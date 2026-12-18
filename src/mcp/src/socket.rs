//! The app's agent socket: where it lives, and binding and connecting to it
//! by its name in its directory when a long home folder makes the whole path
//! longer than a socket address holds.
#[cfg(not(target_os = "macos"))]
use libc::__errno_location as errno;
#[cfg(target_os = "macos")]
use libc::__error as errno;
use rustix::{
    io::retry_on_intr,
    net::{self, AddressFamily, SocketAddrAny, SocketAddrUnix, SocketType},
    process::{Pid, WaitOptions, waitpid},
};
use std::{
    ffi::{CString, c_int},
    io,
    mem::offset_of,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
};

/// The App Group the app and its MCP helper share.
pub const GROUP: &str = "Q6778FGCPH.moe.zhs.thufur";

/// The socket the app serves agents on while it allows them, where the
/// app, its helper and `thufur mcp` all reach it; `THUFUR_AGENTS` names
/// another.
pub fn agents() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("THUFUR_AGENTS") {
        return Some(path.into());
    }
    #[cfg(target_os = "macos")]
    return Some(
        home()?
            .join("Library/Group Containers")
            .join(GROUP)
            .join("agents.sock"),
    );
    #[cfg(not(target_os = "macos"))]
    crate::freedesktop::agents()
}

/// The user's home folder from the user database, since a sandboxed
/// process's `HOME` is its own container.
#[cfg(target_os = "macos")]
fn home() -> Option<PathBuf> {
    use std::{
        ffi::{CStr, OsStr, c_char},
        mem, ptr,
    };
    let mut buffer = vec![0 as c_char; 4096];
    // SAFETY: passwd is plain data, for which all zeros is a valid value.
    let mut entry: libc::passwd = unsafe { mem::zeroed() };
    let mut found = ptr::null_mut();
    // SAFETY: every pointer is to memory of the length given, which outlives
    // the call.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: pw_dir points to a NUL-terminated string in `buffer`.
    let home = unsafe { CStr::from_ptr(entry.pw_dir) };
    Some(OsStr::from_bytes(home.to_bytes()).into())
}

pub fn bind(path: &Path) -> io::Result<UnixListener> {
    thufur_platform::listen_with(path, bind_at, connect)
}

fn bind_at(path: &Path) -> io::Result<UnixListener> {
    if let Ok(address) = SocketAddr::from_pathname(path) {
        return UnixListener::bind_addr(&address);
    }
    let socket = by_name(path, libc::bind)?;
    net::listen(&socket, 128)?;
    Ok(socket.into())
}

pub fn connect(path: &Path) -> io::Result<UnixStream> {
    if let Ok(address) = SocketAddr::from_pathname(path) {
        return UnixStream::connect_addr(&address);
    }
    Ok(by_name(path, libc::connect)?.into())
}

type Call = unsafe extern "C" fn(c_int, *const libc::sockaddr, libc::socklen_t) -> c_int;

/// A new socket that `call` binds or connects to `path`'s name in its
/// directory. A forked child enters the directory and makes the call on the
/// socket both processes share, so this process's working directory, which
/// its other threads rely on, never changes.
fn by_name(path: &Path, call: Call) -> io::Result<OwnedFd> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "not a socket path");
    let name = path.file_name().ok_or_else(invalid)?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let directory = CString::new(directory.as_os_str().as_bytes()).map_err(|_| invalid())?;
    let address = SocketAddrAny::from(SocketAddrUnix::new(name).map_err(|_| invalid())?);
    let length = address.addr_len();
    // A name that fills sun_path leaves no room for its terminator.
    if length as usize != offset_of!(libc::sockaddr_un, sun_path) + name.len() + 1 {
        return Err(invalid());
    }
    #[cfg(not(target_os = "macos"))]
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        net::SocketFlags::CLOEXEC,
        None,
    )?;
    #[cfg(target_os = "macos")]
    let socket = {
        let fd = net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        net::sockopt::set_socket_nosigpipe(&fd, true)?;
        fd
    };
    // SAFETY: the child makes only async-signal-safe calls on memory
    // prepared before the fork, then exits without unwinding.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(io::Error::last_os_error());
    }
    if child == 0 {
        // SAFETY: as above; the error is the child's exit status.
        unsafe {
            let failed = libc::chdir(directory.as_ptr()) != 0
                || call(socket.as_raw_fd(), address.as_ptr().cast(), length) != 0;
            libc::_exit(if failed { *errno() } else { 0 });
        }
    }
    let status = retry_on_intr(|| waitpid(Pid::from_raw(child), WaitOptions::empty()))?;
    match status.and_then(|(_, status)| status.exit_status()) {
        Some(0) => Ok(socket),
        Some(error) => Err(io::Error::from_raw_os_error(error)),
        None => Err(io::Error::other("the socket's child process failed")),
    }
}

#[cfg(test)]
mod tests {
    use rustix::io::{FdFlags, fcntl_getfd};
    use std::io::{Read, Write};

    /// A socket deeper than a socket address holds still binds and connects.
    #[test]
    fn long_path() {
        let root = std::env::temp_dir().join(format!("thufur-socket-{}", std::process::id()));
        let directory = root.join("a".repeat(60)).join("b".repeat(60));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("agents.sock");
        assert_eq!(
            super::connect(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        drop(super::bind(&path).unwrap());
        let listener = super::bind(&path).unwrap();
        let mut client = super::connect(&path).unwrap();
        assert!(fcntl_getfd(&client).unwrap().contains(FdFlags::CLOEXEC));
        let (mut server, _) = listener.accept().unwrap();
        client.write_all(b"x").unwrap();
        let mut byte = [0];
        server.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
        let invalid = directory.join("agents.sock\0suffix");
        assert_eq!(
            super::connect(&invalid).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
