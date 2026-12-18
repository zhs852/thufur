//! The host file operations block backends need beyond the standard library:
//! ordering points, durable flushes and hole punching; and the user network's
//! shared UDP sockets and the socket network's buffers.
use socket2::{Domain, Protocol, Socket, Type};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::{
    fs::File,
    io,
    net::{SocketAddr, UdpSocket},
};
pub use thufur_platform::create_sparse;
#[cfg(windows)]
pub use thufur_platform::{allocated, punch};

#[cfg(unix)]
pub fn allocated(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.blocks() * 512)
}

#[cfg(unix)]
pub fn socket_buffers(
    socket: &std::os::unix::net::UnixDatagram,
    receive: usize,
    send: usize,
) -> io::Result<()> {
    let socket = socket2::SockRef::from(socket);
    socket.set_recv_buffer_size(receive)?;
    socket.set_send_buffer_size(send)
}

#[cfg(target_os = "macos")]
fn fcntl(file: &File, command: libc::c_int) -> io::Result<()> {
    // SAFETY: both commands take no argument and act only on the descriptor,
    // which `file` keeps open.
    if unsafe { libc::fcntl(file.as_raw_fd(), command) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Orders every write issued before against every write issued after, without
/// waiting for the drive's cache.
#[cfg(target_os = "macos")]
pub fn barrier(file: &File) -> io::Result<()> {
    fcntl(file, libc::F_BARRIERFSYNC)
}

/// Orders every write issued before against every write issued after: Linux
/// has no cheaper barrier than making the data durable.
#[cfg(not(target_os = "macos"))]
pub fn barrier(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// Makes every write issued before durable, through the drive's cache.
#[cfg(target_os = "macos")]
pub fn full_sync(file: &File) -> io::Result<()> {
    fcntl(file, libc::F_FULLFSYNC)
}

/// Makes every write issued before durable, through the drive's cache, which
/// Linux's `fsync` flushes.
#[cfg(not(target_os = "macos"))]
pub fn full_sync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Frees the host storage behind `len` bytes at `offset`, which then read as
/// zero; only whole filesystem blocks are freed. Advisory: a filesystem that
/// cannot punch keeps the bytes.
#[cfg(unix)]
pub fn punch(file: &File, offset: u64, len: u64) {
    const BLOCK: u64 = 4096;
    let (start, end) = (
        offset.next_multiple_of(BLOCK),
        (offset + len) / BLOCK * BLOCK,
    );
    if start >= end {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let mut hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: start as libc::off_t,
            fp_length: (end - start) as libc::off_t,
        };
        // SAFETY: F_PUNCHHOLE reads one `fpunchhole_t`, which outlives the call.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &mut hole) };
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: fallocate takes no pointers and acts only on the descriptor.
    unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            start as libc::off_t,
            (end - start) as libc::off_t,
        )
    };
}

pub fn udp_socket(address: SocketAddr) -> io::Result<UdpSocket> {
    // Winsock delivers errors to the first socket on a shared port.
    #[cfg(windows)]
    let address = SocketAddr::new(address.ip(), 0);
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&address.into())?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}
