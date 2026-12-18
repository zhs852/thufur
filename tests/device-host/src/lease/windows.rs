use super::Ref;
use thufur_vmm_protocol::display::Image;

pub(super) struct Surface {
    image: Box<Image>,
    pixels: Vec<u32>,
}

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        let stride = Image::stride(width);
        let mut pixels = vec![0u32; stride as usize / 4 * height as usize];
        let image = Box::new(Image {
            pixels: pixels.as_mut_ptr().cast(),
            stride,
            width,
            height,
        });
        Some(Self { image, pixels })
    }

    pub(super) fn name(&self) -> Ref {
        (&raw const *self.image).cast()
    }

    pub(super) fn pixels(&self, width: u32, _: u32) -> Vec<u32> {
        self.pixels
            .chunks_exact(self.image.stride as usize / 4)
            .flat_map(|row| &row[..width as usize])
            .copied()
            .collect()
    }
}
