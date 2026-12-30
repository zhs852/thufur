//! The PC boards: the PC's memory map, with the firmware at the top of the
//! address space and its alias below 1 MiB behind the PAM registers; the
//! PICs, the I/O APIC, the PIT, the RTC, the HPET and the keyboard
//! controller; the chipset, [`i440fx`] or [`q35`], with the disk and
//! optical drive; the floppy drive with the DMA controllers, on a machine
//! that has one; and the catalog's optional PCI devices. The display's VGA
//! core takes the legacy window and ports.
mod acpi;
mod boot_menu;
mod firmware;
mod i440fx;
mod interrupts;
mod ports;
mod q35;
mod shadow;

use super::{
    Catalog, Images, Pci, Slots, attach,
    drives::{Drives, Floppy, Media, Storage},
    open, place,
    runtime::{Control, Parts, Runtime},
    vmware_system,
};
use crate::{
    Error, Result,
    bus::Bus,
    clock::Clock,
    control::{Board, Inputs},
    device::{
        display::Adapter,
        pci::{Ecam, PciBus, function_path},
        storage::fdc::{self, Fdc},
        system::{
            battery::{self, Battery},
            dma::{self, Dma},
            fw_cfg::{self, FwCfg},
            hpet::{self, Hpet},
            i8042::{self, I8042},
            ich9::{self, Mch},
            ioapic::{self, Ioapic},
            pic::{self, Pic},
            pit::{self, Pit},
            power::{self, Power},
            rtc::{self, Rtc},
            tpm_tis::TpmTis,
            uart::{self, Uart},
        },
        usb::{
            Speed, UsbDevice, carrier,
            ehci::{self, Ehci},
            hid::Tablet,
            passthrough::{self, Hub},
            uhci::{self, Uhci},
            xhci::{self, Xhci},
        },
        vga::{self, Vga},
        vmport::Vmport,
    },
    exec::{
        Stop, X86Backend,
        x86::{self, Message, Model, X86Vm},
    },
    host::{audio::Ring, serial::Port, tpm::Engine},
    irq::Line,
    machine::smbios::{self, Processor},
    memory::{self, Memory},
    timer::Queue,
    tree::{Snap, Tree},
};
use boot_menu::BootMenu;
pub use boot_menu::Notice;
use interrupts::{Irqs, Messages, isa};
use ports::{Coprocessor, DEBUG, Debug, FastGate, Gates, PowerOff, SystemControl};
use shadow::{SHADOW, SHADOW_SIZE, Shadows};
use std::{
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use thufur_vmm_protocol::{Kernel, X86Cpu};

/// The VGA BIOS, beside the BIOS.
pub const VGA_BIOS: &str = "vgabios-x86.bin";

/// Where RAM stops below 4 GiB at most, for the PCI window above it.
const LOW_MEMORY: u64 = 0xe000_0000;
const HIGH_MEMORY: u64 = 1 << 32;
const ONE_MIB: u64 = 1 << 20;
/// Conventional memory, up to the VGA window.
const CONVENTIONAL: u64 = 0xa_0000;

const PCI_PATH: &str = "/pci@cf8";

pub(super) fn storage_and_display(chipset: thufur_vmm_protocol::Chipset) -> (String, String) {
    let ((slot, function), slots) = match chipset {
        thufur_vmm_protocol::Chipset::Q35 => (q35::STORAGE, q35::SLOTS),
        thufur_vmm_protocol::Chipset::I440fx => (i440fx::STORAGE, i440fx::SLOTS),
    };
    (
        function_path(PCI_PATH, slot, function),
        function_path(PCI_PATH, slots.display, 0),
    )
}
/// The TPM's window, where the firmware and guests look for it.
pub(super) const TPM: u64 = 0xfed4_0000;
/// The battery's ports.
const BATTERY: u16 = 0xb00;

pub struct Config {
    pub chipset: Chipset,
    pub model: Model,
    pub cpus: u32,
    pub memory: u64,
    /// The firmware image, which ends at the top of the address space: a
    /// BIOS, or OVMF's code with its `variables` below it.
    pub firmware: PathBuf,
    pub variables: Option<PathBuf>,
    /// Whether OVMF enrolls its keys in a variable store that has none.
    pub secure_boot: bool,
    /// The hard disks' images, qcow2 or raw, in order on the chipset's
    /// controller.
    pub disks: Vec<PathBuf>,
    /// A removable disk, placed after the hard disks, with its image or
    /// empty.
    pub removable: Option<Option<PathBuf>>,
    /// The optical image, whose drive always exists.
    pub optical: Option<PathBuf>,
    /// The floppy drive, which the BIOS alone boots from.
    pub floppy: Option<thufur_vmm_protocol::Floppy>,
    pub boot: Vec<super::Boot>,
    /// Seconds east of UTC that the guest's real-time clock keeps.
    pub zone: i64,
    pub processor: Processor,
    /// The catalog's devices, one of them the display.
    pub devices: Vec<Pci>,
    pub tpm: Option<PathBuf>,
    pub battery: Option<battery::Status>,
    /// The guest is BlackBerry 10, which keeps its time by PIT ticks rather
    /// than the RTC's.
    pub blackberry: bool,
    /// VMware's backdoor port beyond the display's own calls.
    pub vmport: Option<thufur_vmm_protocol::Vmport>,
    /// The entry of BlackBerry 10's boot menu to choose.
    pub boot_device: Option<String>,
    /// What tells the user the boot menu needs them.
    pub notice: Notice,
    pub gdb: Option<String>,
    pub log: Box<dyn Write + Send>,
    /// The host's side of the first serial port, on a machine that has one.
    pub serial: Option<Arc<Port>>,
    /// A kernel OVMF starts in place of the boot devices.
    pub kernel: Option<Kernel>,
    /// The session the Thufur Tools carrier connects to, on the USB 2
    /// controller's first port.
    pub tools: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Chipset {
    I440fx,
    Q35,
}

/// A floppy controller's OpenFirmware path under the ISA bridge at `slot`,
/// as SeaBIOS looks for it.
fn floppy_path(slot: u8) -> String {
    format!("/pci@i0cf8/isa@{slot:x}/fdc@{:04x}/floppy@0", fdc::BASE)
}

struct Wires<'a, V: X86Vm> {
    mmio: &'a Arc<Bus>,
    pio: &'a Arc<Bus>,
    ram: &'a Memory,
    clock: &'a Arc<Clock>,
    queue: &'a Arc<Queue>,
    pic: &'a Arc<Pic>,
    irqs: &'a Arc<Irqs>,
    ioapic: &'a Arc<Ioapic>,
    vm: &'a Arc<V>,
    shadows: &'a Arc<Shadows<V>>,
    tablet: &'a Arc<Tablet>,
}

/// The chipset's USB controllers.
struct Usb {
    /// The USB 2 controller's slot and function.
    ehci: (u8, u8),
    /// The USB 1 controller, whose first port holds the tablet, and another
    /// for the host's devices on a chipset without an xHCI.
    uhci: Arc<Uhci>,
    second_uhci: Option<Arc<Uhci>>,
    /// The slot of the xHCI that takes the host's USB devices, on a chipset
    /// whose guests have its driver.
    xhci: Option<u8>,
}

struct Attached<'a> {
    pci: PciBus<'a>,
    power: Arc<Power>,
    storage: Storage,
    usb: Usb,
    /// The host bridge that opens the PCIe configuration window.
    mch: Option<Arc<Mch>>,
    /// Where the catalog's devices go first.
    slots: Slots,
}

/// A bus over `parts` whose DMA writes reach the VM.
fn bus<'a, V: X86Vm>(
    parts: &Wires<'_, V>,
    intx: impl Fn(u8, u8) -> Result<Box<dyn Line>> + 'a,
) -> PciBus<'a> {
    let mut pci = PciBus::bare(
        PCI_PATH.into(),
        parts.mmio,
        parts.pio,
        parts.ram,
        parts.clock,
        intx,
    );
    pci.messages(Arc::new(Messages(Arc::downgrade(parts.vm))));
    if V::TRANSLATED {
        let vm = Arc::downgrade(parts.vm);
        pci.watch(Arc::new(move |address, bytes| {
            if let Some(vm) = vm.upgrade() {
                vm.device_wrote(address, bytes);
            }
        }));
    }
    pci
}

fn power(parts: &Wires<'_, impl X86Vm>) -> Arc<Power> {
    Power::new(power::Options {
        sci: interrupts::sci(parts.irqs),
        clock: Arc::clone(parts.clock),
        queue: Arc::clone(parts.queue),
        sleep: Box::new(PowerOff(Arc::clone(parts.vm))),
    })
}

/// Puts the tablet on `function` of `slot`, a UHCI controller, whose other
/// port is free.
fn attach_tablet(
    pci: &mut PciBus<'_>,
    tree: &mut Tree,
    parts: &Wires<'_, impl X86Vm>,
    (slot, function): (u8, u8),
    ich9: bool,
) -> Result<Arc<Uhci>> {
    let mut devices: [Option<Arc<dyn UsbDevice>>; uhci::PORTS] = Default::default();
    devices[0] = Some(Arc::clone(parts.tablet) as _);
    let options = uhci::Options {
        devices,
        queue: Arc::clone(parts.queue),
        ich9,
    };
    let uhci = pci.attach_function::<Uhci>(tree, slot, function, options)?;
    let path = format!("{PCI_PATH}/{slot:02x}.{function}/usb@1");
    tree.add(path, Arc::new(Snap(Arc::clone(parts.tablet))))?;
    Ok(uhci)
}

/// What the board wires into its vCPUs. The interrupt controllers come
/// once the VM exists, as the PICs drive its INTR, and before any vCPU runs.
struct Wiring {
    controllers: OnceLock<Controllers>,
    vmport: Option<Arc<Vmport>>,
    /// The display adapter, whose driver's calls also come through the
    /// backdoor.
    adapter: OnceLock<Weak<dyn Adapter>>,
}

struct Controllers {
    pic: Arc<Pic>,
    ioapic: Arc<Ioapic>,
    irqs: Arc<Irqs>,
}

impl Controllers {
    /// The PICs on `vm`'s INTR and the I/O APIC sending it messages.
    fn new(vm: &Arc<impl X86Vm>, blackberry: bool) -> Self {
        let pic = Pic::new(vm.intr(), blackberry);
        let ioapic = {
            let vm = Arc::downgrade(vm);
            Ioapic::new(Box::new(
                move |pin, destination, logical, mode, vector, level| {
                    // The I/O APIC's other modes do not reach these machines.
                    if let (Some(vm), 0 | 1 | 4 | 5) = (vm.upgrade(), mode) {
                        vm.pin_message(
                            pin,
                            Message {
                                destination,
                                logical,
                                mode,
                                vector,
                                level,
                            },
                        );
                    }
                },
            ))
        };
        let irqs = Irqs::new(Arc::clone(&pic), Arc::clone(&ioapic));
        Self { pic, ioapic, irqs }
    }
}

impl Wiring {
    fn controllers(&self) -> &Controllers {
        let controllers = self.controllers.get();
        controllers.expect("interrupt controllers wired before the vCPUs run")
    }
}

impl x86::Board for Wiring {
    fn acknowledge(&self) -> u8 {
        self.controllers().pic.acknowledge()
    }

    fn eoi(&self, vector: u8) {
        self.controllers().ioapic.eoi(vector);
    }

    fn apic_restored(&self, levels: &[u32; 8], cpus: usize) {
        self.controllers().ioapic.apic_restored(levels, cpus);
    }

    fn ferr(&self) {
        self.controllers().irqs.ferr(true);
    }

    fn backdoor(&self, registers: &mut [u64; 8], rates: Option<(u64, u64)>) -> bool {
        let display = self.adapter.get().and_then(Weak::upgrade);
        self.vmport
            .as_ref()
            .is_some_and(|port| port.call(registers, rates))
            || display.is_some_and(|display| display.backdoor(registers))
    }
}

/// The VM of `config`'s processors, wired to the board, with its interrupt
/// controllers.
fn processors<V: X86Vm>(config: &Config, clock: &Arc<Clock>) -> Result<(Arc<V>, Arc<Wiring>)> {
    let hz = match config.processor.mhz {
        0 => 1_000_000_000,
        mhz => u64::from(mhz) * 1_000_000,
    };
    let wiring = Arc::new(Wiring {
        controllers: OnceLock::new(),
        vmport: config.vmport.as_ref().map(Vmport::new),
        adapter: OnceLock::new(),
    });
    let vm = V::new(
        x86::Config {
            cpus: config.cpus,
            brand: config.processor.name.clone(),
            hz,
            model: config.model,
            debugger: config.gdb.clone().map(|address| x86::Debugger {
                address,
                waits: false,
            }),
        },
        Some(Arc::clone(&wiring) as _),
        Arc::clone(clock),
    )?;
    let _ = (wiring.controllers).set(Controllers::new(&vm, config.blackberry));
    Ok((vm, wiring))
}

/// RAM: `low` below 4 GiB, mapped around the legacy window, and `high`
/// above it.
fn ram(vm: &impl X86Vm, low: u64, high: u64) -> Result<Memory> {
    let ranges: Vec<(u64, usize)> = [(0, low), (HIGH_MEMORY, high)]
        .into_iter()
        .filter(|&(_, size)| size != 0)
        .map(|(base, size)| (base, size as usize))
        .collect();
    let ram = memory::new(&ranges)?;
    vm.map_part(&ram, 0, CONVENTIONAL, 0, true)?;
    vm.map_part(&ram, ONE_MIB, low - ONE_MIB, ONE_MIB, true)?;
    if high != 0 {
        vm.map_part(&ram, HIGH_MEMORY, high, HIGH_MEMORY, true)?;
    }
    Ok(ram)
}

/// The chips beside the chipset: the PICs, the I/O APIC, the PIT with the
/// system control port, the RTC, the HPET, the keyboard controller with the
/// A20 gates, and the coprocessor's error port.
fn chips(
    parts: &Wires<'_, impl X86Vm>,
    tree: &mut Tree,
    config: &Config,
    (low, high): (u64, u64),
) -> Result<Arc<I8042>> {
    let (pio, mmio, irqs, ioapic) = (parts.pio, parts.mmio, parts.irqs, parts.ioapic);
    place(pio, tree, pic::MASTER, parts.pic)?;
    place(mmio, tree, ioapic::BASE, ioapic)?;

    // The HPET's legacy mode takes IRQ 0 and 8 from the PIT and the RTC.
    let legacy = Arc::<AtomicBool>::default();
    let pit = Pit::new(
        interrupts::gated(irqs, 0, &legacy),
        Arc::clone(parts.clock),
        parts.queue,
    );
    place(pio, tree, pit::BASE, &pit)?;
    let control = SystemControl {
        pit,
        clock: Arc::clone(parts.clock),
    };
    pio.insert(0x61, 1, Arc::new(control))?;
    let rtc = Rtc::new(
        interrupts::gated(irqs, 8, &legacy),
        Arc::clone(parts.clock),
        parts.queue,
        config.zone,
        !config.blackberry,
    );
    firmware::cmos(&rtc, config, low, high);
    place(pio, tree, rtc::BASE, &rtc)?;
    let hpet = {
        let (ioapic, legacy) = (Arc::clone(ioapic), Arc::clone(&legacy));
        Hpet::new(
            Arc::clone(parts.clock),
            parts.queue,
            Box::new(move |pin, level| ioapic.set(pin.into(), level)),
            Box::new(move |on| legacy.store(on, Ordering::Release)),
        )
    };
    place(mmio, tree, hpet::BASE, &hpet)?;

    let gates = Gates::new(Arc::clone(parts.vm));
    let keyboard = I8042::new(isa(irqs, 1), isa(irqs, 12), Box::new(Arc::clone(&gates)));
    place(pio, tree, i8042::DATA, &keyboard)?;
    pio.insert(0x92, 1, Arc::new(FastGate(gates)))?;
    pio.insert(0xf0, 1, Arc::new(Coprocessor(Arc::clone(irqs))))?;
    Ok(keyboard)
}

/// Floppy drive A: with the DMA controllers, on a machine whose storage
/// lists floppy images.
fn floppy(
    parts: &Wires<'_, impl X86Vm>,
    tree: &mut Tree,
    config: &Config,
) -> Result<Option<Arc<Fdc>>> {
    let Some(floppy) = &config.floppy else {
        return Ok(None);
    };
    if config.variables.is_some() {
        return Err(Error::Config("UEFI has no floppy drive".into()));
    }
    let dma = Dma::new(parts.ram.clone());
    place(parts.pio, tree, dma::FIRST, &dma)?;
    let fdc = Fdc::new(floppy.drive, isa(parts.irqs, fdc::IRQ), &dma);
    if let Some(path) = &floppy.image {
        fdc.change(Some(open(path, false)?))?;
    }
    place(parts.pio, tree, fdc::BASE, &fdc)?;
    tree.describe(Arc::new(acpi::Floppy));
    Ok(Some(fdc))
}

/// The chipset's USB 2 controller, which holds the Thufur Tools carrier at
/// `tools` while it is connected, and the ports the host's USB devices take:
/// an xHCI's every port, or else the USB 2 controller's past the carrier's
/// at high speed and the USB 1 controllers' past the tablet's at full and
/// low speed.
fn usb(
    pci: &mut PciBus<'_>,
    tree: &mut Tree,
    parts: &Wires<'_, impl X86Vm>,
    usb: Usb,
    (tools, ich9): (Option<PathBuf>, bool),
) -> Result<(Arc<Hub>, Option<carrier::Running>)> {
    let options = ehci::Options {
        devices: Default::default(),
        queue: Arc::clone(parts.queue),
        ich9,
    };
    let (slot, function) = usb.ehci;
    let ehci = pci.attach_function::<Ehci>(tree, slot, function, options)?;
    let controller = function_path(PCI_PATH, slot, function);
    let tools = tools
        .map(|socket| {
            let port = (Arc::clone(&ehci), 0, Speed::High);
            super::tools(socket, port, tree, &controller)
        })
        .transpose()?;
    let hub = match usb.xhci {
        Some(slot) => {
            let xhci = pci.attach::<Xhci>(tree, slot, Default::default())?;
            Hub::default()
                .ports(Arc::clone(&xhci), 0..xhci::USB3_PORT, passthrough::USB2)
                .ports(xhci, xhci::USB3_PORT..xhci::PORTS, passthrough::SUPER)
        }
        None => {
            let hub = Hub::default()
                .ports(Arc::clone(&ehci), 1..ehci::PORTS, passthrough::HIGH)
                .ports(usb.uhci, 1..uhci::PORTS, passthrough::USB1);
            match usb.second_uhci {
                Some(second) => hub.ports(second, 0..uhci::PORTS, passthrough::USB1),
                None => hub,
            }
        }
    };
    Ok((Arc::new(hub), tools))
}

/// COM1, connected to the host's side of the port.
fn serial(parts: &Wires<'_, impl X86Vm>, tree: &mut Tree, port: &Arc<Port>) -> Result<()> {
    let uart = Arc::new(Uart::new(isa(parts.irqs, uart::COM1_IRQ), port.writer()));
    port.attach(Arc::downgrade(&uart) as _);
    place(parts.pio, tree, uart::COM1, &uart)?;
    tree.describe(Arc::new(acpi::Com1));
    Ok(())
}

/// The display's VGA core in the legacy window and at the legacy ports.
fn vga(parts: &Wires<'_, impl X86Vm>, core: &Arc<Vga>) -> Result<()> {
    let ports = Arc::new(vga::Ports(Arc::clone(core)));
    parts.pio.insert(vga::PORTS, vga::PORTS_SIZE, ports)?;
    let ports = Arc::new(vga::VbePorts(Arc::clone(core)));
    parts
        .pio
        .insert(vga::VBE_PORTS, vga::VBE_PORTS_SIZE, ports)?;
    let window = Arc::new(vga::Window(Arc::clone(core)));
    parts.mmio.insert(vga::WINDOW, vga::WINDOW_SIZE, window)
}

/// The firmware's files: the ACPI tables over the devices `tree` describes,
/// SMBIOS, the memory map and the boot order.
fn files(
    config: &Config,
    (low, high): (u64, u64),
    (tpm, vmware): (bool, bool),
    tree: &Tree,
) -> Vec<(String, Vec<u8>)> {
    let mut files = match config.chipset {
        Chipset::I440fx => acpi::files(config.cpus, low, tpm, tree),
        Chipset::Q35 => {
            let ecam = match config.variables {
                Some(_) => ich9::ECAM_OVMF,
                None => ich9::ECAM_BIOS,
            };
            acpi::q35::files(config.cpus, low, HIGH_MEMORY + high, ecam, tpm, tree)
        }
    };
    let mut ranges = vec![(0, low)];
    if high != 0 {
        ranges.push((HIGH_MEMORY, high));
    }
    files.extend(smbios::files(
        &config.processor,
        smbios::Architecture::X86 {
            long_mode: config.model == Model::X86_64,
        },
        config.cpus,
        &ranges,
        if vmware {
            smbios::Identity::VmwarePc
        } else {
            smbios::Identity::Thufur
        },
    ));
    files.push(("etc/e820".into(), firmware::e820(low, high)));
    files.push(("etc/show-boot-menu".into(), vec![0, 0]));
    files.push(super::bootorder(
        &config.boot,
        match config.chipset {
            Chipset::I440fx => i440fx::boot_path,
            Chipset::Q35 => q35::boot_path,
        },
    ));
    if config.variables.is_some() {
        files.push((
            "opt/org.thufur/secure-boot".into(),
            vec![u8::from(config.secure_boot)],
        ));
    }
    files
}

pub type Machine = Pc<X86Backend>;

pub struct Pc<V: X86Vm> {
    runtime: Runtime<V>,
    keyboard: Arc<I8042>,
    tablet: Arc<Tablet>,
    power: Arc<Power>,
    battery: Option<Arc<Battery>>,
    storage: Storage,
    floppy: Option<Arc<Fdc>>,
    catalog: Catalog,
    boot_menu: Option<Arc<BootMenu>>,
    /// The queue stops with the machine.
    _timers: Arc<Queue>,
    /// The PCIe configuration window, which the host bridge opens.
    _ecam: Option<Arc<Ecam>>,
    _tools: Option<carrier::Running>,
    usb: Arc<Hub>,
}

pub(crate) struct Backend {
    pub hypervisor: Option<&'static str>,
    pub fallback: Option<String>,
    pub build: fn(Config) -> Result<Box<dyn Board>>,
}

pub(crate) fn model(cpu: X86Cpu) -> Model {
    match cpu {
        X86Cpu::P6 => Model::P6,
        X86Cpu::X86_64 => Model::X86_64,
    }
}

impl Backend {
    fn for_vm<V: X86Vm + 'static>() -> Self {
        Self {
            hypervisor: V::HYPERVISOR,
            fallback: None,
            build: |config| Ok(Box::new(Pc::<V>::new(config)?)),
        }
    }

    pub fn select(
        machine: &thufur_vmm_protocol::Machine,
        translate: bool,
        saved: Option<&super::saved::Image>,
    ) -> Result<Self> {
        #[cfg(all(any(target_os = "linux", windows), target_arch = "x86_64"))]
        let fallback = {
            use crate::exec::X86Accelerator;
            use thufur_platform::hypervisor;
            let thufur_vmm_protocol::Platform::Pc { cpu, gdb, .. } = &machine.platform else {
                return Err(Error::Config("the machine is not a PC".into()));
            };
            let requested = saved.map_or_else(
                || !translate && machine.guest != thufur_vmm_protocol::Guest::BlackBerry10,
                |image| !image.translated(),
            ) && (gdb.is_none() || X86Accelerator::debuggable());
            let fallback = if !requested {
                None
            } else if !hypervisor::native_process() {
                Some("x86 hardware virtualization requires a native process".into())
            } else if let Some(reason) = hypervisor::obstacle() {
                Some(reason.to_string())
            } else if saved.is_some() {
                None
            } else {
                match X86Accelerator::probe(machine.cpus, model(*cpu)) {
                    Ok(()) => None,
                    Err(error @ Error::Hypervisor { .. }) => Some(error.to_string()),
                    Err(error) => return Err(error),
                }
            };
            if requested && fallback.is_none() {
                return Ok(Self::for_vm::<X86Accelerator>());
            }
            fallback
        };
        #[cfg(not(all(any(target_os = "linux", windows), target_arch = "x86_64")))]
        let fallback = {
            let _ = (machine, translate);
            None
        };
        if saved.is_some_and(|image| !image.translated()) {
            return Err(Error::State(
                "the saved machine requires x86 hardware virtualization".into(),
            ));
        }
        Ok(Self {
            fallback,
            ..Self::for_vm::<X86Backend>()
        })
    }
}

impl<V: X86Vm> Pc<V> {
    pub fn new(mut config: Config) -> Result<Self> {
        if config.cpus == 0 || config.memory < 2 * ONE_MIB || !config.memory.is_multiple_of(4096) {
            return Err(Error::Config("the machine's size is not valid".into()));
        }
        let low = match config.chipset {
            Chipset::I440fx => config.memory.min(LOW_MEMORY),
            Chipset::Q35 => q35::low_memory(config.memory),
        };
        let high = config.memory - low;
        let mut tree = Tree::default();
        let clock = Arc::new(Clock::paused_at(0));
        let queue = Queue::new(Arc::clone(&clock))
            .map(Arc::new)
            .map_err(|e| Error::Config(format!("starting the timers: {e}")))?;
        let (mmio, pio) = (Arc::<Bus>::default(), Arc::<Bus>::default());
        let (vm, wiring) = processors::<V>(&config, &clock)?;
        let ram = ram(vm.as_ref(), low, high)?;
        let rom = firmware::map(&vm, &config, &mmio, &mut tree)?;
        let shadows = Shadows::new(Arc::clone(&vm), ram.clone(), rom)?;
        mmio.insert(SHADOW, SHADOW_SIZE, Arc::clone(&shadows) as _)?;

        let Controllers { pic, ioapic, irqs } = wiring.controllers();
        let tablet = Arc::<Tablet>::default();
        let parts = Wires {
            mmio: &mmio,
            pio: &pio,
            ram: &ram,
            clock: &clock,
            queue: &queue,
            pic,
            irqs,
            ioapic,
            vm: &vm,
            shadows: &shadows,
            tablet: &tablet,
        };
        let keyboard = chips(&parts, &mut tree, &config, (low, high))?;
        let floppy = floppy(&parts, &mut tree, &config)?;
        let images = Images {
            disks: &config.disks,
            removable: config.removable.as_ref().map(Option::as_deref),
            optical: config.optical.as_deref(),
        };
        let Attached {
            mut pci,
            power,
            storage,
            usb,
            mch,
            slots,
        } = match config.chipset {
            Chipset::I440fx => i440fx::attach(&parts, images, &mut tree)?,
            Chipset::Q35 => q35::attach(&parts, images, &mut tree)?,
        };
        let tools = (config.tools.take(), config.chipset == Chipset::Q35);
        let (usb, tools) = self::usb(&mut pci, &mut tree, &parts, usb, tools)?;

        let tpm = config.tpm.take();
        let with_tpm = tpm.is_some();
        if let Some(state) = tpm {
            let tpm = Arc::new(TpmTis::new(Engine::start(state)?));
            place(&mmio, &mut tree, TPM, &tpm)?;
        }
        if let Some(port) = &config.serial {
            serial(&parts, &mut tree, port)?;
        }
        let battery = config
            .battery
            .map(|status| -> Result<_> {
                let power = Arc::clone(&power);
                let notify = Box::new(move || power.raise(power::GPE_BATTERY));
                let battery = Arc::new(Battery::new(status, notify)?);
                place(&pio, &mut tree, BATTERY.into(), &battery)?;
                tree.describe(Arc::new(acpi::Battery(BATTERY)));
                Ok(battery)
            })
            .transpose()?;

        let guest = Arc::clone(&vm) as _;
        let vmware = vmware_system(config.vmport.is_some(), &config.devices);
        let devices = std::mem::take(&mut config.devices);
        let mut catalog = attach(&mut pci, &mut tree, devices, slots, &guest)?;
        if let Some(display) = &catalog.display {
            let _ = wiring.adapter.set(Arc::downgrade(display));
        }
        let core = catalog.display.as_ref().and_then(|display| display.vga());
        if let Some(core) = &core {
            vga(&parts, core)?;
        }
        let ecam = mch.map(|mch| {
            let ecam = Arc::new(pci.ecam());
            mch.connect(&ecam);
            ecam
        });
        let reset = {
            let vm = Arc::clone(&vm);
            move || vm.power(Stop::Reset)
        };
        let ports = Arc::new(pci.finish_ports(reset));
        pio.insert(
            crate::device::pci::CONFIG_PORTS,
            crate::device::pci::CONFIG_PORTS_SIZE,
            ports,
        )?;

        let files = files(&config, (low, high), (with_tpm, vmware), &tree);
        let items = firmware::items(config.cpus, config.memory, config.kernel.as_ref())?;
        let fw_cfg = Arc::new(FwCfg::new(ram.clone(), files, items)?);
        let ports = Arc::new(fw_cfg::Ports(Arc::clone(&fw_cfg)));
        pio.insert(fw_cfg::PORTS, fw_cfg::PORTS_SIZE, ports)?;
        let ports = Arc::new(fw_cfg::DmaPorts(Arc::clone(&fw_cfg)));
        pio.insert(fw_cfg::DMA_PORTS, fw_cfg::DMA_PORTS_SIZE, ports)?;
        let section = Arc::new(Snap(fw_cfg));
        tree.add(format!("/fw-cfg@{:x}", fw_cfg::PORTS), section)?;
        pio.insert(DEBUG, 1, Arc::new(Debug(Mutex::new(config.log))))?;

        let boot_menu = config.boot_device.zip(core).map(|(label, core)| {
            let keys = Arc::clone(&keyboard) as _;
            BootMenu::start(label, core, keys, Arc::clone(&clock), &queue, config.notice)
        });
        let disks = Box::new(Drives {
            storage: storage.clone(),
            floppy: floppy.clone(),
        });
        Ok(Self {
            runtime: Runtime::new(Parts {
                vm,
                clock,
                mmio,
                pio,
                cpus: config.cpus,
                ram,
                tree,
                entry: None,
                paced: std::mem::take(&mut catalog.paced),
                backdoor: None,
                disks,
            }),
            keyboard,
            tablet,
            power,
            battery,
            storage,
            floppy,
            catalog,
            boot_menu,
            _timers: queue,
            _ecam: ecam,
            _tools: tools,
            usb,
        })
    }
}

impl<V: X86Vm> Board for Pc<V> {
    fn control(&self) -> Control {
        self.runtime.control()
    }

    fn load(&self, image: super::saved::Image) -> Result<()> {
        if let Some(menu) = &self.boot_menu {
            menu.stop();
        }
        self.runtime.restore(image)
    }

    fn run(&self) -> Result<Stop> {
        self.runtime.run()
    }

    fn inputs(&self) -> Inputs {
        Inputs {
            power: Some(Arc::clone(&self.power) as _),
            keyboard: Some(Arc::clone(&self.keyboard) as _),
            tablet: Some(Arc::clone(&self.tablet) as _),
            // The PS/2 mouse moves for every guest from the firmware on.
            mouse: Some(Arc::clone(&self.keyboard) as _),
            battery: self.battery.clone(),
            display: self.catalog.display.clone(),
            media: Some(Arc::new(Media(self.storage.clone()))),
            floppy: self
                .floppy
                .as_ref()
                .map(|fdc| Arc::new(Floppy(Arc::clone(fdc))) as _),
            usb: Some(Arc::clone(&self.usb)),
            network: self.catalog.adapters.clone(),
        }
    }

    fn sound(&self) -> Vec<Arc<Ring>> {
        self.catalog.outputs.clone()
    }
}
