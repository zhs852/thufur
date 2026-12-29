use rustix::event::{PollFd, PollFlags};
pub use std::fs::rename as move_path;
pub use std::os::unix::{
    fs::FileExt,
    net::{UnixListener as LocalListener, UnixStream as LocalStream},
};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

pub(super) fn offline(error: &io::Error) -> bool {
    use rustix::io::Errno;
    matches!(
        Errno::from_io_error(error),
        Some(Errno::NODEV | Errno::NXIO | Errno::STALE)
    )
}

pub fn plain_path(path: &Path) -> PathBuf {
    path.to_owned()
}

pub fn socket_path(relative: &str) -> io::Result<PathBuf> {
    Ok(std::env::temp_dir().join(relative))
}

pub type DirectoryLock = File;
pub type FileId = (u64, u64);

pub fn lock_directory(path: &Path) -> io::Result<DirectoryLock> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.join(".lock"))?;
    file.try_lock()?;
    Ok(file)
}

/// Sync both parent directories so the new name survives power loss.
pub fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)?;
    sync_parents(from, to)
}

pub fn sync_parents(from: &Path, to: &Path) -> std::io::Result<()> {
    let parent = |path: &Path| match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
        _ => PathBuf::from("."),
    };
    let (from, to) = (parent(from), parent(to));
    sync_directory(&to)?;
    if from != to {
        sync_directory(&from)?;
    }
    Ok(())
}

pub fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

pub fn sync_file(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub fn touch(path: &Path, time: std::time::SystemTime) -> io::Result<()> {
    File::open(path)?.set_modified(time)
}

pub fn linked(metadata: &fs::Metadata) -> bool {
    metadata.is_symlink()
}

pub(super) fn is_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

pub fn identity(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Holding the file open prevents Linux from reusing its inode.
#[cfg(target_os = "linux")]
pub(super) fn hold(path: &Path) -> Option<File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::open(path, flags, Mode::empty())
        .ok()
        .map(File::from)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn hold(_: &Path) -> Option<File> {
    None
}

/// A half-closed client can still read replies. macOS reports HUP with OUT on
/// half-close. Linux reports HUP only on full close.
pub fn peer_gone(stream: &LocalStream) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec};
    let mut fds = [PollFd::new(stream, PollFlags::OUT)];
    rustix::event::poll(&mut fds, Some(&Timespec::default())).is_ok() && {
        let events = fds[0].revents();
        events.contains(PollFlags::HUP)
            && (cfg!(target_os = "linux") || !events.contains(PollFlags::OUT))
    }
}

// Shutting down a listening socket does not wake accept on every host.
pub struct Closing(LocalStream, LocalStream);

impl Closing {
    pub fn new() -> io::Result<Self> {
        let (read, write) = LocalStream::pair()?;
        Ok(Self(read, write))
    }

    pub fn close(&self) {
        let _ = self.1.shutdown(std::net::Shutdown::Both);
    }

    pub fn wait(&self, listener: &LocalListener) -> io::Result<bool> {
        let mut ready = [
            PollFd::new(listener, PollFlags::IN),
            PollFd::new(&self.0, PollFlags::IN),
        ];
        rustix::io::retry_on_intr(|| rustix::event::poll(&mut ready, None))?;
        Ok(ready[1].revents().is_empty())
    }
}

pub fn create_sparse(path: &Path) -> io::Result<File> {
    File::create_new(path)
}

pub fn clone_file(source: &File, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    rustix::fs::fclonefileat(source, rustix::fs::CWD, to, rustix::fs::CloneFlags::empty())?;
    #[cfg(not(target_os = "macos"))]
    rustix::fs::ioctl_ficlone(File::create_new(to)?, source).inspect_err(|_| {
        let _ = fs::remove_file(to);
    })?;
    Ok(())
}

pub fn data_range(file: &File, at: u64, size: u64) -> (u64, u64) {
    use rustix::fs::{SeekFrom, seek};
    match seek(file, SeekFrom::Data(at)) {
        Ok(data) => (data, seek(file, SeekFrom::Hole(data)).unwrap_or(size)),
        Err(rustix::io::Errno::NXIO) => (size, size),
        Err(_) => (at, size),
    }
}
