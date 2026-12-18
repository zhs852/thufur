//! The SVGA device for Rust hosts: the device, the [`Host`] services a host
//! gives it, and the [`Timers`] every host runs the same way.
#[cfg(target_os = "macos")]
use std::path::Path;
use std::{ffi::c_int, ptr, sync::Arc};
use zerocopy::{FromZeros, IntoBytes};

mod abi;
mod adapter;
mod backend;
mod base;
mod extension;
mod guest;
mod host;
pub use host::{Access, DirtySnapshot, Host};
/// The first head that shows one guest window rather than a display; such a
/// head shows only what the GPU fills.
pub const FIRST_WINDOW_HEAD: u32 = thufur_driver_protocol::registers::FIRST_WINDOW_HEAD;
mod loader;
#[cfg(target_os = "macos")]
mod module;
mod pass;
mod protocol;
mod report;
pub use report::{Origin, Report, Reporter, Severity, set_reporter};
mod state;
mod stream;
mod svga;
mod svga3d;
mod timers;
pub use timers::Timers;
pub(crate) use timers::{TimerHandle, Waker};
mod trace {
    #![allow(dead_code, clippy::too_many_arguments)]
    include!(concat!(env!("OUT_DIR"), "/trace.rs"));
}

/// What a head shows, as the library describes it.
#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct Scanout {
    pub pixels: *const u8,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub x: i32,
    pub y: i32,
    pub enabled: bool,
    pub primary: bool,
    /// The guest turned the head off: it shows black because the guest
    /// blanked it, not because its picture is black.
    pub off: bool,
}

impl Default for Scanout {
    fn default() -> Self {
        Self {
            pixels: ptr::null(),
            width: 0,
            height: 0,
            stride: 0,
            x: 0,
            y: 0,
            enabled: false,
            primary: false,
            off: false,
        }
    }
}

pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub xor: bool,
    pixels: Box<[u32]>,
}

impl CursorImage {
    /// An image of `width * height` zeroed pixels.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            hot_x: 0,
            hot_y: 0,
            xor: false,
            pixels: vec![0; width as usize * height as usize].into_boxed_slice(),
        }
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut [u32] {
        &mut self.pixels
    }

    /// The pixels' bytes, as guest memory holds them.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        self.pixels.as_mut_bytes()
    }
}

/// The extension's registers, which a host attaches to their BAR.
#[derive(Clone, Copy)]
pub struct Mmio {
    device: *mut base::State,
}

// SAFETY: The registers are only entered under the device lock.
unsafe impl Send for Mmio {}

impl Mmio {
    pub(crate) fn new(device: *mut base::State) -> Self {
        Self { device }
    }

    /// Reads a register.
    ///
    /// # Safety
    /// The extension is attached and its device lock is held.
    pub unsafe fn get(&self, offset: u64, _size: u32) -> Option<u64> {
        // SAFETY: As the caller promises.
        Some(unsafe { &mut *self.device }.extension_read(offset))
    }

    /// Writes a register.
    ///
    /// # Safety
    /// The extension is attached and its device lock is held.
    pub unsafe fn set(&self, offset: u64, value: u64, _size: u32) {
        // SAFETY: As the caller promises.
        unsafe { &mut *self.device }.extension_write(offset, value);
    }
}

pub use abi::c_layout_checks;
pub use extension::interrupts::Interrupts;
pub use svga::watch::Watch;
pub use thufur_svga::memory::Range as MemoryRange;

#[repr(C)]
pub struct SegmentSpan {
    pub bytes: u64,
    pub offset: u64,
    pub segment: bool,
}

pub struct Config<'a> {
    /// The host's services, which outlive the device.
    pub host: &'a dyn Host,
    /// The VRAM BAR's pages, which outlive the device.
    pub vram: *mut u8,
    pub vram_bytes: u64,
    pub ram_bytes: u64,
    /// The render backend's library; other hosts build Vulkan in.
    #[cfg(target_os = "macos")]
    pub backend: &'a Path,
    /// Graphics memory in MiB.
    pub memory_mb: u32,
    pub display_count: u32,
    pub image_capacity: u32,
    pub buffer_capacity: u32,
    pub svga3: bool,
    /// Whether SVGA II offers guest-backed objects, command buffers and DX,
    /// which SVGA3 always does.
    pub objects: bool,
    /// Whether the guest follows the host's size, which a head then takes
    /// first after its driver starts.
    pub auto_resize: bool,
}

/// Switches the device library's trace points that a comma-separated list
/// names; a trailing `*` matches a prefix. Each prints to standard error.
pub fn trace(patterns: &str, enable: bool) -> Result<(), String> {
    trace::set(patterns, enable);
    Ok(())
}

/// The SVGA device. Every method needs `&mut self` or runs under the lock
/// its host keeps it in.
pub struct Device(Box<base::State>);

// SAFETY: The device is only entered under the lock that holds it.
unsafe impl Send for Device {}

impl Device {
    /// Creates a device; the reason on failure.
    ///
    /// # Safety
    /// `config.host` and `config.vram` outlive the device.
    pub unsafe fn new(config: &Config) -> Result<Self, String> {
        base::State::create(config).map(Self)
    }

    pub fn read(&mut self, address: u64, size: u32) -> u64 {
        self.0.mmio_read(address, size)
    }

    pub fn write(&mut self, address: u64, value: u64, size: u32) {
        self.0.mmio_write(address, value, size);
    }

    /// Reads SVGA II's I/O port at `address` within its BAR.
    pub fn port_read(&mut self, address: u32) -> u64 {
        self.0.port_read(address.into())
    }

    pub fn port_write(&mut self, address: u32, value: u32) {
        self.0.port_write(address.into(), value.into());
    }

    /// What answers SVGA II's ports without the device lock.
    pub fn watch(&self) -> Arc<Watch> {
        Arc::clone(self.0.watch())
    }

    /// What answers the extension's interrupt path without the device lock.
    pub fn interrupts(&self) -> Arc<Interrupts> {
        Arc::clone(self.0.interrupts())
    }

    pub fn reset(&mut self) {
        self.0.reset();
    }

    pub fn refresh(&mut self) -> bool {
        self.0.display_refresh()
    }

    /// Shows `head` again from the GPU, after a change to what the host
    /// composes over the lease it shows, as its cursor.
    pub fn redisplay(&mut self, head: u32) {
        self.0.display_redisplay(head);
    }

    /// Reports a host display's viewport for `head`: its size and nominal
    /// refresh in millihertz. A zero size disconnects the head.
    pub fn display_info(&mut self, head: u32, width: u32, height: u32, refresh_mhz: u32) {
        self.0
            .extension_display_info(head, width, height, refresh_mhz);
    }

    /// Whether the host shows no display's picture, so the displays publish
    /// at a slow pace.
    pub fn desktop_paced(&mut self, paced: bool) {
        self.0.extension_desktop_paced(paced);
    }

    /// Saves the device's state; `-EBUSY` while submitted work remains.
    pub fn save(&mut self) -> Result<Vec<u8>, c_int> {
        let mut output = Vec::new();
        self.0.save(&mut stream::Stream::save(&mut output))?;
        Ok(output)
    }

    /// Reads the graphics budget before allocating the device.
    pub fn saved_memory(input: &[u8]) -> Option<u32> {
        base::State::saved_memory(&mut stream::Stream::load(input))
    }

    /// SVGA3 stages command buffers in a private FIFO to reuse the decoder.
    pub fn fifo_size(svga3: bool) -> u32 {
        if svga3 {
            1 << 20
        } else {
            protocol::SVGA_FIFO_SIZE
        }
    }

    /// Loads a saved stream, the whole of `input`.
    pub fn load(&mut self, input: &[u8]) -> Result<(), String> {
        let mut stream = stream::Stream::load(input);
        self.0.load(&mut stream)?;
        if stream.remaining() == 0 {
            Ok(())
        } else {
            Err("trailing state".to_owned())
        }
    }

    /// The FIFO's memory, which saved state carries beside the stream.
    pub fn fifo(&mut self) -> &mut [u8] {
        // SAFETY: The FIFO lives as long as the device, which the borrow
        // holds.
        unsafe { std::slice::from_raw_parts_mut(self.0.fifo_ptr, self.0.fifo_size as usize) }
    }

    /// Creates the extension's segment ahead of a load that has one.
    pub fn segment_create(&mut self) -> bool {
        self.0.extension.is_some() && self.0.extension_segment().is_ok()
    }

    /// Answers a VMware backdoor call in x0–x7; false when they hold none.
    pub fn backdoor(&mut self, registers: &mut [u64; 8]) -> bool {
        self.0.backdoor_call(registers)
    }

    /// Whether the native driver's display is on.
    pub fn native_display(&mut self) -> bool {
        self.0.extension_display_enabled()
    }

    /// Waits for scanout passes, so that their pictures are shown.
    pub fn scanout_drain(&mut self) {
        self.0.scanout_drain();
    }
}
