use super::{Lease, Lock, Shared, Transport};
use crate::{Error, Result};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use thufur_platform::{LocalStream, Mapping, disconnect};
use thufur_vmm_protocol::display::{
    HEADS, Image,
    shared::{FRAME_MESSAGE, HEAD_REMOVED, Message, POINTER_MESSAGE},
};

pub(super) struct Surface {
    pub(super) image: Box<Image>,
    pub(super) width: u32,
    pub(super) height: u32,
    memory: Arc<Mapping>,
}

// SAFETY: The lease keeps the mapping alive and gives one writer access.
unsafe impl Send for Surface {}

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        let stride = Image::stride(width);
        let mut key = [0; 16];
        getrandom::fill(&mut key).ok()?;
        let memory = Mapping::create(u128::from_le_bytes(key), stride as usize * height as usize)?;
        Some(Self {
            image: Box::new(Image {
                pixels: memory.pixels(),
                stride,
                width,
                height,
            }),
            width,
            height,
            memory: Arc::new(memory),
        })
    }

    pub(super) fn locked<R>(&self, _lock: Lock, access: impl FnOnce(*mut u8, usize) -> R) -> R {
        access(self.image.pixels, self.image.stride as usize)
    }
}

pub(super) struct HostTransport {
    socket: Arc<LocalStream>,
    pointers: Arc<Mutex<HashMap<u64, Arc<Mapping>>>>,
    reader: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl HostTransport {
    fn send(&self, message: Message, id: u128) -> bool {
        let mut packet = [0; Message::SIZE + 16];
        packet[..Message::SIZE].copy_from_slice(&message.encode());
        packet[Message::SIZE..].copy_from_slice(&id.to_le_bytes());
        if (&*self.socket).write_all(&packet).is_err() {
            self.shared.lose();
            return false;
        }
        true
    }
}

impl Transport for HostTransport {
    fn connect(service: &str, shared: Arc<Shared>) -> Result<Self> {
        let failed = |e| Error::Config(format!("connecting the display: {e}"));
        let socket = Arc::new(LocalStream::connect(service).map_err(failed)?);
        socket
            .set_write_timeout(Some(Duration::from_millis(100)))
            .map_err(failed)?;
        let pointers = Arc::new(Mutex::new(HashMap::new()));
        let reader = {
            let socket = Arc::clone(&socket);
            let shared = Arc::clone(&shared);
            let pointers = Arc::clone(&pointers);
            thread::Builder::new()
                .name("display".into())
                .spawn(move || {
                    let mut bytes = [0; 8];
                    while (&*socket).read_exact(&mut bytes).is_ok() {
                        let sequence = u64::from_le_bytes(bytes);
                        if pointers.lock().unwrap().remove(&sequence).is_none() {
                            shared.returned(sequence);
                        }
                    }
                    shared.lose();
                })
                .map_err(failed)?
        };
        Ok(Self {
            socket,
            pointers,
            reader: Some(reader),
            shared,
        })
    }

    fn frame(&self, surface: &Surface, lease: &Lease) -> bool {
        self.send(lease.message(FRAME_MESSAGE), surface.memory.id)
    }

    fn pointer(&self, surface: &Surface, lease: &Lease) -> bool {
        // A pointer can change before the manager opens its mapping.
        let mut pending = self.pointers.lock().unwrap();
        if pending.len() >= HEADS as usize * 2 {
            return false;
        }
        pending.insert(lease.sequence, Arc::clone(&surface.memory));
        drop(pending);
        self.send(lease.message(POINTER_MESSAGE), surface.memory.id)
    }

    fn removed(&self, lease: &Lease) -> bool {
        self.send(lease.message(HEAD_REMOVED), 0)
    }
}

impl Drop for HostTransport {
    fn drop(&mut self) {
        disconnect(&self.socket);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
