pub mod agents;
mod battery;
pub mod display;
pub mod draft;
mod ffi;
mod host;
mod input;
mod links;
pub mod logs;
#[cfg(test)]
#[path = "../../../tests/paths.rs"]
pub mod paths;
pub mod peripherals;
pub mod presets;
mod profile;
pub mod session;
pub mod sharing;
pub mod storage;
pub mod transfer;
mod trash;
mod updates;
pub mod ves;

mod api;
mod manager;

pub use thufur_config as config;
use thufur_config::firmware;
pub use thufur_config::graphics;
pub use thufur_desktop as desktop;

pub use api::{
    Drag, GuestApplication, GuestTrayIcon, GuestWindowIcon, MachineView, Request, Resources,
    SnapshotView, UsbAccessory, WindowControl,
};
pub use manager::{Library, Manager, Resolution, UnavailableMachine};
/// What the guest's Tools report and take, as seamless mode shows it.
pub use thufur_guest::protocol::message as guest;
pub use thufur_platform::hypervisor::Obstacle;
pub use thufur_vmm_protocol::DETENT;
pub use updates::{Channels, Updates};
