//! Opening what the user may not open alone on a Linux host: a USB device's
//! usbfs node, or a TAP device on one of the host's bridges. The caller
//! tries itself first; where the system refuses, `pkexec` runs the
//! `thufur-helper` installed beside it, which polkit's
//! `moe.zhs.thufur.helper` action lets the active local user run, and which
//! sends the descriptor back over its standard output, a socket. Without
//! that action, as in an installation under the user's home, pkexec asks for
//! an administrator instead.
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recvmsg,
    sendmsg, socket_with,
};
use std::{
    ffi::CStr,
    fs,
    io::{self, IoSlice, IoSliceMut},
    mem::{self, MaybeUninit},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::PathBuf,
    process::{Command, Stdio},
};

/// usbfs nodes' character-device major.
const USB_MAJOR: u32 = 189;
const SIOCBRADDIF: libc::c_ulong = 0x89a2;
/// The longest name the helper sends back with a descriptor.
const PAYLOAD: usize = 64;

/// A USB device's usbfs node, opened for its transfers.
pub fn usb(path: &str) -> Result<OwnedFd, String> {
    match open_usb(path) {
        Ok(fd) => Ok(fd),
        Err(error) if denied(&error) => privileged(&["usb", path]).map(|(fd, _)| fd),
        Err(error) => Err(format!("{path}: {error}")),
    }
}

/// A new TAP device on `bridge` and its name; it leaves the bridge and the
/// host when its last descriptor closes.
pub fn tap(bridge: &str) -> Result<(OwnedFd, String), String> {
    match create_tap(bridge) {
        Ok(tap) => Ok(tap),
        Err(error) if denied(&error) => privileged(&["tap", bridge])
            .map(|(fd, name)| (fd, String::from_utf8_lossy(&name).into_owned())),
        Err(error) => Err(format!("The bridge {bridge}: {error}")),
    }
}

fn denied(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

/// Opens `path` if it is a usbfs node, `/dev/bus/usb/BBB/DDD`; the helper
/// opens nothing else for its caller.
pub fn open_usb(path: &str) -> io::Result<OwnedFd> {
    let digits = |part: &str| part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit());
    let valid = path
        .strip_prefix("/dev/bus/usb/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(bus, device)| digits(bus) && digits(device));
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a USB device node",
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_char_device() || libc::major(metadata.rdev()) != USB_MAJOR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a USB device node",
        ));
    }
    Ok(file.into())
}

/// Whether `name` is one of the host's bridges.
pub fn is_bridge(name: &str) -> bool {
    let valid = !name.is_empty()
        && name.len() < libc::IFNAMSIZ
        && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && name != "."
        && name != "..";
    valid && fs::metadata(format!("/sys/class/net/{name}/bridge")).is_ok_and(|m| m.is_dir())
}

fn interface_request(name: &str) -> libc::ifreq {
    // SAFETY: ifreq is plain data, for which zero is a valid value.
    let mut request: libc::ifreq = unsafe { mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *slot = byte as libc::c_char;
    }
    request
}

/// Makes a TAP device, puts it on `bridge` and brings it up.
pub fn create_tap(bridge: &str) -> io::Result<(OwnedFd, String)> {
    if !is_bridge(bridge) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no such bridge on this computer",
        ));
    }
    let tun: OwnedFd = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?
        .into();
    let mut request = interface_request("");
    request.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
    // SAFETY: TUNSETIFF reads and fills the live request.
    if unsafe { libc::ioctl(tun.as_raw_fd(), libc::TUNSETIFF as _, &mut request) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel wrote a NUL-terminated name into the request.
    let name = unsafe { CStr::from_ptr(request.ifr_name.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    let control = socket_with(
        AddressFamily::UNIX,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let index = {
        let mut request = interface_request(&name);
        // SAFETY: SIOCGIFINDEX reads the name and fills the index.
        if unsafe { libc::ioctl(control.as_raw_fd(), libc::SIOCGIFINDEX as _, &mut request) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: SIOCGIFINDEX filled the index.
        unsafe { request.ifr_ifru.ifru_ifindex }
    };
    let mut joining = interface_request(bridge);
    joining.ifr_ifru.ifru_ifindex = index;
    // SAFETY: SIOCBRADDIF reads the bridge's name and the port's index.
    if unsafe { libc::ioctl(control.as_raw_fd(), SIOCBRADDIF as _, &mut joining) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut flags = interface_request(&name);
    // SAFETY: SIOCGIFFLAGS reads the name and fills the flags, which
    // SIOCSIFFLAGS then reads.
    unsafe {
        if libc::ioctl(control.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut flags) < 0 {
            return Err(io::Error::last_os_error());
        }
        flags.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        if libc::ioctl(control.as_raw_fd(), libc::SIOCSIFFLAGS as _, &mut flags) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((tun, name))
}

/// Sends the helper's descriptor and its nonempty payload.
pub fn send(socket: BorrowedFd<'_>, fd: BorrowedFd<'_>, payload: &[u8]) -> io::Result<()> {
    send_message(socket, Some(fd), payload, SendFlags::empty())
}

/// Sends one message with an optional file descriptor. A stream socket
/// needs at least one byte to carry a descriptor.
pub fn send_message(
    socket: BorrowedFd<'_>,
    fd: Option<BorrowedFd<'_>>,
    payload: &[u8],
    flags: SendFlags,
) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if fd.is_some() {
        if payload.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        assert!(control.push(SendAncillaryMessage::ScmRights(fd.as_slice())));
    }
    let sent = sendmsg(
        socket,
        &[IoSlice::new(payload)],
        &mut control,
        flags | SendFlags::NOSIGNAL,
    )?;
    if sent != payload.len() {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

/// Receives one message with at most one descriptor. Reject truncated
/// packets and excess descriptors before handing either to the caller.
pub fn receive_message(
    socket: BorrowedFd<'_>,
    payload: &mut [u8],
) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = recvmsg(
        socket,
        &mut [IoSliceMut::new(payload)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if received
        .flags
        .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut descriptor = None;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            for fd in fds {
                if descriptor.replace(fd).is_some() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
        }
    }
    Ok((received.bytes, descriptor))
}

fn receive(socket: &UnixStream) -> io::Result<(OwnedFd, Vec<u8>)> {
    let mut payload = [0u8; PAYLOAD];
    let (len, descriptor) = receive_message(socket.as_fd(), &mut payload)?;
    let fd =
        descriptor.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "no descriptor"))?;
    Ok((fd, payload[..len].to_vec()))
}

/// The helper beside this program, as `make install-linux` places it or as
/// cargo builds it.
fn helper() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let directory = program.parent()?;
    [
        directory.join("../libexec/thufur/thufur-helper"),
        directory.join("thufur-helper"),
    ]
    .into_iter()
    .find_map(|path| path.canonicalize().ok())
}

fn privileged(arguments: &[&str]) -> Result<(OwnedFd, Vec<u8>), String> {
    let helper = helper().ok_or("Thufur’s helper is not installed beside it.")?;
    let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
    let child = Command::new("pkexec")
        .arg(&helper)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(theirs)))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("pkexec could not start: {error}"))?;
    let received = receive(&ours);
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    received.map_err(|_| match output.status.code() {
        Some(126 | 127) => "The system did not allow it.".into(),
        _ if said.is_empty() => format!("Thufur’s helper failed ({}).", output.status),
        _ => said,
    })
}

#[test]
fn one_descriptor() {
    let (tx, rx) = UnixStream::pair().unwrap();
    let file = fs::File::open("/dev/null").unwrap();
    send(tx.as_fd(), file.as_fd(), b"tap0").unwrap();
    let (fd, payload) = receive(&rx).unwrap();
    assert_eq!(payload, b"tap0");
    assert!(
        rustix::io::fcntl_getfd(&fd)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    assert_eq!(
        fs::File::from(fd).metadata().unwrap().rdev(),
        file.metadata().unwrap().rdev()
    );

    send_message(tx.as_fd(), None, b"x", SendFlags::empty()).unwrap();
    assert_eq!(
        receive(&rx).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );

    let (packets, peer) = rustix::net::socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    send(packets.as_fd(), file.as_fd(), b"long").unwrap();
    assert_eq!(
        receive_message(peer.as_fd(), &mut [0; 3])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    let fds = [file.as_fd(); 3];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
    for count in [2, 3] {
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(&fds[..count])));
        sendmsg(&tx, &[IoSlice::new(b"x")], &mut control, SendFlags::empty()).unwrap();
        assert_eq!(receive(&rx).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
