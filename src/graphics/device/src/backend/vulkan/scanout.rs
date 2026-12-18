//! Scanout reads the surface back into the lease before returning.
use super::{INVALID, Vulkan};
use ash::vk;
use std::ffi::c_void;
use thufur_vmm_protocol::display::Image;

/// A lease the device names by its [`Image`].
///
/// # Safety
/// `lease` is null or a live [`Image`] whose mapping holds `height` rows of
/// `stride` bytes.
unsafe fn rows<'a>(lease: *const c_void) -> Option<(&'a Image, usize)> {
    // SAFETY: As the caller promises.
    let image = unsafe { lease.cast::<Image>().as_ref()? };
    let row = image.width as usize * 4;
    (image.stride as usize >= row).then_some((image, row))
}

impl Vulkan {
    /// Copies the 2D BGRA or RGBA image in `slot` into the lease, its alpha
    /// kept with `alpha` and opaque otherwise.
    pub(super) fn scanout(&self, slot: u32, lease: *const c_void, alpha: bool) -> Result<(), i32> {
        // SAFETY: The device names a lease it holds.
        let (target, row) = unsafe { rows(lease) }.ok_or(INVALID)?;
        let swap = {
            let images = self.images.borrow();
            let image = images.get(&slot).ok_or(INVALID)?;
            if image.layers != 1
                || image.extent.depth != 1
                || image.samples != vk::SampleCountFlags::TYPE_1
                || (image.extent.width, image.extent.height) != (target.width, target.height)
            {
                return Err(INVALID);
            }
            match image.format {
                vk::Format::B8G8R8A8_UNORM => false,
                vk::Format::R8G8B8A8_UNORM => true,
                _ => return Err(INVALID),
            }
        };
        let mut pixels = vec![0; row * target.height as usize];
        match self.read_level(slot, 0, 0, &mut pixels) {
            0 => {}
            error => return Err(error),
        }
        for (y, source) in pixels.chunks_exact(row).enumerate() {
            // SAFETY: Row `y` of the lease's mapping, which only the pass
            // that holds the lease writes.
            let line = unsafe {
                std::slice::from_raw_parts_mut(target.pixels.add(y * target.stride as usize), row)
            };
            line.copy_from_slice(source);
            if swap || !alpha {
                for pixel in line.as_chunks_mut::<4>().0 {
                    if swap {
                        pixel.swap(0, 2);
                    }
                    if !alpha {
                        pixel[3] = 0xff;
                    }
                }
            }
        }
        Ok(())
    }

    /// Copies what a lease shows into tight BGRA rows.
    pub(super) fn scanout_pixels(lease: *const c_void, pixels: &mut [u8]) -> bool {
        // SAFETY: The device names a lease it holds.
        let Some((image, row)) = (unsafe { rows(lease) }) else {
            return false;
        };
        if pixels.len() != row * image.height as usize {
            return false;
        }
        for (y, line) in pixels.chunks_exact_mut(row).enumerate() {
            // SAFETY: Row `y` of the lease's mapping.
            let source = unsafe {
                std::slice::from_raw_parts(image.pixels.add(y * image.stride as usize), row)
            };
            line.copy_from_slice(source);
        }
        true
    }
}
