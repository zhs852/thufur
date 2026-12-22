use super::{BlackBerryDevice, Config, Firmware, Guest};
use serde::{Deserialize, Serialize};
pub use thufur_vmm_protocol::{NetworkModel, SoundModel};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Architecture {
    X86,
    X86_64,
    Aarch64,
}

impl Architecture {
    /// Guest architectures, the host's own first.
    pub const RUNNABLE: &'static [Self] = if cfg!(target_arch = "x86_64") {
        &[Self::X86_64, Self::X86, Self::Aarch64]
    } else {
        &[Self::Aarch64, Self::X86_64, Self::X86]
    };
    /// The host's own architecture, which runs without emulation.
    pub const HOST: Self = Self::RUNNABLE[0];

    /// Whether the host's processor runs the architecture itself.
    pub fn native(self) -> bool {
        self == Self::HOST || (self == Self::X86 && Self::HOST == Self::X86_64)
    }

    pub fn firmware(self) -> &'static str {
        match self {
            Self::Aarch64 => "uefi-arm64-code.fd",
            Self::X86 | Self::X86_64 => "uefi-x86_64-code.fd",
        }
    }

    /// The bundle's UEFI variable store, in `Firmware`, made from the
    /// firmware's store of the same name.
    pub fn vars_file(self) -> &'static str {
        match self {
            Self::Aarch64 => "Firmware/uefi-arm64-vars.fd",
            Self::X86 | Self::X86_64 => "Firmware/uefi-x86_64-vars.fd",
        }
    }

    pub fn vars_name(self) -> &'static str {
        self.vars_file().trim_start_matches("Firmware/")
    }

    /// Whether its machines may boot from BIOS; ARM64's boot from UEFI alone.
    pub fn bios(self) -> bool {
        self != Self::Aarch64
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Chipset {
    I440fx,
    Q35,
    Virt,
}

impl Chipset {
    pub fn name(self) -> &'static str {
        match self {
            Self::I440fx => "i440FX",
            Self::Q35 => "Q35",
            Self::Virt => "Thufur Virt",
        }
    }

    /// How many data disks the chipset's controller holds beside the system
    /// disk and the optical drive: PIIX IDE's two free positions, or AHCI's
    /// four free ports.
    pub fn disks(self) -> usize {
        match self {
            Self::I440fx => thufur_vmm_protocol::IDE_DISKS,
            Self::Q35 | Self::Virt => thufur_vmm_protocol::AHCI_DISKS,
        }
    }

    pub fn supports(self, architecture: Architecture) -> bool {
        matches!(
            (self, architecture),
            (Self::Virt, Architecture::Aarch64)
                | (
                    Self::I440fx | Self::Q35,
                    Architecture::X86 | Architecture::X86_64
                )
        )
    }
}

/// What a machine may carry. Every board carries the catalog's devices but
/// BlackBerry 10's, which carries only those it was made for; `recommended`
/// names the models this guest has drivers for, each list's default first;
/// the app offers the whole catalog with those first.
#[derive(Debug, Serialize)]
pub struct Capabilities {
    pub blackberry_devices: &'static [BlackBerryDevice],
    pub architectures: &'static [Architecture],
    pub chipsets: &'static [Chipset],
    pub uefi_architectures: &'static [Architecture],
    pub uefi_chipsets: &'static [Chipset],
    /// The architectures whose machines carry Thufur Tools, for which an
    /// agent and its image exist.
    pub guest_tools_architectures: &'static [Architecture],
    pub sound_cards: &'static [SoundModel],
    /// The sound cards that record from the host's sound input.
    pub recording_sound_cards: Vec<SoundModel>,
    pub network_adapters: &'static [NetworkModel],
    pub disks: [DiskLimit; 3],
    pub boards: [Board; 3],
    pub recommended: Recommended,
}

#[derive(Debug, Serialize)]
pub struct Board {
    pub architecture: Architecture,
    /// The guest's chipsets for the architecture, the default first.
    pub chipsets: Vec<Chipset>,
    pub uefi_chipsets: Vec<Chipset>,
    pub bios: bool,
}

#[derive(Debug, Serialize)]
pub struct DiskLimit {
    pub chipset: Chipset,
    pub disks: usize,
}

#[derive(Debug, Serialize)]
pub struct Recommended {
    pub sound_cards: &'static [SoundModel],
    pub network_adapters: [Adapters; 3],
}

#[derive(Debug, Serialize)]
pub struct Adapters {
    pub architecture: Architecture,
    pub adapters: &'static [NetworkModel],
}

impl Capabilities {
    pub fn board(&self, architecture: Architecture) -> &Board {
        let board = self
            .boards
            .iter()
            .find(|board| board.architecture == architecture);
        board.expect("a board for each architecture")
    }

    /// Every sound card, those the guest has drivers for first.
    pub fn sound_choices(&self) -> Vec<SoundModel> {
        recommended_first(self.recommended.sound_cards, self.sound_cards)
    }

    /// Every network adapter, those the guest has drivers for first.
    pub fn network_choices(&self, architecture: Architecture) -> Vec<NetworkModel> {
        let recommended = self.recommended.network_adapters(architecture);
        recommended_first(recommended, self.network_adapters)
    }
}

fn recommended_first<T: Copy + PartialEq>(recommended: &[T], all: &[T]) -> Vec<T> {
    let others = all.iter().filter(|model| !recommended.contains(model));
    recommended.iter().chain(others).copied().collect()
}

impl Recommended {
    pub fn network_adapters(&self, architecture: Architecture) -> &'static [NetworkModel] {
        self.network_adapters
            .iter()
            .find(|each| each.architecture == architecture)
            .unwrap()
            .adapters
    }
}

/// Each architecture's recommended adapters: `pc` on the x86 ones.
const fn adapters(pc: &'static [NetworkModel], arm64: &'static [NetworkModel]) -> [Adapters; 3] {
    [
        Adapters {
            architecture: Architecture::X86,
            adapters: pc,
        },
        Adapters {
            architecture: Architecture::X86_64,
            adapters: pc,
        },
        Adapters {
            architecture: Architecture::Aarch64,
            adapters: arm64,
        },
    ]
}

impl Capabilities {
    pub fn for_guest(guest: Guest) -> Self {
        use {Architecture::*, Chipset::*, NetworkModel::*};
        let recommended = match guest {
            Guest::BlackBerry10 => Recommended {
                sound_cards: &[SoundModel::Es1371],
                network_adapters: adapters(&[Pcnet], &[Pcnet]),
            },
            Guest::Windows => Recommended {
                sound_cards: &[SoundModel::Hda, SoundModel::Ac97],
                network_adapters: adapters(&[Rtl8139], &[Vmxnet3]),
            },
            // Every sound card and adapter here has a driver in the kernel;
            // PCnet's is not built for ARM64.
            Guest::Linux => Recommended {
                sound_cards: &[SoundModel::Hda, SoundModel::Ac97, SoundModel::Es1371],
                network_adapters: adapters(&[Vmxnet3, Rtl8139, Pcnet], &[Vmxnet3, Rtl8139]),
            },
            Guest::Other => Recommended {
                sound_cards: &[SoundModel::Hda, SoundModel::Ac97, SoundModel::Es1371],
                network_adapters: adapters(&[Rtl8139, Vmxnet3, Pcnet], &[Vmxnet3, Rtl8139, Pcnet]),
            },
        };
        let blackberry = guest == Guest::BlackBerry10;
        let (architectures, chipsets, uefi_architectures, uefi_chipsets): (&[_], &[_], &[_], &[_]) =
            if blackberry {
                (&[X86_64], &[I440fx], &[], &[])
            } else {
                (
                    &[X86, X86_64, Aarch64],
                    &[I440fx, Q35, Virt],
                    &[X86_64, Aarch64],
                    &[Q35, Virt],
                )
            };
        let (sound_cards, network_adapters): (&[_], &[_]) = if blackberry {
            (&[SoundModel::Es1371], &[Pcnet])
        } else {
            (&SoundModel::ALL, &NetworkModel::ALL)
        };
        let boards = [X86, X86_64, Aarch64].map(|architecture| {
            let chipsets: Vec<_> = (chipsets.iter().copied())
                .filter(|chipset| chipset.supports(architecture))
                .collect();
            let uefi = uefi_architectures.contains(&architecture);
            Board {
                architecture,
                uefi_chipsets: (chipsets.iter().copied())
                    .filter(|chipset| uefi && uefi_chipsets.contains(chipset))
                    .collect(),
                chipsets,
                bios: architecture.bios(),
            }
        });
        Capabilities {
            blackberry_devices: if blackberry {
                &[
                    BlackBerryDevice::AllTouch1280x768,
                    BlackBerryDevice::Keyboard720x720,
                    BlackBerryDevice::AllTouch1280x720,
                    BlackBerryDevice::Keyboard1440x1440,
                    BlackBerryDevice::Classic720x720,
                ]
            } else {
                &[]
            },
            architectures,
            chipsets,
            uefi_architectures,
            uefi_chipsets,
            guest_tools_architectures: match guest {
                Guest::Windows => &[X86, X86_64, Aarch64],
                Guest::Linux => &[X86_64, Aarch64],
                _ => &[],
            },
            sound_cards,
            recording_sound_cards: (sound_cards.iter().copied())
                .filter(|card| card.records())
                .collect(),
            network_adapters,
            disks: [I440fx, Q35, Virt].map(|chipset| DiskLimit {
                chipset,
                disks: chipset.disks(),
            }),
            boards,
            recommended,
        }
    }
}

impl Config {
    pub fn capabilities(&self) -> Capabilities {
        Capabilities::for_guest(self.guest.kind)
    }

    pub fn supports_guest_tools(&self) -> bool {
        self.capabilities()
            .guest_tools_architectures
            .contains(&self.hardware.architecture)
    }

    /// Whether the shared folder is a virtio-fs device, which Linux mounts
    /// with no driver of Thufur's; other guests reach it through the agent.
    pub fn has_shared_folder_device(&self) -> bool {
        self.guest.kind == Guest::Linux && self.supports_guest_tools()
    }

    /// Whether VMware's backdoor port serves its guest RPC: on a PC or an
    /// ARM64 machine that keeps the setting on. BlackBerry 10's board has no
    /// such port.
    pub fn has_vmport(&self) -> bool {
        self.hardware.vmport && self.guest.kind != Guest::BlackBerry10
    }

    pub fn sound_card(&self) -> SoundModel {
        let recommended = self.capabilities().recommended;
        self.audio.model.unwrap_or(recommended.sound_cards[0])
    }

    pub fn network_adapter(&self) -> NetworkModel {
        let recommended = self.capabilities().recommended;
        let architecture = self.hardware.architecture;
        let default = recommended.network_adapters(architecture)[0];
        self.network.model.unwrap_or(default)
    }

    /// Moves the machine to `architecture`, onto the first of the guest's
    /// chipsets for it unless its own is one, only those booting from UEFI,
    /// and with UEFI, if `uefi`. A chipset without UEFI boots from BIOS, and
    /// Secure Boot goes with UEFI. Then clears the devices the guest has no
    /// drivers for there.
    pub fn select(&mut self, architecture: Architecture, uefi: bool) {
        let capabilities = self.capabilities();
        let board = capabilities.board(architecture);
        if self.hardware.architecture != architecture {
            self.graphics.identity = crate::graphics::Identity::Automatic;
        }
        self.hardware.architecture = architecture;
        let chipsets = if uefi && !board.uefi_chipsets.is_empty() {
            &board.uefi_chipsets
        } else {
            &board.chipsets
        };
        if !chipsets.contains(&self.hardware.chipset)
            && let Some(&first) = chipsets.first()
        {
            self.hardware.chipset = first;
        }
        let supports_uefi = board.uefi_chipsets.contains(&self.hardware.chipset);
        self.boot.firmware = if !board.bios || (supports_uefi && (uefi || self.boot.uefi())) {
            Firmware::Uefi
        } else {
            Firmware::Bios
        };
        if !self.boot.uefi() {
            self.boot.secure_boot = false;
        }
        self.drop_unrecommended();
    }

    /// Clears the sound card and network adapter the guest has no drivers
    /// for on this architecture, which then follow the defaults.
    pub fn drop_unrecommended(&mut self) {
        let recommended = self.capabilities().recommended;
        if (self.audio.model).is_some_and(|card| !recommended.sound_cards.contains(&card)) {
            self.audio.model = None;
        }
        let adapters = recommended.network_adapters(self.hardware.architecture);
        if (self.network.model).is_some_and(|adapter| !adapters.contains(&adapter)) {
            self.network.model = None;
        }
    }

    pub fn supports_uefi(&self) -> bool {
        let supported = self.capabilities();
        supported
            .uefi_architectures
            .contains(&self.hardware.architecture)
            && supported.uefi_chipsets.contains(&self.hardware.chipset)
    }

    pub fn validate_hardware(&self) -> Result<(), String> {
        let supported = self.capabilities();
        if !supported
            .architectures
            .contains(&self.hardware.architecture)
            || !supported.chipsets.contains(&self.hardware.chipset)
            || !self.hardware.chipset.supports(self.hardware.architecture)
            || self
                .guest
                .blackberry_device
                .is_some_and(|device| !supported.blackberry_devices.contains(&device))
            || (self.audio.model).is_some_and(|card| !supported.sound_cards.contains(&card))
            || (self.network.model)
                .is_some_and(|adapter| !supported.network_adapters.contains(&adapter))
        {
            return Err("The selected hardware is not supported by this operating system.".into());
        }
        if self.boot.uefi() && !self.supports_uefi() {
            return Err("UEFI is not supported by this architecture and chipset.".into());
        }
        if !self.hardware.architecture.bios() && !self.boot.uefi() {
            return Err("ARM64 virtual machines require UEFI.".into());
        }
        if self.boot.secure_boot && !self.boot.uefi() {
            return Err("Secure Boot requires UEFI.".into());
        }
        if !supported.blackberry_devices.is_empty() && self.guest.blackberry_device.is_none() {
            return Err("Choose a BlackBerry device type.".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Firmware;

    #[test]
    fn chipsets_limit_the_disks() {
        let mut config =
            Config::blank("Test", Guest::Windows, Some(Architecture::Aarch64)).unwrap();
        let disks = (1..=5).map(|n| format!("Disks/Data {n}.qcow2"));
        config.storage.media.extend(disks);
        assert!(config.validate().is_err());
        config.storage.media.remove(0);
        config.validate().unwrap();
        // A machine needs no disk, as a live system's does not.
        config.storage.media = vec!["Images/Live.iso".into()];
        config.validate().unwrap();
        // An entry names its folder.
        config.storage.media = vec!["Live.iso".into()];
        assert!(config.validate().is_err());
    }

    #[test]
    fn boards_follow_the_hardware_rules() {
        for guest in [
            Guest::Windows,
            Guest::Linux,
            Guest::BlackBerry10,
            Guest::Other,
        ] {
            let mut config = Config::blank("Test", guest, None).unwrap();
            if guest != Guest::BlackBerry10 {
                assert_eq!(config.hardware.architecture, Architecture::HOST);
            }
            config.boot.secure_boot = false;
            let capabilities = config.capabilities();
            for board in &capabilities.boards {
                let offered = capabilities.architectures.contains(&board.architecture);
                for chipset in [Chipset::I440fx, Chipset::Q35, Chipset::Virt] {
                    for firmware in [Firmware::Bios, Firmware::Uefi] {
                        config.hardware.architecture = board.architecture;
                        (config.hardware.chipset, config.boot.firmware) = (chipset, firmware);
                        let boots = match firmware {
                            Firmware::Uefi => board.uefi_chipsets.contains(&chipset),
                            Firmware::Bios => board.bios && board.chipsets.contains(&chipset),
                        };
                        assert_eq!(config.validate_hardware().is_ok(), offered && boots);
                    }
                }
            }
            // A machine moved to an offered architecture runs there, with
            // UEFI where it was asked for and the board has it.
            for &architecture in capabilities.architectures {
                for uefi in [false, true] {
                    let mut moved = Config::blank("Test", guest, None).unwrap();
                    moved.select(architecture, uefi);
                    let board = capabilities.board(architecture);
                    assert!(moved.validate_hardware().is_ok());
                    assert!(!uefi || moved.boot.uefi() || board.uefi_chipsets.is_empty());
                }
            }
        }
        // Moving drops the adapter the guest has no driver for there.
        let mut config =
            Config::blank("Test", Guest::Windows, Some(Architecture::Aarch64)).unwrap();
        config.network.model = Some(NetworkModel::Vmxnet3);
        config.graphics.identity = crate::graphics::Identity::Thufur;
        config.select(Architecture::X86_64, true);
        assert_eq!(config.network.model, None);
        assert_eq!(config.hardware.chipset, Chipset::Q35);
        assert!(!config.svga3());
        config.graphics.identity = crate::graphics::Identity::Thufur;
        assert!(config.svga3());
        config.guest.kind = Guest::Linux;
        assert!(!config.svga3());
        config.guest.kind = Guest::Windows;
        config.boot.firmware = Firmware::Bios;
        assert!(!config.svga3());
    }

    #[test]
    fn floppies_need_a_bios() {
        let mut config = Config::blank("Test", Guest::Other, Some(Architecture::X86)).unwrap();
        config.storage.media.push("Floppies/Boot.img".into());
        config.validate().unwrap();
        config.hardware.architecture = Architecture::X86_64;
        (config.hardware.chipset, config.boot.firmware) = (Chipset::Q35, Firmware::Uefi);
        assert!(config.validate().is_err());
    }

    #[test]
    fn kernels_need_uefi_and_input_a_recording_card() {
        let mut config = Config::blank("Test", Guest::Linux, Some(Architecture::X86_64)).unwrap();
        config.boot.kernel = Some(crate::KernelConfig {
            image: "Image".into(),
            initrd: None,
            cmdline: "console=ttyS0".into(),
        });
        config.validate().unwrap();
        config.boot.firmware = Firmware::Bios;
        assert!(config.validate().is_err());
        config.boot.firmware = Firmware::Uefi;
        config.audio.input = true;
        config.audio.model = Some(SoundModel::Es1371);
        assert!(config.validate().is_err());
        config.audio.model = Some(SoundModel::Ac97);
        config.validate().unwrap();
    }
}
