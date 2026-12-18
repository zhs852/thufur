//! memfd scanout surfaces, as the Linux VMM lends them: each a mapped
//! memfd named by its `Image`, rows aligned as the VMM aligns them.
use super::Ref;
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr,
};
use thufur_vmm_protocol::display::Image;

pub(super) struct Surface {
    /// Boxed, so the address the device holds stays put.
    image: Box<Image>,
    _memory: OwnedFd,
    bytes: usize,
}

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        let stride = Image::stride(width);
        let bytes = stride as usize * height as usize;
        // SAFETY: The name is a C string.
        let fd = unsafe { libc::memfd_create(c"thufur-test-lease".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: The descriptor is new and nothing else owns it.
        let memory = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: ftruncate takes no pointers.
        if unsafe { libc::ftruncate(fd, bytes as libc::off_t) } != 0 {
            return None;
        }
        // SAFETY: A new shared mapping of the whole memfd, removed in drop.
        let pixels = unsafe {
            libc::mmap(
                ptr::null_mut(),
                bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memory.as_raw_fd(),
                0,
            )
        };
        if pixels == libc::MAP_FAILED {
            return None;
        }
        let image = Box::new(Image {
            pixels: pixels.cast(),
            stride,
            width,
            height,
            fd: memory.as_raw_fd(),
        });
        Some(Self {
            image,
            _memory: memory,
            bytes,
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
                    self.image.pixels.add(row * self.image.stride as usize),
                    line.as_mut_ptr().cast(),
                    line.len() * 4,
                );
            }
        }
        pixels
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: The mapping is this surface's, made in `new`.
        unsafe { libc::munmap(self.image.pixels.cast(), self.bytes) };
    }
}
