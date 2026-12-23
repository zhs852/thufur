//! Snapshots of a stopped bundle: `thufur_config::snapshot` keeps their
//! records, and their disks' internal snapshots are taken here. A disk
//! snapshot without a record, as version 0.2 took them, can still be applied
//! and deleted by its name.
use clap::Subcommand;
use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};
use thufur_config::{bundle, snapshot};
use thufur_platform::DirectoryLock;
use thufur_vmm::{block::qcow2::Qcow2, device::system::rtc};
use uuid::Uuid;

#[derive(Subcommand)]
pub enum Command {
    /// Lists a bundle's snapshots, the newest first: the ID, the time it was
    /// taken and the name of each. One of the disks alone has a dash for both.
    List { bundle: PathBuf },
    /// Takes a snapshot of a stopped bundle and prints its ID.
    Create { bundle: PathBuf, name: String },
    /// Returns a stopped bundle to a snapshot. What changed since is lost
    /// unless another snapshot has it.
    #[command(alias = "apply")]
    Restore {
        bundle: PathBuf,
        /// The snapshot's ID or its name.
        snapshot: String,
    },
    /// Renames a snapshot.
    Rename {
        bundle: PathBuf,
        /// The snapshot's ID or its name.
        snapshot: String,
        name: String,
    },
    /// Deletes a snapshot.
    Delete {
        bundle: PathBuf,
        /// The snapshot's ID or its name.
        snapshot: String,
    },
    /// Completes a restore and removes a snapshot that was interrupted, as
    /// the next run of the bundle does.
    Recover { bundle: PathBuf },
}

/// What a command names.
enum Target {
    Snapshot(Uuid),
    /// A snapshot of the disks alone.
    Disks(String),
}

pub fn run(command: Command) -> Result<(), String> {
    match command {
        // Listing changes nothing, so it works beside a run as well.
        Command::List { bundle } => list(&bundle).map(|list| print!("{list}")),
        Command::Create { bundle, name } => create(&bundle, &name).map(|id| println!("{id}")),
        Command::Restore { bundle, snapshot } => restore(&bundle, &snapshot),
        Command::Rename {
            bundle,
            snapshot,
            name,
        } => {
            let _lock = open(&bundle)?;
            match target(&bundle, &snapshot)? {
                Target::Snapshot(id) => snapshot::rename(&bundle, id, &name),
                Target::Disks(_) => Err("A snapshot of the disks alone cannot be renamed.".into()),
            }
        }
        Command::Delete { bundle, snapshot } => {
            let _lock = open(&bundle)?;
            match target(&bundle, &snapshot)? {
                Target::Snapshot(id) => {
                    snapshot::retire(&bundle, id)?;
                    delete(&bundle, id)
                }
                Target::Disks(name) => each(&all_disks(&bundle)?, &name, false, |disk| {
                    disk.delete_snapshot(&name)
                }),
            }
        }
        Command::Recover { bundle } => open(&bundle).map(drop),
    }
}

/// Locks the bundle, with nothing left of an interrupted operation.
fn open(bundle: &Path) -> Result<DirectoryLock, String> {
    let lock = bundle::lock(bundle)?;
    recover(bundle)?;
    Ok(lock)
}

/// Takes the snapshot `name` of the stopped bundle.
pub fn create(bundle: &Path, name: &str) -> Result<Uuid, String> {
    let _lock = open(bundle)?;
    snapshot::check_stopped(bundle)?;
    take(bundle, name)
}

/// Returns the stopped bundle to the snapshot whose ID or name `snapshot`
/// is.
pub fn restore(bundle: &Path, snapshot: &str) -> Result<(), String> {
    let _lock = open(bundle)?;
    snapshot::check_stopped(bundle)?;
    let target = target(bundle, snapshot)?;
    let (name, disks) = match &target {
        Target::Snapshot(id) => {
            let covered = snapshot::read(bundle, *id)?.disks;
            (id.to_string(), paths(bundle, &covered)?)
        }
        Target::Disks(name) => (name.clone(), all_disks(bundle)?),
    };
    // Every disk has the snapshot before any returns to it.
    each(&disks, &name, true, |_| Ok(()))?;
    match target {
        Target::Snapshot(id) => {
            snapshot::begin_restore(bundle, id)?;
            finish(bundle, id)
        }
        Target::Disks(_) => each(&disks, &name, true, |disk| disk.apply_snapshot(&name)),
    }
}

/// Completes what a crash interrupted. The caller holds the bundle's lock.
pub fn recover(bundle: &Path) -> Result<(), String> {
    if let Some(id) = snapshot::restoring(bundle)? {
        finish(bundle, id)
            .map_err(|error| format!("Cannot finish restoring the snapshot: {error}"))?;
    }
    snapshot::leftover(bundle)?
        .into_iter()
        .try_for_each(|id| delete(bundle, id))
}

fn take(bundle: &Path, name: &str) -> Result<Uuid, String> {
    let staged = snapshot::begin(bundle, name)?;
    let id = staged.snapshot.id;
    let taken = (|| {
        staged.copy()?;
        for disk in paths(bundle, &staged.snapshot.disks)? {
            Qcow2::open(&disk, false)
                .and_then(|disk| disk.create_snapshot(&id.to_string()))
                .map_err(|error| format!("{}: {error}", disk.display()))?;
        }
        staged.commit()
    })();
    if taken.is_err() {
        let _ = delete(bundle, id);
    }
    taken.map(|()| id)
}

fn finish(bundle: &Path, id: Uuid) -> Result<(), String> {
    let name = id.to_string();
    let disks = paths(bundle, &snapshot::read(bundle, id)?.disks)?;
    each(&disks, &name, true, |disk| disk.apply_snapshot(&name))?;
    snapshot::finish_restore(bundle, id)
}

fn delete(bundle: &Path, id: Uuid) -> Result<(), String> {
    let name = id.to_string();
    each(&all_disks(bundle)?, &name, false, |disk| {
        disk.delete_snapshot(&name)
    })?;
    snapshot::forget(bundle, id)
}

/// Runs `operation` on each disk that has the snapshot `name`, which with
/// `every` all of them must.
fn each(
    disks: &[PathBuf],
    name: &str,
    every: bool,
    operation: impl Fn(&Qcow2) -> io::Result<()>,
) -> Result<(), String> {
    for path in disks {
        let failed = |error: io::Error| format!("{}: {error}", path.display());
        if names(path)?.contains(name) {
            let disk = Qcow2::open(path, false).map_err(failed)?;
            operation(&disk).map_err(failed)?;
        } else if every {
            return Err(format!("{} does not have the snapshot.", path.display()));
        }
    }
    Ok(())
}

fn names(disk: &Path) -> Result<BTreeSet<String>, String> {
    let info = Qcow2::open(disk, true)
        .and_then(|disk| disk.info())
        .map_err(|error| format!("{}: {error}", disk.display()))?;
    Ok(info.snapshots.into_iter().map(|taken| taken.name).collect())
}

fn paths(bundle: &Path, disks: &[String]) -> Result<Vec<PathBuf>, String> {
    (disks.iter())
        .map(|entry| bundle::disk(bundle, entry))
        .collect()
}

fn all_disks(bundle: &Path) -> Result<Vec<PathBuf>, String> {
    bundle::disks(bundle, &bundle::read_config(bundle)?)
}

fn target(bundle: &Path, text: &str) -> Result<Target, String> {
    match snapshot::find(bundle, text)? {
        Some(id) => Ok(Target::Snapshot(id)),
        None if bare(bundle)?.contains(text) => Ok(Target::Disks(text.into())),
        None => Err(format!("The bundle has no snapshot {text}.")),
    }
}

/// The names of the snapshots every disk has without a record.
fn bare(bundle: &Path) -> Result<BTreeSet<String>, String> {
    let shared = (all_disks(bundle)?.iter())
        .map(|disk| names(disk))
        .reduce(|all, disk| Ok(&all? & &disk?))
        .unwrap_or_else(|| Ok(BTreeSet::new()))?;
    let recorded = snapshot::list(bundle)?;
    Ok(shared
        .into_iter()
        .filter(|name| !recorded.iter().any(|taken| taken.id.to_string() == *name))
        .collect())
}

/// The bundle's snapshots a line each: ID, time and name.
pub fn list(bundle: &Path) -> Result<String, String> {
    let recorded = snapshot::list(bundle)?;
    let recorded = (recorded.iter())
        .map(|taken| format!("{}\t{}\t{}\n", taken.id, time(taken.created), taken.name));
    let bare = bare(bundle)?;
    Ok(recorded
        .chain(bare.iter().map(|name| format!("-\t-\t{name}\n")))
        .collect())
}

/// `milliseconds` since the Unix epoch in UTC, as RFC 3339 to the second.
fn time(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let (year, month, day) = rtc::date((seconds / 86_400) as i64);
    let second = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use thufur_vmm::block::Block;

    struct Bundle(PathBuf);

    impl Drop for Bundle {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const VARIABLES: &str = "Firmware/uefi-arm64-vars.fd";
    const TPM: &str = "Firmware/TPM/permall";

    impl Bundle {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("thufur-snapshot-{}", Uuid::new_v4()));
            let blank = serde_json::json!({"architecture": "aarch64"});
            let blank = crate::bundle::Blank::from_arguments(&blank).unwrap();
            crate::bundle::create(&path, &blank).unwrap();
            let bundle = Self(path);
            fs::create_dir_all(bundle.0.join("Firmware/TPM")).unwrap();
            bundle
        }

        fn disk(&self) -> PathBuf {
            all_disks(&self.0).unwrap().remove(0)
        }

        /// Marks the disk, the variables, the TPM and the memory size.
        fn set(&self, mark: u8) {
            let disk = Qcow2::open(&self.disk(), false).unwrap();
            disk.write(0, &[mark; 512]).unwrap();
            disk.flush().unwrap();
            fs::write(self.0.join(VARIABLES), [mark]).unwrap();
            fs::write(self.0.join(TPM), [mark]).unwrap();
            let mut config = bundle::read_config(&self.0).unwrap();
            config.hardware.tpm = true;
            config.hardware.memory = 1024 + u32::from(mark);
            config.name = format!("Machine {mark}");
            bundle::write_config(&self.0, &config).unwrap();
        }

        /// The marks, and the name, which no restore changes.
        fn marks(&self) -> ([u8; 4], String) {
            let mut sector = [0; 512];
            let disk = Qcow2::open(&self.disk(), true).unwrap();
            disk.read(0, &mut sector).unwrap();
            let file = |name| fs::read(self.0.join(name)).unwrap()[0];
            let config = bundle::read_config(&self.0).unwrap();
            let memory = (config.hardware.memory - 1024) as u8;
            ([sector[0], file(VARIABLES), file(TPM), memory], config.name)
        }
    }

    #[test]
    fn a_restore_returns_the_whole_machine() {
        let machine = Bundle::new();
        let bundle = &machine.0;
        machine.set(1);
        let first = create(bundle, "Before").unwrap();
        machine.set(2);
        create(bundle, "After").unwrap();
        machine.set(3);
        restore(bundle, "Before").unwrap();
        assert_eq!(machine.marks(), ([1; 4], "Machine 3".into()));
        restore(bundle, "After").unwrap();
        assert_eq!(machine.marks(), ([2; 4], "Machine 3".into()));
        run(Command::Delete {
            bundle: bundle.clone(),
            snapshot: first.to_string(),
        })
        .unwrap();
        assert!(restore(bundle, "Before").is_err());
        assert_eq!(names(&machine.disk()).unwrap().len(), 1);

        // Version 0.2 took snapshots of the disks alone.
        let disk = Qcow2::open(&machine.disk(), false).unwrap();
        disk.create_snapshot("old").unwrap();
        drop(disk);
        machine.set(3);
        restore(bundle, "old").unwrap();
        assert_eq!(machine.marks().0, [2, 3, 3, 3]);

        // A saved state goes with the disks as they are.
        fs::create_dir_all(bundle.join(bundle::STATE)).unwrap();
        fs::write(bundle.join(bundle::SAVED_STATE), []).unwrap();
        assert!(restore(bundle, "After").is_err());
    }

    #[test]
    fn recovery_completes_what_a_crash_interrupted() {
        let machine = Bundle::new();
        machine.set(1);
        let id = create(&machine.0, "Before").unwrap();
        machine.set(2);

        // The disks had returned, and nothing else.
        snapshot::begin_restore(&machine.0, id).unwrap();
        let disk = Qcow2::open(&machine.disk(), false).unwrap();
        disk.apply_snapshot(&id.to_string()).unwrap();
        drop(disk);
        assert!(snapshot::pending(&machine.0).unwrap());
        recover(&machine.0).unwrap();
        assert_eq!(machine.marks().0, [1; 4]);

        // A snapshot whose disk was done and whose record was not.
        let staged = snapshot::begin(&machine.0, "Lost").unwrap();
        let disk = Qcow2::open(&machine.disk(), false).unwrap();
        disk.create_snapshot(&staged.snapshot.id.to_string())
            .unwrap();
        drop(disk);
        assert_eq!(snapshot::list(&machine.0).unwrap().len(), 1);
        recover(&machine.0).unwrap();
        assert_eq!(names(&machine.disk()).unwrap(), [id.to_string()].into());
        assert!(!snapshot::pending(&machine.0).unwrap());
    }
}
