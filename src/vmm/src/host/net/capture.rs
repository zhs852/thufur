//! Writes classic pcap one frame at a time so the file can be read live.
use super::{Adapter, Backend};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::{SystemTime, UNIX_EPOCH},
};

const MAGIC: u32 = 0xa1b2_c3d4;
const SNAPLEN: u32 = 262_144;
const ETHERNET: u32 = 1;

pub struct Capture {
    file: Mutex<File>,
}

impl Capture {
    pub fn create(path: &Path) -> io::Result<Arc<Self>> {
        let mut file = File::create(path)?;
        let mut header = Vec::with_capacity(24);
        header.extend(MAGIC.to_le_bytes());
        // Version 2.4, local time as UTC, no accuracy given.
        header.extend(2u16.to_le_bytes());
        header.extend(4u16.to_le_bytes());
        header.extend([0; 8]);
        header.extend(SNAPLEN.to_le_bytes());
        header.extend(ETHERNET.to_le_bytes());
        file.write_all(&header)?;
        Ok(Arc::new(Self {
            file: Mutex::new(file),
        }))
    }

    fn record(&self, frame: &[u8]) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let length = u32::try_from(frame.len()).unwrap_or(u32::MAX);
        let kept = &frame[..length.min(SNAPLEN) as usize];
        let mut record = Vec::with_capacity(16 + kept.len());
        record.extend((now.as_secs() as u32).to_le_bytes());
        record.extend(now.subsec_micros().to_le_bytes());
        record.extend((kept.len() as u32).to_le_bytes());
        record.extend(length.to_le_bytes());
        record.extend(kept);
        // The network goes on without a capture it cannot write.
        let _ = self.file.lock().unwrap().write_all(&record);
    }

    pub fn incoming(self: &Arc<Self>, adapter: Weak<dyn Adapter>) -> Arc<dyn Adapter> {
        Arc::new(Incoming {
            adapter,
            capture: Arc::clone(self),
        })
    }

    /// Keeps `incoming` alive (the network holds it only weakly) while the
    /// adapter is connected.
    pub fn outgoing(
        self: &Arc<Self>,
        backend: Arc<dyn Backend>,
        incoming: Arc<dyn Adapter>,
    ) -> Arc<dyn Backend> {
        Arc::new(Outgoing {
            backend,
            _incoming: incoming,
            capture: Arc::clone(self),
        })
    }
}

struct Incoming {
    adapter: Weak<dyn Adapter>,
    capture: Arc<Capture>,
}

impl Adapter for Incoming {
    fn receive(&self, frame: &[u8]) {
        if let Some(adapter) = self.adapter.upgrade() {
            self.capture.record(frame);
            adapter.receive(frame);
        }
    }
}

struct Outgoing {
    backend: Arc<dyn Backend>,
    _incoming: Arc<dyn Adapter>,
    capture: Arc<Capture>,
}

impl Backend for Outgoing {
    fn send(&self, frame: Vec<u8>) {
        self.capture.record(&frame);
        self.backend.send(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sink(Mutex<Vec<Vec<u8>>>);

    impl Adapter for Sink {
        fn receive(&self, frame: &[u8]) {
            self.0.lock().unwrap().push(frame.to_vec());
        }
    }

    impl Backend for Sink {
        fn send(&self, frame: Vec<u8>) {
            self.0.lock().unwrap().push(frame);
        }
    }

    #[test]
    fn both_directions_reach_the_file_and_pass_through() {
        let path = std::env::temp_dir().join(format!("thufur-capture-{}.pcap", std::process::id()));
        let capture = Capture::create(&path).unwrap();
        let adapter = Arc::new(Sink(Mutex::default()));
        let network = Arc::new(Sink(Mutex::default()));
        let weak: Weak<dyn Adapter> = Arc::downgrade(&adapter) as Weak<Sink>;
        let incoming = capture.incoming(weak);
        let outgoing = capture.outgoing(Arc::clone(&network) as _, Arc::clone(&incoming));
        outgoing.send(vec![1; 60]);
        incoming.receive(&[2; 42]);
        drop(adapter);
        incoming.receive(&[3; 42]);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(network.0.lock().unwrap().len(), 1);
        assert_eq!(bytes[..4], MAGIC.to_le_bytes());
        assert_eq!(bytes[20..24], ETHERNET.to_le_bytes());
        let first = &bytes[24..];
        assert_eq!(first[8..12], 60u32.to_le_bytes());
        assert_eq!(first[16..76], [1; 60]);
        let second = &first[76..];
        assert_eq!(second[12..16], 42u32.to_le_bytes());
        assert_eq!(second[16..], [2; 42]);
    }
}
