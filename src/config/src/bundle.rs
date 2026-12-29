use crate::{Config, Optical};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
pub use thufur_platform::{rename, sync_directory, sync_parents};
use thufur_vmm_protocol::{Floppy, FloppyDrive, FloppyMedia};
use uuid::Uuid;

pub const EXTENSION: &str = "thufur";

pub const DISKS: &str = "Disks";
pub const IMAGES: &str = "Images";
pub const FLOPPIES: &str = "Floppies";
pub const STORAGE_DIRECTORIES: [&str; 3] = [IMAGES, FLOPPIES, DISKS];
pub const REMOVABLE: &str = "Removable";
pub const FIRMWARE: &str = "Firmware";
pub const STATE: &str = "State";
pub const SNAPSHOTS: &str = "Snapshots";

pub const SAVED_STATE: &str = "State/run.vmstate";
pub const SAVED_HARDWARE: &str = "State/hardware.json";
pub const SAVED_PREVIEW: &str = "State/preview.png";
/// Only a committed save owns the hardware and preview files.
pub const UNCOMMITTED_STATE: [&str; 4] = [
    "pending.vmstate",
    "preview.pending.png",
    "preview.png",
    "hardware.json",
];

pub fn lock(path: &Path) -> Result<thufur_platform::DirectoryLock, String> {
    thufur_platform::lock_directory(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::WouldBlock => {
            "This virtual machine is already in use by another session or application.".into()
        }
        _ => error.to_string(),
    })
}

pub fn read_config(path: &Path) -> Result<Config, String> {
    Ok(parse_config(&config_text(path)?)?.0)
}

/// Unknown keys are reported and preserved so newer bundles remain editable.
pub fn unknown_keys(path: &Path) -> Result<Vec<String>, String> {
    Ok(parse_config(&config_text(path)?)?.1)
}

const LIMIT: usize = 64 * 1024;

fn config_text(path: &Path) -> Result<String, String> {
    let mut bytes = Vec::new();
    File::open(owned_file(path, "config.toml")?)
        .map_err(|e| e.to_string())?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("VM configuration exceeds 64 KB.".into());
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

fn parse_config(text: &str) -> Result<(Config, Vec<String>), String> {
    let mut unknown = Vec::new();
    let toml = toml::Deserializer::parse(text).map_err(|e| e.to_string())?;
    let config: Config = serde_ignored::deserialize(toml, |path| {
        // An optional table's path names its value as `?`.
        unknown.push(path.to_string().replace("?.", ""));
    })
    .map_err(|e| e.to_string())?;
    config.validate()?;
    Ok((config, unknown))
}

pub fn write_config(path: &Path, config: &Config) -> Result<(), String> {
    let text = config_toml(path, config)?;
    thufur_platform::replace_file(&path.join("config.toml"), text.as_bytes())
        .map_err(|e| e.to_string())
}

/// Keep comments, ordering and unknown keys when updating config.toml.
pub fn config_toml(path: &Path, config: &Config) -> Result<String, String> {
    let text = to_toml(config)?;
    let text = match config_text(path) {
        Ok(old) => merged(&old, &text).unwrap_or(text),
        Err(_) => text,
    };
    if text.len() > LIMIT {
        return Err("VM configuration exceeds 64 KB.".into());
    }
    Ok(text)
}

/// The caller must hold the stopped bundle's lock.
pub fn set_secure_boot(path: &Path, on: bool) -> Result<(), String> {
    let mut config = read_config(path)?;
    config.boot.secure_boot = on;
    write_config(path, &config)
}

/// The caller must hold the stopped bundle's lock.
pub fn set_thufur_display(path: &Path, secure_boot: bool) -> Result<(), String> {
    let mut config = read_config(path)?;
    if config.supports_adapter_identity() {
        config.graphics.identity = crate::graphics::Identity::Thufur;
    }
    config.boot.secure_boot = secure_boot;
    write_config(path, &config)
}

fn merged(old: &str, new: &str) -> Option<String> {
    let unknown = parse_config(old).ok()?.1.into_iter().collect();
    let mut document: toml_edit::DocumentMut = old.parse().ok()?;
    let new: toml_edit::DocumentMut = new.parse().ok()?;
    merge(document.as_table_mut(), new.as_table(), "", &unknown);
    Some(document.to_string())
}

fn merge(
    old: &mut dyn toml_edit::TableLike,
    new: &dyn toml_edit::TableLike,
    at: &str,
    unknown: &HashSet<String>,
) {
    use toml_edit::Item;
    let path = |key: &str| {
        if at.is_empty() {
            key.to_owned()
        } else {
            format!("{at}.{key}")
        }
    };
    let gone: Vec<String> = (old.iter())
        .map(|(key, _)| key.to_owned())
        .filter(|key| new.get(key).is_none() && !unknown.contains(&path(key)))
        .collect();
    for key in gone {
        old.remove(&key);
    }
    for (key, item) in new.iter() {
        let Some(mine) = old.get_mut(key) else {
            old.insert(key, item.clone());
            continue;
        };
        if let (Some(mine), Some(item)) = (mine.as_table_like_mut(), item.as_table_like()) {
            merge(mine, item, &path(key), unknown);
            continue;
        }
        if same(mine, item) {
            continue;
        }
        match (mine, item) {
            (Item::Value(mine), Item::Value(value)) => {
                let decor = mine.decor().clone();
                *mine = value.clone();
                *mine.decor_mut() = decor;
            }
            (mine, item) => *mine = item.clone(),
        }
    }
}

fn same(a: &toml_edit::Item, b: &toml_edit::Item) -> bool {
    let value = |item: &toml_edit::Item| {
        let mut document = toml_edit::DocumentMut::new();
        document.insert("v", item.clone());
        toml::from_str::<toml::Table>(&document.to_string()).ok()
    };
    value(a).is_some_and(|a| Some(a) == value(b))
}

pub fn owned_file(package: &Path, name: &str) -> Result<PathBuf, String> {
    let root = fs::canonicalize(package).map_err(|e| e.to_string())?;
    let file = root.join(name);
    let metadata = fs::symlink_metadata(&file).map_err(|e| format!("{name}: {e}"))?;
    if !metadata.is_file() || thufur_platform::linked(&metadata) {
        return Err(format!(
            "{name} must be a regular file owned by the VM package."
        ));
    }
    Ok(file)
}

pub fn owned_in(package: &Path, directory: &str, name: &str) -> Result<PathBuf, String> {
    let folder = existing_folder(package, directory)?
        .ok_or_else(|| format!("Missing {directory} in the VM package."))?;
    owned_file(&folder, name)
}

pub fn existing_folder(package: &Path, directory: &str) -> Result<Option<PathBuf>, String> {
    let folder = package.join(directory);
    match fs::symlink_metadata(&folder) {
        Ok(metadata) if metadata.is_dir() && !thufur_platform::linked(&metadata) => {
            Ok(Some(folder))
        }
        Ok(_) => Err(format!(
            "{directory} must be an owned directory without a symlink."
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub fn folder(package: &Path, directory: &str) -> Result<PathBuf, String> {
    if let Some(folder) = existing_folder(package, directory)? {
        return Ok(folder);
    }
    let folder = package.join(directory);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    Ok(folder)
}

pub fn image(package: &Path, name: &str) -> Result<PathBuf, String> {
    owned_in(package, IMAGES, name)
}

pub fn saved_hardware(package: &Path) -> Result<impl Read, String> {
    let name = SAVED_HARDWARE.trim_start_matches("State/");
    let path = owned_in(package, STATE, name)?;
    Ok(File::open(path)
        .map_err(|e| e.to_string())?
        .take(128 * 1024))
}

#[derive(serde::Deserialize)]
pub struct SavedMedia {
    pub optical: SavedOptical,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct SavedOptical {
    pub image: Option<PathBuf>,
}

impl SavedOptical {
    pub fn resolve(&self, package: &Path, config: &Config) -> Result<Option<PathBuf>, String> {
        let Some(path) = &self.image else {
            return Ok(None);
        };
        let path = if path.is_absolute() {
            path.clone()
        } else {
            let name = config
                .storage
                .bundled_name(IMAGES, path)
                .ok_or("The saved optical image must belong to this virtual machine.")?;
            image(package, name)?
        };
        validate_iso(&path)?;
        Ok(Some(path))
    }
}

pub fn is_iso(file: &File) -> std::io::Result<bool> {
    use thufur_platform::FileExt;
    let mut descriptor = [0; 6];
    match file.read_exact_at(&mut descriptor, 16 * 2048 + 1) {
        Ok(()) => Ok(&descriptor == b"CD001\x01"),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn inspect_iso(path: &Path) -> io::Result<()> {
    if fs::metadata(path)?.is_file() && is_iso(&File::open(path)?)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Not an ISO 9660 image.",
        ))
    }
}

pub fn validate_iso(path: &Path) -> Result<(), String> {
    inspect_iso(path).map_err(|e| format!("{}: {e}", thufur_platform::plain_path(path).display()))
}

pub fn external_image(path: &Path) -> Result<String, String> {
    let entry = image_entry(path)?;
    validate_iso(Path::new(&entry))?;
    Ok(entry)
}

pub fn image_entry(path: &Path) -> Result<String, String> {
    let path = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    thufur_platform::plain_path(&path)
        .into_os_string()
        .into_string()
        .map_err(|_| "Invalid image path.".into())
}

pub fn optical_path(package: &Path, optical: Optical) -> Result<PathBuf, String> {
    match optical {
        Optical::Bundled(name) => image(package, name),
        Optical::External(path) => Ok(path.to_owned()),
    }
}

/// Only skip an unavailable external disc if a hard disk can take its place.
pub fn startup_image(
    package: &Path,
    config: &Config,
    missing: impl FnOnce(&Path),
) -> Result<Option<PathBuf>, String> {
    let Some(optical) = config.storage.optical_images().next() else {
        return Ok(None);
    };
    if let Optical::External(path) = optical {
        let result = if path.is_absolute() {
            inspect_iso(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        };
        if let Err(error) = result {
            if !thufur_platform::unavailable(&error) || config.storage.disks().next().is_none() {
                return Err(format!("{}: {error}", path.display()));
            }
            missing(path);
            return Ok(None);
        }
    }
    optical_path(package, optical).map(Some)
}

pub fn floppy(package: &Path, name: &str) -> Result<PathBuf, String> {
    owned_in(package, FLOPPIES, name)
}

pub fn floppy_media(path: &Path) -> Result<FloppyMedia, String> {
    let size = fs::metadata(path).map_err(|e| e.to_string())?.len();
    FloppyMedia::of_size(size).ok_or_else(|| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        format!("“{name}” is not a floppy disk image of 360 KB to 2.88 MB.")
    })
}

pub fn floppy_drive(images: &[PathBuf]) -> Result<FloppyDrive, String> {
    let media = images
        .iter()
        .map(|image| floppy_media(image))
        .collect::<Result<Vec<_>, _>>()?;
    FloppyDrive::fitting(media)
        .ok_or_else(|| "One drive cannot take both 5¼-inch and 3½-inch floppy disks.".into())
}

pub fn floppy_drive_of(package: &Path, config: &Config) -> Result<Option<Floppy>, String> {
    let images = config
        .storage
        .floppy_images()
        .map(|name| floppy(package, name))
        .collect::<Result<Vec<_>, _>>()?;
    if images.is_empty() {
        return Ok(None);
    }
    Ok(Some(Floppy {
        drive: floppy_drive(&images)?,
        image: images.into_iter().next(),
    }))
}

pub fn disk(package: &Path, entry: &str) -> Result<PathBuf, String> {
    let name = entry
        .strip_prefix("Disks/")
        .ok_or_else(|| format!("{entry} is not a disk of the VM package."))?;
    owned_in(package, DISKS, name)
}

pub fn disks(package: &Path, config: &Config) -> Result<Vec<PathBuf>, String> {
    // A committed update can still have a replacement disk under the same name.
    for name in STORAGE_DIRECTORIES {
        if existing_folder(package, &format!("{name}.new"))?.is_some() {
            return Err("Finish the interrupted storage update in the library before starting this machine.".into());
        }
    }
    config
        .storage
        .disks()
        .map(|entry| disk(package, entry))
        .collect()
}

pub fn removable(package: &Path, config: &Config) -> Result<Option<PathBuf>, String> {
    let Some(entry) = &config.storage.removable else {
        return Ok(None);
    };
    let name = entry
        .strip_prefix("Removable/")
        .ok_or_else(|| format!("{entry} is not a removable disk of the VM package."))?;
    owned_in(package, REMOVABLE, name).map(Some)
}

/// The ejected setup image still contains the account password.
pub fn forget_removable(package: &Path) -> Result<(), String> {
    let config = read_config(package)?;
    let Some(image) = removable(package, &config)? else {
        return Ok(());
    };
    let mut kept = config.clone();
    kept.storage.removable = None;
    write_config(package, &kept)?;
    fs::remove_file(&image).map_err(|e| e.to_string())?;
    if let Some(folder) = image.parent() {
        let _ = fs::remove_dir(folder);
    }
    Ok(())
}

pub fn variables(
    path: &Path,
    config: &Config,
    firmware: &Path,
    restore: bool,
) -> Result<(), String> {
    if !config.boot.uefi() {
        return Ok(());
    }
    let architecture = config.hardware.architecture;
    let vars = path.join(architecture.vars_file());
    if !vars.exists() {
        if restore {
            return Err("The saved virtual machine is missing its UEFI variables.".into());
        }
        let temporary = folder(path, FIRMWARE)?.join(format!(".uefi-vars-{}", Uuid::new_v4()));
        let result = (|| {
            crate::firmware::copy(
                architecture,
                &firmware.join(architecture.vars_name()),
                &temporary,
            )?;
            rename(&temporary, &vars).map_err(|e| e.to_string())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result?;
    }
    owned_in(path, FIRMWARE, architecture.vars_name()).map(drop)
}

pub fn tpm_state(path: &Path, create: bool) -> Result<PathBuf, String> {
    let state = path.join(FIRMWARE).join("TPM").join("permall");
    let exists = match fs::symlink_metadata(&state) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.to_string()),
    };
    if create || exists {
        let firmware = folder(path, FIRMWARE)?;
        let tpm = folder(&firmware, "TPM")?;
        if exists {
            return owned_file(&tpm, "permall");
        }
    }
    Ok(state)
}

pub fn to_toml(config: &Config) -> Result<String, String> {
    let text = toml::to_string_pretty(config).map_err(|e| e.to_string())?;
    if text.len() > LIMIT {
        return Err("VM configuration exceeds 64 KB.".into());
    }
    Ok(text)
}

pub struct RuntimeDirectory(PathBuf);

impl std::ops::Deref for RuntimeDirectory {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for RuntimeDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Creates a directory only this user can open.
pub(crate) fn private_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let created =
        std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(path);
    #[cfg(not(unix))]
    let created = fs::create_dir(path);
    created.map_err(|e| e.to_string())
}

pub fn runtime_directory(longest_socket: &str) -> Result<RuntimeDirectory, String> {
    let id = Uuid::new_v4().as_u128() as u64;
    let mut runtime = thufur_platform::socket_path(&format!("{id:016x}/{longest_socket}"))
        .map_err(|e| e.to_string())?;
    runtime.pop();
    // Limit local passwordless sockets and temporary files to this user.
    private_directory(&runtime)?;
    Ok(RuntimeDirectory(runtime))
}

#[cfg(test)]
#[path = "../../../tests/paths.rs"]
pub mod paths;

#[cfg(test)]
mod tests {
    use super::{merged, parse_config, read_config, to_toml};

    #[test]
    fn a_format_1_configuration_reads() {
        let package = super::paths::root().join("tests/formats/1/Machine.thufur");
        let mut config = read_config(&package).unwrap();
        assert_eq!(config.name, "Machine");
        assert_eq!(config.hardware.architecture, crate::Architecture::Aarch64);
        assert_eq!((config.hardware.cpus, config.hardware.memory), (2, 2048));
        assert!(config.boot.secure_boot && config.audio.input && config.tools.commands);
        assert!(config.hardware.accelerated);
        assert_eq!(config.graphics.memory, Some(512));
        assert_eq!(config.network.port_mappings[0].host_port, 2222);
        assert_eq!(
            config.storage.media,
            ["Disks/Disk.qcow2", "Images/Setup.iso"]
        );
        assert_eq!(config.sharing.entries.len(), 1);
        assert_eq!(config.tools.clipboard, crate::Clipboard::ToGuest);
        // A configuration from a larger host can still be edited here.
        config.hardware.memory = u32::MAX;
        config.validate().unwrap();
        assert!(config.check_host().is_err());
    }

    #[test]
    fn writing_keeps_what_it_leaves_alone() {
        let fixture = super::paths::root().join("tests/formats/1/Machine.thufur/config.toml");
        let written = std::fs::read_to_string(fixture).unwrap();
        let text = format!("# Mine\n{written}\n[future]\nkey = 1\n")
            .replace("cpus = 2", "cpus = 0x2 # two")
            .replace("vmport = true", "vmport = true\nlater = true");
        let (mut config, unknown) = parse_config(&text).unwrap();
        assert_eq!(unknown, ["future", "hardware.later"]);
        config.boot.secure_boot = false;
        config.hardware.memory = 4096;
        let merged = merged(&text, &to_toml(&config).unwrap()).unwrap();
        assert_eq!(
            merged,
            text.replace("secure_boot = true", "secure_boot = false")
                .replace("memory = 2048", "memory = 4096")
        );
    }
}
