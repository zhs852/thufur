pub mod hypervisor;
#[cfg(target_os = "linux")]
mod mapping;
pub mod packet;
#[cfg(target_os = "linux")]
pub use mapping::Mapping;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(all(feature = "vulkan", not(target_os = "macos")))]
pub mod vulkan;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub fn unavailable(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        error.kind(),
        NotFound
            | NotADirectory
            | PermissionDenied
            | NotConnected
            | NetworkUnreachable
            | HostUnreachable
            | NetworkDown
            | TimedOut
    ) || offline(error)
}

pub fn guest_mac(id: &[u8; 16]) -> [u8; 6] {
    [0x52, 0x54, 0, id[13], id[14], id[15]]
}

pub fn lock_file(path: &Path) -> io::Result<fs::File> {
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.try_lock()?;
    Ok(file)
}

/// An existing temporary path could link to an unrelated file.
pub fn replace_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let nonce = getrandom::u64().map_err(io::Error::other)?;
    let staged = path.with_file_name(format!(".{nonce:016x}.tmp"));
    let mut file = fs::File::create_new(&staged)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| rename(&staged, path));
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

pub struct SocketFile {
    path: PathBuf,
    id: Option<FileId>,
    _held: Option<fs::File>,
}

impl SocketFile {
    pub fn bound(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            _held: hold(path),
            id: identity(path),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        // Another run may have bound a new socket at this path.
        if self.id.is_some() && identity(&self.path) == self.id && is_socket(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn listen(path: &Path) -> io::Result<LocalListener> {
    listen_with(
        path,
        |p| LocalListener::bind(p),
        |p| LocalStream::connect(p),
    )
}

pub fn listen_with(
    path: &Path,
    bind: impl Fn(&Path) -> io::Result<LocalListener>,
    connect: impl FnOnce(&Path) -> io::Result<LocalStream>,
) -> io::Result<LocalListener> {
    match bind(path) {
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            let _held = hold(path);
            // A regular file can also refuse a connection.
            let id = identity(path);
            if id.is_none()
                || !is_socket(path)
                || !connect(path).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
                || identity(path) != id
            {
                return Err(error);
            }
            fs::remove_file(path)?;
            bind(path)
        }
        result => result,
    }
}

#[test]
fn only_a_stale_socket_can_be_replaced() {
    let path = socket_path(&format!("thufur-{}.sock", std::process::id())).unwrap();
    fs::File::create_new(&path).unwrap();
    assert!(listen(&path).is_err());
    fs::remove_file(&path).unwrap();

    let listener = listen(&path).unwrap();
    let first = SocketFile::bound(&path);
    assert!(listen(&path).is_err());
    drop(listener);
    let next = listen(&path).unwrap();
    let second = SocketFile::bound(&path);
    drop(first);
    assert!(LocalStream::connect(&path).is_ok());
    drop(next);
    drop(second);
    assert!(!path.exists());
}

pub fn disconnect(stream: &LocalStream) {
    let _ = stream.shutdown(std::net::Shutdown::Both);
    #[cfg(windows)]
    windows::cancel(stream);
}

/// Shared names must also work on Windows hosts.
pub fn valid_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    !name.is_empty()
        && name.encode_utf16().count() <= 255
        && !name.ends_with(['.', ' '])
        && !matches!(name, "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
        && !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !port.is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
}
