//! A bundle's snapshots: each keeps its disks as qcow2 internal snapshots
//! named by its identity, and in `Snapshots/ID` the configuration, the UEFI
//! variables and the TPM state of the same moment. Neither the guest's memory
//! nor its removable media are part of one.
//!
//! A folder keeps a leading dot until its snapshot is complete, and again
//! from when it is deleted, so what a crash leaves is told apart. While a
//! machine returns to a snapshot, [`RESTORING`] names it, and every step can
//! run again until that file goes.
use crate::{
    Config,
    bundle::{self, FIRMWARE, SNAPSHOTS},
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const RESTORING: &str = "restoring";
const INFO: &str = "snapshot.toml";
const CONFIG: &str = "config.toml";
const TPM: &str = "permall";
/// The machine's screen at the snapshot, which one of a stopped machine lacks.
const PREVIEW: &str = "preview.png";
const NAME_LIMIT: usize = 128;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub name: String,
    /// Milliseconds since the Unix epoch.
    pub created: u64,
    /// The disks it covers, as the storage list named them.
    pub disks: Vec<String>,
}

/// A snapshot being taken: its folder is ready, its disks are not.
pub struct Staged {
    pub snapshot: Snapshot,
    folder: PathBuf,
    /// The files the machine writes, which belong to the disks' moment.
    pub copies: Vec<(PathBuf, PathBuf)>,
}

fn text(error: io::Error) -> String {
    error.to_string()
}

fn folder(package: &Path, id: Uuid) -> PathBuf {
    package.join(SNAPSHOTS).join(id.to_string())
}

fn hidden(package: &Path, id: Uuid) -> PathBuf {
    package.join(SNAPSHOTS).join(format!(".{id}"))
}

fn checked_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.len() > NAME_LIMIT || name.chars().any(char::is_control) {
        return Err(format!(
            "A snapshot’s name must have 1–{NAME_LIMIT} bytes, without line breaks."
        ));
    }
    Ok(name.into())
}

/// The bundle's snapshots, the newest first.
pub fn list(package: &Path) -> Result<Vec<Snapshot>, String> {
    let mut snapshots = Vec::new();
    for entry in entries(package)? {
        if let Ok(id) = Uuid::try_parse(&entry) {
            snapshots.push(read(package, id)?);
        }
    }
    snapshots.sort_by_key(|snapshot| std::cmp::Reverse(snapshot.created));
    Ok(snapshots)
}

fn entries(package: &Path) -> Result<Vec<String>, String> {
    let Some(folder) = bundle::existing_folder(package, SNAPSHOTS)? else {
        return Ok(Vec::new());
    };
    fs::read_dir(folder)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map(|entries| {
            (entries.iter())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .map_err(text)
}

/// The snapshot a user names by its ID or name.
pub fn find(package: &Path, text: &str) -> Result<Option<Uuid>, String> {
    let mut named = (list(package)?.into_iter())
        .filter(|taken| taken.name == text || taken.id.to_string() == text)
        .map(|taken| taken.id);
    match (named.next(), named.next()) {
        (_, Some(_)) => Err(format!("Several snapshots are named {text}; use an ID.")),
        (found, None) => Ok(found),
    }
}

pub fn read(package: &Path, id: Uuid) -> Result<Snapshot, String> {
    let folder = folder(package, id);
    if !folder.is_dir() {
        return Err("The snapshot no longer exists.".into());
    }
    let info = fs::read_to_string(bundle::owned_file(&folder, INFO)?).map_err(text)?;
    let snapshot: Snapshot = toml::from_str(&info)
        .map_err(|error| format!("The snapshot {id} cannot be read: {}", error.message()))?;
    if snapshot.id != id {
        return Err(format!("The snapshot {id} names another."));
    }
    Ok(snapshot)
}

fn write(folder: &Path, snapshot: &Snapshot) -> Result<(), String> {
    let info = toml::to_string_pretty(snapshot).map_err(|error| error.to_string())?;
    thufur_platform::replace_file(&folder.join(INFO), info.as_bytes()).map_err(text)
}

pub fn preview(package: &Path, id: Uuid) -> Option<PathBuf> {
    bundle::owned_file(&folder(package, id), PREVIEW).ok()
}

pub fn rename(package: &Path, id: Uuid, name: &str) -> Result<(), String> {
    let mut snapshot = read(package, id)?;
    snapshot.name = checked_name(name)?;
    write(&folder(package, id), &snapshot)
}

/// Refuses while the machine has a saved state, whose memory goes with the
/// disks as they are now.
pub fn check_stopped(package: &Path) -> Result<(), String> {
    match package.join(bundle::SAVED_STATE).try_exists() {
        Ok(false) => Ok(()),
        Ok(true) => Err(
            "The virtual machine has a saved state. Resume it and shut it down, or discard the state, first."
                .into(),
        ),
        Err(error) => Err(error.to_string()),
    }
}

/// Starts a snapshot of the machine as it is now. The caller holds the
/// bundle's lock, copies [`Staged::copies`], takes the disks' snapshot named
/// by its identity and [commits](Staged::commit) it, or leaves it to
/// recovery.
pub fn begin(package: &Path, name: &str) -> Result<Staged, String> {
    let name = checked_name(name)?;
    let config = bundle::read_config(package)?;
    let disks: Vec<String> = config.storage.disks().map(Into::into).collect();
    if disks.is_empty() {
        return Err("The virtual machine has no disk to take a snapshot of.".into());
    }
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as u64);
    let snapshot = Snapshot {
        id: Uuid::new_v4(),
        name,
        created,
        disks,
    };
    bundle::folder(package, SNAPSHOTS)?;
    let folder = hidden(package, snapshot.id);
    bundle::private_directory(&folder)?;
    fs::copy(bundle::owned_file(package, CONFIG)?, folder.join(CONFIG)).map_err(text)?;
    let mut copies = Vec::new();
    for (live, kept) in firmware(package, &config)? {
        if live.try_exists().map_err(text)? {
            copies.push((live, folder.join(kept)));
        }
    }
    write(&folder, &snapshot)?;
    Ok(Staged {
        snapshot,
        folder,
        copies,
    })
}

/// The files beside the disks that a machine with `config` writes, each with
/// its name in a snapshot.
fn firmware(package: &Path, config: &Config) -> Result<Vec<(PathBuf, &'static str)>, String> {
    let mut files = Vec::new();
    if config.boot.uefi() {
        let architecture = config.hardware.architecture;
        files.push((
            package.join(architecture.vars_file()),
            architecture.vars_name(),
        ));
    }
    if config.hardware.tpm {
        files.push((bundle::tpm_state(package, false)?, TPM));
    }
    Ok(files)
}

impl Staged {
    pub fn copy(&self) -> Result<(), String> {
        for (from, to) in &self.copies {
            fs::copy(from, to).map_err(text)?;
        }
        Ok(())
    }

    /// Where a picture of the screen goes before the commit.
    pub fn preview(&self) -> PathBuf {
        self.folder.join(PREVIEW)
    }

    pub fn commit(self) -> Result<(), String> {
        for entry in fs::read_dir(&self.folder).map_err(text)? {
            thufur_platform::sync_file(&entry.map_err(text)?.path()).map_err(text)?;
        }
        bundle::sync_directory(&self.folder).map_err(text)?;
        let listed = self.folder.with_file_name(self.snapshot.id.to_string());
        bundle::rename(&self.folder, &listed).map_err(text)
    }
}

/// Takes the snapshot `id` off the bundle's list; its disks' snapshots and
/// its folder go with [`forget`].
pub fn retire(package: &Path, id: Uuid) -> Result<(), String> {
    read(package, id)?;
    bundle::rename(&folder(package, id), &hidden(package, id)).map_err(text)
}

/// The snapshots that were not completed, or whose deletion was not.
pub fn leftover(package: &Path) -> Result<Vec<Uuid>, String> {
    let entries = entries(package)?;
    Ok(entries
        .iter()
        .filter_map(|entry| Uuid::try_parse(entry.strip_prefix('.')?).ok())
        .collect())
}

/// Deletes what is left of the snapshot `id` once no disk has it.
pub fn forget(package: &Path, id: Uuid) -> Result<(), String> {
    fs::remove_dir_all(hidden(package, id)).map_err(text)
}

/// Whether a crash left a snapshot partway, or a machine between two states,
/// which must not start.
pub fn pending(package: &Path) -> Result<bool, String> {
    Ok(restoring(package)?.is_some() || !leftover(package)?.is_empty())
}

pub fn restoring(package: &Path) -> Result<Option<Uuid>, String> {
    match fs::read_to_string(package.join(SNAPSHOTS).join(RESTORING)) {
        Ok(id) => Uuid::try_parse(id.trim())
            .map(Some)
            .map_err(|_| "The interrupted restore names no snapshot.".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// The machine's configuration once it returned to the snapshot `id`: its
/// name, storage list, shared items and Thufur Tools settings stay as they
/// are now.
fn restored(package: &Path, id: Uuid) -> Result<Config, String> {
    let kept = bundle::read_config(&folder(package, id))?;
    let now = bundle::read_config(package)?;
    let config = Config {
        id: now.id,
        name: now.name,
        storage: now.storage,
        sharing: now.sharing,
        tools: now.tools,
        ..kept
    };
    config.validate()?;
    Ok(config)
}

/// Marks the machine as returning to the snapshot `id`, once nothing is
/// known to be in the way. The caller holds the bundle's lock, returns the
/// disks and then [finishes](finish_restore).
pub fn begin_restore(package: &Path, id: Uuid) -> Result<(), String> {
    let snapshot = read(package, id)?;
    let config = restored(package, id)?;
    if let Some(missing) = (snapshot.disks.iter())
        .find(|disk| !config.storage.disks().any(|entry| entry == disk.as_str()))
    {
        return Err(format!(
            "The virtual machine no longer has {missing}, which the snapshot covers."
        ));
    }
    let marker = package.join(SNAPSHOTS).join(RESTORING);
    thufur_platform::replace_file(&marker, id.to_string().as_bytes()).map_err(text)
}

/// Returns everything but the disks to the snapshot `id` and ends the
/// restore.
pub fn finish_restore(package: &Path, id: Uuid) -> Result<(), String> {
    let config = restored(package, id)?;
    bundle::folder(package, FIRMWARE)?;
    if config.hardware.tpm {
        bundle::tpm_state(package, true)?;
    }
    let folder = folder(package, id);
    for (live, kept) in firmware(package, &config)? {
        let kept = folder.join(kept);
        if kept.try_exists().map_err(text)? {
            let staged = live.with_file_name(format!(".{id}"));
            fs::copy(kept, &staged).map_err(text)?;
            thufur_platform::sync_file(&staged).map_err(text)?;
            bundle::rename(&staged, &live).map_err(text)?;
        } else if live.try_exists().map_err(text)? {
            fs::remove_file(live).map_err(text)?;
        }
    }
    bundle::write_config(package, &config)?;
    fs::remove_file(package.join(SNAPSHOTS).join(RESTORING)).map_err(text)?;
    bundle::sync_directory(&package.join(SNAPSHOTS)).map_err(text)
}
