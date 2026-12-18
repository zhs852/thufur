//! What the translator takes from the host's operating system: memory that
//! generated code runs from, and the processor features that code may use.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(unix)]
mod mapping;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

pub struct Mapping {
    pub base: *mut u8,
    pub size: usize,
}

/// Runs `write`, which changes `len` bytes at `start`, then makes them
/// visible to instruction fetch on every processor.
///
/// # Safety
/// `start..start + len` lies in a [`Mapping`], and `write` writes
/// only there.
#[cfg(all(target_arch = "x86_64", unix))]
pub unsafe fn write(_: *mut u8, _: usize, write: impl FnOnce()) {
    // Block links are data pointers. Published instructions never change.
    write();
}

/// An optional Arm processor feature generated code may use.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy, Debug)]
pub enum Feature {
    /// FPCR's alternate floating-point handling.
    Afp,
    /// LDAPR.
    Lrcpc,
    /// The large-system atomics.
    Lse,
    /// Unaligned LDAPR and STLR within 16 bytes.
    Lse2,
}

#[cfg(target_arch = "aarch64")]
impl Feature {
    pub fn name(self) -> &'static str {
        match self {
            Self::Afp => "FEAT_AFP",
            Self::Lrcpc => "FEAT_LRCPC",
            Self::Lse => "FEAT_LSE",
            Self::Lse2 => "FEAT_LSE2",
        }
    }
}
