mod file;
mod mapping;
pub mod packet;
pub use file::*;
pub use mapping::Mapping;
pub use rename as move_path;
use std::{
    fs::File,
    io,
    net::{Ipv4Addr, UdpSocket},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{FileExt as _, OpenOptionsExt},
        io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};
pub use uds_windows::{UnixListener as LocalListener, UnixStream as LocalStream};
use windows_sys::Win32::{
    Networking::WinSock::{POLLRDNORM, WSAGetLastError, WSAPOLLFD, WSAPoll},
    Storage::FileSystem::*,
};

pub(super) fn offline(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_BAD_NET_NAME, ERROR_BAD_NETPATH, ERROR_NOT_READY};
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_NOT_READY | ERROR_BAD_NETPATH | ERROR_BAD_NET_NAME)
    )
}

pub trait FileExt {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
}

impl FileExt for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.seek_read(buf, offset)
    }

    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.seek_read(buf, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.seek_write(buf, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n..];
            offset += n as u64;
        }
        Ok(())
    }
}

fn wide(p: &Path) -> io::Result<Vec<u16>> {
    let mut name: Vec<_> = p.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    name.push(0);
    Ok(name)
}

pub fn package_family() -> Option<String> {
    use windows_sys::Win32::{
        Foundation::ERROR_SUCCESS,
        Storage::Packaging::Appx::{GetCurrentPackageFamilyName, PACKAGE_FAMILY_NAME_MAX_LENGTH},
    };
    let mut name = [0; PACKAGE_FAMILY_NAME_MAX_LENGTH as usize + 1];
    let mut length = name.len() as u32;
    // SAFETY: The buffer is of the length given.
    let answer = unsafe { GetCurrentPackageFamilyName(&mut length, name.as_mut_ptr()) };
    (answer == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&name[..length as usize - 1]))
}

pub fn socket_path(relative: &str) -> io::Result<PathBuf> {
    // Winsock counts the complete UTF-8 path including the trailing NUL.
    const CAPACITY: usize = 108;
    let candidate = |dir: &Path| {
        let path = dir.join(relative);
        path.to_str()
            .is_some_and(|s| s.len() < CAPACITY)
            .then_some(path)
    };
    // MSIX can redirect a socket in AppData away from the elevated helper.
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let package = local.as_ref().zip(package_family());
    let package =
        package.map(|(root, family)| root.join("Packages").join(family).join("TempState"));
    let temp = local.map(|root| root.join("Temp"));
    for path in package
        .into_iter()
        .chain([std::env::temp_dir()])
        .chain(temp)
    {
        if !path.is_dir() {
            continue;
        }
        if let Some(socket) = candidate(&path) {
            return Ok(socket);
        }
        let mut short = [0u16; CAPACITY];
        let name = wide(&path)?;
        // SAFETY: The input is terminated and the output holds the stated number of words.
        let len =
            unsafe { GetShortPathNameW(name.as_ptr(), short.as_mut_ptr(), short.len() as u32) }
                as usize;
        if (1..CAPACITY).contains(&len) {
            let path = PathBuf::from(std::ffi::OsString::from_wide(&short[..len]));
            if let Some(socket) = candidate(&path) {
                return Ok(socket);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "Set TMP to a shorter local directory for the machine's sockets.",
    ))
}

pub fn event(manual_reset: bool) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::System::Threading::CreateEventW;
    // SAFETY: A successful call returns a new unnamed event, owned by the caller.
    unsafe {
        let handle = CreateEventW(std::ptr::null(), manual_reset.into(), 0, std::ptr::null());
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

pub fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub type DirectoryLock = OwnedHandle;
pub type FileId = (u64, u128);

pub fn lock_directory(path: &Path) -> io::Result<DirectoryLock> {
    use windows_sys::Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    };
    // An open lock file prevents renaming its directory. The file ID survives a rename.
    let (volume, file) = file_id(open_entry(path, 0)?)?;
    let name: Vec<_> = format!("Global\\Thufur-{volume:x}-{file:x}\0")
        .encode_utf16()
        .collect();
    // SAFETY: The name is terminated and the returned handle has one owner.
    unsafe {
        let raw = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = DirectoryLock::from_raw_handle(raw);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(handle)
    }
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide(from)?, wide(to)?);
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: Both paths stay terminated through the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// [`rename`] writes through, so the directories need no sync of their own.
pub fn sync_parents(_: &Path, _: &Path) -> io::Result<()> {
    Ok(())
}

pub fn sync_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Flush before marking a file read-only because flushing requires write access.
pub fn sync_file(path: &Path) -> io::Result<()> {
    if path.metadata()?.permissions().readonly() {
        return Ok(());
    }
    File::options().write(true).open(path)?.sync_all()
}

pub fn linked(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub fn touch(path: &Path, time: std::time::SystemTime) -> io::Result<()> {
    File::options()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?
        .set_modified(time)
}

pub fn disk_space(path: &Path) -> io::Result<DISK_SPACE_INFORMATION> {
    let directory = if path.metadata()?.is_dir() {
        path
    } else {
        path.parent().ok_or(io::ErrorKind::InvalidInput)?
    };
    let path = wide(directory)?;
    let mut space = DISK_SPACE_INFORMATION::default();
    // SAFETY: The directory name is terminated and space receives the result.
    let status = unsafe { GetDiskSpaceInformationW(path.as_ptr(), &mut space) };
    if status < 0 {
        return Err(io::Error::from_raw_os_error(status & 0xffff));
    }
    Ok(space)
}

pub fn identity(path: &Path) -> Option<FileId> {
    open_entry(path, FILE_FLAG_OPEN_REPARSE_POINT)
        .and_then(file_id)
        .ok()
}

pub(super) fn hold(_: &Path) -> Option<File> {
    None
}

pub(super) fn is_socket(path: &Path) -> bool {
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX;
    let Ok(file) = open_entry(path, FILE_FLAG_OPEN_REPARSE_POINT) else {
        return false;
    };
    // SAFETY: The class fills this structure.
    unsafe { information::<FILE_ATTRIBUTE_TAG_INFO>(&file, FileAttributeTagInfo) }
        .is_ok_and(|tag| tag.ReparseTag == IO_REPARSE_TAG_AF_UNIX)
}

/// # Safety
/// `class` fills a `T`.
unsafe fn information<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut info = T::default();
    // SAFETY: As the caller promises, and the buffer outlives the call.
    let filled = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut info).cast(),
            size_of::<T>() as u32,
        )
    };
    if filled == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn open_entry(path: &Path, flags: u32) -> io::Result<File> {
    File::options()
        .access_mode(0)
        .custom_flags(flags | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn file_id(file: File) -> io::Result<FileId> {
    // SAFETY: The class fills this structure.
    if let Ok(id) = unsafe { information::<FILE_ID_INFO>(&file, FileIdInfo) } {
        return Ok((
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ));
    }
    // exFAT supplies only the shorter file index.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The buffer outlives the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = u128::from(info.nFileIndexHigh) << 32 | u128::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

pub fn peer_pid(stream: &LocalStream) -> io::Result<u32> {
    use windows_sys::Win32::Networking::WinSock::{SIO_AF_UNIX_GETPEERPID, WSAIoctl};
    let mut pid = 0u32;
    // SAFETY: Winsock fills the PID before this synchronous call returns.
    unsafe {
        if WSAIoctl(
            stream.as_raw_socket() as _,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&raw mut pid).cast(),
            size_of_val(&pid) as u32,
            &mut 0,
            std::ptr::null_mut(),
            None,
        ) != 0
        {
            return Err(io::Error::from_raw_os_error(WSAGetLastError()));
        }
    }
    Ok(pid)
}

pub fn peer_gone(stream: &LocalStream) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0},
        Networking::WinSock::{POLLERR, POLLHUP, POLLWRNORM},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    let mut poll = WSAPOLLFD {
        fd: stream.as_raw_socket() as _,
        events: POLLWRNORM,
        revents: 0,
    };
    // Winsock reports HUP even when the client is still reading replies.
    // SAFETY: The socket stays open and the process handle is closed after the wait.
    unsafe {
        if WSAPoll(&mut poll, 1, 0) <= 0 {
            return false;
        }
        if poll.revents & POLLERR != 0 {
            return true;
        }
        if poll.revents & POLLHUP == 0 {
            return false;
        }
        let Ok(pid) = peer_pid(stream) else {
            return false;
        };
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return GetLastError() == ERROR_INVALID_PARAMETER;
        }
        let exited = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
        CloseHandle(process);
        exited
    }
}

pub(super) fn cancel(stream: &LocalStream) {
    // Winsock shutdown can leave a read pending on a duplicate socket.
    // SAFETY: The socket is live and null selects all pending operations.
    unsafe {
        windows_sys::Win32::System::IO::CancelIoEx(stream.as_raw_socket() as _, std::ptr::null())
    };
}

pub fn signal() -> io::Result<UdpSocket> {
    let signal = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    signal.connect(signal.local_addr()?)?;
    signal.set_nonblocking(true)?;
    Ok(signal)
}

pub struct Closing(UdpSocket);

impl Closing {
    pub fn new() -> io::Result<Self> {
        signal().map(Self)
    }

    pub fn close(&self) {
        // Leave the datagram queued so all listeners see it.
        let _ = self.0.send(&[0]);
    }

    pub fn wait(&self, listener: &impl AsRawSocket) -> io::Result<bool> {
        let mut ready =
            [listener.as_raw_socket(), self.0.as_raw_socket()].map(|socket| WSAPOLLFD {
                fd: socket as usize,
                events: POLLRDNORM,
                revents: 0,
            });
        // SAFETY: Both sockets remain open and the array holds both results.
        if unsafe { WSAPoll(ready.as_mut_ptr(), ready.len() as u32, -1) } < 0 {
            // SAFETY: Winsock keeps the error on this thread.
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        Ok(ready[1].revents == 0)
    }
}
