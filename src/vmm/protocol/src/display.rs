//! The display's leases from the VMM's `host::display` sender to the
//! manager's `display::transport` receiver: each head's pictures in a pool
//! of shared BGRA surfaces, each frame returned by its sequence once the
//! manager's last reader lets it go, and each head's pointer image. A host
//! moves them over Mach or in shared memory.

/// The heads the manager takes.
pub const HEADS: u32 = 16;
/// The surfaces each head rotates.
pub const BUFFERS: usize = 4;
pub const MAX_DIMENSION: u32 = 8192;
/// The largest pointer image a guest defines.
pub const MAX_POINTER: u32 = 256;
/// The surfaces' pixel format, `'BGRA'`.
pub const BGRA: u32 = 0x4247_5241;

#[cfg(target_os = "macos")]
pub mod mach;
#[cfg(not(target_os = "macos"))]
pub mod shared;

/// A BGRA lease shared by the device and the window.
#[cfg(not(target_os = "macos"))]
#[repr(C)]
pub struct Image {
    #[cfg(target_os = "linux")]
    pub pixels: *mut u8,
    pub stride: u32,
    pub width: u32,
    pub height: u32,
    /// The memory the GPU gave the lease, which then holds its pixels.
    #[cfg(target_os = "linux")]
    pub gpu: std::sync::OnceLock<std::sync::Arc<thufur_platform::Mapping>>,
    #[cfg(windows)]
    pub memory: std::sync::Arc<thufur_platform::Mapping>,
}

#[cfg(not(target_os = "macos"))]
impl Image {
    /// BGRA rows use the alignment Vulkan buffer copies favor.
    pub fn stride(width: u32) -> u32 {
        (width * 4).next_multiple_of(256)
    }

    pub fn pixels(&self) -> *mut u8 {
        #[cfg(target_os = "linux")]
        return (self.gpu.get()).map_or(self.pixels, |memory| memory.pixels());
        #[cfg(windows)]
        self.memory.pixels()
    }
}
