use super::{Adapter, Backend, packet::ETHERNET};
use std::{
    io,
    sync::{
        Arc, Mutex, Weak,
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};
use thufur_platform::{LocalStream, disconnect, packet};

#[derive(Debug)]
pub struct Socket {
    adapter: Arc<Mutex<Option<Weak<dyn Adapter>>>>,
    stream: Arc<LocalStream>,
    tx: Option<SyncSender<Vec<u8>>>,
    threads: Vec<JoinHandle<()>>,
}

impl Socket {
    #[cfg(windows)]
    pub fn start(
        _: &std::path::Path,
        peer: &std::path::Path,
        adapter: Weak<dyn Adapter>,
    ) -> io::Result<Arc<Self>> {
        let socket = Self::attach(LocalStream::connect(peer)?)?;
        socket.connect(adapter);
        Ok(socket)
    }

    pub(super) fn disconnected(&self) -> bool {
        self.threads.iter().any(JoinHandle::is_finished)
    }

    pub fn connect(&self, adapter: Weak<dyn Adapter>) {
        *self.adapter.lock().unwrap() = Some(adapter);
    }

    pub fn attach(stream: LocalStream) -> io::Result<Arc<Self>> {
        let stream = Arc::new(stream);
        let adapter = Arc::new(Mutex::new(None::<Weak<dyn Adapter>>));
        let (tx, rx) = sync_channel::<Vec<u8>>(64);
        let writer = stream.clone();
        let send = thread::Builder::new()
            .name("ethernet-out".into())
            .spawn(move || {
                for frame in rx {
                    if packet::send(&writer, &frame).is_err() {
                        disconnect(&writer);
                        break;
                    }
                }
            })?;
        let reader = stream.clone();
        let target = adapter.clone();
        let receive = thread::Builder::new()
            .name("ethernet-in".into())
            .spawn(move || {
                let mut buffer = [0; packet::MAX_FRAME];
                while let Ok(frame) = packet::receive(&reader, &mut buffer) {
                    let adapter = target.lock().unwrap().as_ref().and_then(Weak::upgrade);
                    if let Some(adapter) = adapter
                        && frame.len() >= ETHERNET
                    {
                        adapter.receive(frame);
                    }
                }
                disconnect(&reader);
                if target
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|adapter| adapter.strong_count() != 0)
                {
                    crate::report::warning(
                        crate::report::Source::Vmm,
                        "The local Ethernet relay disconnected",
                    );
                }
            })?;
        Ok(Arc::new(Self {
            stream,
            adapter,
            tx: Some(tx),
            threads: vec![send, receive],
        }))
    }
}

impl Backend for Socket {
    fn send(&self, frame: Vec<u8>) {
        if (ETHERNET..=packet::MAX_FRAME).contains(&frame.len()) {
            let _ = self.tx.as_ref().unwrap().try_send(frame);
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.adapter.lock().unwrap().take();
        self.tx.take();
        disconnect(&self.stream);
        for task in self.threads.drain(..) {
            if task.thread().id() != thread::current().id() {
                let _ = task.join();
            }
        }
    }
}
