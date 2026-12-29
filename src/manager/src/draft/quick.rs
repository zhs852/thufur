use super::{Draft, Presets};
use crate::{
    config::{Architecture, Capabilities, Guest},
    storage::images::{MediaSelection, SelectedImage},
};
use std::path::PathBuf;

pub const INSTALLERS: &[&str] = &["iso", "qcow2", "vmdk", "vhd", "vhdx", "vdi", "img", "raw"];

pub struct Quick {
    pub file: PathBuf,
    pub disc: Option<SelectedImage>,
    pub guest: Guest,
    pub architecture: Architecture,
    pub cpus: u32,
    pub memory: u32,
    /// The new disk's size in MiB.
    pub disk_size: Option<u32>,
}

impl Quick {
    /// Other uses the Windows defaults because it has no preset.
    pub fn new(presets: &Presets, file: PathBuf, selection: MediaSelection) -> Self {
        let disc = selection.images.into_iter().next();
        let system = disc.as_ref().and_then(|image| image.system.as_ref());
        let guest = system
            .and_then(|system| system.guest)
            .unwrap_or(Guest::Other);
        let architecture = system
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

    /// Prefer the host architecture to avoid emulation.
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

    pub fn draft(&self, presets: &Presets) -> Draft {
        let preset = presets.get(self.guest);
        let mut config = presets.config(self.guest);
        if self.guest != Guest::BlackBerry10 {
            let architecture = self.effective_architecture();
            config.select(architecture, architecture != Architecture::X86);
        }
        config.hardware.cpus = self.cpus;
        config.hardware.memory = self.memory;
        preset.fit(&mut config.hardware);
        let mut draft = Draft::new(config, true, self.disk_size);
        let files = std::slice::from_ref(&self.file);
        if self.disc.is_some() {
            draft.add(files, &[], self.disc.as_slice(), &[]);
        } else {
            draft.media.retain(|medium| !medium.is_disk());
            draft.add(files, &[0], &[], &[]);
        }
        draft
    }
}
