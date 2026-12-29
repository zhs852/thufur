mod disc;
pub mod images;
pub mod setup;
mod update;
use crate::{
    Resources,
    config::{Config, DISK_SIZE_MIB, Guest, Medium, StorageConfig},
    transfer::Transfer,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
};
use thufur_config::bundle::{self, DISKS, FLOPPIES, IMAGES};
use thufur_platform::identity;
use uuid::Uuid;

pub use update::{recover, update};

pub use thufur_config::bundle::{
    EXTENSION, lock, owned_file, owned_in, read_config, unknown_keys, write_config,
};

#[derive(Clone, Serialize)]
pub struct Machine {
    pub config: Config,
    pub path: PathBuf,
}

impl Machine {
    pub(super) fn read(path: &Path) -> Result<Self, String> {
        let config = read_config(path)?;
        bundle::disks(path, &config)?;
        for name in config.storage.bundled_images() {
            bundle::image(path, name)?;
        }
        bundle::floppy_drive_of(path, &config)?;
        Ok(Self {
            config,
            path: path.into(),
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiskSource {
    Import { path: PathBuf },
    New { size_mib: u32 },
    Resize { size_mib: u32 },
}

impl DiskSource {
    fn validate(&self) -> Result<(), String> {
        if let Self::New { size_mib } | Self::Resize { size_mib } = self
            && !DISK_SIZE_MIB.contains(size_mib)
        {
            return Err("A disk’s size must be 0.1–2048 GB.".into());
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageSource {
    pub name: String,
    pub path: Option<PathBuf>,
}
impl ImageSource {
    pub fn keep<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<Self> {
        names
            .into_iter()
            .map(|name| Self {
                name: name.into(),
                path: None,
            })
            .collect()
    }
}

struct Shelf<'a> {
    directory: &'static str,
    sources: &'a [ImageSource],
    paths: Vec<PathBuf>,
    changed: bool,
}

impl<'a> Shelf<'a> {
    fn new<'b>(
        directory: &'static str,
        sources: &'a [ImageSource],
        package: &Path,
        held: impl Iterator<Item = &'b str>,
    ) -> Result<Self, String> {
        let held: BTreeSet<_> = held.collect();
        let mut paths = Vec::with_capacity(sources.len());
        // Reordering retained files only changes the boot order in config.toml.
        let mut changed = sources.len() != held.len();
        for source in sources {
            let path = match &source.path {
                Some(path) => {
                    changed = true;
                    path.clone()
                }
                None if held.contains(source.name.as_str()) => {
                    owned_in(package, directory, &source.name)?
                }
                None => {
                    return Err(
                        "Cannot retain an image that is not in this virtual machine.".into(),
                    );
                }
            };
            paths.push(path);
        }
        Ok(Self {
            directory,
            sources,
            paths,
            changed,
        })
    }

    fn prepare(&self, destination: &Path, transfer: &Transfer) -> Result<(), String> {
        fs::create_dir(destination).map_err(|e| e.to_string())?;
        for (image, source) in self.sources.iter().zip(&self.paths) {
            let file = destination.join(&image.name);
            if file.exists() {
                return Err("Image filenames must be distinct on this filesystem.".into());
            }
            match image.path {
                Some(_) => transfer.copy(source, &file)?,
                None => fs::hard_link(source, file).map_err(|e| e.to_string())?,
            }
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskEntry {
    pub name: String,
    /// None keeps the existing disk.
    pub disk: Option<DiskSource>,
}

impl DiskEntry {
    pub fn keep(config: &Config) -> Vec<Self> {
        config
            .storage
            .disks()
            .map(|name| Self {
                name: name.into(),
                disk: None,
            })
            .collect()
    }
}

pub(crate) fn package_path(
    root: &Path,
    config: &Config,
    current: Option<&Path>,
) -> Result<PathBuf, String> {
    let current = current.and_then(identity);
    let available = |path: &Path| match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir() && current.is_some() && identity(path) == current),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.to_string()),
    };
    let name = config.name.trim();
    #[cfg(windows)]
    if !thufur_platform::valid_name(name) {
        return Err("The machine name is not a valid file name on this host.".into());
    }
    let plain = root.join(format!("{name}.{EXTENSION}"));
    if available(&plain)? {
        return Ok(plain);
    }
    let id = config.id.to_string();
    for length in [8, 12, 36] {
        let path = root.join(format!("{name} {}.{EXTENSION}", &id[..length]));
        if available(&path)? {
            return Ok(path);
        }
    }
    Err("A virtual machine package with this name and identity already exists.".into())
}

fn image_command(resources: &Resources, arguments: &[&std::ffi::OsStr]) -> Result<Vec<u8>, String> {
    let mut command = resources.vmm_command();
    run(command.arg("disk").args(arguments)).and_then(disk_output)
}

/// The snapshot command acquires the stopped package's lock.
pub fn snapshot_command(
    resources: &Resources,
    operation: &str,
    package: &Path,
    arguments: &[&str],
) -> Result<String, String> {
    let mut command = resources.vmm_command();
    command
        .args(["snapshot", operation])
        .arg("--")
        .arg(package)
        .args(arguments);
    let printed = run(&mut command).and_then(command_output)?;
    Ok(String::from_utf8_lossy(&printed).trim_end().into())
}

pub fn recover_snapshots(resources: &Resources, package: &Path) -> Result<(), String> {
    if !thufur_config::snapshot::pending(package)? {
        return Ok(());
    }
    snapshot_command(resources, "recover", package, &[]).map(drop)
}

fn run(command: &mut std::process::Command) -> Result<Output, String> {
    command
        .output()
        .map_err(|e| format!("Cannot run the bundled VMM: {e}"))
}

fn disk_output(result: Output) -> Result<Vec<u8>, String> {
    command_output(result).map_err(|error| format!("Disk operation failed: {error}"))
}

fn command_output(result: Output) -> Result<Vec<u8>, String> {
    if !result.status.success() {
        let error = String::from_utf8_lossy(&result.stderr);
        let error = error.trim();
        // A sandbox denial can terminate the VMM before it writes an error.
        let error = if error.is_empty() {
            result.status.to_string()
        } else {
            error.strip_prefix("thufur: ").unwrap_or(error).to_string()
        };
        return Err(error);
    }
    Ok(result.stdout)
}

fn inspect_disk(resources: &Resources, disk: &Path) -> Result<DiskInfo, String> {
    let info = image_command(resources, &["info".as_ref(), disk.as_os_str()])
        .map_err(|e| e.replace("Disk operation failed", "Cannot inspect VM disk"))?;
    serde_json::from_slice(&info).map_err(|e| e.to_string())
}

pub fn standalone_disks(
    resources: &Resources,
    package: &Path,
    config: &Config,
) -> Result<Vec<PathBuf>, String> {
    let disks = bundle::disks(package, config)?;
    for disk in &disks {
        inspect_disk(resources, disk)?;
    }
    Ok(disks)
}

#[derive(Deserialize, Serialize)]
pub struct DiskInfo {
    pub size: u64,
    pub allocated: u64,
}
pub fn disk_info(resources: &Resources, package: &Path, entry: &str) -> Result<DiskInfo, String> {
    inspect_disk(resources, &bundle::disk(package, entry)?)
}

pub struct Sources {
    pub floppies: Vec<ImageSource>,
    pub disks: Vec<DiskEntry>,
    pub setup: Option<setup::Setup>,
}

impl Sources {
    fn prepare(
        &self,
        mut config: Config,
        package: &Path,
        held: &StorageConfig,
        transfer: &Transfer,
    ) -> Result<(Config, Shelf<'_>), String> {
        config.name = config.name.trim().into();
        config.sharing = crate::sharing::canonicalize(config.sharing)?;
        let root = thufur_platform::plain_path(package);
        // A disconnected installation disc must not prevent unrelated edits.
        for entry in &mut config.storage.media {
            if let Some(path) = Medium::of(entry).and_then(Medium::external)
                && !held.media.contains(entry)
            {
                if !path.is_absolute() {
                    return Err(format!("Choose an optical image on this host: {entry}"));
                }
                *entry = bundle::external_image(path)?;
            }
            if let Ok(path) = Path::new(entry).strip_prefix(&root)
                && let Some(name) = held.bundled_name(IMAGES, path)
            {
                *entry = format!("{IMAGES}/{name}");
            }
        }
        config.validate()?;
        config.check_host()?;
        if config
            .storage
            .disks()
            .ne(self.disks.iter().map(|disk| disk.name.as_str()))
        {
            return Err("The disks must match the storage configuration.".into());
        }
        if config
            .storage
            .floppy_images()
            .ne(self.floppies.iter().map(|image| image.name.as_str()))
        {
            return Err("The images must match the ordered storage list.".into());
        }
        if config.guest.kind == Guest::BlackBerry10
            && self
                .disks
                .iter()
                .any(|source| matches!(source.disk, Some(DiskSource::New { .. })))
            && config.storage.optical_images().next().is_none()
        {
            return Err("A new BlackBerry disk requires a boot image. Import the installed simulator disk otherwise.".into());
        }
        let floppies = Shelf::new(FLOPPIES, &self.floppies, package, held.floppy_images())?;
        if !floppies.paths.is_empty() {
            bundle::floppy_drive(&floppies.paths)?;
        }
        for path in self.floppies.iter().filter_map(|image| image.path.as_ref()) {
            transfer.expect_file(path);
        }
        for disk in &self.disks {
            if let Some(DiskSource::Import { path }) = &disk.disk {
                transfer.expect_file(path);
            }
        }
        Ok((config, floppies))
    }
}

pub(crate) fn destination(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("Choose an absolute path for the destination.".into());
    }
    let folder = fs::canonicalize(path)
        .map_err(|e| format!("{}: {e}", thufur_platform::plain_path(path).display()))?;
    if !folder.is_dir()
        || folder.ancestors().any(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(EXTENSION))
        })
    {
        return Err("Choose a folder outside any virtual machine package.".into());
    }
    Ok(folder)
}

pub(crate) fn check_target(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err("An item with the same name already exists in the destination.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

const STAGING_PREFIX: &str = ".import-";

pub(crate) fn is_staging(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(STAGING_PREFIX))
        .is_some_and(|id| Uuid::try_parse(id).is_ok())
}

struct Staging {
    path: PathBuf,
    committed: bool,
}

impl Staging {
    fn in_dir(directory: &Path) -> Result<Self, String> {
        let path = directory.join(format!("{STAGING_PREFIX}{}", Uuid::new_v4()));
        fs::create_dir(&path).map_err(|e| e.to_string())?;
        Ok(Self {
            path,
            committed: false,
        })
    }

    fn commit(mut self, target: &Path) -> Result<(), String> {
        sync_tree(&self.path)?;
        check_target(target)?;
        bundle::rename(&self.path, target).map_err(|e| e.to_string())?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub fn create(
    root: &Path,
    resources: &Resources,
    mut config: Config,
    sources: Sources,
    transfer: &Transfer,
) -> Result<Machine, String> {
    config.id = Uuid::new_v4();
    if let Some(setup) = &sources.setup {
        setup.validate(&config)?;
        config.storage.removable = Some(setup::ENTRY.into());
    }
    if config.storage.bundled_images().next().is_some() {
        return Err("Choose an external optical image for a new machine.".into());
    }
    let (config, floppies) = sources.prepare(config, root, &StorageConfig::default(), transfer)?;
    let staging = Staging::in_dir(root)?;
    if !sources.floppies.is_empty() {
        floppies.prepare(&staging.path.join(FLOPPIES), transfer)?;
    }
    if !sources.disks.is_empty() {
        fs::create_dir(staging.path.join(DISKS)).map_err(|e| e.to_string())?;
    }
    for source in &sources.disks {
        let disk = source
            .disk
            .clone()
            .ok_or("Cannot retain a disk that is not in this virtual machine.")?;
        prepare_disk(resources, disk, &staging.path.join(&source.name), transfer)?;
    }
    if let Some(setup) = &sources.setup {
        let folder = staging.path.join(bundle::REMOVABLE);
        fs::create_dir(&folder).map_err(|e| e.to_string())?;
        // Only schedule the installer if the session can mount the Tools image.
        let tools = resources.tools.is_some() && config.supports_guest_tools();
        setup::write(
            setup,
            config.hardware.architecture,
            tools,
            &staging.path.join(setup::ENTRY),
        )?;
    }
    publish(root, staging, config)
}

fn prepare_disk(
    resources: &Resources,
    disk: DiskSource,
    destination: &Path,
    transfer: &Transfer,
) -> Result<(), String> {
    disk.validate()?;
    match disk {
        DiskSource::Import { path } => {
            let source = fs::canonicalize(path).map_err(|e| e.to_string())?;
            if !source.is_file() {
                return Err("Choose an existing disk image file.".into());
            }
            let bytes = fs::metadata(&source).map_or(0, |metadata| metadata.len());
            let mut import = resources.vmm_command();
            import
                .args(["disk", "convert", "--progress"])
                .args([&source, destination]);
            transfer
                .import(&mut import, bytes)
                .map_err(|e| format!("Cannot run the bundled VMM: {e}"))
                .and_then(disk_output)
                .map(drop)
                .map_err(|error| transfer.failure(error))
        }
        DiskSource::Resize { .. } => {
            Err("Only an existing virtual machine disk can be resized.".into())
        }
        DiskSource::New { size_mib } => {
            image_command(
                resources,
                &[
                    "create".as_ref(),
                    destination.as_os_str(),
                    (u64::from(size_mib) << 20).to_string().as_ref(),
                ],
            )?;
            Ok(())
        }
    }
}

pub fn copy_package(source: &Path, destination: &Path, transfer: &Transfer) -> Result<(), String> {
    check_target(destination)?;
    let root = destination
        .parent()
        .ok_or("The package has no parent folder.")?;
    stage_copy(source, root, transfer)?.commit(destination)
}

fn stage_copy(source: &Path, root: &Path, transfer: &Transfer) -> Result<Staging, String> {
    fn list(
        source: &Path,
        folder: &Path,
        entries: &mut Vec<(PathBuf, bool)>,
    ) -> Result<(), String> {
        for entry in fs::read_dir(source.join(folder)).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            // The lock and logs belong to the original machine.
            if folder.as_os_str().is_empty() && (name == ".lock" || name == "Logs") {
                continue;
            }
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            let path = folder.join(name);
            if kind.is_dir() {
                entries.push((path.clone(), true));
                list(source, &path, entries)?;
            } else if kind.is_file() {
                entries.push((path, false));
            } else {
                return Err(
                    "A virtual machine package may hold only its own files and folders.".into(),
                );
            }
        }
        Ok(())
    }
    let mut entries = vec![(PathBuf::new(), true)];
    list(source, Path::new(""), &mut entries)?;
    for (path, folder) in &entries {
        if !folder {
            transfer.expect_file(&source.join(path));
        }
    }
    let staging = Staging::in_dir(root)?;
    for (path, folder) in entries {
        let (from, to) = (source.join(&path), staging.path.join(&path));
        if !folder {
            transfer.copy(&from, &to)?;
            continue;
        }
        if !path.as_os_str().is_empty() {
            fs::create_dir(&to).map_err(|e| e.to_string())?;
        }
        // The TPM directory must remain private to its owner.
        let permissions = fs::metadata(&from)
            .map_err(|e| e.to_string())?
            .permissions();
        fs::set_permissions(&to, permissions).map_err(|e| e.to_string())?;
    }
    Ok(staging)
}

fn publish(root: &Path, staging: Staging, config: Config) -> Result<Machine, String> {
    write_config(&staging.path, &config)?;
    let path = package_path(root, &config, None)?;
    staging.commit(&path)?;
    Ok(Machine { config, path })
}

pub fn duplicate(
    root: &Path,
    machine: &Machine,
    name: &str,
    transfer: &Transfer,
) -> Result<Machine, String> {
    let mut config = machine.config.clone();
    config.id = Uuid::new_v4();
    config.name = name.trim().into();
    config.validate()?;
    let staging = stage_copy(&machine.path, root, transfer)?;
    publish(root, staging, config)
}

fn sync_tree(path: &Path) -> Result<(), String> {
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            thufur_platform::sync_file(&entry.path()).map_err(|e| e.to_string())?;
        }
    }
    bundle::sync_directory(path).map_err(|e| e.to_string())
}
