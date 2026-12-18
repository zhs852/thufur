//! The ARM64 board. Its memory map is the one EDK2's ARM virtual platform
//! expects: two flash banks at zero, the GIC, the PL011 and PL031, fw_cfg,
//! the GED, PCIe ECAM below RAM and RAM at 1 GiB with the device tree at its
//! start, and a 64-bit PCI window above RAM. Its fixed devices are the
//! platform's, the AHCI controller with the disk and optical drive, and the
//! xHCI with the keyboard and tablet; the catalog's optional PCI devices
//! take the slots the description gives them.
mod acpi;
mod fdt;

use super::{
    Catalog, Images, Pci, Slots, attach,
    drives::{Drives, Media, Storage},
    place,
    runtime::{Control, Parts, Runtime},
    saved, vmware_system,
};
use crate::{
    Error, Result,
    bus::{Backdoor, Bus},
    clock::Clock,
    control::{Board, Inputs},
    device::system::gic::{self, Gic},
    device::vmport::Vmport,
    device::{
        pci::{PciBus, PortWindow, function_path},
        storage::ahci::Ahci,
        system::battery::{self, Battery},
        system::fw_cfg::{self, FwCfg},
        system::ged::{self, Ged},
        system::pflash::{self, Pflash},
        system::pl011::{self, Pl011},
        system::pl031::Pl031,
        system::tpm_tis::TpmTis,
        usb::{
            Speed, UsbDevice, carrier,
            hid::{Keyboard, TabletMouse},
            passthrough::{self, Hub},
            xhci::{self, Xhci},
        },
    },
    exec::{
        Access, ArmBackend, ArmTranslator, Stop, Stopper, Vm,
        arm::{self, ArmVm, Granule, Host, Interrupts},
    },
    host::audio::Ring,
    host::serial::Port,
    host::tpm::Engine,
    irq::Shared,
    machine::smbios::{self, Processor},
    memory::{self, Bytes, GuestAddress, Memory},
    tree::{Saved, Section, Snap, Tree},
};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use thufur_vmm_protocol::{AHCI_DISKS, Boot, Kernel};

const FLASH: [u64; 2] = [0, 0x0400_0000];
const FLASH_SIZE: u64 = 0x0400_0000;
const DISTRIBUTOR: u64 = 0x0800_0000;
const REDISTRIBUTORS: u64 = 0x080a_0000;
const REDISTRIBUTORS_END: u64 = 0x0900_0000;
const UART: u64 = 0x0900_0000;
const RTC: u64 = 0x0901_0000;
const FW_CFG: u64 = 0x0902_0000;
const GED: u64 = 0x0908_0000;
/// The battery's registers and the TPM's TIS window.
const BATTERY: u64 = 0x090c_0000;
pub(super) const TPM: u64 = 0x0c00_0000;
const MMIO: u64 = 0x1000_0000;
const MMIO_SIZE: u64 = 0x2eff_0000;
const PIO: u64 = 0x3eff_0000;
const PIO_SIZE: u64 = 0x1_0000;
const ECAM: u64 = 0x3f00_0000;
/// The 64-bit PCI window, which holds BARs too large for the low one, such
/// as the display adapter's segment. It starts at the first multiple of its
/// size above RAM.
const HIGH_MMIO_SIZE: u64 = 0x8_0000_0000;
/// Sixteen buses.
const ECAM_SIZE: u64 = 0x100_0000;
const RAM: u64 = 0x4000_0000;
fn high_mmio(memory: u64) -> u64 {
    (RAM + memory).next_multiple_of(HIGH_MMIO_SIZE)
}

/// The software GIC's path in the machine tree, which a machine on the
/// in-kernel GIC lacks.
const GIC_PATH: &str = "/intc@8000000";
/// A section with no state, whose presence says the machine has a virtual
/// EL2: the guest found it in the firmware tables and may be running on it.
const EL2_PATH: &str = "/el2";
const PCI_PATH: &str = "/pcie@3f000000";

pub(super) fn storage_and_display() -> (String, String) {
    (
        function_path(PCI_PATH, AHCI_SLOT, 0),
        function_path(PCI_PATH, SLOTS.display, 0),
    )
}

/// The SPIs of PCI INTA–INTD, swizzled by slot.
const PCI_SPI: u32 = 3;
const GED_SPI: u32 = 9;
/// The PMU's private interrupt.
const PMU_INTERRUPT: u32 = 23;
/// Secure physical, non-secure physical, virtual and hypervisor timer PPIs.
const TIMERS: [u32; 4] = [29, gic::PHYSICAL_TIMER, gic::VIRTUAL_TIMER, 26];
/// The UART's, where EDK2's platform and other virtual boards have it.
const UART_SPI: u32 = 1;
/// The AHCI controller's and the xHCI's slots.
const AHCI_SLOT: u8 = 2;
const XHCI_SLOT: u8 = 3;
/// Where the catalog's devices go first.
const SLOTS: Slots = Slots {
    display: 1,
    network: 4,
    sound: 5,
    shared_folder: 6,
};
/// The SATA ports of the hard disks in order around the optical drive's.
const HARD_DISKS: [usize; AHCI_DISKS] = [0, 2, 3, 4, 5];
const OPTICAL_PORT: usize = 1;

/// A boot device's OpenFirmware path, whose root EDK2 takes by its name.
fn boot_path(device: Boot) -> Option<String> {
    let port = match device {
        Boot::Disk(index) => *HARD_DISKS.get(index)?,
        Boot::Optical => OPTICAL_PORT,
        Boot::Floppy => return None,
    };
    Some(format!(
        "/pci@{ECAM:x}/pci8086,2922@{AHCI_SLOT:x}/drive@{port:x}/disk@0"
    ))
}
/// SPIs the software GIC provides.
const SPIS: u32 = 64;

fn gsi(spi: u32) -> u32 {
    32 + spi
}

pub struct Config {
    /// The host facilities to use, normally [`Host::probe`]; a subset runs
    /// the machine as an older host would.
    pub host: Host,
    pub cpus: u32,
    pub memory: u64,
    /// The firmware image, executed in place from the first bank.
    pub firmware: PathBuf,
    /// The UEFI variable store backing the second bank.
    pub variables: PathBuf,
    /// The hard disks' images, qcow2 or raw, on the SATA ports in order
    /// around the optical drive's.
    pub disks: Vec<PathBuf>,
    /// A removable disk, placed after the hard disks, with its image or
    /// empty.
    pub removable: Option<Option<PathBuf>>,
    /// The optical image on the second SATA port, which always has a drive.
    pub optical: Option<PathBuf>,
    pub boot: Vec<Boot>,
    /// Seconds east of UTC that the guest's real-time clock keeps.
    pub zone: i64,
    /// The processor SMBIOS reports; its speed also clocks the PMU's cycle
    /// counter where the VMM emulates it.
    pub processor: Processor,
    pub tpm: Option<PathBuf>,
    pub battery: Option<battery::Status>,
    /// The Thufur Tools session's socket, which the carrier connects to.
    pub tools: Option<PathBuf>,
    /// VMware's backdoor port beyond the display's own calls.
    pub vmport: Option<thufur_vmm_protocol::Vmport>,
    /// The catalog's devices; at most one display.
    pub devices: Vec<Pci>,
    /// Whether the firmware enforces Secure Boot, enrolling Thufur's keys on
    /// an unprovisioned variable store.
    pub secure_boot: bool,
    pub log: Box<dyn Write + Send>,
    /// The host's side of the serial port, on a machine whose guest finds
    /// one; the firmware's output goes there too, as both use the one UART.
    pub serial: Option<Arc<Port>>,
    /// A kernel the firmware starts in place of the boot devices.
    pub kernel: Option<Kernel>,
    /// The backend's [`arm::Config::el1_start`], for a Windows guest.
    pub el1_start: bool,
}

struct El2;

impl Section for El2 {
    fn save(&self) -> Result<Saved<'_>> {
        Ok(Saved::state(Vec::new()))
    }

    fn restore(&self, _: &[u8], _: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        Ok(())
    }
}

/// Facilities fixed when the guest booted, even if the host now offers
/// a different backend or has gained or lost its battery.
pub(crate) struct SavedHost {
    pub(crate) host: Host,
    battery: bool,
}

impl SavedHost {
    pub(crate) fn read(image: &saved::Image, host: Host) -> Result<Self> {
        let host = if image.translated() {
            ArmTranslator::host()
        } else if host.translated || ArmBackend::TRANSLATED {
            return Err(Error::State(
                "the saved machine requires ARM64 hardware virtualization".into(),
            ));
        } else {
            crate::snapshot::decode::<<ArmBackend as Vm>::State>(&image.header.resume.vm).map_err(
                |_| {
                    Error::State(
                        "the saved ARM64 hypervisor state is incompatible with this host".into(),
                    )
                },
            )?;
            host
        };
        let has = |name: &str| image.section(name).is_some();
        let kernel_gic = !has(GIC_PATH);
        let el2 = has(EL2_PATH);
        if kernel_gic && !host.kernel_gic {
            return Err(Error::State(
                "the machine was saved on the in-kernel GIC, which this host lacks".into(),
            ));
        }
        if el2 && !host.el2 {
            return Err(Error::State(
                "the machine was saved with a virtual EL2, which this host lacks".into(),
            ));
        }
        Ok(Self {
            host: Host {
                kernel_gic,
                el2,
                ..host
            },
            battery: has(&super::device_path::<Battery>(BATTERY)),
        })
    }
}

pub(crate) fn build(mut config: Config, saved: Option<&SavedHost>) -> Result<Box<dyn Board>> {
    if let Some(saved) = saved {
        config.battery = saved.battery.then(|| {
            config.battery.unwrap_or(battery::Status {
                online: true,
                ..battery::Status::default()
            })
        });
    }
    if config.host.translated {
        return Ok(Box::new(Arm::<ArmTranslator>::new(config)?));
    }
    Ok(Box::new(Machine::new(config)?))
}

pub type Machine = Arm<ArmBackend>;

pub struct Arm<V: ArmVm> {
    runtime: Runtime<V>,
    ged: Arc<Ged>,
    battery: Option<Arc<Battery>>,
    ahci: Arc<Ahci>,
    keyboard: Arc<Keyboard>,
    tablet: Arc<TabletMouse>,
    catalog: Catalog,
    /// The Thufur Tools carrier, which disconnects with the machine.
    _tools: Option<carrier::Running>,
    usb: Arc<Hub>,
}

impl<V: ArmVm> Arm<V> {
    pub fn new(config: Config) -> Result<Self> {
        let redistributors = u64::from(config.cpus) * gic::REDISTRIBUTOR_SIZE;
        if config.cpus == 0 || REDISTRIBUTORS + redistributors > REDISTRIBUTORS_END {
            return Err(Error::Config(format!(
                "{} vCPUs do not fit the machine",
                config.cpus
            )));
        }
        let host = config.host;
        let granule = if host.granule_4k {
            Granule::K4
        } else {
            Granule::K16
        };
        if config.memory == 0 || !config.memory.is_multiple_of(0x4000) {
            return Err(Error::Config("RAM must be a multiple of 16 KiB".into()));
        }
        let mut tree = Tree::default();
        let clock = Arc::new(Clock::paused_at(0));
        let mmio = Arc::new(Bus::default());
        // A guest's own hypervisor runs wherever the host can give it an EL2.
        let el2 = host.el2 && host.kernel_gic;
        if el2 {
            tree.add(EL2_PATH.into(), Arc::new(El2))?;
        }
        let interrupts = if host.kernel_gic {
            Interrupts::Kernel {
                distributor: DISTRIBUTOR,
                redistributors: REDISTRIBUTORS,
            }
        } else {
            let gic = Gic::new(config.cpus, SPIS)?;
            mmio.insert(DISTRIBUTOR, gic::DISTRIBUTOR_SIZE, gic.distributor())?;
            for cpu in 0..config.cpus {
                mmio.insert(
                    REDISTRIBUTORS + u64::from(cpu) * gic::REDISTRIBUTOR_SIZE,
                    gic::REDISTRIBUTOR_SIZE,
                    gic.redistributor(cpu),
                )?;
            }
            // Restored before the devices that drive its lines.
            tree.add(GIC_PATH.into(), Arc::new(Snap(Arc::clone(&gic))))?;
            Interrupts::Emulated(gic)
        };
        let vm = Arc::new(V::new(
            arm::Config {
                cpus: config.cpus,
                interrupts,
                granule,
                address_bits: 64 - (high_mmio(config.memory) + HIGH_MMIO_SIZE - 1).leading_zeros(),
                cycle_mhz: u32::from(config.processor.mhz),
                pmu_interrupt: PMU_INTERRUPT,
                el2,
                el1_start: config.el1_start,
            },
            Arc::clone(&clock),
        )?);
        let ram = memory::new(&[(RAM, config.memory as usize)])?;
        vm.map(&ram, Access::ReadWrite)?;

        flash(&vm, &mmio, &mut tree, (&config.firmware, &config.variables))?;

        let uart = Arc::new(match &config.serial {
            Some(port) => Pl011::new(port.writer(), Some(vm.line(gsi(UART_SPI))?)),
            None => Pl011::new(config.log, None),
        });
        if let Some(port) = &config.serial {
            port.attach(Arc::downgrade(&uart) as _);
        }
        place(&mmio, &mut tree, UART, &uart)?;
        tree.describe(Arc::new(pl011::Description {
            base: UART,
            line: config.serial.is_some().then_some(UART_SPI),
        }));
        place(&mmio, &mut tree, RTC, &Arc::new(Pl031::new(config.zone)))?;
        let tpm = config.tpm.is_some();
        if let Some(state) = config.tpm {
            let tpm = Arc::new(TpmTis::new(Engine::start(state)?));
            place(&mmio, &mut tree, TPM, &tpm)?;
        }
        let ged = Arc::new(Ged::new(vm.line(gsi(GED_SPI))?));
        place(&mmio, &mut tree, GED, &ged)?;
        tree.describe(Arc::new(ged::Description {
            base: GED,
            line: GED_SPI,
            battery: config.battery.is_some(),
        }));
        let battery = config
            .battery
            .map(|status| -> Result<_> {
                let ged = Arc::clone(&ged);
                let notify = Box::new(move || ged.raise(ged::BATTERY));
                let battery = Arc::new(Battery::new(status, notify)?);
                place(&mmio, &mut tree, BATTERY, &battery)?;
                tree.describe(Arc::new(battery::Acpi::Memory(BATTERY)));
                Ok(battery)
            })
            .transpose()?;
        tree.describe(Arc::new(fw_cfg::Description(FW_CFG)));

        let pio = Arc::<Bus>::default();
        mmio.insert(PIO, PIO_SIZE, Arc::new(PortWindow(Arc::clone(&pio))))?;
        mmio.abort(MMIO, MMIO_SIZE);
        mmio.abort(high_mmio(config.memory), HIGH_MMIO_SIZE);
        // Functions whose pins swizzle to one SPI share it.
        let wires = (0..4)
            .map(|pin| Ok(Shared::new(vm.line(gsi(PCI_SPI + pin))?)))
            .collect::<Result<Vec<_>>>()?;
        let mut pci = PciBus::new(PCI_PATH.into(), &mmio, &pio, &ram, &clock, |slot| {
            Ok(wires[(intx(slot) - PCI_SPI) as usize].source())
        });
        if V::TRANSLATED {
            let vm = Arc::downgrade(&vm);
            pci.watch(Arc::new(move |address, bytes| {
                if let Some(vm) = vm.upgrade() {
                    vm.device_wrote(address, bytes);
                }
            }));
        }
        let images = Images {
            disks: &config.disks,
            removable: config.removable.as_ref().map(Option::as_deref),
            optical: config.optical.as_deref(),
        };
        let mut ports = [None, None, None, None, None, None];
        for (port, drive) in super::drives(images, &HARD_DISKS, OPTICAL_PORT)? {
            ports[port] = Some(drive);
        }
        let ahci = pci.attach::<Ahci>(&mut tree, AHCI_SLOT, ports)?;
        let (keyboard, tablet) = (Arc::<Keyboard>::default(), Arc::<TabletMouse>::default());
        let mut devices: [Option<Arc<dyn UsbDevice>>; xhci::PORTS] = Default::default();
        devices[0] = Some(Arc::clone(&keyboard) as _);
        devices[1] = Some(Arc::clone(&tablet) as _);
        let xhci = pci.attach::<Xhci>(&mut tree, XHCI_SLOT, devices)?;
        // Host devices take the ports the built-in devices leave.
        let hub = Arc::new(
            Hub::default()
                .ports(Arc::clone(&xhci), 2..xhci::USB3_PORT, passthrough::USB2)
                .ports(
                    Arc::clone(&xhci),
                    (xhci::USB3_PORT..xhci::PORTS).filter(|&port| port != xhci::USB3_TOOLS),
                    passthrough::SUPER,
                ),
        );
        let usb = function_path(PCI_PATH, XHCI_SLOT, 0);
        tree.add(
            format!("{usb}/usb@1"),
            Arc::new(Snap(Arc::clone(&keyboard))),
        )?;
        tree.add(format!("{usb}/usb@2"), Arc::new(Snap(Arc::clone(&tablet))))?;
        let tools = config
            .tools
            .map(|socket| {
                let port = (Arc::clone(&xhci), xhci::USB3_TOOLS, Speed::Super);
                super::tools(socket, port, &mut tree, &usb)
            })
            .transpose()?;

        let guest = Arc::clone(&vm) as _;
        let vmware = vmware_system(config.vmport.is_some(), &config.devices);
        let mut catalog = attach(&mut pci, &mut tree, config.devices, SLOTS, &guest)?;
        mmio.insert(ECAM, ECAM_SIZE, Arc::new(pci.finish()))?;

        let device_tree = fdt::build(config.cpus, config.memory, el2, &tree)?;
        ram.write_slice(&device_tree, GuestAddress(RAM))
            .map_err(|e| Error::Config(format!("placing the device tree: {e}")))?;
        let serial = config.serial.is_some().then_some((UART, gsi(UART_SPI)));
        let mut files = acpi::files(
            config.cpus,
            el2,
            tpm,
            serial,
            &tree,
            high_mmio(config.memory),
        );
        files.extend(smbios::files(
            &config.processor,
            smbios::Architecture::Arm64,
            config.cpus,
            &[(RAM, config.memory)],
            if vmware {
                smbios::Identity::Vmware
            } else {
                smbios::Identity::Thufur
            },
        ));
        files.push((
            "opt/org.thufur/secure-boot".into(),
            vec![u8::from(config.secure_boot)],
        ));
        files.push(super::bootorder(&config.boot, boot_path));
        let kernel = match &config.kernel {
            Some(kernel) => super::kernel::items(kernel, false)?,
            None => Vec::new(),
        };
        let fw_cfg = Arc::new(FwCfg::new(ram.clone(), files, kernel)?);
        mmio.insert(FW_CFG, fw_cfg::SIZE, Arc::clone(&fw_cfg) as _)?;
        tree.add(format!("/fw-cfg@{FW_CFG:x}"), Arc::new(Snap(fw_cfg)))?;
        let vmport = config.vmport.as_ref().map(Vmport::new);
        let backdoor = (catalog.display.is_some() || vmport.is_some()).then(|| {
            let display = catalog.display.clone();
            Arc::new(move |registers: &mut [u64; 8]| {
                vmport
                    .as_ref()
                    .is_some_and(|port| port.call(registers, None))
                    || display
                        .as_ref()
                        .is_some_and(|display| display.backdoor(registers))
            }) as Backdoor
        });
        let disks = Box::new(Drives {
            storage: Storage::Ahci(Arc::clone(&ahci)),
            floppy: None,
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
                entry: Some((FLASH[0], RAM)),
                paced: std::mem::take(&mut catalog.paced),
                backdoor,
                disks,
            }),
            ged,
            battery,
            ahci,
            keyboard,
            tablet,
            catalog,
            _tools: tools,
            usb: hub,
        })
    }

    /// Guest RAM, to inspect or save while the vCPUs are stopped.
    pub fn ram(&self) -> &Memory {
        self.runtime.ram()
    }

    pub fn keyboard(&self) -> Arc<Keyboard> {
        Arc::clone(&self.keyboard)
    }

    pub fn stopper(&self) -> Stopper {
        self.runtime.stopper()
    }

    /// Pauses, resumes, saves, resets or quits the running machine; see
    /// [`Control`].
    pub fn control(&self) -> Control {
        self.runtime.control()
    }

    pub fn run(&self) -> Result<Stop> {
        self.runtime.run()
    }
}

impl<V: ArmVm> Board for Arm<V> {
    fn control(&self) -> Control {
        self.runtime.control()
    }

    fn load(&self, image: super::saved::Image) -> Result<()> {
        self.runtime.restore(image)
    }

    fn run(&self) -> Result<Stop> {
        self.runtime.run()
    }

    fn inputs(&self) -> Inputs {
        Inputs {
            power: Some(Arc::clone(&self.ged) as _),
            keyboard: Some(self.keyboard()),
            // The tablet's mouse interface moves for a guest that reads it.
            tablet: Some(Arc::clone(&self.tablet) as _),
            mouse: Some(Arc::clone(&self.tablet) as _),
            battery: self.battery.clone(),
            display: self.catalog.display.clone(),
            media: Some(Arc::new(Media(Storage::Ahci(Arc::clone(&self.ahci))))),
            floppy: None,
            usb: Some(Arc::clone(&self.usb)),
            network: self.catalog.adapters.clone(),
        }
    }

    fn sound(&self) -> Vec<Arc<Ring>> {
        self.catalog.outputs.clone()
    }
}

/// The two flash banks: the firmware's code, executed in place, and the
/// variable store, written through to `variables`.
fn flash(
    vm: &Arc<impl ArmVm>,
    mmio: &Bus,
    tree: &mut Tree,
    (firmware, variables): (&Path, &Path),
) -> Result<()> {
    let code = File::open(firmware)
        .map_err(|e| Error::Config(format!("opening {}: {e}", firmware.display())))?;
    let store = OpenOptions::new()
        .read(true)
        .write(true)
        .open(variables)
        .map_err(|e| Error::Config(format!("opening {}: {e}", variables.display())))?;
    for (base, file, writable) in [(FLASH[0], code, false), (FLASH[1], store, true)] {
        let flash = load(base, &file)?;
        let romd = {
            let (vm, flash) = (Arc::clone(vm), flash.clone());
            Box::new(move |mapped| {
                if mapped {
                    vm.map(&flash, Access::ReadOnly)
                } else {
                    vm.unmap(&flash)
                }
            })
        };
        let file = writable.then_some(file);
        let bank = Arc::new(Pflash::new(flash, base, pflash::ARM, file, romd)?);
        place(mmio, tree, base, &bank)?;
    }
    let banks = FLASH.map(|base| (base, FLASH_SIZE)).to_vec();
    tree.describe(Arc::new(pflash::Description(banks)));
    Ok(())
}

/// The SPI of INTA in `slot`, swizzled as the device tree's interrupt map
/// describes.
fn intx(slot: u8) -> u32 {
    PCI_SPI + u32::from(slot) % 4
}

/// A flash bank holding the start of `file`, the rest erased.
fn load(base: u64, mut file: &File) -> Result<Memory> {
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .map_err(|e| Error::Config(format!("reading flash contents: {e}")))?;
    if contents.len() as u64 > FLASH_SIZE {
        return Err(Error::Config("flash contents exceed the bank".into()));
    }
    contents.resize(FLASH_SIZE as usize, 0xff);
    let flash = memory::new(&[(base, FLASH_SIZE as usize)])?;
    flash
        .write_slice(&contents, GuestAddress(base))
        .map_err(|e| Error::Config(format!("loading flash: {e}")))?;
    Ok(flash)
}
