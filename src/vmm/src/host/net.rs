pub mod capture;
mod dns;
mod names;
pub mod packet;
#[cfg_attr(windows, path = "windows/socket.rs")]
pub mod socket;
pub mod user;

pub trait Backend: Send + Sync {
    fn send(&self, frame: Vec<u8>);
}

pub trait Adapter: Send + Sync {
    fn receive(&self, frame: &[u8]);
}
