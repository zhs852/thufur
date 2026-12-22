//! Clears of color targets and a depth-stencil attachment, by rectangles,
//! inside a render pass over them.
use super::{Vulkan, images::Image, unsupported};
use crate::backend::*;
use ash::vk;

const COLOR: u32 = 1;
const DEPTH: u32 = 2;
const STENCIL: u32 = 4;

/// SVGA3D_ALPHA8, which has no color to encode.
const ALPHA8: u32 = 32;

impl Vulkan {
    /// A 2D view of one face's level, kept until the commands using it ran.
    pub(super) fn view(&self, image: &Image, face: u32, level: u32) -> Option<vk::ImageView> {
        self.view_as(image, face, level, image.format)
    }

    /// `view`, in `format`, which the image's own must be compatible with.
    pub(super) fn view_as(
        &self,
        image: &Image,
        face: u32,
        level: u32,
        format: vk::Format,
    ) -> Option<vk::ImageView> {
        if image.kind == thufur_svga::mips::TextureKind::Volume {
            return None;
        }
        let range = vk::ImageSubresourceRange {
            aspect_mask: image.aspect,
            base_mip_level: level,
            level_count: 1,
            base_array_layer: face,
            layer_count: 1,
        };
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(image.attachment());
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(image.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(range);
        // SAFETY: The image is live and the range lies inside it.
        let view = unsafe { self.device().create_image_view(&info, None) }.ok()?;
        self.commands.borrow_mut().retire(view);
        Some(view)
    }
}

/// A view that round-trips all bits of a sample. A8 is in a format
/// compatibility class of its own, so it must use normalized alpha.
pub(super) fn sample_format(format: vk::Format, unit: usize) -> Option<vk::Format> {
    Some(match unit {
        1 if format == vk::Format::A8_UNORM_KHR => format,
        1 => vk::Format::R8_UINT,
        2 => vk::Format::R16_UINT,
        4 => vk::Format::R32_UINT,
        8 => vk::Format::R32G32_UINT,
        16 => vk::Format::R32G32B32A32_UINT,
        _ => return None,
    })
}

impl Vulkan {
    /// Whether images of `format` with `usage` may have `samples`.
    pub(super) fn supports_samples(
        &self,
        format: vk::Format,
        samples: vk::SampleCountFlags,
        usage: vk::ImageUsageFlags,
    ) -> bool {
        // SAFETY: `physical` is the instance's device.
        unsafe {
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
        }
        .is_ok_and(|p| p.sample_counts.contains(samples))
    }

    /// Copies `pixel` over the rectangles of `count` layers from `first` of
    /// a multisample image, which copies from buffers cannot write: through
    /// a matching view, a clear writes every sample
    /// exactly the pixel's bits.
    pub(super) fn clear_samples(
        &self,
        image: &Image,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool {
        let Some(format) = sample_format(image.format, pixel.len()) else {
            return false;
        };
        let mut words = [0u32; 4];
        match pixel {
            [byte] => words[0] = u32::from(*byte),
            [low, high] => words[0] = u32::from(u16::from_le_bytes([*low, *high])),
            _ => {
                for (word, bytes) in words.iter_mut().zip(pixel.as_chunks::<4>().0) {
                    *word = u32::from_le_bytes(*bytes);
                }
            }
        }
        if !self.supports_samples(format, image.samples, vk::ImageUsageFlags::COLOR_ATTACHMENT) {
            return unsupported("clears of this multisample format", false);
        }
        let mut usage =
            vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::COLOR_ATTACHMENT);
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(image.image)
            .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: first,
                layer_count: count,
            });
        // SAFETY: The image is live and the range lies inside it.
        let Ok(view) = (unsafe { self.device().create_image_view(&info, None) }) else {
            return false;
        };
        self.commands.borrow_mut().retire(view);
        let extent = vk::Extent2D {
            width: image.extent.width,
            height: image.extent.height,
        };
        let cleared: Vec<_> = rectangles
            .iter()
            .filter_map(|r| {
                let width = r.width.min(extent.width.saturating_sub(r.x));
                let height = r.height.min(extent.height.saturating_sub(r.y));
                (width != 0 && height != 0).then_some(vk::ClearRect {
                    rect: vk::Rect2D {
                        offset: vk::Offset2D {
                            x: r.x as i32,
                            y: r.y as i32,
                        },
                        extent: vk::Extent2D { width, height },
                    },
                    base_array_layer: 0,
                    layer_count: count,
                })
            })
            .collect();
        if cleared.is_empty() {
            return true;
        }
        let attachment = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let rendering = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent,
            })
            .layer_count(count)
            .color_attachments(&attachment);
        let clear = [vk::ClearAttachment {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            color_attachment: 0,
            clear_value: vk::ClearValue {
                color: if format == vk::Format::A8_UNORM_KHR {
                    vk::ClearColorValue {
                        float32: [0., 0., 0., f32::from(pixel[0]) / 255.],
                    }
                } else {
                    vk::ClearColorValue { uint32: words }
                },
            },
        }];
        self.record(|device, commands| {
            // SAFETY: The buffer is recording and the view lives until it ran.
            unsafe {
                device.cmd_begin_rendering(commands, &rendering);
                device.cmd_clear_attachments(commands, &clear, &cleared);
                device.cmd_end_rendering(commands);
            }
        });
        true
    }

    /// Clears each bound color target, the first with the depth and
    /// stencil, or the depth and stencil alone when none is bound.
    pub(super) fn clear_targets(&self, group: &ThufurTargetClear) -> bool {
        let views = &group.colors;
        if !thufur_svga::targets::valid(views)
            || views.iter().any(|v| v.view_format != 0 || v.layers > 1)
        {
            return false;
        }
        let mut plans = Vec::new();
        for view in views.iter().filter(|v| v.surface != u32::MAX) {
            if !view.buffer.is_null() {
                return super::unsupported("buffer target clears", false);
            }
            if group.input.flags & COLOR == 0 {
                break;
            }
            let Some(image) = self
                .images
                .borrow()
                .get(&view.surface)
                .map(|i| (i.aspect, i.svga))
            else {
                return false;
            };
            if image.0 != vk::ImageAspectFlags::COLOR {
                return false;
            }
            let mut plan = group.input;
            plan.color = view.surface;
            plan.color_face = view.face;
            plan.color_level = view.level;
            plan.color_srgb &= u32::from(image.1 != ALPHA8);
            if !plans.is_empty() {
                plan.flags &= COLOR;
            }
            plans.push(plan);
        }
        if plans.is_empty() {
            if group.input.flags & COLOR != 0 {
                return false;
            }
            let mut plan = group.input;
            plan.color = u32::MAX;
            plan.color_srgb = 0;
            plans.push(plan);
        }
        plans.iter().all(|plan| DepthStencil::clear(self, plan))
    }
}

impl DepthStencil for Vulkan {
    fn define(&self, slot: u32, width: u32, height: u32) -> i32 {
        let Some((native, aspect)) = self.native(9) else {
            return super::INVALID;
        };
        self.realize(
            slot,
            super::images::Shape::flat(9, native, aspect, width, height),
        )
    }

    fn clear(&self, clear: &ThufurDepthStencilClear) -> bool {
        let rectangles = if clear.rectangle_count == 0 {
            &[][..]
        } else if clear.rectangles.is_null() {
            return false;
        } else {
            // SAFETY: The record's rectangles live through the call.
            unsafe { std::slice::from_raw_parts(clear.rectangles, clear.rectangle_count as usize) }
        };
        let images = self.images.borrow();
        let color = (clear.flags & COLOR != 0)
            .then(|| {
                let image = images.get(&clear.color)?;
                (image.aspect == vk::ImageAspectFlags::COLOR).then_some(())?;
                let view = self.view(image, clear.color_face, clear.color_level)?;
                Some((view, image.level_extent(clear.color_level)))
            })
            .map_or(Some(None), |color| color.map(Some));
        let depth_aspects = [
            (DEPTH, vk::ImageAspectFlags::DEPTH),
            (STENCIL, vk::ImageAspectFlags::STENCIL),
        ]
        .into_iter()
        .filter(|&(flag, _)| clear.flags & flag != 0)
        .fold(vk::ImageAspectFlags::empty(), |aspects, (_, aspect)| {
            aspects | aspect
        });
        let depth = (!depth_aspects.is_empty())
            .then(|| {
                let image = images.get(&clear.attachment)?;
                image.aspect.contains(depth_aspects).then_some(())?;
                let view = self.view(image, clear.depth_face, clear.depth_level)?;
                Some((view, image.aspect, image.level_extent(clear.depth_level)))
            })
            .map_or(Some(None), |depth| depth.map(Some));
        let (Some(color), Some(depth)) = (color, depth) else {
            return false;
        };
        if color.is_none() && depth.is_none() || clear.flags & !(COLOR | DEPTH | STENCIL) != 0 {
            return false;
        }
        let extent = [
            color.map(|(_, extent)| extent),
            depth.map(|(.., extent)| extent),
        ]
        .into_iter()
        .flatten()
        .reduce(|a, b| vk::Extent3D {
            width: a.width.min(b.width),
            height: a.height.min(b.height),
            depth: 1,
        })
        .expect("an attachment");
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: vk::Extent2D {
                width: extent.width,
                height: extent.height,
            },
        };
        let rects: Vec<vk::ClearRect> = if rectangles.is_empty() {
            vec![vk::ClearRect {
                rect: area,
                base_array_layer: 0,
                layer_count: 1,
            }]
        } else {
            rectangles
                .iter()
                .filter_map(|rect| {
                    let width = rect.width.min(extent.width.checked_sub(rect.x)?);
                    let height = rect.height.min(extent.height.checked_sub(rect.y)?);
                    (width != 0 && height != 0).then_some(vk::ClearRect {
                        rect: vk::Rect2D {
                            offset: vk::Offset2D {
                                x: rect.x as i32,
                                y: rect.y as i32,
                            },
                            extent: vk::Extent2D { width, height },
                        },
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                })
                .collect()
        };
        drop(images);
        if rects.is_empty() {
            return true;
        }
        let colors: Vec<_> = color
            .iter()
            .map(|&(view, _)| {
                vk::RenderingAttachmentInfo::default()
                    .image_view(view)
                    .image_layout(vk::ImageLayout::GENERAL)
                    .load_op(vk::AttachmentLoadOp::LOAD)
                    .store_op(vk::AttachmentStoreOp::STORE)
            })
            .collect();
        let depth_attachment = depth.map(|(view, ..)| {
            vk::RenderingAttachmentInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE)
        });
        let mut rendering = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&colors);
        let stencil =
            depth.is_some_and(|(_, aspect, _)| aspect.contains(vk::ImageAspectFlags::STENCIL));
        if let Some(attachment) = &depth_attachment {
            rendering = rendering.depth_attachment(attachment);
            if stencil {
                rendering = rendering.stencil_attachment(attachment);
            }
        }
        let mut attachments = Vec::new();
        if color.is_some() {
            attachments.push(vk::ClearAttachment {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                color_attachment: 0,
                clear_value: vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: thufur_svga::pixels::clear_color(
                            clear.argb,
                            clear.color_srgb != 0,
                        ),
                    },
                },
            });
        }
        if depth.is_some() {
            attachments.push(vk::ClearAttachment {
                aspect_mask: depth_aspects,
                color_attachment: 0,
                clear_value: vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue {
                        depth: clear.depth,
                        stencil: clear.stencil,
                    },
                },
            });
        }
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the views outlive the pass.
            unsafe {
                device.cmd_begin_rendering(commands, &rendering);
                device.cmd_clear_attachments(commands, &attachments, &rects);
                device.cmd_end_rendering(commands);
            }
        });
        true
    }
}

impl Targets for Vulkan {
    fn clear_buffer(
        &self,
        buffer: Handle,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool {
        self.clear_row(buffer, first, count, pixel, rectangles)
    }

    fn clear_group(&self, group: &ThufurTargetClear) -> bool {
        self.clear_targets(group)
    }

    fn maximum(&self) -> u32 {
        self.context
            .limits
            .max_color_attachments
            .min(THUFUR_COLOR_TARGETS)
    }

    /// Stipples would need a strip's records drawn as one strip, whose
    /// counter Vulkan keeps; guests draw them themselves.
    fn lines(&self) -> Lines {
        let features = &self.context.features;
        Lines {
            smooth: features.smooth_lines,
            stippled: false,
            widths: [features.line_width; 2],
        }
    }
}
