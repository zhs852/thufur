//! Scanout: the GPU copies the surface into the lease behind the work before
//! it, or into staging where it cannot reach the lease, which the waiter's
//! thread then writes.
use super::{ALLOCATION, INVALID, RENDERER, Vulkan, commands::Staging};
use ash::vk;
use std::{
    ffi::c_void,
    sync::{Arc, Mutex},
};
use thufur_vmm_protocol::display::Image;

type Done = extern "C" fn(*mut c_void, bool);

/// The staging of the last pass that finished, for one of the same size.
#[derive(Clone, Default)]
pub struct Passes(Arc<Mutex<Option<Staging>>>);

impl Passes {
    fn take(&self, bytes: usize) -> Option<Staging> {
        self.0.lock().unwrap().take_if(|spare| spare.bytes == bytes)
    }

    fn keep(&self, staging: Option<Staging>, device: &ash::Device) {
        let old = std::mem::replace(&mut *self.0.lock().unwrap(), staging);
        if let Some(old) = old {
            old.free(device);
        }
    }

    /// No pass runs any more.
    pub fn destroy(&self, device: &ash::Device) {
        self.keep(None, device);
    }
}

/// A pass in flight: tight rows of `row` bytes in staging, if the GPU did not
/// fill the lease, that go to the lease's pixels, `stride` apart.
struct Pass {
    staging: Option<Staging>,
    pixels: *mut u8,
    row: usize,
    stride: usize,
    swap: bool,
    alpha: bool,
    done: Done,
    data: *mut c_void,
}

// SAFETY: The device holds the lease and the data until `done`, which it
// takes on any thread.
unsafe impl Send for Pass {}

impl Pass {
    fn finish(self, ran: bool, device: &ash::Device, passes: &Passes) {
        if ran && let Some(staging) = &self.staging {
            for (y, source) in staging.bytes().chunks_exact(self.row).enumerate() {
                // SAFETY: Row `y` of the lease's mapping, which only the pass
                // that holds the lease writes.
                let line = unsafe {
                    std::slice::from_raw_parts_mut(self.pixels.add(y * self.stride), self.row)
                };
                line.copy_from_slice(source);
                if self.swap || !self.alpha {
                    for pixel in line.as_chunks_mut::<4>().0 {
                        if self.swap {
                            pixel.swap(0, 2);
                        }
                        if !self.alpha {
                            pixel[3] = 0xff;
                        }
                    }
                }
            }
        }
        if self.staging.is_some() {
            passes.keep(self.staging, device);
        }
        (self.done)(self.data, ran);
    }
}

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
    #[cfg(not(target_os = "linux"))]
    fn lease_buffer(&self, _lease: &Image) -> Option<vk::Buffer> {
        None
    }

    /// Starts copying the 2D BGRA or RGBA image in `slot` into the lease,
    /// its alpha kept with `alpha` and of no meaning otherwise, and calls
    /// `done` with `data` once the lease shows it.
    pub(super) fn scanout(
        &self,
        slot: u32,
        lease: *const c_void,
        alpha: bool,
        done: Done,
        data: *mut c_void,
    ) -> Result<(), i32> {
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
        let copy = self.level_copy(slot, 0, 0, false).ok_or(INVALID)?;
        // The copy cannot swap, but the window still reads the lease in place.
        let staging = match self.lease_buffer(target).filter(|_| !swap) {
            Some(lease) => {
                copy.spaced(target.stride / 4).copy(self, lease, false);
                None
            }
            None => {
                let staging = match self.passes.take(copy.bytes()) {
                    Some(staging) => staging,
                    None => self.staging(copy.bytes()).ok_or(ALLOCATION)?,
                };
                copy.copy(self, staging.buffer, false);
                Some(staging)
            }
        };
        if !self.submit() {
            if let Some(staging) = staging {
                self.commands.borrow_mut().retire(staging);
            }
            return Err(RENDERER);
        }
        let pass = Pass {
            staging,
            pixels: target.pixels(),
            row,
            stride: target.stride as usize,
            swap,
            alpha,
            done,
            data,
        };
        let (device, passes) = (self.device().clone(), self.passes.clone());
        let commands = self.commands.borrow();
        commands.after(commands.submitted(), move |ran| {
            pass.finish(ran, &device, &passes);
        });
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
                std::slice::from_raw_parts(image.pixels().add(y * image.stride as usize), row)
            };
            line.copy_from_slice(source);
        }
        true
    }
}
