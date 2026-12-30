//! Linux `SOCK_SEQPACKET` display transport. Reused pool fds are cached per
//! head to avoid remapping every frame.
use super::{Frame, HEADS, Pointer, Receive, Received, Wake};
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
    fd::{AsFd, BorrowedFd, OwnedFd},
    io::{Errno, read, write},
    net::{
        AddressFamily, SendFlags, SocketAddrUnix, SocketFlags, SocketType, accept_with, bind,
        listen, send, socket_with,
    },
};
use std::{cell::RefCell, io::ErrorKind, path::PathBuf, sync::Arc};
use thufur_platform::Mapping;
pub(super) use thufur_vmm_protocol::display::shared::Message;
use thufur_vmm_protocol::display::{
    BUFFERS,
    shared::{FRAME_MESSAGE, HEAD_REMOVED, POINTER_MESSAGE},
};

/// A received lease's memory. Its sender writes it again only once its frame
/// is acknowledged, and never writes a pointer image it sent.
pub struct Surface(Arc<Mapping>);

impl Surface {
    pub(super) fn holds(&self, width: u32, height: u32, stride: u32) -> bool {
        stride >= width * 4 && stride as usize * height as usize <= self.0.bytes()
    }

    pub(super) fn image(&self, height: u32, stride: u32) -> &[u8] {
        // SAFETY: The receiver checked that the mapping covers the rows,
        // and the sender does not write them during the lease.
        unsafe { std::slice::from_raw_parts(self.0.pixels(), stride as usize * height as usize) }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.bytes() as u64
    }

    pub fn dmabuf(&self) -> Option<BorrowedFd<'_>> {
        self.0.dmabuf()
    }
}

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

    fn map(&self, head: u32, file: OwnedFd) -> Option<Arc<Mapping>> {
        let identity = Some(Mapping::identity(&file)?);
        let mut mappings = self.mappings.borrow_mut();
        let recent = &mut mappings[head as usize];
        let mapping = match (recent.iter())
            .position(|mapping| Mapping::identity(mapping.file()) == identity)
        {
            Some(at) => recent.remove(at),
            None => Arc::new(Mapping::open(file, false)?),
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
            let (len, file) = match thufur_helper::receive_message(connection.as_fd(), &mut bytes) {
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
                self.closed();
                continue;
            }
            let message = Message::decode(&bytes[..len])?;
            return self.message(&connection, &message, file);
        }
    }
}

impl Receiver {
    fn message(
        &self,
        connection: &Arc<OwnedFd>,
        message: &Message,
        file: Option<OwnedFd>,
    ) -> Option<Received> {
        let mut frame = Frame::from_message(message);
        match message.kind {
            HEAD_REMOVED if file.is_none() => {
                self.mappings.borrow_mut()[message.head as usize].clear();
                Some(Received::Head {
                    frame,
                    removed: true,
                })
            }
            POINTER_MESSAGE => {
                let surface = Surface(Arc::new(Mapping::open(file?, false)?));
                Pointer::received(message, surface, message.primary)
            }
            FRAME_MESSAGE => {
                let file = file?;
                frame.ack = Some(Ack {
                    socket: Arc::clone(connection),
                    sequence: message.sequence,
                });
                frame.surface = self.map(message.head, file).map(Surface);
                frame.origin = [message.x, message.y];
                frame.primary = message.primary;
                frame.off = message.off;
                frame.received()
            }
            _ => None,
        }
    }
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
