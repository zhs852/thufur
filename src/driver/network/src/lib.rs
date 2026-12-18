//! Thufur's NDIS 6 miniport for vmxnet3. The device logic is portable and
//! runs in the VMM's regressions; the NDIS boundary exists only on Windows.
#![cfg_attr(all(windows, feature = "ndis"), no_std)]
#[cfg(all(windows, feature = "ndis"))]
mod bindings;
pub mod device;
