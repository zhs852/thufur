//! The Q35 chipset: the memory controller hub with the PCIe configuration
//! window, the ICH9 LPC bridge with the ACPI registers, AHCI, and USB in
//! slot 29: UHCI for the tablet and EHCI with no device, each with its own
//! ports, as neither hands one to the other. An xHCI in slot 4 takes the
//! host's USB devices, which the guests Q35 serves drive in-box.
use super::{
    Attached, Storage, Usb, Wires, attach_tablet, bus,
    interrupts::{Route, lines},
    power,
};
use crate::{
    Result,
    device::{
        storage::ahci::Ahci,
        system::{
            ich9::{ECAM_BIOS, Lpc, LpcOptions, Mch, MchOptions},
            piix,
            power::{APM, APM_SIZE, Apm},
        },
    },
    machine::{self, Boot, Images, Slots},
    tree::Tree,
};
use std::sync::{Arc, OnceLock};

const LPC_SLOT: u8 = 0x1f;
pub(super) const STORAGE: (u8, u8) = (LPC_SLOT, AHCI_FUNCTION);
pub(super) const SLOTS: Slots = Slots {
    display: 1,
    network: 2,
    sound: 3,
    shared_folder: 5,
};
const AHCI_FUNCTION: u8 = 2;
const USB_SLOT: u8 = 0x1d;
const EHCI_FUNCTION: u8 = 7;
/// The xHCI for the host's USB devices, past the catalog's usual slots.
const XHCI_SLOT: u8 = 4;
/// The AHCI port of the optical drive.
const OPTICAL_PORT: usize = 2;
/// The SATA ports of the hard disks in order.
const HARD_DISKS: [usize; thufur_vmm_protocol::AHCI_DISKS] = [0, 1, 3, 4, 5];

pub(super) fn boot_path(device: Boot) -> Option<String> {
    let port = match device {
        Boot::Disk(index) => *HARD_DISKS.get(index)?,
        Boot::Optical => OPTICAL_PORT,
        Boot::Floppy => return Some(super::floppy_path(LPC_SLOT)),
    };
    Some(format!(
        "/pci@i0cf8/pci8086,2922@{LPC_SLOT:x},{AHCI_FUNCTION:x}/drive@{port:x}/disk@0"
    ))
}

/// RAM below 4 GiB, which stops short of the configuration window and, past
/// its size, leaves firmware 2 GiB of room.
pub(super) fn low_memory(memory: u64) -> u64 {
    if memory >= ECAM_BIOS {
        0x8000_0000
    } else {
        memory
    }
}

pub(super) fn attach<'a>(
    parts: &Wires<'_, impl super::X86Vm>,
    images: Images,
    tree: &mut Tree,
) -> Result<Attached<'a>> {
    let route = Arc::<OnceLock<Route>>::default();
    let mut pci = bus(parts, lines(&route));
    let options = MchOptions {
        shadow: Arc::clone(parts.shadows) as _,
        mmio: Arc::clone(parts.mmio),
    };
    let mch = pci.attach::<Mch>(tree, 0, options)?;
    let power = power(parts);
    let irq: piix::Irq = {
        let irqs = Arc::clone(parts.irqs);
        Arc::new(move |irq, source, level| irqs.set_pic(irq, source, level))
    };
    let pin = {
        let ioapic = Arc::clone(parts.ioapic);
        Arc::new(move |pin, level| ioapic.set(pin, level))
    };
    let options = LpcOptions {
        power: Arc::clone(&power),
        pio: Arc::clone(parts.pio),
        irq,
        pin,
    };
    let lpc = pci.attach::<Lpc>(tree, LPC_SLOT, options)?;
    let _ = route.set(Box::new(move |slot, pin, source| {
        lpc.line(slot, pin, source)
    }));
    let mut drives = [None, None, None, None, None, None];
    for (port, drive) in machine::drives(images, &HARD_DISKS, OPTICAL_PORT)? {
        drives[port] = Some(drive);
    }
    let ahci = pci.attach_function::<Ahci>(tree, LPC_SLOT, AHCI_FUNCTION, drives)?;
    let apm = Arc::new(Apm(Arc::clone(&power)));
    parts.pio.insert(APM, APM_SIZE, apm)?;
    let uhci = attach_tablet(&mut pci, tree, parts, (USB_SLOT, 0), true)?;
    Ok(Attached {
        pci,
        power,
        storage: Storage::Ahci(ahci),
        usb: Usb {
            ehci: (USB_SLOT, EHCI_FUNCTION),
            uhci,
            second_uhci: None,
            xhci: Some(XHCI_SLOT),
        },
        mch: Some(mch),
        slots: SLOTS,
    })
}
