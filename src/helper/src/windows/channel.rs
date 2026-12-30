use super::{adapter, switches, usb, wide};
use std::{
    env,
    ffi::OsString,
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    process,
    time::{Duration, Instant},
};
use thufur_platform::{LocalStream, SocketFile, listen, packet, peer_pid};
use uuid::Uuid;
use windows_sys::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            GetCurrentProcess, GetProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW, WaitForSingleObject,
        },
        UI::Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
    },
    core::w,
};

const START: Duration = Duration::from_secs(30);

const BRIDGE: u8 = 0;
pub(super) const USB: u8 = 1;
pub(super) const RESTORE_USB: u8 = 2;

fn launch(path: &Path) -> io::Result<OwnedHandle> {
    let exe = env::current_exe()?.with_file_name("thufur-helper.exe");
    let file: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    let path = path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    if path.contains('"') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let arguments = wide(&format!("{} \"{path}\"", process::id()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: file.as_ptr(),
        lpParameters: arguments.as_ptr(),
        ..Default::default()
    };
    // SAFETY: The shell consumes the strings synchronously and returns a new process handle.
    unsafe {
        if ShellExecuteExW(&mut info) == 0 {
            let error = io::Error::last_os_error();
            Err(if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                io::Error::other("The request for permission was cancelled.")
            } else {
                io::Error::other(format!("Cannot start thufur-helper.exe: {error}"))
            })
        } else if info.hProcess.is_null() {
            Err(io::Error::other("No process for the helper."))
        } else {
            Ok(OwnedHandle::from_raw_handle(info.hProcess))
        }
    }
}

pub fn connect(path: &Path, id: &Uuid, name: Option<&str>) -> io::Result<LocalStream> {
    let mut request = id.as_bytes().to_vec();
    request.extend_from_slice(name.unwrap_or_default().as_bytes());
    ask(path, BRIDGE, &request)
}

/// Starts a helper, which does what is asked until the stream closes.
pub(super) fn ask(path: &Path, kind: u8, request: &[u8]) -> io::Result<LocalStream> {
    let listener = listen(path)?;
    let _file = SocketFile::bound(path);
    listener.set_nonblocking(true)?;
    let helper = super::with_com(|| launch(path))?;
    // SAFETY: The open process handle prevents reuse of the helper's PID.
    let pid = unsafe { GetProcessId(helper.as_raw_handle()) };
    if pid == 0 {
        return Err(io::Error::last_os_error());
    }
    let start = Instant::now();
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) if peer_pid(&stream)? == pid => break stream,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        // SAFETY: The launch handle stays open while we wait for the first connection.
        if unsafe { WaitForSingleObject(helper.as_raw_handle(), 25) } == WAIT_OBJECT_0 {
            return Err(io::Error::other("The helper exited before connecting."));
        }
        if start.elapsed() >= START {
            return Err(io::ErrorKind::TimedOut.into());
        }
    };
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(START + switches::DISCOVERY))?;
    packet::send(&stream, &[&[kind], request].concat())?;
    let mut buffer = [0; packet::MAX_FRAME];
    let reply = packet::receive(&stream, &mut buffer)?;
    if !reply.is_empty() {
        return Err(io::Error::other(
            String::from_utf8_lossy(reply).into_owned(),
        ));
    }
    stream.set_read_timeout(None)?;
    Ok(stream)
}

fn image(process: HANDLE) -> io::Result<PathBuf> {
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    // SAFETY: The caller's handle is open. The output buffer holds len UTF-16 units.
    if unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

fn sibling(pid: u32, names: &[&str]) -> io::Result<OwnedHandle> {
    // SAFETY: OpenProcess returns a new handle.
    let handle = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(handle)
    };
    let peer = image(handle.as_raw_handle())?;
    // `current_exe` keeps the links and case this process was started with.
    // SAFETY: The pseudo handle needs no closing.
    let current = image(unsafe { GetCurrentProcess() })?;
    if !names.iter().any(|name| {
        let sibling = current.with_file_name(name);
        sibling.as_os_str().eq_ignore_ascii_case(&peer)
    }) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(handle)
}

pub fn worker(stream: &LocalStream) -> io::Result<()> {
    let pid = peer_pid(stream)?;
    if pid == process::id() {
        return Ok(());
    }
    sibling(pid, &["thufur.exe"]).map(drop)
}

pub fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [pid, path] = args.as_slice() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let pid = pid
        .to_str()
        .and_then(|s| s.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let path = Path::new(path);
    let Some(Component::Prefix(drive)) = path.components().next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !path.has_root() || !matches!(drive.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let _caller = sibling(pid, &["thufur.exe", "thufur-app.exe"])?;
    let stream = LocalStream::connect(path)?;
    if peer_pid(&stream)? != pid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_read_timeout(Some(START))?;
    let mut buffer = [0; packet::MAX_FRAME];
    let request = packet::receive(&stream, &mut buffer)?;
    stream.set_read_timeout(None)?;
    match request.split_first().ok_or(io::ErrorKind::InvalidData)? {
        (&BRIDGE, request) => answer(&stream, bridge(request))?.forward(stream),
        (&USB, id) => {
            let id = std::str::from_utf8(id).map_err(io::Error::other)?;
            let _loan = answer(&stream, usb::Loan::new(id))?;
            packet::receive(&stream, &mut buffer).map(drop)
        }
        (&RESTORE_USB, id) => {
            let id = std::str::from_utf8(id).map_err(io::Error::other)?;
            answer(&stream, usb::restore(id))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn bridge(request: &[u8]) -> io::Result<adapter::Nic> {
    let (id, name) = request
        .split_at_checked(16)
        .ok_or(io::ErrorKind::InvalidData)?;
    let id = Uuid::from_slice(id).map_err(io::Error::other)?;
    let name = std::str::from_utf8(name).map_err(io::Error::other)?;
    switches::select((!name.is_empty()).then_some(name))
        .and_then(|switch| adapter::Nic::open(switch, id))
}

/// Tells the caller how the request went, in no words for a success.
fn answer<T>(stream: &LocalStream, result: io::Result<T>) -> io::Result<T> {
    let error = result.as_ref().err().map(io::Error::to_string);
    packet::send(stream, error.unwrap_or_default().as_bytes())?;
    result
}
