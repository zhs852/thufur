//! Surface images: their definitions and whole-level transfers.
use super::{
    BUDGET, INVALID, Vulkan, error, formats,
    images::{Image, Shape, level_bytes},
    regions::Copies,
};
use crate::backend::*;
use ash::vk;
use thufur_svga::{guest::device_storage_format, mips::TextureKind};

impl Vulkan {
    /// Makes a slot's image of `shape`, replacing what it held.
    pub(super) fn realize(&self, slot: u32, mut shape: Shape) -> i32 {
        if shape.format == vk::Format::UNDEFINED
            || shape.extent.width == 0
            || shape.extent.height == 0
            || shape.levels == 0
        {
            return INVALID;
        }
        let chroma = if shape.svga == SVGA3D_NV12 {
            let extent = shape.extent;
            if !extent.width.is_multiple_of(2)
                || !extent.height.is_multiple_of(2)
                || shape.levels != 1
                || !matches!(shape.kind, TextureKind::Flat | TextureKind::Array)
            {
                return INVALID;
            }
            shape.svga = SVGA3D_R8_UNORM;
            Some(Shape {
                svga: SVGA3D_R8G8_UNORM,
                format: vk::Format::R8G8_UNORM,
                extent: vk::Extent3D {
                    width: extent.width / 2,
                    height: extent.height / 2,
                    depth: 1,
                },
                ..shape
            })
        } else {
            None
        };
        let new = |shape| Image::new(&self.context, &mut self.commands.borrow_mut(), shape);
        let make = |shape| match new(shape) {
            // Submissions in flight may hold the memory of released images.
            Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY) if self.flush() => new(shape),
            made => made,
        };
        let mut image = match make(shape) {
            Ok(image) => image,
            Err(failure) => return error(failure),
        };
        if let Some(chroma) = chroma {
            match make(chroma) {
                Ok(uv) => {
                    image.bytes += uv.bytes;
                    image.chroma = Some(Box::new(uv));
                }
                Err(failure) => {
                    self.release_unused(image);
                    return error(failure);
                }
            }
        }
        let held = self.images.borrow().get(&slot).map_or(0, |old| old.bytes);
        if self.allocated.get() - held + image.bytes > self.budget {
            self.release_unused(image);
            return BUDGET;
        }
        self.store(slot, image);
        0
    }

    /// Frees an image that never held anything of the guest's.
    fn release_unused(&self, image: Image) {
        self.commands.borrow_mut().retire(image);
    }

    /// The copy of a face's or layer's level of a slot's image, with the
    /// bytes it takes packed.
    pub(super) fn level_copy(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        words: bool,
    ) -> Option<Copies> {
        Copies::level(self.images.borrow().get(&slot)?, face, level, words)
    }

    /// Writes a whole level of a face from packed rows.
    fn write_level(&self, slot: u32, face: u32, level: u32, data: &[u8]) -> i32 {
        let Some(copy) = self.level_copy(slot, face, level, false) else {
            return INVALID;
        };
        copy.write(self, data)
    }

    /// Reads a whole level of a face as packed rows, after the work before.
    pub(super) fn read_level(&self, slot: u32, face: u32, level: u32, data: &mut [u8]) -> i32 {
        let Some(copy) = self.level_copy(slot, face, level, false) else {
            return INVALID;
        };
        copy.read(self, data)
    }
}

impl Formats for Vulkan {
    fn define(&self, slot: u32, width: u32, height: u32, format: u32) -> i32 {
        if !matches!(format, 1 | 2 | 7 | 8 | 10) {
            return INVALID;
        }
        let Some((native, aspect)) = self.native(format) else {
            return INVALID;
        };
        self.realize(slot, Shape::flat(format, native, aspect, width, height))
    }

    /// What images of the format's storage take, and what views of it do:
    /// a view has the storage's format, sRGB if asked.
    fn support(&self, format: u32, srgb: bool) -> u32 {
        use format_support::*;
        // The device expands luminance and packed RGB before upload.
        let storage = if format == SVGA3D_LUMINANCE8 || thufur_svga::format::packed_rgb(format) {
            SVGA3D_A8R8G8B8
        } else {
            device_storage_format(format)
        };
        let Some((native, aspect)) = self.native(storage) else {
            return 0;
        };
        let stored = self.format_features(native);
        let transfers = vk::FormatFeatureFlags::TRANSFER_SRC | vk::FormatFeatureFlags::TRANSFER_DST;
        let used = vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::COLOR_ATTACHMENT
            | vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT;
        if !stored.contains(transfers) || !stored.intersects(used) {
            return 0;
        }
        let color = aspect == vk::ImageAspectFlags::COLOR;
        let mut support = SUPPORTED | MIPPED | ARRAY | MULTISAMPLE;
        if color && self.volumes(native, stored) {
            support |= VOLUME;
        }
        // As `generate_mips` blits them.
        let generated = vk::FormatFeatureFlags::BLIT_SRC
            | vk::FormatFeatureFlags::BLIT_DST
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
        if color && stored.contains(generated) {
            support |= GENERATED;
        }
        let view = match (color, srgb) {
            (false, _) => Some(native),
            (true, false) => Some(formats::color(storage)),
            (true, true) => formats::srgb(formats::color(storage)),
        };
        let Some(view) = view.filter(|&view| view != vk::Format::UNDEFINED) else {
            return support;
        };
        let features = self.format_features(view);
        for (feature, bit) in [
            (vk::FormatFeatureFlags::SAMPLED_IMAGE, SAMPLED),
            (
                vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR,
                FILTERED,
            ),
            (vk::FormatFeatureFlags::COLOR_ATTACHMENT, COLOR_TARGET),
            (vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND, BLENDED),
            (
                vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT,
                DEPTH_TARGET,
            ),
        ] {
            if features.contains(feature) {
                support |= bit;
            }
        }
        support
    }

    fn fetches(&self, kind: u32) -> bool {
        let format = formats::vertex(kind);
        // SAFETY: `physical` is the instance's device.
        let features = unsafe {
            self.context
                .instance
                .get_physical_device_format_properties(self.context.physical, format)
        };
        format != vk::Format::UNDEFINED
            && features
                .buffer_features
                .contains(vk::FormatFeatureFlags::VERTEX_BUFFER)
    }
}

impl Vulkan {
    pub(super) fn format_features(&self, format: vk::Format) -> vk::FormatFeatureFlags {
        // SAFETY: `physical` is the instance's device.
        unsafe {
            self.context
                .instance
                .get_physical_device_format_properties(self.context.physical, format)
        }
        .optimal_tiling_features
    }

    /// Whether volume images of `format`, which has `features`, can be made
    /// for the uses `Image::new` gives them.
    fn volumes(&self, format: vk::Format, features: vk::FormatFeatureFlags) -> bool {
        let mut usage = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
        if features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
            usage |= vk::ImageUsageFlags::SAMPLED;
        }
        if features.contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT) {
            usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
        }
        // SAFETY: `physical` is the instance's device.
        unsafe {
            self.context
                .instance
                .get_physical_device_image_format_properties(
                    self.context.physical,
                    format,
                    vk::ImageType::TYPE_3D,
                    vk::ImageTiling::OPTIMAL,
                    usage,
                    vk::ImageCreateFlags::MUTABLE_FORMAT,
                )
        }
        .is_ok()
    }
}

impl MipStorage for Vulkan {
    fn define(
        &self,
        slot: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        format: u32,
        levels: u32,
        // Atomics take any color image through an R32_UINT storage view,
        // which every image is made ready for.
        _atomic_views: u32,
    ) -> i32 {
        let depth = depth.max(1);
        let (kind, depth, layers) = match kind {
            2 => (TextureKind::Flat, 1, 1),
            3 => (TextureKind::Cube, 1, 6 * depth),
            4 => (TextureKind::Volume, depth, 1),
            5 => (TextureKind::Array, 1, depth),
            _ => return INVALID,
        };
        let storage = if format == SVGA3D_NV12 {
            SVGA3D_R8_UNORM
        } else {
            format
        };
        let Some((native, aspect)) = self.native(storage) else {
            return INVALID;
        };
        self.realize(
            slot,
            Shape {
                svga: format,
                format: native,
                aspect,
                kind,
                extent: vk::Extent3D {
                    width,
                    height,
                    depth,
                },
                levels,
                layers,
                samples: vk::SampleCountFlags::TYPE_1,
            },
        )
    }

    /// Copies the encoded pixel over each rectangle, or the whole level if
    /// none, so that every format clears to exactly its bits.
    fn clear(
        &self,
        slot: u32,
        level: u32,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool {
        let images = self.images.borrow();
        let Some(image) = images.get(&slot) else {
            return false;
        };
        let image = match (&image.chroma, pixel.len()) {
            (Some(chroma), 2) => chroma,
            _ => image,
        };
        let texel = vk::Extent3D {
            width: 1,
            height: 1,
            depth: 1,
        };
        let volume = image.kind == TextureKind::Volume;
        let extent = image.level_extent(level);
        let (slices, layers) = if volume {
            (extent.depth, 1)
        } else {
            (image.layers, count)
        };
        if image.aspect != vk::ImageAspectFlags::COLOR
            || level_bytes(image.svga, texel) != Some(pixel.len())
            || level >= image.levels
            || u64::from(first) + u64::from(count) > u64::from(slices)
            || count == 0
        {
            return false;
        }
        let whole = [ThufurClearRect {
            x: 0,
            y: 0,
            width: extent.width,
            height: extent.height,
        }];
        let rectangles = if rectangles.is_empty() {
            &whole
        } else {
            rectangles
        };
        if image.samples != vk::SampleCountFlags::TYPE_1 {
            return self.clear_samples(image, first, count, pixel, rectangles);
        }
        let mut regions = Vec::new();
        let mut bytes = 0;
        for r in rectangles {
            let width = r.width.min(extent.width.saturating_sub(r.x));
            let height = r.height.min(extent.height.saturating_sub(r.y));
            if width == 0 || height == 0 {
                continue;
            }
            let depth = if volume { count } else { 1 };
            regions.push(
                vk::BufferImageCopy::default()
                    .buffer_offset(bytes as u64)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: image.aspect,
                        mip_level: level,
                        base_array_layer: if volume { 0 } else { first },
                        layer_count: layers,
                    })
                    .image_offset(vk::Offset3D {
                        x: r.x as i32,
                        y: r.y as i32,
                        z: if volume { first as i32 } else { 0 },
                    })
                    .image_extent(vk::Extent3D {
                        width,
                        height,
                        depth,
                    }),
            );
            bytes += (width * height * depth * layers) as usize * pixel.len();
        }
        if regions.is_empty() {
            return true;
        }
        let Some(mut staging) = self.staging(bytes) else {
            return false;
        };
        for texel in staging.bytes_mut().chunks_exact_mut(pixel.len()) {
            texel.copy_from_slice(pixel);
        }
        let target = image.image;
        drop(images);
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the staging and the image
            // outlive the copy, and every region lies inside both.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    commands,
                    staging.buffer,
                    target,
                    vk::ImageLayout::GENERAL,
                    &regions,
                );
            }
        });
        self.commands.borrow_mut().retire(staging);
        true
    }

    fn compressed(&self, format: u32) -> i32 {
        i32::from(formats::compressed(format))
    }

    fn upload(&self, slot: u32, face: u32, level: u32, data: &[u8]) -> i32 {
        self.write_level(slot, face, level, data)
    }

    fn upload_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &thufur_svga::transfer::Plan,
        count: u32,
        total: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> i32 {
        self.write_regions(slot, face, level, plan, count, total, fill)
    }
}

impl Renderer for Vulkan {
    fn cuts_count_primitives(&self) -> bool {
        true
    }

    fn upload(&self, slot: u32, pixels: &[u8]) -> i32 {
        self.write_level(slot, 0, 0, pixels)
    }

    fn readback(&self, slot: u32, pixels: &mut [u8]) -> bool {
        if self.read_level(slot, 0, 0, pixels) != 0 {
            return false;
        }
        // X8R8G8B8's X reads as 255.
        if self
            .images
            .borrow()
            .get(&slot)
            .is_some_and(|image| image.svga == 1)
        {
            pixels
                .iter_mut()
                .skip(3)
                .step_by(4)
                .for_each(|alpha| *alpha = 0xff);
        }
        true
    }

    fn draw(&self, draw: &ThufurDraw) -> Status {
        Status::of(self.built(|| self.legacy(draw)))
    }
}

impl Vulkan {
    /// A surface's state: a color surface's levels, or a depth surface's
    /// words.
    fn surface_state(&self, slot: u32, level: u32, data: &mut [u8], writing: bool) -> i32 {
        let images = self.images.borrow();
        let Some(image) = images.get(&slot) else {
            return INVALID;
        };
        if image.samples != vk::SampleCountFlags::TYPE_1 {
            let height = image.extent.height;
            drop(images);
            return if level == 0 {
                self.sample_state(slot, 0, 0, height, data, writing)
            } else {
                INVALID
            };
        }
        drop(images);
        let Some(copy) = self.level_copy(slot, 0, level, true) else {
            return INVALID;
        };
        if writing {
            copy.write(self, data)
        } else {
            copy.read(self, data)
        }
    }
}

impl SurfaceState for Vulkan {
    fn read(&self, slot: u32, level: u32, data: &mut [u8]) -> i32 {
        self.surface_state(slot, level, data, false)
    }

    fn write(&self, slot: u32, level: u32, data: &[u8]) -> i32 {
        // Writing only reads `data`; the shared path takes it mutably.
        self.surface_state(slot, level, &mut data.to_vec(), true)
    }
}

impl Mipmaps for Vulkan {
    fn generate(&self, slot: u32, filter: u32) -> i32 {
        self.generate_mips(slot, filter)
    }

    fn generate_view(&self, slot: u32, format: u32, range: thufur_svga::draw::TextureView) -> bool {
        self.generate_view_mips(slot, format, range)
    }

    fn read(&self, slot: u32, face: u32, level: u32, data: &mut [u8]) -> i32 {
        self.read_level(slot, face, level, data)
    }

    fn read_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &thufur_svga::transfer::Plan,
        count: u32,
        data: &mut [u8],
    ) -> i32 {
        self.packed_regions(slot, face, level, plan, count, data, false)
    }
}

impl Core for Vulkan {
    fn reset(&self) {
        self.flush();
        for (_, image) in self.images.take() {
            self.allocated.set(self.allocated.get() - image.bytes);
            image.free(self.device());
        }
    }

    fn surface_destroy(&self, slot: u32) {
        let image = self.images.borrow_mut().remove(&slot);
        if let Some(image) = image {
            self.release(image);
        }
    }

    fn allocated_bytes(&self) -> u64 {
        self.allocated.get()
    }
}
