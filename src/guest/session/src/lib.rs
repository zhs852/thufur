//! The host's side of Thufur Tools, written once for every guest: one
//! [`Session`] per running machine sits between the carrier's byte stream
//! and the front end's [`Desktop`], negotiates with the agent, applies the
//! user's [`Policy`] and moves offers' bytes on their own streams.
//!
//! The session does no I/O of its own. A front end serves it on the socket
//! the carrier connects to through a [`Channel`], which restarts it for each
//! connection and closes the connection on a [`Fault`], so the carrier
//! replugs.
#![forbid(unsafe_code)]
mod channel;
mod files;
pub mod folders;
pub mod image;
mod session;
mod vmport;

pub use channel::{Channel, WeakChannel};
pub use session::{Agent, Clipboard, ClipboardFetch, ClipboardRead, Fault, Policy, Ran, Session};
pub use thufur_guest_protocol as protocol;
pub use vmport::{Clip, GuestTools};

use protocol::{
    StreamId,
    message::{self, Item, Offer, Outcome, Position},
};
use std::io::Read;

pub trait Desktop {
    /// An agent whose major version the host does not speak arrives with no capabilities.
    fn connected(&mut self, agent: &Agent);
    /// The channel reset; offers and streams from before it are gone.
    fn disconnected(&mut self);
    /// Rate-limited to at most once a minute, since a faulting guest can reconnect repeatedly.
    fn faulted(&mut self, _fault: &Fault) {}
    fn guest_offer(&mut self, offer: &Offer);
    /// Opens a representation or file for a guest fetch; the session serves tree listings itself.
    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>>;
    fn guest_drag(&mut self, _event: Drag) {}
    fn guest_notification(&mut self, _id: u32, _content: Option<message::Notification>) {}
    fn guest_media(&mut self, _player: Option<&message::Player>) {}
    fn guest_network(&mut self, _network: &message::Network) {}
    /// Apply `setting` once the machine is off and restart; only called when policy allows.
    fn guest_firmware_restart(&mut self, _setting: message::FirmwareSetting) {}
    /// The guest's windows changed, front-most first, or it cannot list
    /// them for now.
    fn guest_windows(&mut self, _windows: Option<&[message::Window]>) {}
    fn guest_pointer(&mut self, _shape: message::PointerShape) {}
    fn guest_pointer_held(&mut self, _held: Option<message::Hold>) {}
    fn guest_pointer_position(&mut self, _position: message::Position) {}
    fn guest_applications(&mut self, _applications: &[message::Application]) {}
    fn guest_application_icon(&mut self, _id: u32, _png: &[u8]) {}
    fn guest_window_icon(&mut self, _id: u64, _png: &[u8]) {}
    fn guest_tray(&mut self, _icons: &[message::TrayIcon]) {}
    fn guest_tray_image(&mut self, _id: u32, _png: &[u8]) {}
    fn guest_tools(&mut self, _tools: &GuestTools) {}
    fn fetched(&mut self, stream: StreamId, outcome: Outcome);
}

pub use protocol::transfer::Sink;

/// Parses `NUMBER activate|minimize|close|frame X Y WIDTH HEIGHT`.
pub fn window_request(text: &str) -> Result<(u64, message::WindowControl), String> {
    use message::{Rect, WindowControl};
    let wrong = || format!("not a window request: {text}");
    let mut words = text.split_whitespace();
    let window = words.next().and_then(|word| word.parse().ok());
    let window = window.ok_or_else(wrong)?;
    let control = match words.next() {
        Some("activate") => WindowControl::Activate,
        Some("minimize") => WindowControl::Minimize,
        Some("close") => WindowControl::Close,
        Some("frame") => {
            let mut next = || words.next().ok_or_else(wrong);
            let (x, y, width, height) = (next()?, next()?, next()?, next()?);
            let frame = (|| {
                Some(Rect {
                    x: x.parse().ok()?,
                    y: y.parse().ok()?,
                    width: width.parse().ok()?,
                    height: height.parse().ok()?,
                })
            })();
            WindowControl::Frame(frame.ok_or_else(wrong)?)
        }
        _ => return Err(wrong()),
    };
    Ok((window, control))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Drag {
    Enter(message::Drag),
    Move(Position),
    Drop,
    Leave,
}
