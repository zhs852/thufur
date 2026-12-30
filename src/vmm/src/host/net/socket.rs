//! Bridges Ethernet frames over Unix datagrams because the app holds Apple's
//! vmnet entitlement and this worker cannot.
use super::{Adapter, Backend};
use crate::host::file::socket_buffers;
use std::{
    io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const RECEIVE_BUFFER: usize = 2 * 1024 * 1024;
/// How often the receiving thread looks for its stop: nothing can wake it,
/// since `shutdown` does not end a datagram `recv` here and the socket's
/// directory may be gone by the time it stops.
const STOP_POLL: Duration = Duration::from_millis(200);
const SEND_BUFFER: usize = 64 * 1024;

pub struct Socket {
    socket: UnixDatagram,
    peer: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Socket {
    pub fn start(local: &Path, peer: &Path, adapter: Weak<dyn Adapter>) -> io::Result<Arc<Self>> {
        match std::fs::remove_file(local) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let socket = UnixDatagram::bind(local)?;
        socket_buffers(&socket, RECEIVE_BUFFER, SEND_BUFFER)?;
        let reader = socket.try_clone()?;
        reader.set_read_timeout(Some(STOP_POLL))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("network-socket".into())
            .spawn(move || {
                let mut frame = vec![0; SEND_BUFFER];
                while !stopping.load(Ordering::Acquire) {
                    match reader.recv(&mut frame) {
                        Ok(size) => {
                            let Some(adapter) = adapter.upgrade() else {
                                return;
                            };
                            adapter.receive(&frame[..size]);
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => return,
                    }
                }
            })?;
        Ok(Arc::new(Self {
            socket,
            peer: peer.into(),
            stop,
            thread: Mutex::new(Some(thread)),
        }))
    }
}

impl Backend for Socket {
    fn send(&self, frame: Vec<u8>) {
        let _ = self.socket.send_to(&frame, &self.peer);
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}
