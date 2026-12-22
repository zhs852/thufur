//! Shared memory scanout surfaces, as the Linux VMM lends them: each named by
//! its `Image`, whose memory the device may replace with the GPU's.
use super::Ref;
use std::{ptr, sync::OnceLock};
use thufur_platform::Mapping;
use thufur_vmm_protocol::display::Image;

pub(super) struct Surface {
    /// Boxed, so the address the device holds stays put.
    image: Box<Image>,
    _memory: Mapping,
}

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        let stride = Image::stride(width);
        let memory = Mapping::create(stride as usize * height as usize)?;
        let image = Box::new(Image {
            pixels: memory.pixels(),
            stride,
            width,
            height,
            gpu: OnceLock::new(),
        });
        Some(Self {
            image,
            _memory: memory,
        })
    }

    pub(super) fn name(&self) -> Ref {
        (&raw const *self.image).cast()
    }

    pub(super) fn pixels(&self, width: u32, height: u32) -> Vec<u32> {
        let mut pixels = vec![0; width as usize * height as usize];
        for (row, line) in pixels.chunks_mut(width as usize).enumerate() {
            // SAFETY: The mapping holds `height` rows of `stride` bytes, each
            // at least `width` pixels.
            unsafe {
                ptr::copy_nonoverlapping(
                    self.image.pixels().add(row * self.image.stride as usize),
                    line.as_mut_ptr().cast(),
                    line.len() * 4,
                );
            }
        }
        pixels
    }
}
