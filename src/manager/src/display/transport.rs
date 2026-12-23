//! The receiving end of the VM's display leases, shared with `thufur`: each
//! head's frames, which go back to the sender once their last reader drops
//! them, and each head's pointer image, which the manager keeps. A host's
//! module gives the lease's [`Surface`], the [`Ack`] that returns a frame,
//! and the [`Receiver`] of its transport.
#[cfg(target_os = "macos")]
mod mach;
#[cfg(target_os = "linux")]
mod memfd;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "macos")]
use mach as platform;
#[cfg(target_os = "linux")]
use memfd as platform;
pub(super) use platform::Receiver;
pub use platform::Surface;
use platform::{Ack, Message};
use std::path::Path;
use thufur_vmm_protocol::display::BUFFERS;
pub(super) use thufur_vmm_protocol::display::{HEADS, MAX_DIMENSION};

/// What a host's receiver gives the display's thread.
pub(super) trait Receive: Sized {
    type Waker: Wake;
    /// A new name for the receiver of a session whose runtime directory is
    /// `runtime`.
    fn service(runtime: &Path) -> Result<String, String> {
        runtime
            .join("display")
            .into_os_string()
            .into_string()
            .map_err(|_| "The runtime directory is not valid UTF-8.".into())
    }
    /// Registers the receiver as `service`, which the VM connects to.
    fn open(service: &str) -> Result<Self, String>;
    /// Blocks for the next event; `None` reports a receiver failure.
    fn receive(&self) -> Option<Received>;
    /// What ends a blocked [`Receive::receive`] from another thread, while
    /// the receiver lives.
    fn waker(&self) -> Self::Waker;
}

pub(super) trait Wake: Send {
    fn wake(&self);
}

/// One head's lease: its surface, and the acknowledgement that returns it
/// when the frame drops, which a removed head has neither of.
pub struct Frame {
    // Dropped first: the sender reuses the surface once it hears of it.
    ack: Option<Ack>,
    surface: Option<Surface>,
    width: u32,
    height: u32,
    stride: u32,
    sequence: u64,
    head: u32,
    origin: [i32; 2],
    primary: bool,
    off: bool,
}

impl Frame {
    fn from_message(message: &Message) -> Self {
        Self {
            ack: None,
            surface: None,
            width: message.width,
            height: message.height,
            stride: message.stride,
            sequence: message.sequence,
            head: message.head,
            origin: [0; 2],
            primary: false,
            off: false,
        }
    }

    pub fn head(&self) -> u32 {
        self.head
    }
    pub fn origin(&self) -> [i32; 2] {
        self.origin
    }
    pub fn primary(&self) -> bool {
        self.primary
    }
    /// Whether the guest turned the head off, which a black picture alone
    /// does not say.
    pub fn off(&self) -> bool {
        self.off
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn stride(&self) -> u32 {
        self.stride
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub(crate) fn pool_bytes(&self) -> u64 {
        self.surface
            .as_ref()
            .map_or(0, |surface| BUFFERS as u64 * surface.bytes())
    }
    pub fn surface(&self) -> Option<&Surface> {
        self.surface.as_ref()
    }
    pub fn pixels(&self) -> &[u8] {
        self.surface
            .as_ref()
            .map_or(&[], |surface| surface.image(self.height, self.stride))
    }

    // An invalid lease is still acknowledged when dropped.
    fn received(self) -> Option<Received> {
        let valid = self.ack.is_some()
            && self.stride.is_multiple_of(16)
            && self
                .surface
                .as_ref()
                .is_some_and(|surface| surface.holds(self.width, self.height, self.stride));
        valid.then_some(Received::Head {
            frame: self,
            removed: false,
        })
    }
}

/// A head's guest pointer: its premultiplied BGRA image, which the
/// manager keeps, its hot spot, and whether the guest shows it.
pub struct Pointer {
    surface: Surface,
    width: u32,
    height: u32,
    stride: u32,
    sequence: u64,
    head: u32,
    hot: [u32; 2],
    visible: bool,
}

impl Pointer {
    fn received(message: &Message, surface: Surface, visible: bool) -> Option<Received> {
        let pointer = Pointer {
            surface,
            width: message.width,
            height: message.height,
            stride: message.stride,
            sequence: message.sequence,
            head: message.head,
            hot: [message.x as u32, message.y as u32],
            visible,
        };
        pointer.valid().then_some(Received::Pointer(pointer))
    }

    pub fn head(&self) -> u32 {
        self.head
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn stride(&self) -> u32 {
        self.stride
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn hot(&self) -> [u32; 2] {
        self.hot
    }
    pub fn visible(&self) -> bool {
        self.visible
    }
    pub fn surface(&self) -> &Surface {
        &self.surface
    }
    pub fn pixels(&self) -> &[u8] {
        self.surface.image(self.height, self.stride)
    }

    fn valid(&self) -> bool {
        self.surface.holds(self.width, self.height, self.stride)
            && self.hot[0] < self.width
            && self.hot[1] < self.height
    }
}

pub(super) enum Received {
    Wake,
    Head { frame: Frame, removed: bool },
    Pointer(Pointer),
}
