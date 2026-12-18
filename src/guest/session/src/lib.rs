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

/// The host desktop as the session sees it: the pasteboard, and later drags,
/// Now Playing and windows. The app and `thufur run` each implement it.
pub trait Desktop {
    /// An agent finished negotiating. An agent whose major version the host
    /// does not speak arrives with no capabilities.
    fn connected(&mut self, agent: &Agent);
    /// The channel reset; offers and streams from before it are gone.
    fn disconnected(&mut self);
    /// A connection ended on `fault`, for the machine's log. A guest can
    /// fault every time its carrier returns, so the channel reports at most
    /// one a minute.
    fn faulted(&mut self, _fault: &Fault) {}
    /// The guest offers content: its clipboard, or what it drags.
    fn guest_offer(&mut self, offer: &Offer);
    /// The bytes of a representation or file of the host's offer `offer`,
    /// which the guest is fetching, or `None` when they are no longer there.
    /// The session serves the offer's tree listing itself.
    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>>;
    /// The guest's drag of its drag offer moves over the host.
    fn guest_drag(&mut self, _event: Drag) {}
    /// The guest's player changed, or went away.
    fn guest_media(&mut self, _player: Option<&message::Player>) {}
    /// The guest's names on its network changed.
    fn guest_network(&mut self, _network: &message::Network) {}
    /// The guest is shutting down and asks to start again with `setting`
    /// changed, which the front end applies while the machine is off. Only a
    /// front end whose policy allows it hears this.
    fn guest_firmware_restart(&mut self, _setting: message::FirmwareSetting) {}
    /// The guest's windows changed, front-most first, or it cannot list
    /// them for now.
    fn guest_windows(&mut self, _windows: Option<&[message::Window]>) {}
    /// The guest pointer's shape changed while its windows show.
    fn guest_pointer(&mut self, _shape: message::PointerShape) {}
    /// Where a guest program holds the pointer inside part of its desktop.
    fn guest_pointer_held(&mut self, _held: Option<message::Hold>) {}
    /// Where the guest's pointer is while a program holds it.
    fn guest_pointer_position(&mut self, _position: message::Position) {}
    /// What the guest can open changed, whose icons follow.
    fn guest_applications(&mut self, _applications: &[message::Application]) {}
    /// An application's icon, as a PNG.
    fn guest_application_icon(&mut self, _id: u32, _png: &[u8]) {}
    /// The icon of what a listed window belongs to, as a PNG.
    fn guest_window_icon(&mut self, _id: u64, _png: &[u8]) {}
    /// The notification area's icons while seamless mode is on, whose images
    /// follow.
    fn guest_tray(&mut self, _icons: &[message::TrayIcon]) {}
    /// A listed notification-area icon's image, as a PNG.
    fn guest_tray_image(&mut self, _id: u32, _png: &[u8]) {}
    /// What VMware Tools in the guest says of itself changed, through the
    /// backdoor port's guest RPC.
    fn guest_tools(&mut self, _tools: &GuestTools) {}
    /// A fetch the host started on `stream` ended.
    fn fetched(&mut self, stream: StreamId, outcome: Outcome);
}

pub use protocol::transfer::Sink;

/// A window and a request for it, from the words an outside client's front
/// end carries: `NUMBER activate|minimize|close|frame X Y WIDTH HEIGHT`.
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

/// A drag of one side's drag offer over the other's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Drag {
    Enter(message::Drag),
    Move(Position),
    Drop,
    Leave,
}
