use super::{Frame, HEADS, Pointer, Receive, Received, Wake};
use std::{
    cell::RefCell,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use thufur_platform::{Closing, LocalListener, LocalStream, Mapping};
pub(super) use thufur_vmm_protocol::display::shared::Message;
use thufur_vmm_protocol::display::{
    BUFFERS, Image,
    shared::{FRAME_MESSAGE, HEAD_REMOVED, POINTER_MESSAGE},
};

pub struct Surface(Arc<Mapping>);

impl Surface {
    pub(super) fn holds(&self, width: u32, height: u32, stride: u32) -> bool {
        stride >= width * 4 && stride as usize * height as usize <= self.0.bytes
    }

    pub(super) fn image(&self, height: u32, stride: u32) -> &[u8] {
        // SAFETY: The mapping covers every row and stays read-only until the lease returns.
        unsafe { std::slice::from_raw_parts(self.0.pixels(), stride as usize * height as usize) }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.bytes as u64
    }

    /// The memory for a GPU to read.
    pub fn memory(&self) -> &Mapping {
        &self.0
    }
}

pub(super) struct Ack {
    writer: Arc<Mutex<LocalStream>>,
    sequence: u64,
}

impl Drop for Ack {
    fn drop(&mut self) {
        let mut writer = self.writer.lock().unwrap();
        if writer.write_all(&self.sequence.to_le_bytes()).is_err() {
            thufur_platform::disconnect(&writer);
        }
    }
}

struct Connection {
    reader: LocalStream,
    writer: Arc<Mutex<LocalStream>>,
    mappings: Vec<Vec<Arc<Mapping>>>,
}

impl Connection {
    fn receive(&mut self, packet: &[u8]) -> Option<Received> {
        let (header, key) = packet.split_at(Message::SIZE);
        let message = Message::decode(header)?;
        let id = u128::from_le_bytes(key.try_into().ok()?);
        let mut frame = Frame::from_message(&message);
        let recent = &mut self.mappings[message.head as usize];
        if message.kind == HEAD_REMOVED {
            recent.clear();
            return (id == 0).then_some(Received::Head {
                frame,
                removed: true,
            });
        }
        if message.stride != Image::stride(message.width) {
            return None;
        }
        let bytes = message.height as usize * message.stride as usize;
        let ack = Ack {
            writer: Arc::clone(&self.writer),
            sequence: message.sequence,
        };
        match message.kind {
            POINTER_MESSAGE => {
                let surface = Surface(Arc::new(Mapping::open(id, bytes)?));
                Pointer::received(&message, surface, message.primary)
            }
            FRAME_MESSAGE => {
                let memory = match recent.iter().position(|m| m.id == id) {
                    Some(index) => recent.remove(index),
                    None => Arc::new(Mapping::open(id, bytes)?),
                };
                recent.insert(0, Arc::clone(&memory));
                recent.truncate(BUFFERS);
                frame.surface = Some(Surface(memory));
                frame.ack = Some(ack);
                frame.origin = [message.x, message.y];
                frame.primary = message.primary;
                frame.off = message.off;
                frame.received()
            }
            _ => None,
        }
    }
}

pub(in crate::display) struct Receiver {
    listener: LocalListener,
    wake: Arc<Closing>,
    connection: RefCell<Option<Connection>>,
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
        let failed = |error| format!("Cannot open the display receiver: {error}");
        Ok(Self {
            listener: LocalListener::bind(service).map_err(failed)?,
            wake: Arc::new(Closing::new().map_err(failed)?),
            connection: RefCell::new(None),
        })
    }

    fn waker(&self) -> Waker {
        Waker(Arc::clone(&self.wake))
    }

    fn receive(&self) -> Option<Received> {
        let mut state = self.connection.borrow_mut();
        loop {
            let Some(peer) = state.as_mut() else {
                if !self.wake.wait(&self.listener).ok()? {
                    return Some(Received::Wake);
                }
                let (reader, _) = self.listener.accept().ok()?;
                let writer = reader.try_clone().ok()?;
                writer
                    .set_write_timeout(Some(Duration::from_millis(100)))
                    .ok()?;
                *state = Some(Connection {
                    reader,
                    writer: Arc::new(Mutex::new(writer)),
                    mappings: (0..HEADS).map(|_| Vec::new()).collect(),
                });
                continue;
            };
            let mut packet = [0; Message::SIZE + 16];
            let mut at = 0;
            while at < packet.len() {
                if !self.wake.wait(&peer.reader).ok()? {
                    return Some(Received::Wake);
                }
                match peer.reader.read(&mut packet[at..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => at += n,
                }
            }
            if at == packet.len() {
                return peer.receive(&packet);
            }
            *state = None;
        }
    }
}

pub(in crate::display) struct Waker(Arc<Closing>);

impl Wake for Waker {
    fn wake(&self) {
        self.0.close();
    }
}
