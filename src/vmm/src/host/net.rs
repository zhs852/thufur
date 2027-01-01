pub mod capture;
mod dns;
mod names;
pub mod packet;
#[cfg(not(windows))]
pub mod socket;
pub mod stream;
#[cfg(windows)]
pub use stream as socket;
pub mod user;

pub trait Backend: Send + Sync {
    fn send(&self, frame: Vec<u8>);
}

pub trait Adapter: Send + Sync {
    fn receive(&self, frame: &[u8]);
}
