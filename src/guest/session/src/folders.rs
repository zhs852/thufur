//! The shared folder's file server, written once for every host. It serves
//! the items a machine shares and nothing outside them: it never follows a
//! link, refuses writes under a read-only item, and when both sides changed
//! a file it keeps both, the guest's beside the host's.
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thufur_guest_protocol::{
    message::{FolderAnswer, FolderChange, Shared},
    transfer::Sink,
    tree::{self, Entry, Kind},
};

/// What a conflicting guest version is called beside the host's.
const CONFLICT: &str = " (Guest conflict)";

#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub path: PathBuf,
    pub writable: bool,
}

impl Item {
    /// The host item at `path`, named as it is on the host.
    pub fn new(path: &Path, writable: bool) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        Some(Self {
            name: path.file_name()?.to_str()?.to_owned(),
            path: path.to_path_buf(),
            writable,
        })
    }
}

/// A write under way: its bytes go to a hidden file beside the target,
/// which takes the target's place once they all arrived. Dropped before
/// then, as when its session restarts, it removes the file.
pub struct Pending {
    target: PathBuf,
    temporary: PathBuf,
    relative: String,
    modified: Option<u64>,
    base: Option<u64>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        // Empty once the file took the target's place.
        if !self.temporary.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

pub struct Server {
    items: Vec<Item>,
}

/// The longest name the host gives a file, in bytes.
const MAX_NAME: usize = 255;

/// A hidden name beside `name` for work under way, which `tag` makes its
/// own: one the listing leaves out, within the host's limit however long
/// `name` is.
pub fn hidden(name: &str, tag: &str) -> String {
    let suffix = format!(".thufur-{tag}");
    let mut end = name.len().min(MAX_NAME - 1 - suffix.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(".{}{suffix}", &name[..end])
}

/// Whether this host keeps files under the names in `path` as they are.
pub fn representable(path: &str) -> bool {
    !cfg!(windows) || path.split('/').all(thufur_platform::valid_name)
}

fn millis(time: SystemTime) -> Option<u64> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    Some(since.as_millis() as u64)
}

fn modified(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()?
        .modified()
        .ok()
        .and_then(millis)
}

fn failed(error: &io::Error) -> FolderAnswer {
    match error.kind() {
        io::ErrorKind::NotFound => FolderAnswer::NotFound,
        io::ErrorKind::AlreadyExists => FolderAnswer::Exists,
        io::ErrorKind::PermissionDenied => FolderAnswer::ReadOnly,
        _ => FolderAnswer::Failed,
    }
}

impl Server {
    pub fn new(items: Vec<Item>) -> Self {
        Self { items }
    }

    /// The items as the guest sees them; those whose names cannot cross or
    /// that are gone stay out.
    pub fn shared(&self) -> Vec<Shared> {
        self.items
            .iter()
            .filter(|item| tree::name(&item.name))
            .filter_map(|item| {
                let metadata = fs::metadata(&item.path).ok()?;
                Some(Shared {
                    name: item.name.clone(),
                    directory: metadata.is_dir(),
                    writable: item.writable,
                })
            })
            .collect()
    }

    /// The first item's host path, which stands for the folder's top.
    pub(crate) fn first(&self) -> Option<PathBuf> {
        self.items.first().map(|item| item.path.clone())
    }

    /// The item a path starts with and the host path it names, with no
    /// link anywhere below the item.
    pub(crate) fn resolve(&self, path: &str) -> Result<(&Item, PathBuf), FolderAnswer> {
        if !tree::relative(path) || !representable(path) {
            return Err(FolderAnswer::NotFound);
        }
        let mut components = path.split('/');
        let name = components.next().unwrap_or_default();
        let item = self
            .items
            .iter()
            .find(|item| item.name == name)
            .ok_or(FolderAnswer::NotFound)?;
        let mut host = item.path.clone();
        for component in components {
            if fs::symlink_metadata(&host).is_ok_and(|m| thufur_platform::linked(&m)) {
                return Err(FolderAnswer::NotFound);
            }
            host.push(component);
        }
        if fs::symlink_metadata(&host).is_ok_and(|m| thufur_platform::linked(&m)) {
            return Err(FolderAnswer::NotFound);
        }
        Ok((item, host))
    }

    pub(crate) fn writable(&self, path: &str) -> Result<(&Item, PathBuf), FolderAnswer> {
        let (item, host) = self.resolve(path)?;
        match (item.writable, path.contains('/')) {
            (true, true) => Ok((item, host)),
            // The items themselves are the user's choice, not the guest's.
            _ => Err(FolderAnswer::ReadOnly),
        }
    }

    /// A directory's entries as a listing of single names; `""` lists the
    /// items.
    pub fn list(&self, path: &str) -> Option<Vec<u8>> {
        let entries: Vec<Entry> = if path.is_empty() {
            self.shared()
                .into_iter()
                .filter_map(|shared| {
                    let (_, host) = self.resolve(&shared.name).ok()?;
                    entry(shared.name, &host)
                })
                .collect()
        } else {
            let (_, host) = self.resolve(path).ok()?;
            let mut entries: Vec<Entry> = fs::read_dir(host)
                .ok()?
                .filter_map(Result::ok)
                .filter_map(|child| {
                    let name = child.file_name().into_string().ok()?;
                    let hidden = name.starts_with(".") && name.contains(".thufur-");
                    (tree::name(&name) && !hidden)
                        .then(|| entry(name, &child.path()))
                        .flatten()
                })
                .collect();
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            entries
        };
        tree::encode(&entries).ok()
    }

    pub fn read(&self, path: &str, offset: u64, length: u64) -> Option<Box<dyn Read + Send>> {
        let (_, host) = self.resolve(path).ok()?;
        // Opening a FIFO would wait for a writer, holding the session.
        if !fs::symlink_metadata(&host).ok()?.is_file() {
            return None;
        }
        let mut file = File::open(host).ok()?;
        file.seek(SeekFrom::Start(offset)).ok()?;
        Some(Box::new(file.take(length)))
    }

    pub fn write(
        &self,
        path: &str,
        modified: Option<u64>,
        base: Option<u64>,
    ) -> Result<(Sink, Pending), FolderAnswer> {
        let (_, target) = self.writable(path)?;
        let parent = target.parent().ok_or(FolderAnswer::NotFound)?;
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        // Each write has its own, made new, so that writes of one file do not
        // share one and none follows a link in its place.
        static WRITES: AtomicU64 = AtomicU64::new(0);
        let write = WRITES.fetch_add(1, Ordering::Relaxed);
        let process = std::process::id();
        let temporary = parent.join(hidden(name, &format!("{process}-{write}")));
        let file = File::create_new(&temporary).map_err(|error| failed(&error))?;
        let pending = Pending {
            target,
            temporary,
            relative: path.into(),
            modified,
            base,
        };
        Ok((Box::new(file), pending))
    }

    /// Ends a write: a complete one takes the target's place, or the place
    /// beside it when the host's file changed since the guest's version.
    pub fn finish(&self, mut pending: Pending, complete: bool) -> FolderAnswer {
        if !complete {
            return FolderAnswer::Failed;
        }
        if let Some(time) = pending.modified {
            let time = UNIX_EPOCH + Duration::from_millis(time);
            let _ = File::options()
                .write(true)
                .open(&pending.temporary)
                .and_then(|file| file.set_modified(time));
        }
        let current = modified(&pending.target);
        let conflict = current.is_some() && current != pending.base;
        let (target, relative) = match conflict {
            true => beside(&pending.target, &pending.relative),
            false => (pending.target.clone(), pending.relative.clone()),
        };
        if let Err(error) = fs::rename(&pending.temporary, &target) {
            return failed(&error);
        }
        pending.temporary = PathBuf::new();
        match conflict {
            true => FolderAnswer::Conflict(relative),
            false => FolderAnswer::Done(modified(&target)),
        }
    }

    pub fn change(&self, change: &FolderChange) -> FolderAnswer {
        let result = match change {
            FolderChange::MakeDirectory(path) => self
                .writable(path)
                .map(|(_, host)| fs::create_dir(host).map_err(|error| failed(&error))),
            FolderChange::Delete(path) => self.writable(path).map(|(_, host)| {
                let removed = match fs::symlink_metadata(&host) {
                    Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&host),
                    _ => fs::remove_file(&host),
                };
                removed.map_err(|error| failed(&error))
            }),
            FolderChange::Rename { from, to } | FolderChange::Replace { from, to } => {
                self.writable(from).and_then(|(item, source)| {
                    let (other, target) = self.writable(to)?;
                    if other.name != item.name {
                        return Err(FolderAnswer::ReadOnly);
                    }
                    let keep = matches!(change, FolderChange::Rename { .. });
                    if keep && fs::symlink_metadata(&target).is_ok() {
                        return Err(FolderAnswer::Exists);
                    }
                    Ok(fs::rename(source, target).map_err(|error| failed(&error)))
                })
            }
        };
        match result {
            Ok(Ok(())) => FolderAnswer::Done(None),
            Ok(Err(answer)) | Err(answer) => answer,
        }
    }
}

/// An entry for a host path, unless it is a link or neither file nor folder.
fn entry(name: String, host: &Path) -> Option<Entry> {
    let metadata = fs::symlink_metadata(host).ok()?;
    if thufur_platform::linked(&metadata) {
        return None;
    }
    let (kind, size) = match &metadata {
        m if m.is_dir() => (Kind::Directory, 0),
        m if m.is_file() => (Kind::File, m.len()),
        _ => return None,
    };
    Some(Entry {
        path: name,
        kind,
        size,
        modified: metadata.modified().ok().and_then(millis),
    })
}

/// A free name beside `target` for the guest's conflicting version, and its
/// path in the shared folder.
fn beside(target: &Path, relative: &str) -> (PathBuf, String) {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    let parent = relative.rsplit_once('/').map_or("", |(parent, _)| parent);
    for number in 1.. {
        let suffix = match number {
            1 => CONFLICT.to_string(),
            n => format!(" (Guest conflict {n})"),
        };
        let candidate = format!("{stem}{suffix}{extension}");
        let host = target.with_file_name(&candidate);
        if fs::symlink_metadata(&host).is_err() {
            return (host, format!("{parent}/{candidate}"));
        }
    }
    unreachable!("some name is free")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_server_keeps_to_its_items_and_both_versions_of_a_conflict() {
        use thufur_vmm_protocol::{FileReply, FileRequest};
        let root = std::env::temp_dir().join(format!("thufur-folders-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Shared/sub")).unwrap();
        fs::create_dir_all(root.join("Locked")).unwrap();
        fs::write(root.join("Shared/a.txt"), b"host").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", root.join("Shared/link")).unwrap();
        let server = Server::new(vec![
            Item {
                name: "Shared".into(),
                path: root.join("Shared"),
                writable: true,
            },
            Item {
                name: "Locked".into(),
                path: root.join("Locked"),
                writable: false,
            },
        ]);
        let names = |path| -> Vec<String> {
            let listing = tree::decode(&server.list(path).unwrap()).unwrap();
            listing.into_iter().map(|entry| entry.path).collect()
        };
        assert_eq!(names(""), ["Shared", "Locked"]);
        assert_eq!(names("Shared"), ["a.txt", "sub"]);
        assert!(server.list("Shared/link").is_none());
        #[cfg(windows)]
        for path in ["Shared/.. /file", "Shared/nul.txt", "Shared/COM¹"] {
            assert!(server.resolve(path).is_err());
        }
        let mut read = String::new();
        server
            .read("Shared/a.txt", 1, 2)
            .unwrap()
            .read_to_string(&mut read)
            .unwrap();
        assert_eq!(read, "os");
        let file = "Shared/a.txt";
        assert!(
            matches!(server.file(FileRequest::Usage(file.into())), Ok(FileReply::Usage(usage)) if usage.blocks > 0 && usage.block_size > 0)
        );
        server.file(FileRequest::Sync(file.into())).unwrap();
        server
            .file(FileRequest::Touch {
                path: "Shared/sub".into(),
                modified: 1_600_000_000_000_000_000,
            })
            .unwrap();
        assert_eq!(modified(&root.join("Shared/sub")), Some(1_600_000_000_000));

        // A write over a version the guest saw takes its place.
        let seen = modified(&root.join("Shared/a.txt"));
        let (mut sink, pending) = server.write("Shared/a.txt", None, seen).unwrap();
        sink.write_all(b"guest").unwrap();
        drop(sink);
        assert!(matches!(
            server.finish(pending, true),
            FolderAnswer::Done(_)
        ));
        assert_eq!(fs::read(root.join("Shared/a.txt")).unwrap(), b"guest");

        // One over a version the host changed since goes beside it.
        let (mut sink, pending) = server.write("Shared/a.txt", None, Some(1)).unwrap();
        sink.write_all(b"stale").unwrap();
        drop(sink);
        let answer = server.finish(pending, true);
        assert_eq!(
            answer,
            FolderAnswer::Conflict("Shared/a (Guest conflict).txt".into())
        );
        assert_eq!(fs::read(root.join("Shared/a.txt")).unwrap(), b"guest");

        // A failed write leaves nothing; read-only items and the items
        // themselves refuse changes.
        let (_, pending) = server.write("Shared/new.bin", None, None).unwrap();
        assert_eq!(server.finish(pending, false), FolderAnswer::Failed);
        assert!(!names("Shared").iter().any(|name| name.contains("new")));
        // Nor does an abandoned one, of a name as long as a name can be.
        let before = fs::read_dir(root.join("Shared")).unwrap().count();
        let long = format!("Shared/{}", "\u{e9}".repeat(127));
        let (_, pending) = server.write(&long, None, None).unwrap();
        drop(pending);
        assert_eq!(fs::read_dir(root.join("Shared")).unwrap().count(), before);
        assert!(matches!(
            server.write("Locked/x", None, None),
            Err(FolderAnswer::ReadOnly)
        ));
        let delete = FolderChange::Delete("Shared".into());
        assert_eq!(server.change(&delete), FolderAnswer::ReadOnly);
        let rename = FolderChange::Rename {
            from: "Shared/sub".into(),
            to: "Shared/moved".into(),
        };
        assert_eq!(server.change(&rename), FolderAnswer::Done(None));
        // A rename keeps a file it would land on; a replacing one takes its
        // place, as POSIX renames do.
        let (from, to) = ("Shared/a (Guest conflict).txt", "Shared/a.txt");
        let rename = FolderChange::Rename {
            from: from.into(),
            to: to.into(),
        };
        assert_eq!(server.change(&rename), FolderAnswer::Exists);
        let replace = FolderChange::Replace {
            from: from.into(),
            to: to.into(),
        };
        assert_eq!(server.change(&replace), FolderAnswer::Done(None));
        assert_eq!(fs::read(root.join(to)).unwrap(), b"stale");
        let delete = FolderChange::Delete("Shared/moved".into());
        assert_eq!(server.change(&delete), FolderAnswer::Done(None));
        fs::remove_dir_all(&root).unwrap();
    }
}
