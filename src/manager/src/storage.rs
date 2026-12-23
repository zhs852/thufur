mod disc;
pub mod images;
pub mod setup;
mod update;
use crate::{
    Resources,
    config::{Config, DISK_SIZE_MIB},
    transfer::Transfer,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
};
use thufur_config::bundle::{DISKS, FLOPPIES, IMAGES};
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

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiskSource {
    Import {
        path: PathBuf,
    },
    /// A new disk or a disk's new size, in MiB.
    New {
        size_mib: u32,
    },
    Resize {
        size_mib: u32,
    },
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

/// One kind of image the storage list names, kept in its own directory of
/// the package: the optical images in `Images`, the floppy images in
/// `Floppies`.
struct Shelf<'a> {
    directory: &'static str,
    sources: &'a [ImageSource],
    /// Where each source's file is now.
    paths: Vec<PathBuf>,
    validate: fn(&Path) -> Result<(), String>,
    /// Whether the directory is staged anew.
    changed: bool,
}

impl<'a> Shelf<'a> {
    /// The images `sources` name in the order `listed` gives, beside the
    /// `held` ones of the package at `package`, if any.
    fn new(
        directory: &'static str,
        listed: Vec<&str>,
        sources: &'a [ImageSource],
        held: (&Path, Vec<&str>),
        validate: fn(&Path) -> Result<(), String>,
    ) -> Result<Self, String> {
        if listed
            .iter()
            .copied()
            .ne(sources.iter().map(|image| image.name.as_str()))
        {
            return Err("The images must match the ordered storage list.".into());
        }
        let (package, held) = held;
        let paths = images::sources(sources, |name| {
            if !held.contains(&name) {
                return Err("Cannot retain an image that is not in this virtual machine.".into());
            }
            owned_in(package, directory, name)
        })?;
        let changed = listed.iter().collect::<BTreeSet<_>>() != held.iter().collect()
            || sources.iter().any(|image| image.path.is_some());
        Ok(Self {
            directory,
            sources,
            paths,
            validate,
            changed,
        })
    }

    /// Counts the images to copy as `transfer`'s to do.
    fn expect(&self, transfer: &Transfer) {
        for (image, path) in self.sources.iter().zip(&self.paths) {
            if image.path.is_some() {
                transfer.expect_file(path);
            }
        }
    }

    /// Fills `destination` with the images, which a list without them
    /// leaves out.
    fn prepare(&self, destination: &Path, transfer: &Transfer) -> Result<(), String> {
        if self.sources.is_empty() {
            return Ok(());
        }
        images::prepare(
            destination,
            self.sources,
            &self.paths,
            self.validate,
            transfer,
        )
    }
}

/// Refuses floppy images no one drive takes.
fn check_floppies(floppies: &Shelf) -> Result<(), String> {
    if floppies.paths.is_empty() {
        return Ok(());
    }
    floppies.paths.iter().try_for_each(|path| floppy(path))?;
    thufur_config::bundle::floppy_drive(&floppies.paths).map(drop)
}

fn floppy(path: &Path) -> Result<(), String> {
    thufur_config::bundle::floppy_media(path).map(drop)
}

/// A disk to keep, resize or make, by its entry in the storage list.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskEntry {
    pub name: String,
    /// What makes the disk, or none to keep the one the VM has.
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

/// Runs a `thufur disk` operation and returns what it prints.
fn image_command(resources: &Resources, arguments: &[&std::ffi::OsStr]) -> Result<Vec<u8>, String> {
    let mut command = resources.vmm_command();
    run(command.arg("disk").args(arguments)).and_then(disk_output)
}

/// Runs a `thufur snapshot` operation on the stopped `package`, whose lock it
/// takes, and returns what it prints.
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

/// Completes what a crash interrupted of the stopped package's snapshots.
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

/// What an operation of the VMM's command line printed, or why it failed.
fn command_output(result: Output) -> Result<Vec<u8>, String> {
    if !result.status.success() {
        let error = String::from_utf8_lossy(&result.stderr);
        let error = error.trim();
        // A VMM that dies before it prints, such as one its sandbox refuses, tells only how.
        let error = if error.is_empty() {
            result.status.to_string()
        } else {
            error.strip_prefix("thufur: ").unwrap_or(error).to_string()
        };
        return Err(error);
    }
    Ok(result.stdout)
}

/// A qcow2 disk's virtual size and allocated bytes; images with a backing
/// file are refused.
fn inspect_disk(resources: &Resources, disk: &Path) -> Result<DiskInfo, String> {
    let info = image_command(resources, &["info".as_ref(), disk.as_os_str()])
        .map_err(|e| e.replace("Disk operation failed", "Cannot inspect VM disk"))?;
    serde_json::from_slice(&info).map_err(|e| e.to_string())
}

/// The machine's hard disks in boot order, each an independent qcow2 image.
pub fn standalone_disks(
    resources: &Resources,
    package: &Path,
    config: &Config,
) -> Result<Vec<PathBuf>, String> {
    let disks = thufur_config::bundle::disks(package, config)?;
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
    inspect_disk(resources, &thufur_config::bundle::disk(package, entry)?)
}

/// Counts what `images`, `floppies` and `disks` copy or import as
/// `transfer`'s to do.
fn expect(transfer: &Transfer, images: &Shelf, floppies: &Shelf, disks: &[DiskEntry]) {
    images.expect(transfer);
    floppies.expect(transfer);
    for source in disks {
        if let Some(DiskSource::Import { path }) = &source.disk {
            transfer.expect_file(path);
        }
    }
}

/// Checks that `sources` name the configuration's disks in order.
fn match_disks(config: &Config, sources: &[DiskEntry]) -> Result<(), String> {
    if config
        .storage
        .disks()
        .ne(sources.iter().map(|source| source.name.as_str()))
    {
        return Err("The disks must match the storage configuration.".into());
    }
    Ok(())
}

fn check_blackberry(config: &Config, disks: &[DiskEntry]) -> Result<(), String> {
    if config.guest.kind == crate::config::Guest::BlackBerry10
        && disks
            .iter()
            .any(|source| matches!(source.disk, Some(DiskSource::New { .. })))
        && config.storage.optical_images().next().is_none()
    {
        return Err("A new BlackBerry disk requires a boot image. Import the installed simulator disk otherwise.".into());
    }
    Ok(())
}

pub struct Sources {
    pub images: Vec<ImageSource>,
    pub floppies: Vec<ImageSource>,
    pub disks: Vec<DiskEntry>,
    /// Automatic setup's account, whose answer medium a new machine carries
    /// as its removable disk.
    pub setup: Option<setup::Setup>,
}

pub fn create(
    root: &Path,
    resources: &Resources,
    mut config: Config,
    sources: Sources,
    transfer: &Transfer,
) -> Result<Machine, String> {
    let Sources {
        images,
        floppies,
        disks,
        setup,
    } = sources;
    config.id = Uuid::new_v4();
    if let Some(setup) = &setup {
        setup.validate(&config)?;
        config.storage.removable = Some(setup::ENTRY.into());
    }
    config.name = config.name.trim().into();
    config.sharing = crate::sharing::canonicalize(config.sharing)?;
    let none = || (root, Vec::new());
    let optical = config.storage.optical_images().collect();
    let images = Shelf::new(IMAGES, optical, &images, none(), images::validate)?;
    let listed = config.storage.floppy_images().collect();
    let floppies = Shelf::new(FLOPPIES, listed, &floppies, none(), floppy)?;
    check_floppies(&floppies)?;
    match_disks(&config, &disks)?;
    config.validate()?;
    config.check_host()?;
    check_blackberry(&config, &disks)?;
    expect(transfer, &images, &floppies, &disks);
    let staging = root.join(format!(".import-{}", config.id));
    fs::create_dir(&staging).map_err(|e| e.to_string())?;
    let result = (|| {
        for shelf in [&images, &floppies] {
            shelf.prepare(&staging.join(shelf.directory), transfer)?;
        }
        if !disks.is_empty() {
            fs::create_dir(staging.join(DISKS)).map_err(|e| e.to_string())?;
        }
        for source in &disks {
            let disk = source
                .disk
                .clone()
                .ok_or("Cannot retain a disk that is not in this virtual machine.")?;
            prepare_disk(resources, disk, &staging.join(&source.name), transfer)?;
        }
        if let Some(setup) = &setup {
            let folder = staging.join(thufur_config::bundle::REMOVABLE);
            fs::create_dir(&folder).map_err(|e| e.to_string())?;
            // The first sign-in starts the Thufur Tools installer where the
            // session will put the image in the drive.
            let tools = resources.tools.is_some() && config.supports_guest_tools();
            setup::write(
                setup,
                config.hardware.architecture,
                tools,
                &staging.join(setup::ENTRY),
            )?;
        }
        publish(root, &staging, config)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result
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

/// Copies the package at `source` to the new directory `destination`: its
/// own files and folders, cloned where the volume can, without its lock or
/// its logs, which belong to the original.
pub fn copy_package(source: &Path, destination: &Path, transfer: &Transfer) -> Result<(), String> {
    /// What the package's folder `folder` holds, each folder before what is
    /// in it and whether each entry is one.
    fn list(
        source: &Path,
        folder: &Path,
        entries: &mut Vec<(PathBuf, bool)>,
    ) -> Result<(), String> {
        for entry in fs::read_dir(source.join(folder)).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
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
    let result = entries.iter().try_for_each(|(path, folder)| {
        let (from, to) = (source.join(path), destination.join(path));
        if !folder {
            return transfer.copy(&from, &to);
        }
        fs::create_dir(&to).map_err(|e| e.to_string())?;
        // As the TPM's, which only the owner may read.
        let permissions = fs::metadata(&from)
            .map_err(|e| e.to_string())?
            .permissions();
        fs::set_permissions(&to, permissions).map_err(|e| e.to_string())
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(destination);
    }
    result
}

fn publish(root: &Path, staging: &Path, config: Config) -> Result<Machine, String> {
    write_config(staging, &config)?;
    let path = package_path(root, &config, None)?;
    sync_tree(staging)?;
    thufur_config::bundle::rename(staging, &path).map_err(|e| e.to_string())?;
    Ok(Machine { config, path })
}

/// Copies `machine` into the library at `root` as a machine of its own,
/// named `name`.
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
    let staging = root.join(format!(".import-{}", config.id));
    copy_package(&machine.path, &staging, transfer)?;
    let result = publish(root, &staging, config);
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result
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
    thufur_config::bundle::sync_directory(path).map_err(|e| e.to_string())
}
