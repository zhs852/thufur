//! The i440FX chipset: the host bridge, the PIIX3 functions, the PIIX4's
//! power management and PIIX IDE, and a second PIIX3 UHCI for the host's
//! USB devices.
use super::{
    Attached, Storage, Usb, Wires, attach_tablet, bus,
    interrupts::{Route, isa, lines},
    power,
};
use crate::{
    Result,
    device::{
        storage::ide::{self, Ide},
        system::{
            piix::{self, I440fx, Piix3, Pm, PmOptions},
            power::{APM, APM_SIZE, Apm, Gpe},
        },
        usb::uhci::{self, Uhci},
    },
    machine::{self, Boot, Images, Slots},
    tree::Tree,
};
use std::sync::{Arc, OnceLock};

pub(super) const STORAGE: (u8, u8) = (CHIPSET_SLOT, IDE_FUNCTION);
pub(super) const SLOTS: Slots = Slots {
    display: 2,
    network: 3,
    sound: 4,
    shared_folder: 7,
};
/// The USB 2 controller's slot, after the catalog's.
const EHCI_SLOT: u8 = 5;
/// A second PIIX3 UHCI, as QEMU adds one, whose two ports take the host's
/// full- and low-speed devices.
const UHCI_SLOT: u8 = 6;
const CHIPSET_SLOT: u8 = 1;
const IDE_FUNCTION: u8 = 1;
const USB_FUNCTION: u8 = 2;
const PM_FUNCTION: u8 = 3;
/// The IDE positions of the hard disks in order: the primary's master and
/// slave, then the secondary's slave; the optical drive is the secondary
/// master.
const HARD_DISKS: [usize; thufur_vmm_protocol::IDE_DISKS] = [0, 1, 3];
const OPTICAL: usize = 2;

pub(super) fn boot_path(device: Boot) -> Option<String> {
    let position = match device {
        Boot::Disk(index) => *HARD_DISKS.get(index)?,
        Boot::Optical => OPTICAL,
        Boot::Floppy => return Some(super::floppy_path(CHIPSET_SLOT)),
    };
    Some(format!(
        "/pci@i0cf8/ide@{CHIPSET_SLOT:x},{IDE_FUNCTION:x}/drive@{:x}/disk@{:x}",
        position / 2,
        position % 2
    ))
}

pub(super) fn attach<'a>(
    parts: &Wires<'_, impl super::X86Vm>,
    images: Images,
    tree: &mut Tree,
) -> Result<Attached<'a>> {
    let route = Arc::<OnceLock<Route>>::default();
    let mut pci = bus(parts, lines(&route));
    pci.attach::<I440fx>(tree, 0, Arc::clone(parts.shadows) as _)?;
    let irq: piix::Irq = {
        let irqs = Arc::clone(parts.irqs);
        Arc::new(move |irq, source, level| irqs.set(irq, source, level))
    };
    let piix3 = pci.attach::<Piix3>(tree, CHIPSET_SLOT, irq)?;
    let _ = route.set(Box::new(move |slot, pin, source| {
        piix3.line(slot, pin, source)
    }));
    let options = ide::Options {
        drives: {
            let mut drives = [[None, None], [None, None]];
            for (position, drive) in machine::drives(images, &HARD_DISKS, OPTICAL)? {
                drives[position / 2][position % 2] = Some(drive);
            }
            drives
        },
        lines: [isa(parts.irqs, 14), isa(parts.irqs, 15)],
    };
    let ide = pci.attach_function::<Ide>(tree, CHIPSET_SLOT, IDE_FUNCTION, options)?;
    for (index, (ports, control)) in ide::PORTS.into_iter().zip(ide::CONTROL).enumerate() {
        let command = Arc::new(ide::Ports(Arc::clone(&ide), index));
        parts.pio.insert(ports, ide::PORTS_SIZE, command)?;
        let control_port = Arc::new(ide::ControlPort(Arc::clone(&ide), index));
        parts.pio.insert(control, 1, control_port)?;
    }
    let power = power(parts);
    let options = PmOptions {
        power: Arc::clone(&power),
        pio: Arc::clone(parts.pio),
    };
    pci.attach_function::<Pm>(tree, CHIPSET_SLOT, PM_FUNCTION, options)?;
    let gpe = Gpe {
        power: Arc::clone(&power),
        half: piix::GPE_SIZE / 2,
    };
    parts.pio.insert(piix::GPE, piix::GPE_SIZE, Arc::new(gpe))?;
    let apm = Arc::new(Apm(Arc::clone(&power)));
    parts.pio.insert(APM, APM_SIZE, apm)?;
    let uhci = attach_tablet(&mut pci, tree, parts, (CHIPSET_SLOT, USB_FUNCTION), false)?;
    let options = uhci::Options {
        devices: Default::default(),
        queue: Arc::clone(parts.queue),
        ich9: false,
    };
    let second = pci.attach::<Uhci>(tree, UHCI_SLOT, options)?;
    Ok(Attached {
        pci,
        power,
        storage: Storage::Ide(ide),
        usb: Usb {
            ehci: (EHCI_SLOT, 0),
            uhci,
            second_uhci: Some(second),
            xhci: None,
        },
        mch: None,
        slots: SLOTS,
    })
}
