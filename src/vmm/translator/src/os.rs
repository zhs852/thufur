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

/// # Safety
/// `start..start + len` lies in a [`Mapping`], and `write` writes
/// only there.
#[cfg(all(target_arch = "x86_64", unix))]
pub unsafe fn write(_: *mut u8, _: usize, write: impl FnOnce()) {
    // Block links are data pointers. Published instructions never change.
    write();
}

#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy, Debug)]
pub enum Feature {
    Afp,
    Lrcpc,
    Lse,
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
