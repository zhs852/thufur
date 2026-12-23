//! Desktop ownership. The host's transport moves the VM's private surfaces;
//! dropping a frame's final reference returns it to its head's four-slot pool.
mod scene;
mod transport;
use scene::Scene;
pub use scene::Snapshot;
#[cfg(windows)]
pub use thufur_vmm_protocol::display::BUFFERS;
pub use transport::{Frame, Pointer, Surface};
use transport::{Receive, Received, Receiver, Wake};

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Info {
    pub head: u32,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

impl Info {
    pub fn valid(self) -> bool {
        self.head < transport::HEADS
            && self.width <= transport::MAX_DIMENSION
            && self.height <= transport::MAX_DIMENSION
            && ((self.width == 0 && self.height == 0)
                || (self.width != 0 && self.height != 0 && self.refresh != 0))
    }
}

use std::{
    io::Write,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

/// A preview owns its pixels independently of the VM's surface pool.
pub struct Preview {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub sequence: u64,
}
impl Preview {
    pub fn copy(frame: &Frame) -> Self {
        Self {
            pixels: frame.pixels().to_vec(),
            width: frame.width(),
            height: frame.height(),
            stride: frame.stride(),
            sequence: frame.sequence(),
        }
    }

    /// The picture as an opaque PNG, which every host's toolkit reads.
    pub fn png(&self) -> Result<Vec<u8>, String> {
        let rgb = thufur_vmm_protocol::png::rgb_from_bgra(
            &self.pixels,
            self.width,
            self.height,
            self.stride as usize,
        );
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_compression(png::Compression::Fast);
        (encoder.write_header())
            .and_then(|mut writer| writer.write_image_data(&rgb).and_then(|()| writer.finish()))
            .map_err(|e| e.to_string())?;
        Ok(png)
    }

    pub fn write_png(&self, path: &Path) -> Result<(), String> {
        let png = self.png()?;
        let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        file.write_all(&png).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())
    }
}

#[derive(Default)]
pub struct Display {
    latest: Mutex<Scene>,
    pub error: Mutex<Option<String>>,
    cancelled: AtomicBool,
    /// Ends the receiver's wait while it lives.
    waker: Mutex<Option<<Receiver as Receive>::Waker>>,
    updates: Arc<crate::Updates>,
    state_updates: Arc<crate::Updates>,
}

impl Display {
    pub fn new(updates: Arc<crate::Updates>, state_updates: Arc<crate::Updates>) -> Self {
        Self {
            updates,
            state_updates,
            ..Self::default()
        }
    }

    pub fn snapshot(&self, after: u64) -> Option<Arc<Snapshot>> {
        self.latest.lock().ok()?.snapshot(after)
    }
    pub fn primary(&self) -> Option<Arc<Frame>> {
        self.latest.lock().ok()?.primary()
    }
    pub fn pool_bytes(&self) -> u64 {
        self.latest.lock().unwrap().pool_bytes()
    }

    /// Starts receiving the VM's leases at a new service for the session
    /// whose runtime directory is `runtime`, which the VM connects to.
    pub fn listen(self: &Arc<Self>, runtime: &Path) -> Result<(JoinHandle<()>, String), String> {
        self.cancelled.store(false, Ordering::Release);
        *self.error.lock().unwrap() = None;
        let service = Receiver::service(runtime)?;
        let receiver = Receiver::open(&service)?;
        *self.waker.lock().unwrap() = Some(receiver.waker());
        let display = Arc::clone(self);
        let worker = thread::spawn(move || {
            while !display.cancelled.load(Ordering::Acquire) {
                match receiver.receive() {
                    Some(Received::Head { frame, removed }) => {
                        display
                            .latest
                            .lock()
                            .unwrap()
                            .update(Arc::new(frame), removed);
                        display.updates.notify();
                    }
                    Some(Received::Pointer(pointer)) => {
                        display.latest.lock().unwrap().pointer(Arc::new(pointer));
                        display.updates.notify();
                    }
                    Some(Received::Wake) => {}
                    None => {
                        *display.error.lock().unwrap() =
                            Some("Native display transport failed.".into());
                        display.state_updates.notify();
                        break;
                    }
                }
            }
            {
                let mut waker = display.waker.lock().unwrap();
                *waker = None;
                drop(receiver);
            }
            *display.latest.lock().unwrap() = Scene::default();
            display.updates.notify();
        });
        Ok((worker, service))
    }

    pub fn close(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(waker) = self.waker.lock().unwrap().as_ref() {
            waker.wake();
        }
        *self.latest.lock().unwrap() = Scene::default();
    }
}
