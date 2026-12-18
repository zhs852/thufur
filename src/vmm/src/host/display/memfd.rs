//! Linux: each lease is a memfd mapped shared, named to the graphics device
//! by its [`Image`], and it travels to the manager in a `SOCK_SEQPACKET`
//! message's `SCM_RIGHTS`. A thread returns frames as the manager sends
//! their sequences back, and hears of the manager's end.
use super::{Lease, Shared, Transport};
use crate::report::{self, Source};
use crate::{Error, Result};
use rustix::{
    fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create},
    io::Errno,
    net::{
        AddressFamily, RecvFlags, SendFlags, Shutdown, SocketAddrUnix, SocketFlags, SocketType,
        connect, recv, shutdown, socket_with,
    },
};
use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};
use thufur_vmm_protocol::display::{
    Image,
    shared::{FRAME_MESSAGE, HEAD_REMOVED, Message, POINTER_MESSAGE},
};

pub(super) struct Surface {
    /// Boxed, so the address the device holds stays put.
    pub(super) image: Box<Image>,
    memory: OwnedFd,
    bytes: usize,
    pub(super) width: u32,
    pub(super) height: u32,
}

// SAFETY: The mapping and its descriptor are usable from any thread; the
// lease protocol keeps one writer at a time.
unsafe impl Send for Surface {}

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        let stride = Image::stride(width);
        let bytes = stride as usize * height as usize;
        let memory = memfd_create(
            c"thufur-display",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )
        .ok()?;
        ftruncate(&memory, bytes as u64).ok()?;
        // The manager maps the memfd only if it can never shrink under it.
        fcntl_add_seals(
            &memory,
            SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL,
        )
        .ok()?;
        // SAFETY: A new shared mapping of the whole memfd, which stays open
        // until the mapping is removed in `drop`.
        let pixels = unsafe {
            libc::mmap(
                ptr::null_mut(),
                bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memory.as_raw_fd(),
                0,
            )
        };
        if pixels == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            image: Box::new(Image {
                pixels: pixels.cast(),
                stride,
                width,
                height,
                fd: memory.as_raw_fd(),
            }),
            memory,
            bytes,
            width,
            height,
        })
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: The mapping is this surface's, made in `new`.
        unsafe { libc::munmap(self.image.pixels.cast(), self.bytes) };
    }
}

/// The manager's receiver, connected at its path.
pub(super) struct Socket {
    socket: Arc<OwnedFd>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl Socket {
    /// Sends without waiting for room; a closed receiver is lost for good.
    fn send(&self, message: &Message, memfd: Option<BorrowedFd<'_>>) -> bool {
        let Err(error) = thufur_helper::send_message(
            self.socket.as_fd(),
            memfd,
            &message.encode(),
            SendFlags::DONTWAIT,
        ) else {
            return true;
        };
        match error.raw_os_error() {
            Some(libc::EAGAIN) => return false,
            Some(libc::EPIPE | libc::ECONNRESET | libc::ENOTCONN) => self.shared.lose(),
            _ => {}
        }
        report::error(
            Source::Vmm,
            format!("Sending a display lease failed: {error}"),
        );
        false
    }
}

impl Transport for Socket {
    fn connect(service: &str, shared: Arc<Shared>) -> Result<Self> {
        let failed = |error: Errno| Error::Config(format!("connecting the display: {error}"));
        let socket = Arc::new(
            socket_with(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .map_err(failed)?,
        );
        if service.is_empty() {
            return Err(Error::Config("invalid display service".into()));
        }
        let address = SocketAddrUnix::new(service)
            .map_err(|_| Error::Config("invalid display service".into()))?;
        connect(&socket, &address).map_err(failed)?;
        let stopping = Arc::new(AtomicBool::new(false));
        let thread = {
            let (socket, shared, stopping) = (
                Arc::clone(&socket),
                Arc::clone(&shared),
                Arc::clone(&stopping),
            );
            thread::Builder::new()
                .name("display".into())
                .spawn(move || acknowledgements(&socket, &shared, &stopping))
                .map_err(|e| Error::Config(format!("starting the display thread: {e}")))?
        };
        Ok(Self {
            socket,
            stopping,
            thread: Some(thread),
            shared,
        })
    }

    fn frame(&self, surface: &Surface, lease: &Lease) -> bool {
        self.send(&lease.message(FRAME_MESSAGE), Some(surface.memory.as_fd()))
    }

    fn pointer(&self, surface: &Surface, lease: &Lease) -> bool {
        self.send(
            &lease.message(POINTER_MESSAGE),
            Some(surface.memory.as_fd()),
        )
    }

    fn removed(&self, lease: &Lease) -> bool {
        self.send(&lease.message(HEAD_REMOVED), None)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let _ = shutdown(&self.socket, Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Returns frames as the manager acknowledges them, until the sender stops
/// or the manager closes its end.
fn acknowledgements(socket: &OwnedFd, shared: &Shared, stopping: &AtomicBool) {
    loop {
        let mut sequence = [0u8; 8];
        match recv(socket, &mut sequence, RecvFlags::TRUNC) {
            Ok((_, 8)) => {
                shared.returned(u64::from_le_bytes(sequence));
                continue;
            }
            Err(Errno::INTR) => continue,
            _ => {}
        }
        if !stopping.load(Ordering::Acquire) {
            shared.lose();
        }
        return;
    }
}
