//! Startup-owned mappings for CPU-only system display at any IRQL.
use super::*;
use crate::protocol::svga::{ID_3, Register};

#[derive(Clone, Copy)]
pub(in crate::bindings) struct LegacyRegisters(NonNull<u8>);

impl LegacyRegisters {
    pub(super) fn new(base: NonNull<u8>) -> Self {
        Self(base)
    }

    fn read(self, register: Register) -> u32 {
        // SAFETY: The owner maps this aligned word in the 4 KiB SVGA BAR.
        let value = unsafe {
            self.0
                .as_ptr()
                .add(register as usize * 4)
                .cast::<u32>()
                .read_volatile()
        };
        fence(Ordering::Acquire);
        u32::from_le(value)
    }

    fn write(self, register: Register, value: u32) {
        fence(Ordering::Release);
        // SAFETY: The owner maps this aligned word in the 4 KiB SVGA BAR.
        unsafe {
            self.0
                .as_ptr()
                .add(register as usize * 4)
                .cast::<u32>()
                .write_volatile(value.to_le())
        };
    }

    pub(super) fn id_valid(self) -> bool {
        let id = self.read(Register::Id);
        id & !255 == ID_3 & !255 && id <= ID_3
    }
    pub(super) fn framebuffer_address(self) -> u32 {
        self.read(Register::FramebufferStart)
    }
    pub(super) fn framebuffer_bytes(self) -> u32 {
        self.read(Register::VramSize)
    }
}

pub(in crate::bindings) struct Framebuffer {
    control: Mapping,
    pixels: Mapping,
    physical: u64,
    bytes: usize,
}

impl Framebuffer {
    pub(super) fn new(
        control: Mapping,
        pixels: Mapping,
        physical: u64,
        bytes: u64,
    ) -> Result<Self, NTSTATUS> {
        if bytes < 640 * 480 * 4 {
            return Err(THUFUR_INVALID);
        }
        Ok(Self {
            control,
            pixels,
            physical,
            bytes: bytes as usize,
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::bindings) struct FramebufferPort {
    control: LegacyRegisters,
    pixels: NonNull<u8>,
    physical: u64,
    bytes: usize,
}

impl Adapter {
    pub(in crate::bindings) fn framebuffer_port(&self) -> FramebufferPort {
        FramebufferPort {
            control: LegacyRegisters(self.framebuffer.control.base),
            pixels: self.framebuffer.pixels.base,
            physical: self.framebuffer.physical,
            bytes: self.framebuffer.bytes,
        }
    }
}

impl FramebufferPort {
    pub fn fits(self, width: u32, height: u32) -> bool {
        width != 0
            && height != 0
            && width <= 8192
            && height <= 8192
            && u64::from(width) * u64::from(height) * 4 <= self.bytes as u64
    }

    /// # Safety
    /// The mapping is pinned. Only bugcheck may reprogram the legacy mode,
    /// without using the DMA engine.
    pub unsafe fn mode(self, width: u32, height: u32) {
        self.control.write(Register::Enable, 0);
        self.control.write(Register::Width, width);
        self.control.write(Register::Height, height);
        self.control.write(Register::BitsPerPixel, 32);
        self.control.write(Register::PitchLock, 0);
    }

    pub fn physical(self) -> u64 {
        self.physical
    }

    /// Leaves the released device scanning out a cleared framebuffer of
    /// `width` by `height` with tight rows, as firmware does at boot.
    ///
    /// # Safety
    /// The mapping is pinned, the mode fits it, and RELEASE has completed, so
    /// no other issuer drives the device.
    pub unsafe fn post(self, width: u32, height: u32) {
        // SAFETY: The caller passes a fitting mode for this pinned mapping.
        unsafe {
            self.mode(width, height);
            for pixel in 0..width as usize * height as usize {
                self.pixels
                    .as_ptr()
                    .cast::<u32>()
                    .add(pixel)
                    .write_volatile(0);
            }
        }
        fence(Ordering::Release);
        self.control.write(Register::Enable, 1);
    }

    /// # Safety
    /// Both the source and this mapping are pinned, nonpaged and live. The
    /// complete framebuffer mode fits the mapping; source spans are readable.
    pub unsafe fn write(
        self,
        mode: (u32, u32),
        source: *const u8,
        size: (u32, u32),
        stride: u32,
        position: (u32, u32),
    ) {
        let (width, height) = mode;
        let (x, y) = position;
        if source.is_null()
            || x >= width
            || y >= height
            || size.0 == 0
            || size.1 == 0
            || u64::from(size.0) * 4 > u64::from(stride)
            || u64::from(stride) * u64::from(size.1) > isize::MAX as u64
        {
            return;
        }
        let w = size.0.min(width - x);
        let h = size.1.min(height - y);
        for row in 0..h {
            for column in 0..w {
                // SAFETY: The source stride and full span were checked before
                // access. Clipping keeps each aligned output pixel in VRAM.
                unsafe {
                    let pixel = source
                        .add(row as usize * stride as usize + column as usize * 4)
                        .cast::<u32>()
                        .read_unaligned();
                    self.pixels
                        .as_ptr()
                        .add(((y + row) as usize * width as usize + (x + column) as usize) * 4)
                        .cast::<u32>()
                        .write_volatile(pixel);
                }
            }
        }
        fence(Ordering::Release);
    }
}
