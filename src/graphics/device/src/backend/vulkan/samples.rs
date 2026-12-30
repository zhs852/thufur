//! Vulkan cannot copy between buffers and multisample images, so sample
//! state is drawn to and from a single-sample spread image.
use super::{
    ALLOCATION, INVALID, RENDERER, Vulkan,
    blits::fullscreen,
    clears::sample_format,
    depth_state::{Depth, join, split},
    error,
    images::{Image, Shape, level_bytes},
    pipelines::{PassLayout, module},
    unsupported,
};
use ash::vk;
use std::collections::HashMap;
use thufur_shader::spirv::{self, Samples};
use thufur_svga::pixels::depth::planes;

/// The spread's texel for a depth sample: its float bits and stencil.
const DEPTH_SPREAD: vk::Format = vk::Format::R32G32_UINT;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    write: bool,
    kind: Samples,
    format: vk::Format,
    stencil: vk::Format,
    samples: vk::SampleCountFlags,
}

pub struct Resampler {
    layout: PassLayout,
    vertex: vk::ShaderModule,
    modules: HashMap<(bool, Samples), vk::ShaderModule>,
    built: HashMap<Key, vk::Pipeline>,
}

impl Resampler {
    fn new(device: &ash::Device) -> Result<Self, vk::Result> {
        let layout = PassLayout::new(
            device,
            [0, 1],
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::ShaderStageFlags::FRAGMENT,
            spirv::SAMPLE_CONSTANTS,
        )?;
        let vertex =
            module(device, &spirv::blit_vertex()).inspect_err(|_| layout.destroy(device))?;
        Ok(Self {
            layout,
            vertex,
            modules: HashMap::new(),
            built: HashMap::new(),
        })
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        // SAFETY: The GPU is idle and nothing else holds these objects.
        unsafe {
            for (_, pipeline) in self.built.drain() {
                device.destroy_pipeline(pipeline, None);
            }
            for (_, module) in self.modules.drain() {
                device.destroy_shader_module(module, None);
            }
            device.destroy_shader_module(self.vertex, None);
        }
        self.layout.destroy(device);
    }

    fn pipeline(&mut self, device: &ash::Device, key: Key) -> Result<vk::Pipeline, vk::Result> {
        if let Some(&pipeline) = self.built.get(&key) {
            return Ok(pipeline);
        }
        let fragment = match self.modules.get(&(key.write, key.kind)) {
            Some(&fragment) => fragment,
            None => {
                let words = if key.write {
                    spirv::sample_write(key.kind)
                } else {
                    spirv::sample_read(key.kind)
                };
                let fragment = module(device, &words)?;
                self.modules.insert((key.write, key.kind), fragment);
                fragment
            }
        };
        let colored = !key.write || matches!(key.kind, Samples::Color | Samples::Alpha);
        let stencil = vk::StencilOpState {
            fail_op: vk::StencilOp::KEEP,
            pass_op: vk::StencilOp::REPLACE,
            depth_fail_op: vk::StencilOp::KEEP,
            compare_op: vk::CompareOp::ALWAYS,
            compare_mask: 0xff,
            write_mask: 0,
            reference: 0xff,
        };
        let depth = vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(key.kind == Samples::Depth)
            .depth_write_enable(key.kind == Samples::Depth)
            .depth_compare_op(vk::CompareOp::ALWAYS)
            .stencil_test_enable(key.kind == Samples::Stencil)
            .front(stencil)
            .back(stencil);
        let pipeline = fullscreen(
            device,
            self.layout.pipeline,
            [self.vertex, fragment],
            key.format,
            key.samples,
            (!colored).then_some((key.stencil, &depth)),
        )?;
        self.built.insert(key, pipeline);
        Ok(pipeline)
    }
}

#[derive(Clone, Copy)]
enum Held {
    Color(usize),
    /// The device's depth texels of `storage` format, `raw` bytes each,
    /// widened to 32-bit words when `words`.
    Depth {
        storage: u32,
        raw: usize,
        words: bool,
    },
}

impl Held {
    fn of(image: &Image) -> Option<Self> {
        if image.aspect == vk::ImageAspectFlags::COLOR {
            let one = vk::Extent3D {
                width: 1,
                height: 1,
                depth: 1,
            };
            return level_bytes(image.svga, one).map(Self::Color);
        }
        let storage = planes::storage_format(image.svga);
        let raw = planes::unit(image.svga) as usize;
        (raw != 0).then_some(Self::Depth {
            storage,
            raw,
            words: matches!(storage, 8 | 10),
        })
    }

    fn unit(self) -> usize {
        match self {
            Self::Color(unit) => unit,
            Self::Depth { raw, words, .. } => {
                if words {
                    4
                } else {
                    raw
                }
            }
        }
    }

    fn spread(self, format: vk::Format) -> Option<(vk::Format, usize)> {
        match self {
            Self::Color(unit) => sample_format(format, unit).map(|format| (format, unit)),
            Self::Depth { .. } => Some((DEPTH_SPREAD, 8)),
        }
    }

    fn spread_texel(self, state: &[u8], texel: &mut [u8]) -> bool {
        let Self::Depth {
            storage,
            raw,
            words,
        } = self
        else {
            texel.copy_from_slice(state);
            return true;
        };
        if words && state[2..4] != [0, 0] {
            return false;
        }
        let mut bytes = [0; 8];
        bytes[..raw].copy_from_slice(&state[..raw]);
        let (depth, stencil) = split(storage, &bytes);
        texel[..4].copy_from_slice(&depth.float().to_bits().to_le_bytes());
        texel[4..].copy_from_slice(&u32::from(stencil).to_le_bytes());
        true
    }

    fn state_sample(self, texel: &[u8], state: &mut [u8]) {
        let Self::Depth { storage, raw, .. } = self else {
            state.copy_from_slice(texel);
            return;
        };
        let word = |at: usize| u32::from_le_bytes(texel[at..at + 4].try_into().unwrap());
        let mut bytes = [0; 8];
        join(
            storage,
            Depth::Float(f32::from_bits(word(0))),
            word(4) as u8,
            &mut bytes,
        );
        state.fill(0);
        state[..raw].copy_from_slice(&bytes[..raw]);
    }
}

impl Vulkan {
    pub(super) fn sample_state(
        &self,
        slot: u32,
        layer: u32,
        first: u32,
        rows: u32,
        data: &mut [u8],
        writing: bool,
    ) -> i32 {
        let images = self.images.borrow();
        let Some(image) = images.get(&slot) else {
            return INVALID;
        };
        let height = image.extent.height;
        let Some(held) = Held::of(image) else {
            return INVALID;
        };
        let samples = image.samples.as_raw() as usize;
        let width = image.extent.width as usize;
        if samples <= 1
            || layer >= image.layers
            || rows == 0
            || first >= height
            || rows > height - first
            || data.len() != width * rows as usize * samples * held.unit()
        {
            return INVALID;
        }
        let Some((spread, spread_unit)) = held.spread(image.format) else {
            return INVALID;
        };
        let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::COLOR_ATTACHMENT;
        if matches!(held, Held::Color(_)) && !self.supports_samples(spread, image.samples, usage) {
            return unsupported("multisample state of this format", INVALID);
        }
        let batch = (self.context.limits.max_image_dimension2_d as usize / samples).max(1) as u32;
        let row_bytes = width * samples * held.unit();
        let mut at = 0;
        while at < rows {
            let count = batch.min(rows - at);
            let part = &mut data[at as usize * row_bytes..(at + count) as usize * row_bytes];
            let result = self.sample_run(
                image,
                Run {
                    layer,
                    first: first + at,
                    rows: count,
                    held,
                    spread,
                    spread_unit,
                },
                part,
                writing,
            );
            if result != 0 {
                return result;
            }
            at += count;
        }
        0
    }

    fn sample_run(&self, image: &Image, run: Run, data: &mut [u8], writing: bool) -> i32 {
        let samples = image.samples.as_raw() as usize;
        let width = image.extent.width as usize;
        let rows = run.rows as usize;
        let shape = Shape::flat(
            image.svga,
            run.spread,
            vk::ImageAspectFlags::COLOR,
            image.extent.width,
            run.rows * samples as u32,
        );
        let spread = match Image::new(&self.context, &mut self.commands.borrow_mut(), shape) {
            Ok(spread) => spread,
            Err(failure) => return error(failure),
        };
        let bytes = width * rows * samples * run.spread_unit;
        let Some(mut staging) = self.staging(bytes) else {
            self.commands.borrow_mut().retire(spread);
            return ALLOCATION;
        };
        let unit = run.held.unit();
        // Sample s of the state's pixel (x, r) is the spread's (x, r × samples + s).
        let places = || {
            (0..rows).flat_map(|r| {
                (0..width).flat_map(move |x| {
                    (0..samples).map(move |s| {
                        ((r * width + x) * samples + s, (r * samples + s) * width + x)
                    })
                })
            })
        };
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(spread.extent);
        let (spread_image, buffer) = (spread.image, staging.buffer);
        if writing {
            let texels = staging.bytes_mut();
            for (state, texel) in places() {
                let texel = &mut texels[texel * run.spread_unit..(texel + 1) * run.spread_unit];
                if !run
                    .held
                    .spread_texel(&data[state * unit..(state + 1) * unit], texel)
                {
                    staging.free(self.device());
                    self.commands.borrow_mut().retire(spread);
                    return INVALID;
                }
            }
            self.record(|device, commands| {
                // SAFETY: The buffer is recording; the staging and the
                // spread outlive the copy.
                unsafe {
                    device.cmd_copy_buffer_to_image(
                        commands,
                        buffer,
                        spread_image,
                        vk::ImageLayout::GENERAL,
                        &[region],
                    );
                }
            });
        }
        let drawn = self.draw_samples(image, &spread, &run, writing);
        let mut commands = self.commands.borrow_mut();
        if writing || drawn.is_err() {
            commands.retire(staging);
            commands.retire(spread);
            return drawn.err().unwrap_or(0);
        }
        drop(commands);
        self.record(|device, commands| {
            // SAFETY: As for the write's copy.
            unsafe {
                device.cmd_copy_image_to_buffer(
                    commands,
                    spread_image,
                    vk::ImageLayout::GENERAL,
                    buffer,
                    &[region],
                );
            }
        });
        let read = self.flush();
        if read {
            let texels = staging.bytes();
            for (state, texel) in places() {
                run.held.state_sample(
                    &texels[texel * run.spread_unit..(texel + 1) * run.spread_unit],
                    &mut data[state * unit..(state + 1) * unit],
                );
            }
        }
        staging.free(self.device());
        spread.free(self.device());
        if read { 0 } else { RENDERER }
    }

    fn sample_source(
        &self,
        image: &Image,
        layer: u32,
        format: vk::Format,
        aspect: vk::ImageAspectFlags,
    ) -> Result<vk::ImageView, i32> {
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(image.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: layer,
                layer_count: 1,
            });
        // SAFETY: The image is live and the range lies inside it.
        let view = unsafe { self.device().create_image_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    fn draw_samples(
        &self,
        image: &Image,
        spread: &Image,
        run: &Run,
        writing: bool,
    ) -> Result<(), i32> {
        let device = self.device();
        let samples = image.samples.as_raw();
        let stenciled = image.aspect.contains(vk::ImageAspectFlags::STENCIL);
        let color = image.aspect == vk::ImageAspectFlags::COLOR;
        let mut sources = Vec::new();
        if writing {
            sources.push(self.sample_source(spread, 0, run.spread, vk::ImageAspectFlags::COLOR)?);
        } else if color {
            sources.push(self.sample_source(
                image,
                run.layer,
                run.spread,
                vk::ImageAspectFlags::COLOR,
            )?);
        } else {
            sources.push(self.sample_source(
                image,
                run.layer,
                image.format,
                vk::ImageAspectFlags::DEPTH,
            )?);
            if stenciled {
                sources.push(self.sample_source(
                    image,
                    run.layer,
                    image.format,
                    vk::ImageAspectFlags::STENCIL,
                )?);
            }
        }
        let target = if writing && color {
            self.view_as(image, run.layer, 0, run.spread)
        } else if writing {
            self.view(image, run.layer, 0)
        } else {
            self.view(spread, 0, 0)
        }
        .ok_or(RENDERER)?;
        let mut resampler = self.resampler.borrow_mut();
        if resampler.is_none() {
            *resampler = Some(Resampler::new(device).map_err(error)?);
        }
        let resampler = resampler.as_mut().unwrap();
        let kinds: &[Samples] = match (color, writing, stenciled) {
            (true, ..) if run.spread == vk::Format::A8_UNORM_KHR => &[Samples::Alpha],
            (true, ..) => &[Samples::Color],
            (false, false, false) => &[Samples::Depth],
            (false, false, true) => &[Samples::Stencil],
            (false, true, false) => &[Samples::Depth],
            (false, true, true) => &[Samples::Depth, Samples::Stencil],
        };
        let (format, stencil) = match (color, writing) {
            (true, _) | (false, false) => (run.spread, vk::Format::UNDEFINED),
            (false, true) => (
                image.format,
                if stenciled {
                    image.format
                } else {
                    vk::Format::UNDEFINED
                },
            ),
        };
        let mut pipelines = Vec::new();
        for &kind in kinds {
            let key = Key {
                write: writing,
                kind,
                format,
                stencil,
                samples: if writing {
                    image.samples
                } else {
                    vk::SampleCountFlags::TYPE_1
                },
            };
            pipelines.push((kind, resampler.pipeline(device, key).map_err(error)?));
        }
        let layout = resampler.layout.pipeline;
        let set = self
            .commands
            .borrow_mut()
            .descriptors(device, resampler.layout.set)
            .map_err(error)?;
        let infos: Vec<_> = sources
            .iter()
            .map(|&view| {
                [vk::DescriptorImageInfo {
                    sampler: vk::Sampler::null(),
                    image_view: view,
                    image_layout: vk::ImageLayout::GENERAL,
                }]
            })
            .collect();
        let writes: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(binding, info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding as u32)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(info)
            })
            .collect();
        // SAFETY: The set is unused and the writes' infos are live.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
        let (area, viewport) = if writing {
            let area = vk::Rect2D {
                offset: vk::Offset2D {
                    x: 0,
                    y: run.first as i32,
                },
                extent: vk::Extent2D {
                    width: image.extent.width,
                    height: run.rows,
                },
            };
            (area, image.extent)
        } else {
            let extent = vk::Extent2D {
                width: spread.extent.width,
                height: spread.extent.height,
            };
            (
                vk::Rect2D {
                    offset: vk::Offset2D::default(),
                    extent,
                },
                spread.extent,
            )
        };
        let viewport = vk::Viewport {
            x: 0.,
            y: 0.,
            width: viewport.width as f32,
            height: viewport.height as f32,
            min_depth: 0.,
            max_depth: 1.,
        };
        let attachment = [vk::RenderingAttachmentInfo::default()
            .image_view(target)
            .image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let mut rendering = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1);
        rendering = if color || !writing {
            rendering.color_attachments(&attachment)
        } else if stenciled {
            rendering
                .depth_attachment(&attachment[0])
                .stencil_attachment(&attachment[0])
        } else {
            rendering.depth_attachment(&attachment[0])
        };
        let clear = [vk::ClearAttachment {
            aspect_mask: vk::ImageAspectFlags::STENCIL,
            color_attachment: 0,
            clear_value: vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue::default(),
            },
        }];
        let cleared = [vk::ClearRect {
            rect: area,
            base_array_layer: 0,
            layer_count: 1,
        }];
        let push = |device: &ash::Device, commands, sample: u32, bit: u32| {
            let constants: Vec<u8> = [samples, run.first, sample, bit]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            // SAFETY: The buffer is recording inside the pass.
            unsafe {
                device.cmd_push_constants(
                    commands,
                    layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &constants,
                );
            }
        };
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the views, the set and the
            // pipelines live until it ran.
            unsafe {
                device.cmd_begin_rendering(commands, &rendering);
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &[set],
                    &[],
                );
                device.cmd_set_viewport(commands, 0, &[viewport]);
                device.cmd_set_scissor(commands, 0, &[area]);
                for &(kind, pipeline) in &pipelines {
                    device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    if !writing {
                        push(device, commands, 0, 0);
                        device.cmd_draw(commands, 3, 1, 0, 0);
                        continue;
                    }
                    // Each bit is set on its own, for no reference can vary
                    // by sample without exporting it from the shader.
                    let bits = if kind == Samples::Stencil {
                        device.cmd_clear_attachments(commands, &clear, &cleared);
                        0..8
                    } else {
                        0..1
                    };
                    for sample in 0..samples {
                        for bit in bits.clone() {
                            if kind == Samples::Stencil {
                                device.cmd_set_stencil_write_mask(
                                    commands,
                                    vk::StencilFaceFlags::FRONT_AND_BACK,
                                    1 << bit,
                                );
                            }
                            push(device, commands, sample, bit);
                            device.cmd_draw(commands, 3, 1, 0, 0);
                        }
                    }
                }
                device.cmd_end_rendering(commands);
            }
        });
        Ok(())
    }
}

struct Run {
    layer: u32,
    first: u32,
    rows: u32,
    held: Held,
    spread: vk::Format,
    spread_unit: usize,
}
