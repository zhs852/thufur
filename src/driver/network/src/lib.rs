#![cfg_attr(all(windows, feature = "ndis"), no_std)]
#[cfg(all(windows, feature = "ndis"))]
mod bindings;
pub mod device;
