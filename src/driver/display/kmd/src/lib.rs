#![cfg_attr(target_os = "windows", no_std)]
pub use thufur_driver_protocol as protocol;
pub mod allocation;
pub mod aperture;
#[cfg(target_os = "windows")]
mod bindings;
#[cfg(feature = "diagnostics")]
pub mod diagnostics;
pub mod mmu;
pub mod objects;
pub mod page_table;
pub mod paging;
pub mod present;
pub mod queue;
pub mod scheduler;
pub mod submission;
