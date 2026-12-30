#[cfg(target_os = "macos")]
mod cocoa;
#[cfg(not(target_os = "macos"))]
mod winit;

#[cfg(not(target_os = "macos"))]
use self::winit as platform;
#[cfg(target_os = "macos")]
use cocoa as platform;
pub use platform::{open, pointer, refresh, run, stop};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU32, AtomicU64, Ordering},
    mpsc::Sender,
};
use thufur_vmm::host::display::Shown;
use thufur_vmm_protocol::{DETENT, Envelope, Request};

/// A slow event loop must not hold the entire pool. Queue one redraw and
/// replace its picture until the window takes it. A pending None clears it.
#[derive(Default)]
pub struct Frames(Mutex<Option<Option<Shown>>>);

impl Frames {
    pub fn show(self: &Arc<Self>, picture: Option<Shown>) {
        if self.0.lock().unwrap().replace(picture).is_none() {
            platform::redraw(Arc::clone(self));
        }
    }

    fn take(&self) -> Option<Shown> {
        self.0.lock().unwrap().take().flatten()
    }
}

/// Request identities the window uses, apart from the monitor's.
const IDENTITY: u64 = 1 << 63;

pub struct Input {
    requests: Mutex<Sender<Envelope>>,
    next: AtomicU64,
    closes: AtomicU32,
    /// Scrolling too small to send, up and to the right.
    wheel: Mutex<(f64, f64)>,
    pub focused: OnceLock<Box<dyn Fn(bool) + Send + Sync>>,
}

impl Input {
    pub fn new(requests: Sender<Envelope>) -> Self {
        Self {
            requests: Mutex::new(requests),
            next: AtomicU64::new(IDENTITY),
            closes: AtomicU32::new(0),
            wheel: Mutex::default(),
            focused: OnceLock::new(),
        }
    }

    pub(crate) fn send(&self, request: Request) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let _ = self.requests.lock().unwrap().send(Envelope { id, request });
    }

    #[cfg(target_os = "macos")]
    fn key(&self, code: u16, down: bool) {
        if let Some(usage) = thufur_config::keys::usage(code) {
            self.usage(usage, down);
        }
    }

    fn usage(&self, usage: u8, down: bool) {
        self.send(Request::Key { usage, down });
    }

    fn pointer(&self, x: u16, y: u16, buttons: u8) {
        self.send(Request::Pointer { x, y, buttons });
    }

    fn scroll(&self, up: f64, right: f64) {
        let mut rest = self.wheel.lock().unwrap();
        let up = rest.0 + up * f64::from(DETENT);
        let right = rest.1 + right * f64::from(DETENT);
        *rest = (up.fract(), right.fract());
        let (vertical, horizontal) = (up as i16, right as i16);
        if (vertical, horizontal) != (0, 0) {
            self.send(Request::Wheel {
                vertical,
                horizontal,
            });
        }
    }

    pub fn viewport(&self, width: u32, height: u32) {
        self.send(Request::Viewport {
            head: 0,
            width,
            height,
            refresh_mhz: refresh(),
        });
    }

    /// Leaves the guest's pointer out of the pictures, since the window
    /// shows it as the host's.
    pub fn takes_pointer(&self) {
        self.send(Request::HostPointer(true));
    }

    fn focus(&self, focused: bool) {
        if let Some(focus) = self.focused.get() {
            focus(focused);
        }
    }

    fn close(&self) {
        match self.closes.fetch_add(1, Ordering::Relaxed) {
            0 => self.send(Request::PowerButton),
            _ => self.send(Request::Quit),
        }
    }
}

pub fn owns(id: u64) -> bool {
    id & IDENTITY != 0
}
