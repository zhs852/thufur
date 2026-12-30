use super::{
    Vulkan,
    images::{Image, Shape, block},
};
use crate::backend::*;
use ash::vk;
use thufur_svga::mips::TextureKind;

impl Vulkan {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn placed_shape(
        &self,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> Option<Shape> {
        let kind = TextureKind::try_from(kind).ok()?;
        let largest = width.max(height).max(if kind == TextureKind::Volume {
            depth
        } else {
            1
        });
        let samples = samples.max(1);
        let counts = match samples {
            1 => vk::SampleCountFlags::TYPE_1,
            2 => vk::SampleCountFlags::TYPE_2,
            4 => vk::SampleCountFlags::TYPE_4,
            8 => vk::SampleCountFlags::TYPE_8,
            _ => return None,
        };
        if width == 0
            || height == 0
            || depth == 0
            || width > 16384
            || height > 16384
            || depth > 2048
            || mips == 0
            || mips > 32 - largest.leading_zeros()
            || (samples > 1
                && (mips != 1 || matches!(kind, TextureKind::Cube | TextureKind::Volume)))
        {
            return None;
        }
        let (native, aspect) = self.native(format)?;
        let (extent_depth, layers) = match kind {
            TextureKind::Volume => (depth, 1),
            TextureKind::Cube => (1, 6 * depth),
            TextureKind::Array => (1, depth),
            TextureKind::Flat => (1, 1),
        };
        Some(Shape {
            svga: format,
            format: native,
            aspect,
            kind,
            extent: vk::Extent3D {
                width,
                height,
                depth: extent_depth,
            },
            levels: mips,
            layers,
            samples: counts,
        })
    }

    pub(super) fn place_image(
        &self,
        slot: u32,
        shape: Shape,
        memory: (vk::DeviceMemory, u32),
        offset: u64,
    ) -> R {
        let image = Image::placed(
            &self.context,
            &mut self.commands.borrow_mut(),
            shape,
            memory,
            offset,
            self.segment_handles(),
        )
        .map_err(|_| c"no placed image")?;
        self.store(slot, image);
        Ok(())
    }

    pub(super) fn space_copy_buffer(&self, space: Handle, to: u64, from: u64, bytes: u64) -> R {
        if bytes == 0 {
            return Ok(());
        }
        let (target, at) = self.space_range(space, to, bytes).ok_or(c"copy target")?;
        let (source, from) = self.space_range(space, from, bytes).ok_or(c"copy source")?;
        let region = [vk::BufferCopy::default()
            .src_offset(from)
            .dst_offset(at)
            .size(bytes)];
        self.record(|device, commands| {
            // SAFETY: The buffer is recording and the windows are live.
            unsafe { device.cmd_copy_buffer(commands, source, target, &region) };
        });
        Ok(())
    }

    pub(super) fn space_fill(
        &self,
        space: Handle,
        va: u64,
        bytes: u64,
        pattern: &[u8],
        unit: u32,
    ) -> R {
        let unit = unit as usize;
        if bytes == 0
            || unit == 0
            || unit > 16
            || pattern.len() < unit
            || !bytes.is_multiple_of(unit as u64)
        {
            return Err(c"fill");
        }
        let (target, at) = self.space_range(space, va, bytes).ok_or(c"fill target")?;
        let mut source = self
            .staging(usize::try_from(bytes).map_err(|_| c"fill size")?)
            .ok_or(c"no memory")?;
        for chunk in source.bytes_mut().chunks_mut(unit) {
            chunk.copy_from_slice(&pattern[..unit]);
        }
        let region = [vk::BufferCopy::default().dst_offset(at).size(bytes)];
        let buffer = source.buffer;
        self.record(|device, commands| {
            // SAFETY: As in `space_copy_buffer`; the staging is retired
            // after the copy.
            unsafe { device.cmd_copy_buffer(commands, buffer, target, &region) };
        });
        self.commands.borrow_mut().retire(source);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn space_copy_image(
        &self,
        space: Handle,
        slot: u32,
        plane: u32,
        face: u32,
        mip: u32,
        region: &[u32; 6],
        va: u64,
        row: u32,
        image: u32,
        to_image: bool,
    ) -> R {
        let &[x, y, z, width, height, depth] = region;
        let images = self.images.borrow();
        let surface = images.get(&slot).ok_or(c"no surface")?;
        let mut layers = surface.layers_of(face, mip).ok_or(c"copy subresource")?;
        let color = surface.aspect == vk::ImageAspectFlags::COLOR;
        let (aspect, side, unit) = if color && plane == 0 {
            let (side, unit) = block(surface.svga).ok_or(c"copy format")?;
            (vk::ImageAspectFlags::COLOR, side, unit)
        } else if !color && plane == 0 {
            (vk::ImageAspectFlags::DEPTH, 1, depth_unit(surface.format))
        } else if plane == 1 && surface.aspect.contains(vk::ImageAspectFlags::STENCIL) {
            (vk::ImageAspectFlags::STENCIL, 1, 1)
        } else {
            return Err(c"copy plane");
        };
        layers.aspect_mask = aspect;
        let extent = surface.level_extent(mip);
        if surface.samples != vk::SampleCountFlags::TYPE_1
            || depth == 0
            || z.checked_add(depth).is_none_or(|end| end > extent.depth)
        {
            return Err(c"copy region");
        }
        let width = super::regions::span(x, width, extent.width, side).ok_or(c"copy width")?;
        let height = super::regions::span(y, height, extent.height, side).ok_or(c"copy height")?;
        let rows = height.div_ceil(side);
        let line = width.div_ceil(side) * unit;
        if row < line
            || row > i32::MAX as u32
            || !row.is_multiple_of(unit)
            || ((depth > 1 || image != 0) && (image / row < rows || !image.is_multiple_of(row)))
        {
            return Err(c"copy pitch");
        }
        let bytes = u64::from(depth - 1) * u64::from(image)
            + u64::from(rows - 1) * u64::from(row)
            + u64::from(line);
        let (buffer, at) = self.space_range(space, va, bytes).ok_or(c"copy VA")?;
        if !at.is_multiple_of(u64::from(unit)) {
            return Err(c"copy alignment");
        }
        let copy = vk::BufferImageCopy::default()
            .buffer_offset(at)
            .buffer_row_length(row / unit * side)
            .buffer_image_height((image / row) * side)
            .image_subresource(layers)
            .image_offset(vk::Offset3D {
                x: x as i32,
                y: y as i32,
                z: z as i32,
            })
            .image_extent(vk::Extent3D {
                width,
                height,
                depth,
            });
        let target = surface.image;
        drop(images);
        if !color && !at.is_multiple_of(4) {
            return self.copy_unaligned_plane(buffer, target, copy, row, line, to_image);
        }
        self.copy_buffer_image(buffer, target, &[copy], to_image);
        Ok(())
    }

    /// D3D12 allows texel-aligned D16 and stencil footprints. Vulkan
    /// requires a four-byte offset, so move only the texels, leaving the
    /// guest's row padding alone.
    fn copy_unaligned_plane(
        &self,
        buffer: vk::Buffer,
        target: vk::Image,
        copy: vk::BufferImageCopy,
        row: u32,
        line: u32,
        upload: bool,
    ) -> R {
        let rows = copy.image_extent.height;
        if copy.image_extent.depth != 1 {
            return Err(c"depth volume");
        }
        let staging = self
            .staging(rows as usize * line as usize)
            .ok_or(c"plane staging")?;
        let lines = || {
            let regions: Vec<_> = (0..u64::from(rows))
                .map(|y| {
                    let guest = copy.buffer_offset + y * u64::from(row);
                    let packed = y * u64::from(line);
                    let (src, dst) = if upload {
                        (guest, packed)
                    } else {
                        (packed, guest)
                    };
                    vk::BufferCopy::default()
                        .src_offset(src)
                        .dst_offset(dst)
                        .size(u64::from(line))
                })
                .collect();
            let (src, dst) = if upload {
                (buffer, staging.buffer)
            } else {
                (staging.buffer, buffer)
            };
            self.record(|device, commands| {
                // SAFETY: The rows lie in the checked window and the staging
                // buffer, which lives through both commands.
                unsafe { device.cmd_copy_buffer(commands, src, dst, &regions) };
            });
        };
        let packed = copy
            .buffer_offset(0)
            .buffer_row_length(0)
            .buffer_image_height(0);
        if upload {
            lines();
        }
        self.copy_buffer_image(staging.buffer, target, &[packed], upload);
        if !upload {
            lines();
        }
        self.commands.borrow_mut().retire(staging);
        Ok(())
    }
}

fn depth_unit(format: vk::Format) -> u32 {
    match format {
        vk::Format::D16_UNORM | vk::Format::D16_UNORM_S8_UINT => 2,
        _ => 4,
    }
}
