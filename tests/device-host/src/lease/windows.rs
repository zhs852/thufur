use super::Ref;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use thufur_platform::Mapping;
use thufur_vmm_protocol::display::Image;

pub(super) struct Surface(Box<Image>);

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id =
            u128::from(NEXT.fetch_add(1, Ordering::Relaxed)) << 32 | u128::from(std::process::id());
        let stride = Image::stride(width);
        let memory = Mapping::create(id, stride as usize * height as usize)?;
        Some(Self(Box::new(Image {
            stride,
            width,
            height,
            memory: Arc::new(memory),
        })))
    }

    pub(super) fn name(&self) -> Ref {
        (&raw const *self.0).cast()
    }

    pub(super) fn pixels(&self, width: u32, height: u32) -> Vec<u32> {
        let stride = self.0.stride as usize / 4;
        // SAFETY: The mapping holds `height` rows of `stride` pixels, which
        // no pass writes any more.
        let pixels = unsafe {
            std::slice::from_raw_parts(self.0.pixels().cast::<u32>(), stride * height as usize)
        };
        (pixels.chunks_exact(stride))
            .flat_map(|row| &row[..width as usize])
            .copied()
            .collect()
    }
}
