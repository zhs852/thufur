use super::pipelines::{PassLayout, module};
use super::{INVALID, RENDERER, Vulkan, error, formats, images::Image, images::Shape, unsupported};
use crate::backend::*;
use ash::vk;
use std::{collections::HashMap, ops::Range};
use thufur_shader::spirv;
use thufur_svga::{draw::TextureView, guest::device_storage_format, mips::TextureKind, pixels};

pub struct Blitter {
    layout: PassLayout,
    modules: [vk::ShaderModule; 2],
    built: HashMap<vk::Format, vk::Pipeline>,
}

impl Blitter {
    fn new(device: &ash::Device) -> Result<Self, vk::Result> {
        let layout = PassLayout::new(
            device,
            [spirv::BLIT_SOURCE],
            vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            vk::ShaderStageFlags::FRAGMENT,
            spirv::BLIT_CONSTANTS,
        )?;
        let vertex =
            module(device, &spirv::blit_vertex()).inspect_err(|_| layout.destroy(device))?;
        let fragment = module(device, &spirv::blit_fragment()).inspect_err(|_| {
            // SAFETY: No pipeline has been created with this module yet.
            unsafe { device.destroy_shader_module(vertex, None) };
            layout.destroy(device);
        })?;
        Ok(Self {
            layout,
            modules: [vertex, fragment],
            built: HashMap::new(),
        })
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        // SAFETY: The GPU is idle and nothing else holds these objects.
        unsafe {
            for (_, pipeline) in self.built.drain() {
                device.destroy_pipeline(pipeline, None);
            }
            for module in self.modules {
                device.destroy_shader_module(module, None);
            }
        }
        self.layout.destroy(device);
    }

    fn pipeline(
        &mut self,
        device: &ash::Device,
        format: vk::Format,
    ) -> Result<vk::Pipeline, vk::Result> {
        if let Some(&pipeline) = self.built.get(&format) {
            return Ok(pipeline);
        }
        let pipeline = fullscreen(
            device,
            self.layout.pipeline,
            self.modules,
            format,
            vk::SampleCountFlags::TYPE_1,
            None,
        )?;
        self.built.insert(format, pipeline);
        Ok(pipeline)
    }
}

pub(super) fn fullscreen(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    modules: [vk::ShaderModule; 2],
    format: vk::Format,
    samples: vk::SampleCountFlags,
    depth: Option<(vk::Format, &vk::PipelineDepthStencilStateCreateInfo<'_>)>,
) -> Result<vk::Pipeline, vk::Result> {
    let stages = [
        (vk::ShaderStageFlags::VERTEX, modules[0]),
        (vk::ShaderStageFlags::FRAGMENT, modules[1]),
    ]
    .map(|(stage, module)| {
        vk::PipelineShaderStageCreateInfo::default()
            .stage(stage)
            .module(module)
            .name(c"main")
    });
    let input = vk::PipelineVertexInputStateCreateInfo::default();
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .line_width(1.0);
    let multisample =
        vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(samples);
    let attachment = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let mut blend = vk::PipelineColorBlendStateCreateInfo::default();
    let formats = [format];
    let mut rendering = vk::PipelineRenderingCreateInfo::default();
    if let Some((stencil, _)) = depth {
        rendering = rendering
            .depth_attachment_format(format)
            .stencil_attachment_format(stencil);
    } else {
        blend = blend.attachments(&attachment);
        rendering = rendering.color_attachment_formats(&formats);
    }
    let states = [
        vk::DynamicState::VIEWPORT,
        vk::DynamicState::SCISSOR,
        vk::DynamicState::STENCIL_WRITE_MASK,
    ];
    let dynamic = if depth.is_some_and(|(_, state)| state.stencil_test_enable == vk::TRUE) {
        &states[..]
    } else {
        &states[..2]
    };
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(dynamic);
    let mut info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .push_next(&mut rendering);
    if let Some((_, depth)) = depth {
        info = info.depth_stencil_state(depth);
    }
    // SAFETY: The device, the modules and the create info are live.
    unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map(|pipelines| pipelines[0])
        .map_err(|(_, failure)| failure)
}

fn inside(rect: &ThufurBlitRect, extent: vk::Extent3D) -> bool {
    rect.width != 0
        && rect.height != 0
        && u64::from(rect.x) + u64::from(rect.width) <= u64::from(extent.width)
        && u64::from(rect.y) + u64::from(rect.height) <= u64::from(extent.height)
}

fn subresource(image: &Image, face: u32, level: u32) -> Option<(vk::ImageSubresourceLayers, i32)> {
    if image.kind == TextureKind::Volume {
        let depth = image.level_extent(level).depth;
        let layers = image.layers_of(0, level)?;
        return (face < depth).then_some((layers, face as i32));
    }
    Some((image.layers_of(face, level)?, 0))
}

fn offset(x: u32, y: u32, z: i32) -> vk::Offset3D {
    vk::Offset3D {
        x: x as i32,
        y: y as i32,
        z,
    }
}

impl Vulkan {
    fn features(&self, format: vk::Format) -> vk::FormatFeatureFlags {
        // SAFETY: `physical` is the instance's device.
        unsafe {
            self.context
                .instance
                .get_physical_device_format_properties(self.context.physical, format)
        }
        .optimal_tiling_features
    }

    fn copy_region(&self, source: &Image, target: &Image, region: vk::ImageCopy) {
        self.record(|device, commands| {
            // SAFETY: Both images outlive the copy and the regions do not overlap.
            unsafe {
                device.cmd_copy_image(
                    commands,
                    source.image,
                    vk::ImageLayout::GENERAL,
                    target.image,
                    vk::ImageLayout::GENERAL,
                    &[region],
                );
            }
        });
    }

    fn blit_rect(&self, b: &ThufurBlit) -> Result<(), i32> {
        if b.filter > 1 {
            return Err(INVALID);
        }
        let images = self.images.borrow();
        let (Some(src), Some(dst)) = (images.get(&b.source), images.get(&b.target)) else {
            return Err(INVALID);
        };
        let color = vk::ImageAspectFlags::COLOR;
        if src.aspect != color
            || dst.aspect != color
            || pixels::texel_type(src.svga) != 0
            || pixels::texel_type(dst.svga) != 0
        {
            return Err(INVALID);
        }
        let ((from, from_z), (to, to_z)) = (
            subresource(src, b.source_face, b.source_level).ok_or(INVALID)?,
            subresource(dst, b.target_face, b.target_level).ok_or(INVALID)?,
        );
        let (from_extent, to_extent) = (
            src.level_extent(b.source_level),
            dst.level_extent(b.target_level),
        );
        if !inside(&b.src, from_extent) || !inside(&b.dst, to_extent) {
            return Err(INVALID);
        }
        let single = vk::SampleCountFlags::TYPE_1;
        if src.samples != single || dst.samples != single {
            let whole = |r: &ThufurBlitRect, e: vk::Extent3D| {
                r.x == 0 && r.y == 0 && r.width == e.width && r.height == e.height
            };
            if src.samples == single
                || dst.samples != single
                || src.format != dst.format
                || b.filter != 0
                || !whole(&b.src, from_extent)
                || !whole(&b.dst, to_extent)
                || from_extent != to_extent
            {
                return Err(INVALID);
            }
            let format = src.svga;
            drop(images);
            let resolved = Multisample::resolve(
                self,
                b.source,
                b.source_face,
                b.target,
                b.target_face,
                b.target_level,
                format,
            );
            return if resolved { Ok(()) } else { Err(INVALID) };
        }
        let same = b.source == b.target
            && (b.source_face, b.source_level) == (b.target_face, b.target_level);
        let sized = b.src.width == b.dst.width && b.src.height == b.dst.height;
        if b.filter == 0 && src.format == dst.format && sized && !same {
            let region = vk::ImageCopy::default()
                .src_subresource(from)
                .src_offset(offset(b.src.x, b.src.y, from_z))
                .dst_subresource(to)
                .dst_offset(offset(b.dst.x, b.dst.y, to_z))
                .extent(vk::Extent3D {
                    width: b.src.width,
                    height: b.src.height,
                    depth: 1,
                });
            if formats::compressed(src.svga)
                && [b.src.x, b.src.y, b.dst.x, b.dst.y]
                    .iter()
                    .any(|v| v % 4 != 0)
            {
                return Err(INVALID);
            }
            self.copy_region(src, dst, region);
            return Ok(());
        }
        if src.kind == TextureKind::Volume || dst.kind == TextureKind::Volume {
            return Err(unsupported(
                "stretching or converting blits of volumes",
                INVALID,
            ));
        }
        if !self
            .features(dst.format)
            .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
            || !self
                .features(src.format)
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        {
            return Err(INVALID);
        }
        // A level both read and written is read from a copy of its rectangle.
        let snapshot = if same {
            let shape = Shape::flat(src.svga, src.format, color, b.src.width, b.src.height);
            let copy =
                Image::new(&self.context, &mut self.commands.borrow_mut(), shape).map_err(error)?;
            let region = vk::ImageCopy::default()
                .src_subresource(from)
                .src_offset(offset(b.src.x, b.src.y, 0))
                .dst_subresource(copy.layers_of(0, 0).ok_or(INVALID)?)
                .extent(copy.extent);
            self.copy_region(src, &copy, region);
            Some(copy)
        } else {
            None
        };
        let (input, level, face, rect) = match &snapshot {
            Some(copy) => (
                copy,
                0,
                0,
                ThufurBlitRect {
                    x: 0,
                    y: 0,
                    ..b.src
                },
            ),
            None => (src, b.source_level, b.source_face, b.src),
        };
        let drawn = self.draw_blit(input, level, face, rect, dst, b, [input.format, dst.format]);
        if let Some(copy) = snapshot {
            self.commands.borrow_mut().retire(copy);
        }
        drawn
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_blit(
        &self,
        input: &Image,
        level: u32,
        face: u32,
        rect: ThufurBlitRect,
        dst: &Image,
        b: &ThufurBlit,
        viewed: [vk::Format; 2],
    ) -> Result<(), i32> {
        let device = self.device();
        let state = draw::Sampler {
            min: 1 + b.filter,
            mag: 1 + b.filter,
            ..draw::Sampler::default()
        };
        let sampler = self.sampler(&state, 1, false, None)?;
        let alpha = if formats::opaque(input.svga) {
            vk::ComponentSwizzle::ONE
        } else {
            vk::ComponentSwizzle::IDENTITY
        };
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(input.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(viewed[0])
            .components(vk::ComponentMapping {
                a: alpha,
                ..Default::default()
            })
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: level,
                level_count: 1,
                base_array_layer: face,
                layer_count: 1,
            });
        // SAFETY: The image is live and the range lies inside it.
        let source = unsafe { device.create_image_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(source);
        let target = self
            .view_as(dst, b.target_face, b.target_level, viewed[1])
            .ok_or(RENDERER)?;
        let mut blitter = self.blitter.borrow_mut();
        if blitter.is_none() {
            *blitter = Some(Blitter::new(device).map_err(error)?);
        }
        let blitter = blitter.as_mut().unwrap();
        let pipeline = blitter.pipeline(device, viewed[1]).map_err(error)?;
        let (set_layout, layout) = (blitter.layout.set, blitter.layout.pipeline);
        let set = self
            .commands
            .borrow_mut()
            .descriptors(device, set_layout)
            .map_err(error)?;
        let image = [vk::DescriptorImageInfo {
            sampler,
            image_view: source,
            image_layout: vk::ImageLayout::GENERAL,
        }];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(spirv::BLIT_SOURCE)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&image);
        // SAFETY: The set is unused and the write's infos are live.
        unsafe { device.update_descriptor_sets(&[write], &[]) };
        let extent = input.level_extent(level);
        let constants: Vec<u8> = [
            rect.x as f32,
            rect.y as f32,
            rect.width as f32,
            rect.height as f32,
            b.dst.x as f32,
            b.dst.y as f32,
            b.dst.width as f32,
            b.dst.height as f32,
            1. / extent.width as f32,
            1. / extent.height as f32,
        ]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
        let area = dst.level_extent(b.target_level);
        let attachment = [vk::RenderingAttachmentInfo::default()
            .image_view(target)
            .image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let rendering = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: area.width,
                    height: area.height,
                },
            })
            .layer_count(1)
            .color_attachments(&attachment);
        let d = &b.dst;
        let viewport = vk::Viewport {
            x: d.x as f32,
            y: d.y as f32,
            width: d.width as f32,
            height: d.height as f32,
            min_depth: 0.,
            max_depth: 1.,
        };
        let scissor = vk::Rect2D {
            offset: vk::Offset2D {
                x: d.x as i32,
                y: d.y as i32,
            },
            extent: vk::Extent2D {
                width: d.width,
                height: d.height,
            },
        };
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the views, the set and the
            // pipeline live until it ran.
            unsafe {
                device.cmd_begin_rendering(commands, &rendering);
                device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &[set],
                    &[],
                );
                device.cmd_push_constants(
                    commands,
                    layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &constants,
                );
                device.cmd_set_viewport(commands, 0, &[viewport]);
                device.cmd_set_scissor(commands, 0, &[scissor]);
                device.cmd_draw(commands, 3, 1, 0, 0);
                device.cmd_end_rendering(commands);
            }
        });
        Ok(())
    }

    pub(super) fn generate_mips(&self, slot: u32, filter: u32) -> i32 {
        let images = self.images.borrow();
        let Some(image) = images.get(&slot) else {
            return INVALID;
        };
        if !(1..=2).contains(&filter)
            || image.aspect != vk::ImageAspectFlags::COLOR
            || image.levels < 2
        {
            return INVALID;
        }
        let filter = if filter == 2 {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };
        if !self.halve(image, 1..image.levels, 0..image.layers, filter) {
            return unsupported("mipmap generation for this format", INVALID);
        }
        0
    }

    /// Generates mips in the view's format so sRGB views filter linear values, matching D3D's GenerateMips.
    pub(super) fn generate_view_mips(&self, slot: u32, format: u32, range: TextureView) -> bool {
        let images = self.images.borrow();
        let Some(image) = images.get(&slot) else {
            return false;
        };
        if image.aspect != vk::ImageAspectFlags::COLOR
            || image.samples != vk::SampleCountFlags::TYPE_1
        {
            return false;
        }
        let mut viewed = match format {
            0 => image.format,
            format => formats::color(device_storage_format(format)),
        };
        if thufur_svga::format::srgb(format) {
            let Some(srgb) = formats::srgb(viewed) else {
                return unsupported("sRGB views of this format", false);
            };
            viewed = srgb;
        }
        let levels = range.first_level + 1..range.first_level + range.levels;
        if viewed == image.format {
            let layers = match image.kind {
                TextureKind::Volume => 0..image.layers,
                _ => range.first_layer..range.first_layer + range.layers,
            };
            return self.halve(image, levels, layers, vk::Filter::LINEAR)
                || unsupported("mipmap generation for this format", false);
        }
        if image.kind == TextureKind::Volume {
            // A 3D blit filters in all three axes but takes images, not
            // views. Stage only the selected mip chain in the view format.
            let first = range.first_level;
            let shape = Shape {
                svga: image.svga,
                format: viewed,
                aspect: image.aspect,
                kind: image.kind,
                extent: image.level_extent(first),
                levels: range.levels,
                layers: 1,
                samples: image.samples,
            };
            let Ok(copy) = Image::new(&self.context, &mut self.commands.borrow_mut(), shape) else {
                return false;
            };
            let layer = |mip_level| vk::ImageSubresourceLayers {
                aspect_mask: image.aspect,
                mip_level,
                base_array_layer: 0,
                layer_count: 1,
            };
            self.copy_region(
                image,
                &copy,
                vk::ImageCopy::default()
                    .src_subresource(layer(first))
                    .dst_subresource(layer(0))
                    .extent(copy.extent),
            );
            let generated = self.halve(&copy, 1..range.levels, 0..1, vk::Filter::LINEAR);
            if generated {
                for level in levels {
                    self.copy_region(
                        &copy,
                        image,
                        vk::ImageCopy::default()
                            .src_subresource(layer(level - first))
                            .dst_subresource(layer(level))
                            .extent(image.level_extent(level)),
                    );
                }
            }
            self.commands.borrow_mut().retire(copy);
            return generated;
        }
        let needed = vk::FormatFeatureFlags::COLOR_ATTACHMENT
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
        if !self.features(viewed).contains(needed)
            || !(self.features(image.format)).contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
        {
            return unsupported("mipmap generation for this format", false);
        }
        let whole = |extent: vk::Extent3D| ThufurBlitRect {
            x: 0,
            y: 0,
            width: extent.width,
            height: extent.height,
        };
        for layer in range.first_layer..range.first_layer + range.layers {
            for level in levels.clone() {
                let source = whole(image.level_extent(level - 1));
                let blit = ThufurBlit {
                    source: slot,
                    target: slot,
                    src: source,
                    dst: whole(image.level_extent(level)),
                    filter: 1,
                    source_level: level - 1,
                    target_level: level,
                    source_face: layer,
                    target_face: layer,
                };
                let drawn =
                    self.draw_blit(image, level - 1, layer, source, image, &blit, [viewed; 2]);
                if drawn.is_err() {
                    return false;
                }
            }
        }
        true
    }

    fn halve(
        &self,
        image: &Image,
        levels: Range<u32>,
        layers: Range<u32>,
        filter: vk::Filter,
    ) -> bool {
        let mut needed = vk::FormatFeatureFlags::BLIT_SRC | vk::FormatFeatureFlags::BLIT_DST;
        if filter == vk::Filter::LINEAR {
            needed |= vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
        }
        if !self.features(image.format).contains(needed) {
            return false;
        }
        let corner = |extent: vk::Extent3D| vk::Offset3D {
            x: extent.width as i32,
            y: extent.height as i32,
            z: extent.depth as i32,
        };
        let subresource = |level| vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: level,
            base_array_layer: layers.start,
            layer_count: layers.len() as u32,
        };
        let target = image.image;
        for level in levels {
            let region = vk::ImageBlit::default()
                .src_subresource(subresource(level - 1))
                .src_offsets([
                    vk::Offset3D::default(),
                    corner(image.level_extent(level - 1)),
                ])
                .dst_subresource(subresource(level))
                .dst_offsets([vk::Offset3D::default(), corner(image.level_extent(level))]);
            self.record(|device, commands| {
                // SAFETY: The buffer is recording; the levels differ.
                unsafe {
                    device.cmd_blit_image(
                        commands,
                        target,
                        vk::ImageLayout::GENERAL,
                        target,
                        vk::ImageLayout::GENERAL,
                        &[region],
                        filter,
                    );
                }
            });
        }
        true
    }
}

impl Blits for Vulkan {
    fn blit(&self, blit: &ThufurBlit) -> i32 {
        match self.blit_rect(blit) {
            Ok(()) => 0,
            Err(failure) => failure,
        }
    }
}
