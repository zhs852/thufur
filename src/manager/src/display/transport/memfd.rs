//! Linux: the VM connects to a `SOCK_SEQPACKET` socket at the receiver's
//! path, and each lease's memfd arrives in its message's `SCM_RIGHTS`. A
//! frame goes back as its sequence on the same socket. A head's pool of
//! memfds comes round again and again, so the receiver keeps each head's
//! recent mappings and maps a memfd only the first time it sees it.
use super::{Frame, HEADS, Pointer, Receive, Received, Wake};
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{SealFlags, fcntl_get_seals, fstat},
    io::{Errno, read, write},
    mm::{MapFlags, ProtFlags, mmap, munmap},
    net::{
        AddressFamily, SendFlags, SocketAddrUnix, SocketFlags, SocketType, accept_with, bind,
        listen, send, socket_with,
    },
};
use std::{
    cell::RefCell,
    io::ErrorKind,
    path::{Path, PathBuf},
    ptr::{self, NonNull},
    sync::Arc,
};
pub(super) use thufur_vmm_protocol::display::shared::Message;
use thufur_vmm_protocol::display::{
    BUFFERS,
    shared::{FRAME_MESSAGE, HEAD_REMOVED, POINTER_MESSAGE},
};

/// A sender that could shrink a mapped memfd would fault its reader, so a
/// lease's memfd must keep its size.
const SEALS: SealFlags = SealFlags::SHRINK.union(SealFlags::SEAL);

/// A memfd mapped read-only, and the file it maps, which the mapping keeps
/// alive and so unique.
struct Mapping {
    address: NonNull<u8>,
    length: usize,
    file: (u64, u64),
}

// SAFETY: The mapping can be unmapped by any thread.
unsafe impl Send for Mapping {}
// SAFETY: The mapping is read-only.
unsafe impl Sync for Mapping {}

impl Mapping {
    fn new(memfd: &OwnedFd, file: (u64, u64), length: usize) -> Option<Self> {
        if length == 0 {
            return None;
        }
        // SAFETY: A new shared read-only mapping of the whole memfd, which
        // its seals keep from shrinking; it is removed in `drop`.
        let address = unsafe {
            mmap(
                ptr::null_mut(),
                length,
                ProtFlags::READ,
                MapFlags::SHARED,
                memfd,
                0,
            )
        }
        .ok()?;
        Some(Self {
            address: NonNull::new(address.cast())?,
            length,
            file,
        })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: The mapping is this one's, made in `new`.
        let _ = unsafe { munmap(self.address.as_ptr().cast(), self.length) };
    }
}

/// A received lease's memfd. Its sender writes it again only once its frame
/// is acknowledged, and never writes a pointer image it sent.
pub struct Surface(Arc<Mapping>);

impl Surface {
    /// Whether the surface holds a `width` by `height` BGRA image in rows
    /// of `stride` bytes.
    pub(super) fn holds(&self, width: u32, height: u32, stride: u32) -> bool {
        stride >= width * 4 && stride as usize * height as usize <= self.0.length
    }

    /// The image of a surface that [holds](Surface::holds) `height` rows of
    /// `stride` bytes.
    pub(super) fn image(&self, height: u32, stride: u32) -> &[u8] {
        // SAFETY: The receiver checked that the mapping covers the rows,
        // and the sender does not write them during the lease.
        unsafe {
            std::slice::from_raw_parts(self.0.address.as_ptr(), stride as usize * height as usize)
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.length as u64
    }
}

/// Acknowledges a frame's sequence when dropped, unless the VM left.
pub(super) struct Ack {
    socket: Arc<OwnedFd>,
    sequence: u64,
}

impl Drop for Ack {
    fn drop(&mut self) {
        let _ = send(
            &*self.socket,
            &self.sequence.to_le_bytes(),
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        );
    }
}

pub(in crate::display) struct Receiver {
    path: PathBuf,
    listener: OwnedFd,
    wake: Arc<OwnedFd>,
    connection: RefCell<Option<Arc<OwnedFd>>>,
    /// Each head's recent mappings, newest first.
    mappings: RefCell<Vec<Vec<Arc<Mapping>>>>,
}

impl Receiver {
    /// Waits for the connection's next message, or for a wake; `None` reports
    /// a failure, `Some(None)` a wake.
    fn wait(&self) -> Option<Option<Arc<OwnedFd>>> {
        loop {
            let connection = self.connection.borrow().clone();
            let source: BorrowedFd<'_> = match &connection {
                Some(connection) => connection.as_fd(),
                None => self.listener.as_fd(),
            };
            let mut fds = [
                PollFd::new(&source, PollFlags::IN),
                PollFd::new(&self.wake, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(_) => return None,
            }
            if !fds[1].revents().is_empty() {
                let mut count = [0; 8];
                read(&self.wake, &mut count).ok()?;
                return Some(None);
            }
            if fds[0].revents().is_empty() {
                continue;
            }
            match connection {
                Some(connection) => return Some(Some(connection)),
                None => {
                    // The VM is the one peer; a later one replaces a closed one.
                    let accepted = accept_with(&self.listener, SocketFlags::CLOEXEC).ok()?;
                    *self.connection.borrow_mut() = Some(Arc::new(accepted));
                }
            }
        }
    }

    /// The mapping of `memfd` for `head`, kept with the head's recent ones.
    fn map(&self, head: u32, memfd: &OwnedFd) -> Option<Arc<Mapping>> {
        let (file, length) = sealed(memfd)?;
        let mut mappings = self.mappings.borrow_mut();
        let recent = &mut mappings[head as usize];
        let mapping = match recent.iter().position(|mapping| mapping.file == file) {
            Some(at) => recent.remove(at),
            None => Arc::new(Mapping::new(memfd, file, length)?),
        };
        recent.insert(0, Arc::clone(&mapping));
        // A resize brings a new pool while frames of the old one still show.
        recent.truncate(2 * BUFFERS);
        Some(mapping)
    }

    fn closed(&self) {
        *self.connection.borrow_mut() = None;
        self.mappings.borrow_mut().iter_mut().for_each(Vec::clear);
    }
}

impl Receive for Receiver {
    type Waker = Waker;

    fn service(runtime: &Path) -> Result<String, String> {
        runtime
            .join("display")
            .into_os_string()
            .into_string()
            .map_err(|_| "The runtime directory is not valid UTF-8.".into())
    }

    fn open(service: &str) -> Result<Self, String> {
        let failed = |error: Errno| format!("Cannot open the display receiver: {error}");
        let path = PathBuf::from(service);
        let address = SocketAddrUnix::new(&path).map_err(failed)?;
        let listener = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .map_err(failed)?;
        bind(&listener, &address).map_err(failed)?;
        listen(&listener, 1).map_err(failed)?;
        let wake = eventfd(0, EventfdFlags::CLOEXEC).map_err(failed)?;
        Ok(Self {
            path,
            listener,
            wake: Arc::new(wake),
            connection: RefCell::new(None),
            mappings: RefCell::new((0..HEADS).map(|_| Vec::new()).collect()),
        })
    }

    fn waker(&self) -> Waker {
        Waker(Arc::clone(&self.wake))
    }

    fn receive(&self) -> Option<Received> {
        loop {
            let Some(connection) = self.wait()? else {
                return Some(Received::Wake);
            };
            let mut bytes = [0; Message::SIZE];
            let (len, memfd) = match thufur_helper::receive_message(connection.as_fd(), &mut bytes)
            {
                Ok(result) => result,
                Err(error) => match error.kind() {
                    ErrorKind::Interrupted | ErrorKind::WouldBlock => continue,
                    ErrorKind::InvalidData => return None,
                    _ => {
                        self.closed();
                        continue;
                    }
                },
            };
            if len == 0 {
                // The VM left; a stopped session closes the receiver.
                self.closed();
                continue;
            }
            let message = Message::decode(&bytes[..len])?;
            return self.message(&connection, &message, memfd);
        }
    }
}

impl Receiver {
    fn message(
        &self,
        connection: &Arc<OwnedFd>,
        message: &Message,
        memfd: Option<OwnedFd>,
    ) -> Option<Received> {
        let mut frame = Frame::from_message(message);
        match message.kind {
            HEAD_REMOVED if memfd.is_none() => {
                self.mappings.borrow_mut()[message.head as usize].clear();
                Some(Received::Head {
                    frame,
                    removed: true,
                })
            }
            POINTER_MESSAGE => {
                let memfd = memfd?;
                let (file, length) = sealed(&memfd)?;
                let surface = Surface(Arc::new(Mapping::new(&memfd, file, length)?));
                Pointer::received(message, surface, message.primary)
            }
            FRAME_MESSAGE => {
                let memfd = memfd?;
                frame.ack = Some(Ack {
                    socket: Arc::clone(connection),
                    sequence: message.sequence,
                });
                frame.surface = self.map(message.head, &memfd).map(Surface);
                frame.origin = [message.x, message.y];
                frame.primary = message.primary;
                frame.off = message.off;
                frame.received()
            }
            _ => None,
        }
    }
}

/// The file `memfd` names and its length, if its seals keep that length.
fn sealed(memfd: &OwnedFd) -> Option<((u64, u64), usize)> {
    if !fcntl_get_seals(memfd).ok()?.contains(SEALS) {
        return None;
    }
    let status = fstat(memfd).ok()?;
    Some((
        (status.st_dev as u64, status.st_ino as u64),
        usize::try_from(status.st_size).ok()?,
    ))
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(in crate::display) struct Waker(Arc<OwnedFd>);

impl Wake for Waker {
    fn wake(&self) {
        let _ = write(&self.0, &1u64.to_ne_bytes());
    }
}
