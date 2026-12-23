//! Which formats render at which sample counts, multisample images and
//! their resolves, and the formats' native choice.
use super::{INVALID, Vulkan, formats, images::Shape, recording::attachment};
use crate::backend::*;
use ash::vk;
use thufur_shader::spirv::dx::Numeric;
use thufur_svga::{
    format,
    guest::{device_storage_format, view_compatible},
    mips::TextureKind,
    pixels::depth::planes,
};

const ATTACHMENTS: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw()
        | vk::ImageUsageFlags::TRANSFER_SRC.as_raw()
        | vk::ImageUsageFlags::TRANSFER_DST.as_raw(),
);

impl Vulkan {
    /// The Vulkan format and aspects an SVGA3D format is stored in here.
    pub(super) fn native(&self, format: u32) -> Option<(vk::Format, vk::ImageAspectFlags)> {
        if let Some((candidates, aspect, _)) = formats::depth(format) {
            let usage = vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT;
            return candidates
                .iter()
                .find(|&&candidate| self.sample_counts(candidate, usage).is_some())
                .map(|&candidate| (candidate, aspect));
        }
        let color = formats::color(format);
        if color == vk::Format::A8_UNORM_KHR && !self.context.features.maintenance5 {
            return None;
        }
        (color != vk::Format::UNDEFINED).then_some((color, vk::ImageAspectFlags::COLOR))
    }

    /// The sample counts a 2D image of `format` with `usage` may have.
    pub(super) fn sample_counts(
        &self,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Option<vk::SampleCountFlags> {
        // SAFETY: `physical` is the instance's device.
        let properties = unsafe {
            self.context
                .instance
                .get_physical_device_image_format_properties(
                    self.context.physical,
                    format,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    usage,
                    vk::ImageCreateFlags::empty(),
                )
        };
        properties.ok().map(|properties| properties.sample_counts)
    }
}

impl Multisample for Vulkan {
    fn copy(&self, source: u32, source_face: u32, target: u32, target_face: u32) -> i32 {
        let images = self.images.borrow();
        let (Some(from), Some(to)) = (images.get(&source), images.get(&target)) else {
            return INVALID;
        };
        let (Some(from_layers), Some(to_layers)) =
            (from.layers_of(source_face, 0), to.layers_of(target_face, 0))
        else {
            return INVALID;
        };
        if from.samples != to.samples || from.aspect != to.aspect || from.extent != to.extent {
            return INVALID;
        }
        // Color formats copy by their texels' size; depth ones only alike.
        if from.aspect != vk::ImageAspectFlags::COLOR && from.format != to.format {
            return super::unsupported("multisample copies between depth formats", INVALID);
        }
        let region = vk::ImageCopy::default()
            .src_subresource(from_layers)
            .dst_subresource(to_layers)
            .extent(from.extent);
        let (from, to) = (from.image, to.image);
        drop(images);
        self.record(|device, commands| {
            // SAFETY: The buffer is recording and both images are live.
            unsafe {
                device.cmd_copy_image(
                    commands,
                    from,
                    vk::ImageLayout::GENERAL,
                    to,
                    vk::ImageLayout::GENERAL,
                    &[region],
                );
            }
        });
        0
    }

    fn resolve(
        &self,
        source: u32,
        source_face: u32,
        target: u32,
        target_face: u32,
        target_level: u32,
        format: u32,
    ) -> bool {
        let images = self.images.borrow();
        let (Some(from), Some(to)) = (images.get(&source), images.get(&target)) else {
            return false;
        };
        // D3D resolves through typed views, including linearizing sRGB
        // samples before averaging. The storage may itself be typeless.
        let storage = device_storage_format(format);
        let mut view = formats::color(storage);
        if format::srgb(format) {
            let Some(srgb) = formats::srgb(view) else {
                return false;
            };
            view = srgb;
        }
        if from.samples == vk::SampleCountFlags::TYPE_1
            || to.samples != vk::SampleCountFlags::TYPE_1
            || from.aspect != vk::ImageAspectFlags::COLOR
            || to.aspect != vk::ImageAspectFlags::COLOR
            || from.layers_of(source_face, 0).is_none()
            || to.layers_of(target_face, target_level).is_none()
            || from.level_extent(0) != to.level_extent(target_level)
            || !view_compatible(from.svga, storage)
            || !view_compatible(to.svga, storage)
            || !self.renders(view, vk::FormatFeatureFlags::COLOR_ATTACHMENT)
        {
            return false;
        }
        let (Some(source), Some(target)) = (
            self.view_as(from, source_face, 0, view),
            self.view_as(to, target_face, target_level, view),
        ) else {
            return false;
        };
        let mode = match formats::numeric(view) {
            Numeric::Float => vk::ResolveModeFlags::AVERAGE,
            Numeric::Signed | Numeric::Unsigned => vk::ResolveModeFlags::SAMPLE_ZERO,
        };
        let colors = [attachment(source)
            .resolve_mode(mode)
            .resolve_image_view(target)
            .resolve_image_layout(vk::ImageLayout::GENERAL)];
        let rendering = vk::RenderingInfo::default()
            .render_area(vk::Rect2D::default().extent(vk::Extent2D {
                width: from.extent.width,
                height: from.extent.height,
            }))
            .layer_count(1)
            .color_attachments(&colors);
        drop(images);
        self.record(|device, commands| {
            // SAFETY: Both views cover the render area and live until completion.
            unsafe {
                device.cmd_begin_rendering(commands, &rendering);
                device.cmd_end_rendering(commands);
            }
        });
        true
    }

    fn define(
        &self,
        slot: u32,
        width: u32,
        height: u32,
        format: u32,
        samples: u32,
        layers: u32,
    ) -> i32 {
        let Some((native, aspect)) = self.native(format) else {
            return INVALID;
        };
        if self.counts(format) & 1 << samples == 0 || layers == 0 {
            return INVALID;
        }
        let shape = Shape {
            layers,
            kind: if layers > 1 {
                TextureKind::Array
            } else {
                TextureKind::Flat
            },
            samples: vk::SampleCountFlags::from_raw(samples),
            ..Shape::flat(format, native, aspect, width, height)
        };
        self.realize(slot, shape)
    }

    /// Bit `n` for each sample count `n` the format renders at.
    fn counts(&self, format: u32) -> u32 {
        let Some((native, aspect)) = self.native(format) else {
            return 0;
        };
        let attachment = if aspect == vk::ImageAspectFlags::COLOR {
            ATTACHMENTS
        } else {
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
        };
        let counts = self
            .sample_counts(native, attachment)
            .unwrap_or_default()
            .as_raw();
        [2, 4, 8]
            .into_iter()
            .filter(|&n| counts & n != 0)
            .fold(0, |mask, n| mask | 1 << n)
    }

    /// Rows of samples, a D16 or D15S1 sample as its 16 bits rather than
    /// the state's word.
    fn transfer(
        &self,
        slot: u32,
        face: u32,
        row: u32,
        rows: u32,
        data: &mut [u8],
        upload: bool,
    ) -> i32 {
        let Some(svga) = self.images.borrow().get(&slot).map(|image| image.svga) else {
            return INVALID;
        };
        if !matches!(planes::storage_format(svga), 8 | 10) {
            return self.sample_state(slot, face, row, rows, data, upload);
        }
        let mut words: Vec<u8> = data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|half| [half[0], half[1], 0, 0])
            .collect();
        let result = self.sample_state(slot, face, row, rows, &mut words, upload);
        if result == 0 && !upload {
            for (half, word) in data
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(words.as_chunks::<4>().0)
            {
                *half = [word[0], word[1]];
            }
        }
        result
    }
}
