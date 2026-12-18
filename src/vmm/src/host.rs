//! Host services: everything that reaches the host's system on the devices'
//! behalf. Devices see only these interfaces; each host's parts sit behind
//! them.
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
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[path = "host/usb_unavailable.rs"]
pub mod usb;
#[cfg(windows)]
pub(crate) mod windows;
