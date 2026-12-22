//! What a guest drags out of the machine's view, written where the host's
//! destination asks: it appears there only once all of it arrived, marked
//! as the host marks what it receives.
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thufur_guest::{
    folders,
    protocol::{
        message::Outcome,
        tree::{Entry, Kind},
    },
};

/// A file a fetch fills, counting what it wrote, which fails past the size
/// the listing gave it and so abandons the fetch.
struct Counted {
    file: File,
    written: Arc<AtomicU64>,
    left: u64,
}

impl Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.file.write(bytes)?;
        self.left -= written as u64;
        self.written.fetch_add(written as u64, Ordering::Relaxed);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Fetches a file of the guest's tree by its place into a sink, returning
/// how the fetch ended.
pub type Fetch<'a> = dyn FnMut(u32, Box<dyn Write + Send>) -> Outcome + 'a;

/// Writes the top-level entry `top` of a guest's tree, with what it holds,
/// to `destination`. It is written beside `destination` under a hidden name
/// and moved there only once every file arrived, so a failed or cancelled
/// transfer leaves nothing. Every file carries the host's mark for what
/// arrives from elsewhere, such as macOS's quarantine.
pub fn receive(
    entries: &[Entry],
    top: usize,
    destination: &Path,
    written: &Arc<AtomicU64>,
    fetch: &mut Fetch,
) -> io::Result<()> {
    let name = entries
        .get(top)
        .filter(|entry| !entry.path.contains('/'))
        .map(|entry| entry.path.as_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such item"))?;
    let parent = destination.parent().unwrap_or(Path::new("."));
    let staging = parent.join(folders::hidden(name, &std::process::id().to_string()));
    let result = write(entries, name, &staging, written, fetch)
        .and_then(|()| fs::rename(&staging, destination));
    if result.is_err() {
        let _ = match fs::symlink_metadata(&staging) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&staging),
            _ => fs::remove_file(&staging),
        };
    }
    result
}

fn write(
    entries: &[Entry],
    name: &str,
    staging: &Path,
    written: &Arc<AtomicU64>,
    fetch: &mut Fetch,
) -> io::Result<()> {
    let prefix = format!("{name}/");
    let mut directories = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let target = match entry.path.strip_prefix(&prefix) {
            Some(relative) => staging.join(relative),
            None if entry.path == name => staging.to_path_buf(),
            None => continue,
        };
        let modified = entry
            .modified
            .map(|millis| UNIX_EPOCH + Duration::from_millis(millis));
        if entry.kind == Kind::Directory {
            fs::create_dir(&target)?;
            directories.push((target, modified));
            continue;
        }
        let file = File::create_new(&target)?;
        let sink = Counted {
            file,
            written: Arc::clone(written),
            left: entry.size,
        };
        match fetch(index as u32, Box::new(sink)) {
            Outcome::Complete => {}
            Outcome::Cancelled => return Err(io::ErrorKind::Interrupted.into()),
            _ => return Err(io::Error::other("the guest could not send a file")),
        }
        finish(&target, modified)?;
    }
    // Writing into a folder changes its time, so folders take theirs last.
    for (directory, modified) in directories.iter().rev() {
        finish(directory, *modified)?;
    }
    Ok(())
}

/// Gives a received file or folder its time and the host's mark.
fn finish(path: &Path, modified: Option<SystemTime>) -> io::Result<()> {
    crate::platform::received(path)?;
    match modified {
        Some(modified) => crate::platform::attributes(path)?.set_modified(modified),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use thufur_guest::protocol::listing::Listing;

    #[test]
    fn a_walked_folder_lands_whole_or_not_at_all() {
        let root = std::env::temp_dir().join(format!("thufur-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("source");
        fs::create_dir_all(source.join("inner")).unwrap();
        fs::write(source.join("a.txt"), b"alpha").unwrap();
        fs::write(source.join("inner/b.bin"), vec![7; 70_000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", source.join("link")).unwrap();
        let listing = Listing::walk(std::slice::from_ref(&source)).unwrap();
        let paths: Vec<&str> = listing.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "source",
                "source/a.txt",
                "source/inner",
                "source/inner/b.bin"
            ]
        );

        let mut copy = |index: u32, mut sink: Box<dyn Write + Send>| {
            let mut bytes = Vec::new();
            listing
                .open(index)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            sink.write_all(&bytes).unwrap();
            Outcome::Complete
        };
        let written = Arc::default();
        let destination = root.join("copy");
        receive(&listing.entries, 0, &destination, &written, &mut copy).unwrap();
        assert_eq!(
            fs::read(destination.join("inner/b.bin")).unwrap().len(),
            70_000
        );
        assert_eq!(written.load(Ordering::Relaxed), 70_005);

        let mut cancel = |_, _| Outcome::Cancelled;
        let cancelled = root.join("cancelled");
        assert!(receive(&listing.entries, 0, &cancelled, &written, &mut cancel).is_err());
        // A file that grows past its listed size fails the fetch.
        let mut grow = |_, mut sink: Box<dyn Write + Send>| match sink.write_all(&[0; 6]) {
            Ok(()) => Outcome::Complete,
            Err(_) => Outcome::Failed,
        };
        let grown = root.join("grown");
        assert!(receive(&listing.entries, 0, &grown, &written, &mut grow).is_err());
        let left: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        fs::remove_dir_all(&root).unwrap();
    }
}
