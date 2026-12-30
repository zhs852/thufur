use super::Ref;
use objc2_core_foundation::{CFMutableDictionary, CFNumber, CFRetained, CFString};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use std::ptr;

const BGRA: i32 = 0x4247_5241;

pub(super) struct Surface(CFRetained<IOSurfaceRef>);

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        // SAFETY: The keys are the framework's constants.
        let keys = unsafe {
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ]
        };
        // Metal needs aligned rows even at odd guest widths.
        let stride = IOSurfaceRef::align_property(keys[3], width as usize * 4);
        let values = [width as i32, height as i32, 4, stride as i32, BGRA];
        let properties = CFMutableDictionary::<CFString, CFNumber>::with_capacity(keys.len());
        for (key, value) in keys.into_iter().zip(values) {
            properties.set(key, &CFNumber::new_i32(value));
        }
        // SAFETY: Each property is a CFString key with a CFNumber value.
        unsafe { IOSurfaceRef::new(properties.as_opaque()) }.map(Self)
    }

    pub(super) fn name(&self) -> Ref {
        CFRetained::as_ptr(&self.0).as_ptr().cast()
    }

    pub(super) fn pixels(&self, width: u32, height: u32) -> Vec<u32> {
        let surface = &self.0;
        // SAFETY: A null seed is allowed; the lock makes the pixels readable
        // until the unlock.
        unsafe { surface.lock(IOSurfaceLockOptions::ReadOnly, ptr::null_mut()) };
        let (stride, base) = (surface.bytes_per_row(), surface.base_address());
        let mut pixels = vec![0; width as usize * height as usize];
        for (row, line) in pixels.chunks_mut(width as usize).enumerate() {
            // SAFETY: The locked surface holds `height` rows of `stride`
            // bytes, each at least `width` pixels.
            unsafe {
                ptr::copy_nonoverlapping(
                    base.as_ptr().cast::<u8>().add(row * stride),
                    line.as_mut_ptr().cast(),
                    line.len() * 4,
                );
            }
        }
        // SAFETY: Locked above.
        unsafe { surface.unlock(IOSurfaceLockOptions::ReadOnly, ptr::null_mut()) };
        pixels
    }
}
