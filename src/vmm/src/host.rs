#[cfg_attr(windows, path = "host/windows/alarm.rs")]
pub(crate) mod alarm;
pub mod audio;
pub mod clock;
pub mod display;
mod echo;
pub mod file;
#[forbid(unsafe_code)]
pub mod net;
pub mod realtime;
pub mod reclaim;
pub mod resolver;
pub mod serial;
pub mod tpm;
#[cfg(target_os = "macos")]
pub mod usb;
#[cfg(target_os = "linux")]
#[path = "host/usbfs.rs"]
pub mod usb;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub use windows::usb;
