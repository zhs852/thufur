use super::{Adapter, Backend};
use std::{
    io,
    path::Path,
    sync::{
        Arc, Weak,
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};
use thufur_platform::{LocalStream, disconnect, packet};

pub struct Socket {
    stream: Arc<LocalStream>,
    tx: Option<SyncSender<Vec<u8>>>,
    threads: Vec<JoinHandle<()>>,
}

impl Socket {
    pub fn start(_: &Path, peer: &Path, adapter: Weak<dyn Adapter>) -> io::Result<Arc<Self>> {
        let stream = Arc::new(LocalStream::connect(peer)?);
        let (tx, rx) = sync_channel::<Vec<u8>>(64);
        let writer = stream.clone();
        let send = thread::Builder::new()
            .name("bridge-out".into())
            .spawn(move || {
                for frame in rx {
                    if packet::send(&writer, &frame).is_err() {
                        disconnect(&writer);
                        break;
                    }
                }
            })?;
        let reader = stream.clone();
        let receive = thread::Builder::new()
            .name("bridge-in".into())
            .spawn(move || {
                let mut buffer = [0; packet::MAX_FRAME];
                while let Ok(frame) = packet::receive(&reader, &mut buffer) {
                    let Some(adapter) = adapter.upgrade() else {
                        break;
                    };
                    if frame.len() >= 14 {
                        adapter.receive(frame);
                    }
                }
                disconnect(&reader);
            })?;
        Ok(Arc::new(Self {
            stream,
            tx: Some(tx),
            threads: vec![send, receive],
        }))
    }
}

impl Backend for Socket {
    fn send(&self, frame: Vec<u8>) {
        if (14..=packet::MAX_FRAME).contains(&frame.len()) {
            let _ = self.tx.as_ref().unwrap().try_send(frame);
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.tx.take();
        disconnect(&self.stream);
        for task in self.threads.drain(..) {
            if task.thread().id() != thread::current().id() {
                let _ = task.join();
            }
        }
    }
}
