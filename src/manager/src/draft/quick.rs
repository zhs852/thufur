use super::{Draft, Presets};
use crate::{
    config::{Architecture, Capabilities, Guest},
    storage::images::{MediaSelection, SelectedImage},
};
use std::path::PathBuf;

/// The images Quick Setup installs from.
pub const INSTALLERS: &[&str] = &["iso", "qcow2", "vmdk", "vhd", "vhdx", "vdi", "img", "raw"];

/// Quick Setup's choices, from which it makes the machine anew when one
/// changes.
pub struct Quick {
    pub file: PathBuf,
    /// The disc's name in the machine, or none for a disk image.
    pub disc: Option<String>,
    pub guest: Guest,
    pub architecture: Architecture,
    pub cpus: u32,
    pub memory: u32,
    /// The new disk's size in MiB.
    pub disk_size: Option<u32>,
}

impl Quick {
    /// Takes what the disc installs, Other when it does not tell, and the
    /// preset's processors, memory and disk size; Other, which has no
    /// machine of its own, takes Windows's.
    pub fn new(presets: &Presets, file: PathBuf, selection: MediaSelection) -> Self {
        let image = selection.images.into_iter().next();
        let (disc, system) = image.map_or((None, None), |image| (Some(image.name), image.system));
        let guest = system
            .as_ref()
            .and_then(|system| system.guest)
            .unwrap_or(Guest::Other);
        let architecture = (system.as_ref())
            .and_then(|system| system.architectures.first().copied())
            .unwrap_or(Architecture::HOST);
        let hardware = presets.config(guest).hardware;
        Self {
            file,
            disc,
            guest,
            architecture,
            cpus: hardware.cpus,
            memory: hardware.memory,
            disk_size: (presets.get(guest).disk_default_mib)
                .or(presets.get(Guest::Windows).disk_default_mib),
        }
    }

    /// The system's architectures, the host's own first.
    pub fn architectures(&self) -> Vec<Architecture> {
        let offered = Capabilities::for_guest(self.guest).architectures;
        Architecture::RUNNABLE
            .iter()
            .copied()
            .filter(|architecture| offered.contains(architecture))
            .collect()
    }

    pub fn effective_architecture(&self) -> Architecture {
        let architectures = self.architectures();
        if architectures.contains(&self.architecture) {
            self.architecture
        } else {
            architectures.first().copied().unwrap_or(Architecture::HOST)
        }
    }

    /// The preset's machine on the chosen system and architecture, a
    /// 64-bit one booting from UEFI and x86 from BIOS, that installs from
    /// the disc onto a new disk, or has the disk image as its disk.
    pub fn draft(&self, presets: &Presets) -> Draft {
        let preset = presets.get(self.guest);
        let mut config = presets.config(self.guest);
        if self.guest != Guest::BlackBerry10 {
            let architecture = self.effective_architecture();
            config.select(architecture, architecture != Architecture::X86);
        }
        let hardware = &mut config.hardware;
        hardware.cpus = self.cpus.clamp(1, preset.cpu_max);
        hardware.memory = self.memory.clamp(preset.memory_min, preset.memory_max);
        let mut draft = Draft::new(config, true, self.disk_size);
        let files = [self.file.clone()];
        match &self.disc {
            Some(disc) => {
                let image = SelectedImage {
                    index: 0,
                    name: disc.clone(),
                    system: None,
                };
                draft.add(&files, &[], &[image], &[]);
            }
            None => {
                draft.media.retain(|medium| !medium.is_disk());
                draft.add(&files, &[0], &[], &[]);
            }
        }
        draft
    }
}
