//! JSON Lines logs following the OpenTelemetry log data model (`timestamp` in
//! Unix ms, `message` as Body, `source` as scope, remaining fields as
//! Attributes). Repeated records with the same source, severity, message, and
//! request increment in place.
mod archive;
mod redact;
mod tail;
pub use archive::Archive;
pub(crate) use tail::Tail;

use crate::storage;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// The largest an archive's log grows; the oldest records go first.
pub const FILE_LIMIT: usize = 2 * 1024 * 1024;
const ARCHIVE_LIMIT: usize = 64;
pub const GLOBAL_LIMIT: u64 = 4 * 1024 * 1024;
pub const VM_LIMIT: u64 = 16 * 1024 * 1024;
const LOG: &str = "thufur.jsonl";

#[derive(Deserialize, Serialize)]
struct Metadata {
    name: String,
    started: f64,
}

#[derive(Serialize)]
pub struct LogSession {
    pub id: Uuid,
    pub name: String,
    pub started: f64,
}

#[derive(Serialize)]
pub struct LogText {
    pub text: String,
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    /// Held while an archive is written; the archives trimmed away, which
    /// take no more records.
    trimmed: Arc<Mutex<HashSet<Uuid>>>,
    total_limit: u64,
}
impl Store {
    pub fn new(root: PathBuf, total_limit: u64) -> Result<Self, String> {
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        directory(&root)?;
        let store = Self {
            root,
            trimmed: Arc::default(),
            total_limit,
        };
        store.trim(&mut store.trimmed.lock().unwrap())?;
        Ok(store)
    }

    pub fn list(&self) -> Result<Vec<LogSession>, String> {
        let _guard = self.trimmed.lock().unwrap();
        list(&self.root)
    }

    pub fn read(&self, session: Uuid) -> Result<LogText, String> {
        let _guard = self.trimmed.lock().unwrap();
        read(&self.root, session)
    }

    /// Returns a redacted copy without modifying the stored log.
    pub fn export(&self, session: Uuid) -> Result<String, String> {
        let log = self.read(session)?;
        Ok(redact::redact(&log.text, redact::home().as_deref()))
    }

    /// A new archive for a run of `name`, made on its first record.
    pub fn archive(&self, name: &str) -> Archive {
        Archive::new(
            self.clone(),
            Metadata {
                name: name.into(),
                started: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64(),
            },
        )
    }

    /// Removes every archive; live ones start again with their next record.
    pub fn clear(&self) -> Result<(), String> {
        let _guard = self.trimmed.lock().unwrap();
        for session in list(&self.root)? {
            fs::remove_dir_all(self.root.join(format!("thufur-{}", session.id)))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn trim(&self, trimmed: &mut HashSet<Uuid>) -> Result<(), String> {
        let mut archives = list(&self.root)?;
        let mut sizes = Vec::new();
        for archive in &archives {
            let path = self.root.join(format!("thufur-{}", archive.id));
            let size = fs::read_dir(&path).map_err(|e| e.to_string())?.try_fold(
                0_u64,
                |size, entry| {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
                    Ok::<_, String>(size + metadata.len())
                },
            )?;
            sizes.push(size);
        }
        let mut total: u64 = sizes.iter().sum();
        while archives.len() > ARCHIVE_LIMIT || total > self.total_limit {
            let archive = archives.pop().unwrap();
            total -= sizes.pop().unwrap();
            fs::remove_dir_all(self.root.join(format!("thufur-{}", archive.id)))
                .map_err(|e| e.to_string())?;
            trimmed.insert(archive.id);
        }
        Ok(())
    }
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn directory(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("The log directory must be an owned directory without a symlink.".into());
    }
    Ok(())
}

/// The archives under `root` that hold a record, newest first.
pub fn list(root: &Path) -> Result<Vec<LogSession>, String> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    directory(root)?;
    let mut sessions = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix("thufur-"))
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        directory(&entry.path())?;
        let recorded = storage::owned_file(&entry.path(), LOG)
            .is_ok_and(|path| fs::metadata(path).is_ok_and(|m| m.len() > 0));
        if !recorded {
            continue;
        }
        let metadata: Metadata = serde_json::from_reader(
            File::open(storage::owned_file(&entry.path(), "session.json")?)
                .map_err(|e| e.to_string())?
                .take(4096),
        )
        .map_err(|e| e.to_string())?;
        sessions.push(LogSession {
            id,
            name: metadata.name,
            started: metadata.started,
        });
    }
    sessions.sort_by(|a, b| b.started.total_cmp(&a.started));
    Ok(sessions)
}

/// The log of archive `session` under `root`, its last [`FILE_LIMIT`] bytes
/// at most.
pub fn read(root: &Path, session: Uuid) -> Result<LogText, String> {
    directory(root)?;
    let path = root.join(format!("thufur-{session}"));
    directory(&path)?;
    let mut file = File::open(storage::owned_file(&path, LOG)?).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let offset = size.saturating_sub(FILE_LIMIT as u64);
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(LogText {
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}
