use crate::{profile::Hardware, storage};
use serde::Serialize;
use std::path::{Path, PathBuf};
use thufur_config::bundle;

#[derive(Serialize)]
pub struct Peripherals {
    disks: Vec<Disk>,
    images: Vec<PathBuf>,
    floppies: Vec<PathBuf>,
}

#[derive(Serialize)]
struct Disk {
    device: String,
    image: Option<PathBuf>,
    removable: bool,
}

pub enum Operation {
    Query,
    Media {
        device: String,
        image: Option<PathBuf>,
    },
}

pub(crate) struct Removable {
    pub images: Vec<PathBuf>,
    pub optical: Option<PathBuf>,
    /// A configured floppy image also enables the drive.
    pub floppy_drive: Option<thufur_vmm_protocol::FloppyDrive>,
    pub floppies: Vec<PathBuf>,
    pub floppy: Option<PathBuf>,
    pub disk_ejected: bool,
    /// The first sign-in installs Tools after setup ejects its answer disk.
    pub tools_after_setup: Option<PathBuf>,
}

/// Save bundled media relative to the package so a moved VM can resume.
pub(crate) fn record(
    hardware: &mut Hardware,
    package: &Path,
    removable: &Removable,
) -> Result<(), String> {
    let config = storage::read_config(package)?;
    let relative = |image: &Path, directory: &str| match image.strip_prefix(package) {
        Ok(path) if config.storage.bundled_name(directory, path).is_some() => path.to_owned(),
        _ => image.to_owned(),
    };
    let image = removable
        .optical
        .as_deref()
        .map(|path| relative(path, bundle::IMAGES));
    hardware.optical = Some(bundle::SavedOptical { image });
    hardware.removable_ejected = removable.disk_ejected;
    hardware.floppy = removable
        .floppy
        .as_deref()
        .map(|path| relative(path, bundle::FLOPPIES));
    Ok(())
}

pub(crate) fn listed(disks: &[PathBuf], removable: &Removable) -> Peripherals {
    let drive = |device: String, image: Option<&Path>, removable| Disk {
        device,
        image: image.map(Path::to_path_buf),
        removable,
    };
    let disks = disks
        .iter()
        .enumerate()
        .map(|(index, disk)| drive(format!("disk{index}"), Some(disk), false));
    let floppy = removable
        .floppy_drive
        .map(|_| drive(FLOPPY.into(), removable.floppy.as_deref(), true));
    Peripherals {
        disks: disks
            .chain([drive(OPTICAL.into(), removable.optical.as_deref(), true)])
            .chain(floppy)
            .collect(),
        images: removable.images.clone(),
        floppies: removable.floppies.clone(),
    }
}

pub(crate) const OPTICAL: &str = "optical";
pub(crate) const FLOPPY: &str = "floppy";

impl Removable {
    pub(crate) fn insertable(&self, image: &Path) -> Result<PathBuf, String> {
        if !image.is_absolute() {
            return Err(format!(
                "Choose an optical image on this host: {}",
                image.display()
            ));
        }
        let image = std::fs::canonicalize(image).map_err(|e| e.to_string())?;
        bundle::validate_iso(&image)?;
        // Keep the canonical prefix so saved states can use package-relative paths.
        if self.images.contains(&image) {
            Ok(image)
        } else {
            Ok(thufur_platform::plain_path(&image))
        }
    }
}

pub(crate) fn insertable_floppy(
    image: &Path,
    drive: thufur_vmm_protocol::FloppyDrive,
) -> Result<PathBuf, String> {
    let image = std::fs::canonicalize(image).map_err(|e| e.to_string())?;
    if !drive.takes(bundle::floppy_media(&image)?) {
        return Err("This floppy drive cannot read a disk of this size.".into());
    }
    Ok(image)
}
