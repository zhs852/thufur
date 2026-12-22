//! The app or CLI owns the host network port so the VMM can stay unprivileged.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{Bridge, interfaces};
#[cfg(target_os = "macos")]
pub use macos::{Bridge, automatic, interfaces};
use std::path::Path;
use uuid::Uuid;
#[cfg(windows)]
pub use windows::{Bridge, interfaces};

/// A guest's adapter bridged to one of the host's interfaces until dropped.
pub trait Bridged: Sized {
    /// An absent interface asks the host to choose one.
    fn start(interface: Option<&str>, id: &Uuid, local: &Path, peer: &Path)
    -> Result<Self, String>;
    /// The address the guest's adapter must use.
    fn mac(&self) -> [u8; 6];
    /// Reports link changes and any loss before registration.
    fn on_link(&self, report: impl Fn(bool) + Send + 'static);
}
