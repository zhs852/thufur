//! The machine description the VMM runs for a configuration.
use crate::{Architecture, Chipset, Config, Guest, Medium, NetworkConfig, Protocol, host::battery};
use std::path::{Path, PathBuf};
use thufur_vmm_protocol as protocol;

impl NetworkConfig {
    pub fn user_backend(&self) -> protocol::NetworkBackend {
        let forwards = self
            .port_mappings
            .iter()
            .map(|mapping| protocol::Forward {
                protocol: match mapping.protocol {
                    Protocol::Tcp => protocol::Protocol::Tcp,
                    Protocol::Udp => protocol::Protocol::Udp,
                },
                host: mapping.host_port,
                guest: mapping.guest_port,
            })
            .collect();
        protocol::NetworkBackend::User { forwards }
    }
}

/// The files and services a machine description names.
pub struct Files<'a> {
    /// The bundle, which relative kernel paths are in.
    pub bundle: &'a Path,
    pub disks: &'a [PathBuf],
    /// The removable disk, after the hard disks, with its image or empty.
    pub removable: Option<Option<&'a Path>>,
    pub optical: Option<&'a Path>,
    pub floppy: Option<protocol::Floppy>,
    pub firmware: &'a Path,
    pub variables: PathBuf,
    pub tpm: Option<PathBuf>,
    /// The Thufur Tools session's socket, for a machine that carries them.
    pub tools: Option<PathBuf>,
    /// The socket of the session serving the backdoor port's guest RPC.
    pub vmport: Option<PathBuf>,
    /// The socket of the session serving the shared folder's device.
    pub shared_folder: Option<PathBuf>,
    /// The render backend the device library loads.
    pub backend: &'a Path,
    /// The display receiver's service; a front end that shows the display
    /// itself has none.
    pub service: Option<&'a str>,
}

/// The machine `config` describes with a display adapter of
/// `graphics_memory` MiB, or none, the adapter's `identity`, the host's
/// `battery` and the network `backend`, on the files given.
pub fn machine(
    config: &Config,
    graphics_memory: Option<u32>,
    identity: protocol::Identity,
    battery: Option<battery::State>,
    backend: protocol::NetworkBackend,
    files: Files,
) -> protocol::Machine {
    let guest = match config.guest.kind {
        Guest::Windows => protocol::Guest::Windows,
        Guest::BlackBerry10 => protocol::Guest::BlackBerry10,
        // Nothing in a machine is Linux's alone.
        Guest::Linux | Guest::Other => protocol::Guest::Other,
    };
    let arm64 = config.hardware.architecture == Architecture::Aarch64;
    let display = graphics_memory.map(|memory| {
        let options = protocol::Display {
            graphics_memory_mib: memory,
            backend: files.backend.into(),
            auto_resize: config.graphics.auto_resize,
            service: files.service.map(Into::into),
        };
        if !arm64 && config.supports_adapter_identity() && identity == protocol::Identity::Thufur {
            protocol::Device::NativeDisplay(options)
        } else {
            protocol::Device::Display(options)
        }
    });
    let network = config.network.enabled.then(|| {
        let mac = match backend {
            protocol::NetworkBackend::Bridge { mac, .. } => mac,
            protocol::NetworkBackend::User { .. } => {
                thufur_platform::guest_mac(config.id.as_bytes())
            }
        };
        let network = protocol::Network {
            mac,
            backend,
            capture: None,
        };
        protocol::Device::Network(config.network_adapter(), network)
    });
    let sound = config.audio.enabled.then(|| {
        let sound = protocol::Sound {
            input: config.audio.input,
        };
        protocol::Device::Sound(config.sound_card(), sound)
    });
    let shared_folder = config.has_shared_folder_device().then(|| {
        protocol::Device::SharedFolder(protocol::SharedFolder {
            session: files.shared_folder.clone(),
        })
    });
    let blackberry = config.guest.kind == Guest::BlackBerry10;
    protocol::Machine {
        guest,
        platform: platform(config, identity),
        cpus: config.hardware.cpus,
        memory_mib: config.hardware.memory,
        firmware: protocol::Firmware {
            code: files.firmware.into(),
            variables: config.boot.uefi().then_some(files.variables),
        },
        disks: files.disks.to_vec(),
        removable: files.removable.map(|image| image.map(Path::to_path_buf)),
        optical: files.optical.map(Path::to_path_buf),
        floppy: files.floppy,
        boot: boot(config),
        // Windows keeps local time in its real-time clock.
        zone: if config.guest.kind == Guest::Windows {
            crate::host::utc_offset()
        } else {
            0
        },
        processor: protocol::Processor {
            name: crate::host::brand(),
            mhz: u16::try_from(crate::host::cpu_mhz()).unwrap_or(0),
        },
        tpm: files.tpm,
        battery: battery.map(battery::State::protocol),
        devices: [display, network, sound, shared_folder]
            .into_iter()
            .flatten()
            .collect(),
        tools: files.tools.filter(|_| config.supports_guest_tools()),
        vmport: config.has_vmport().then_some(protocol::Vmport {
            session: files.vmport,
        }),
        boot_device: config
            .guest
            .blackberry_device
            .filter(|_| blackberry)
            .map(|device| device.menu_label().into()),
        serial: config.hardware.serial,
        kernel: config.boot.kernel.as_ref().map(|kernel| protocol::Kernel {
            image: files.bundle.join(&kernel.image),
            initrd: kernel
                .initrd
                .as_ref()
                .map(|initrd| files.bundle.join(initrd)),
            cmdline: kernel.cmdline.clone(),
        }),
    }
}

/// The boot devices in the storage list's order: each disk in its place and
/// each drive in its first image's, the optical drive last while it has
/// none.
fn boot(config: &Config) -> Vec<protocol::Boot> {
    let mut disks = 0..;
    let mut boot: Vec<_> = config
        .storage
        .media()
        .map(|medium| match medium {
            Medium::Disk(_) => protocol::Boot::Disk(disks.next().unwrap()),
            Medium::Optical(_) => protocol::Boot::Optical,
            Medium::Floppy(_) => protocol::Boot::Floppy,
        })
        .collect();
    boot.push(protocol::Boot::Optical);
    let mut seen = Vec::new();
    boot.retain(|device| {
        let first = !seen.contains(device);
        seen.push(*device);
        first
    });
    boot
}

pub fn platform(config: &Config, identity: protocol::Identity) -> protocol::Platform {
    if config.hardware.architecture == Architecture::Aarch64 {
        protocol::Platform::Arm64 {
            secure_boot: config.boot.secure_boot,
            identity,
        }
    } else {
        protocol::Platform::Pc {
            chipset: match config.hardware.chipset {
                Chipset::Q35 => protocol::Chipset::Q35,
                _ => protocol::Chipset::I440fx,
            },
            cpu: match config.hardware.architecture {
                Architecture::X86 => protocol::X86Cpu::P6,
                _ => protocol::X86Cpu::X86_64,
            },
            firmware: if config.boot.uefi() {
                protocol::X86Firmware::Ovmf {
                    secure_boot: config.boot.secure_boot,
                }
            } else {
                protocol::X86Firmware::SeaBios
            },
            gdb: None,
        }
    }
}
