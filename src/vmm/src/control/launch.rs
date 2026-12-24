//! What a [`Launch`] runs on and the machines it builds there.
use super::{Board, Events, Frontend, Launch, Slot};
use crate::{
    Error, Result,
    device::{display, pci::Rom, system::battery},
    exec::{
        ArmBackend, ArmTranslator, Vm,
        arm::{ArmVm, Host},
    },
    host::{
        audio::Microphone,
        display::Sender,
        net::{capture::Capture, user},
    },
    machine::{Network, Nic, Pci, arm, flat, pc, smbios::Processor},
    report::{self, Source},
};
use std::{io::Write, sync::Arc};
use thufur_vmm_protocol::{self as protocol, Event, Platform};

/// Builds each machine of a session around a log, with the disc the manager
/// last chose.
type Build = Box<dyn Fn(Box<dyn Write + Send>, &Slot) -> Result<Box<dyn Board>>>;

enum Execution {
    Arm(Host, Option<arm::SavedHost>),
    Pc(pc::Backend),
    Flat(Option<String>),
}

impl Launch {
    fn execution(&self, host: Host, translate: bool) -> Result<Execution> {
        let machine = &self.machine;
        let image = self.restore.as_ref();
        if let Some(image) = image {
            image.check_machine(machine)?;
        }
        Ok(match &machine.platform {
            Platform::Arm64 { .. } => {
                let saved = image
                    .map(|image| arm::SavedHost::read(image, host))
                    .transpose()?;
                let host = match &saved {
                    Some(saved) => saved.host,
                    None if translate => ArmTranslator::host(),
                    None => host,
                };
                Execution::Arm(host, saved)
            }
            Platform::Pc { .. } => Execution::Pc(pc::Backend::select(machine, translate, image)?),
            Platform::Flat { gdb } => Execution::Flat(gdb.clone()),
        })
    }

    /// The backend a launch would use and why it fell back to translation.
    pub fn backend(&self, translate: bool) -> Result<(&'static str, Option<String>)> {
        let (hypervisor, fallback) = match self.execution(Host::probe(), translate)? {
            Execution::Arm(host, _) if host.translated => {
                (None, host.fallback.map(|e| e.to_string()))
            }
            Execution::Arm(..) => (ArmBackend::HYPERVISOR, None),
            Execution::Pc(backend) => (backend.hypervisor, backend.fallback),
            Execution::Flat(_) => (None, None),
        };
        if let Some(name) = hypervisor {
            return Ok((name, None));
        }
        thufur_translator::codegen::probe().map_err(Error::Config)?;
        Ok(("translator", fallback))
    }
}

pub(super) fn build(
    start: &Launch,
    host: Host,
    events: &Events,
    front: &Frontend,
) -> Result<Build> {
    match start.execution(host, front.translate)? {
        Execution::Flat(gdb) => {
            let machine = start.machine.clone();
            Ok(Box::new(move |log, _| {
                Ok(Box::new(flat::Machine::new(flat::Config {
                    cpus: machine.cpus,
                    memory: u64::from(machine.memory_mib) << 20,
                    image: machine.firmware.code.clone(),
                    log,
                    gdb: gdb.clone(),
                })?))
            }))
        }
        Execution::Pc(backend) => {
            if let Some(reason) = &backend.fallback {
                report::warning(Source::Vmm, format!("{reason}; using the translator"));
            }
            let configure = pc_configuration(start.machine.clone(), events, front)?;
            Ok(Box::new(move |log, slot| {
                let mut config = configure(log);
                if let Some(optical) = &slot.optical {
                    config.optical.clone_from(optical);
                }
                if let (Some(removable), true) = (&mut config.removable, slot.removable_ejected) {
                    *removable = None;
                }
                if let (Some(floppy), Some(image)) = (&mut config.floppy, &slot.floppy) {
                    floppy.image.clone_from(image);
                }
                (backend.build)(config)
            }))
        }
        Execution::Arm(host, saved) => {
            let configure = arm_configuration(start.machine.clone(), host, events, front)?;
            Ok(Box::new(move |log, slot| {
                let mut config = configure(log);
                if let Some(optical) = &slot.optical {
                    config.optical.clone_from(optical);
                }
                if let (Some(removable), true) = (&mut config.removable, slot.removable_ejected) {
                    *removable = None;
                }
                arm::build(config, saved.as_ref())
            }))
        }
    }
}

/// Checks that this VMM has the machine and returns what builds its
/// configuration around a log.
fn arm_configuration(
    machine: protocol::Machine,
    host: Host,
    events: &Events,
    front: &Frontend,
) -> Result<impl Fn(Box<dyn Write + Send>) -> arm::Config + use<>> {
    let unsupported = |what: &str| Err(Error::Config(format!("{what} is not available")));
    let Platform::Arm64 { secure_boot, .. } = machine.platform else {
        return unsupported("this machine");
    };
    if machine.guest == protocol::Guest::BlackBerry10 {
        return unsupported("BlackBerry 10 on ARM64");
    }
    if machine.floppy.is_some() {
        return unsupported("a floppy drive on ARM64");
    }
    let Some(variables) = machine.firmware.variables.clone() else {
        return Err(Error::Config("UEFI needs a variable store".into()));
    };
    let devices = catalog(&machine, events, front)?;
    let serial = front.serial.clone();
    let processor = Processor {
        name: machine.processor.name.clone(),
        mhz: machine.processor.mhz,
    };
    Ok(move |log| arm::Config {
        host,
        cpus: machine.cpus,
        memory: u64::from(machine.memory_mib) << 20,
        firmware: machine.firmware.code.clone(),
        variables: variables.clone(),
        disks: machine.disks.clone(),
        removable: machine.removable.clone(),
        optical: machine.optical.clone(),
        boot: machine.boot.clone(),
        zone: machine.zone,
        processor: processor.clone(),
        tpm: machine.tpm.clone(),
        battery: machine.battery.map(status),
        tools: machine.tools.clone(),
        vmport: machine.vmport.clone(),
        devices: devices.clone(),
        secure_boot,
        log,
        serial: serial.clone(),
        kernel: machine.kernel.clone(),
        el1_start: machine.guest == protocol::Guest::Windows,
    })
}

/// The catalog's devices `machine` names, its display one of the front end's adapters.
fn catalog(machine: &protocol::Machine, events: &Events, front: &Frontend) -> Result<Vec<Pci>> {
    let nic = |network: &protocol::Network| {
        let backend = match &network.backend {
            protocol::NetworkBackend::User { forwards } => {
                let forwards = forwards.iter().map(|forward| user::Forward {
                    protocol: match forward.protocol {
                        protocol::Protocol::Tcp => user::Protocol::Tcp,
                        protocol::Protocol::Udp => user::Protocol::Udp,
                    },
                    host: forward.host,
                    guest: forward.guest,
                });
                Network::User(user::Config {
                    forwards: forwards.collect(),
                    ..if machine.guest == protocol::Guest::BlackBerry10 {
                        user::Config::blackberry()
                    } else {
                        user::Config::default()
                    }
                })
            }
            protocol::NetworkBackend::Bridge { socket, peer, .. } => Network::Socket {
                local: socket.clone(),
                peer: peer.clone(),
            },
        };
        let capture = network
            .capture
            .as_deref()
            .map(|path| {
                Capture::create(path)
                    .map_err(|e| Error::Config(format!("creating {}: {e}", path.display())))
            })
            .transpose()?;
        Ok(Nic {
            mac: network.mac,
            network: backend,
            capture,
        })
    };
    let display = |options: &protocol::Display, board| -> Result<Pci> {
        let adapters = front.adapters.as_ref().ok_or_else(|| {
            Error::Config("this VMM has no display adapter for the machine's display".into())
        })?;
        let leases = match &front.leases {
            Some(leases) => Some(Arc::clone(leases)),
            None => options
                .service
                .as_deref()
                .map(Sender::connect)
                .transpose()?
                .map(Arc::new),
        };
        let native: display::Native = {
            let events = Arc::clone(events);
            Arc::new(move |on| events(Event::NativeDisplay(on)))
        };
        let card = adapters.card(display::Request {
            options,
            board,
            guest: machine.guest,
            leases,
            native,
        })?;
        Ok(Pci::Display(card))
    };
    let devices = machine
        .devices
        .iter()
        .map(|device| match device {
            protocol::Device::Display(options) => match machine.platform {
                Platform::Arm64 { identity, .. } => {
                    display(options, display::Board::Mmio { identity })
                }
                Platform::Pc { .. } => {
                    let rom = std::fs::read(machine.firmware.code.with_file_name(pc::VGA_BIOS))
                        .map_err(|e| Error::Config(format!("reading the VGA BIOS: {e}")))?;
                    display(
                        options,
                        display::Board::Vga {
                            vga_bios: Arc::new(Rom(rom)),
                        },
                    )
                }
                Platform::Flat { .. } => Err(Error::Config("this board has no display".into())),
            },
            protocol::Device::NativeDisplay(options) => match machine.platform {
                Platform::Pc {
                    chipset: protocol::Chipset::Q35,
                    cpu: protocol::X86Cpu::X86_64,
                    firmware: protocol::X86Firmware::Ovmf { .. },
                    ..
                } if machine.guest == protocol::Guest::Windows => display(
                    options,
                    display::Board::Mmio {
                        identity: protocol::Identity::Thufur,
                    },
                ),
                _ => Err(Error::Config(
                    "the native PC display requires x64 Windows on Q35 with UEFI".into(),
                )),
            },
            &protocol::Device::Network(model, ref network) => {
                Ok(Pci::Network(model, nic(network)?))
            }
            &protocol::Device::Sound(model, ref sound) => {
                Ok(Pci::Sound(model, sound.input.then(Microphone::new)))
            }
            protocol::Device::SharedFolder(options) => Ok(Pci::SharedFolder(options.clone())),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(devices)
}

/// Checks that this VMM has the PC machine and returns what builds its
/// configuration around a log.
fn pc_configuration(
    machine: protocol::Machine,
    events: &Events,
    front: &Frontend,
) -> Result<impl Fn(Box<dyn Write + Send>) -> pc::Config + use<>> {
    let Platform::Pc {
        chipset,
        cpu,
        gdb,
        firmware,
    } = machine.platform.clone()
    else {
        return Err(Error::Config("this is not a PC machine".into()));
    };
    if machine.kernel.is_some() && firmware == protocol::X86Firmware::SeaBios {
        return Err(Error::Config("direct kernel boot needs UEFI".into()));
    }
    let blackberry = machine.guest == protocol::Guest::BlackBerry10;
    let devices = catalog(&machine, events, front)?;
    let serial = front.serial.clone();
    let processor = Processor {
        name: machine.processor.name.clone(),
        mhz: machine.processor.mhz,
    };
    let notice: pc::Notice = {
        let events = Arc::clone(events);
        Arc::new(move |text| events(Event::Notice(text)))
    };
    Ok(move |log| pc::Config {
        chipset: match chipset {
            protocol::Chipset::I440fx => pc::Chipset::I440fx,
            protocol::Chipset::Q35 => pc::Chipset::Q35,
        },
        model: pc::model(cpu),
        cpus: machine.cpus,
        memory: u64::from(machine.memory_mib) << 20,
        firmware: machine.firmware.code.clone(),
        variables: machine.firmware.variables.clone(),
        secure_boot: firmware == protocol::X86Firmware::Ovmf { secure_boot: true },
        disks: machine.disks.clone(),
        removable: machine.removable.clone(),
        optical: machine.optical.clone(),
        floppy: machine.floppy.clone(),
        boot: machine.boot.clone(),
        zone: machine.zone,
        processor: processor.clone(),
        devices: devices.clone(),
        tpm: machine.tpm.clone(),
        battery: machine.battery.map(status),
        blackberry,
        boot_device: machine.boot_device.clone(),
        vmport: machine.vmport.clone(),
        notice: Arc::clone(&notice),
        gdb: gdb.clone(),
        log,
        serial: serial.clone(),
        kernel: machine.kernel.clone(),
        tools: machine.tools.clone(),
    })
}

pub(super) fn status(battery: protocol::Battery) -> battery::Status {
    battery::Status {
        present: battery.present,
        online: battery.online,
        charging: battery.charging,
        critical: battery.critical,
        percent: battery.percent,
    }
}
