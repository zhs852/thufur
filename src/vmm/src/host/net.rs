//! Networks the guest's adapter connects to. An adapter exchanges only
//! Ethernet frames with a [`Backend`], so backends are interchangeable: the
//! user network, or a socket to the app's bridge.
pub mod capture;
mod dns;
mod names;
pub mod packet;
#[cfg_attr(windows, path = "windows/socket.rs")]
pub mod socket;
pub mod user;

/// Takes the frames an adapter sends.
pub trait Backend: Send + Sync {
    fn send(&self, frame: Vec<u8>);
}

/// Takes frames for the guest; it may drop them when the guest supplies no
/// buffers, as a full receive ring on hardware does.
pub trait Adapter: Send + Sync {
    fn receive(&self, frame: &[u8]);
}
