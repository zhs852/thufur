//! The hardware a managed session runs with and a saved state keeps.
use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, path::Path};

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Hardware {
    /// The display adapter's allocation; a machine without one has none.
    pub(crate) graphics: Option<crate::graphics::Allocation>,
    pub(crate) svga3: bool,
    pub(crate) identity: thufur_vmm_protocol::Identity,
    pub(crate) tpm: bool,
    pub(crate) battery: Option<crate::battery::State>,
    pub(crate) optical: Option<crate::peripherals::Optical>,
    /// The floppy disk in the drive, one of the machine's relative to the
    /// package.
    pub(crate) floppy: Option<std::path::PathBuf>,
    /// The guest ejected the removable disk, whose drive the restored
    /// machine has empty.
    pub(crate) removable_ejected: bool,
}

impl Hardware {
    pub fn for_launch(
        config: &Config,
        package: &Path,
        restore: bool,
        graphics_memory: impl FnOnce(Option<u32>, bool) -> Result<u32, String>,
    ) -> Result<Self, String> {
        if !restore {
            let svga3 = config.svga3();
            let graphics = config
                .graphics
                .enabled
                .then(|| graphics_memory(config.graphics.memory, svga3))
                .transpose()?
                .map(|memory| crate::graphics::Allocation { memory });
            return Ok(Self {
                graphics,
                svga3,
                identity: config.graphics.identity.protocol(),
                tpm: config.hardware.tpm,
                battery: crate::battery::read()?,
                optical: None,
                floppy: None,
                removable_ejected: false,
            });
        }
        let name = thufur_config::bundle::SAVED_HARDWARE.trim_start_matches("State/");
        let path = crate::storage::owned_in(package, thufur_config::bundle::STATE, name)?;
        let saved: Self = serde_json::from_reader(
            fs::File::open(path)
                .map_err(|e| e.to_string())?
                .take(128 * 1024),
        )
        .map_err(|e| format!("Cannot read saved hardware: {e}"))?;
        if saved.optical.is_none() {
            return Err("The saved hardware is missing its optical state.".into());
        }
        if let Some(graphics) = &saved.graphics {
            graphics.validate(saved.svga3)?;
            graphics_memory(Some(graphics.memory), saved.svga3)?;
        }
        saved.validate_optical(config, package)?;
        saved.validate_floppy(config)?;
        Ok(saved)
    }

    pub(crate) fn graphics_reservation(&self) -> u32 {
        self.graphics
            .as_ref()
            .map_or(0, |graphics| graphics.reservation())
    }

    fn validate_floppy(&self, config: &Config) -> Result<(), String> {
        let Some(image) = &self.floppy else {
            return Ok(());
        };
        if image.is_absolute() {
            return thufur_config::bundle::floppy_media(image).map(drop);
        }
        let name = image.file_name().and_then(|name| name.to_str());
        if image.parent() != Some(Path::new("Floppies"))
            || !name.is_some_and(|name| config.storage.floppy_images().any(|image| image == name))
        {
            return Err("The saved floppy disk must belong to this virtual machine.".into());
        }
        Ok(())
    }

    fn validate_optical(&self, config: &Config, package: &Path) -> Result<(), String> {
        if let Some(image) = self
            .optical
            .as_ref()
            .and_then(|optical| optical.image.as_ref())
        {
            if image.is_absolute() {
                return crate::storage::images::validate(image);
            }
            let name = image
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("Invalid saved optical image.")?;
            if image.parent() != Some(Path::new("Images"))
                || !config.storage.optical_images().any(|image| image == name)
            {
                return Err("The saved optical image must belong to this virtual machine.".into());
            }
            crate::storage::images::validate(&crate::storage::images::path(package, name)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_1_saved_hardware_restores() {
        let package = crate::paths::root().join("tests/formats/1/Machine.thufur");
        let config = crate::storage::read_config(&package).unwrap();
        let saved = Hardware::for_launch(&config, &package, true, |memory, svga3| {
            assert!(svga3);
            Ok(memory.unwrap())
        })
        .unwrap();
        assert_eq!(saved.graphics.as_ref().map(|g| g.memory), Some(512));
        assert!(saved.svga3 && saved.tpm && saved.removable_ejected);
        assert_eq!(saved.identity, thufur_vmm_protocol::Identity::Thufur);
        assert!(
            saved
                .battery
                .is_some_and(|battery| battery == crate::battery::State::ac())
        );
        assert!(saved.optical.is_some_and(|optical| optical.image.is_none()));
        assert!(saved.floppy.is_none());
    }
}
