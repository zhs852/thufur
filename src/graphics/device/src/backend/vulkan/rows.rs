//! Buffer render targets: a row image per buffer that a draw renders into,
//! its elements copied in before the draw and out after; and buffer
//! clears, copies of the repeated element.
use super::{
    INVALID, Vulkan, commands, error, formats,
    images::{Image, Shape},
};
use crate::backend::*;
use ash::vk;
use thufur_svga::pixels;

/// A buffer target's row and the elements it covers.
pub(super) struct Row {
    buffer: vk::Buffer,
    offset: u64,
    image: vk::Image,
    count: u32,
}

impl Vulkan {
    /// Readies the rows a draw's buffer targets render into.
    pub(super) fn ready_rows(&self, d: &ThufurDraw) -> Result<Vec<Row>, i32> {
        if d.raster.colors.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: Set color targets are the draw's eight.
        let views = unsafe { &*d.raster.colors.cast::<[ThufurColorTarget; 8]>() };
        let mut rows = Vec::new();
        for view in views
            .iter()
            .filter(|v| v.surface != u32::MAX && !v.buffer.is_null())
        {
            let unit = u64::from(pixels::render_unit(view.view_format));
            let format = formats::color(view.view_format);
            let (buffer, start) = self.buffer_start(view.buffer).ok_or(INVALID)?;
            let (_, bytes) = self.native_buffer(view.buffer).ok_or(INVALID)?;
            let offset = start + u64::from(view.face) * unit;
            if unit == 0
                || format == vk::Format::UNDEFINED
                || view.level == 0
                || (u64::from(view.face) + u64::from(view.level)) * unit > bytes
                || !offset.is_multiple_of(unit)
            {
                return Err(INVALID);
            }
            let mut held = self.rows.borrow_mut();
            let key = view.buffer as usize;
            let image = match held.get(&key) {
                Some(row) if row.svga == view.view_format && row.extent.width == view.level => {
                    row.image
                }
                _ => {
                    let shape = Shape::flat(
                        view.view_format,
                        format,
                        vk::ImageAspectFlags::COLOR,
                        view.level,
                        1,
                    );
                    let row = Image::new(&self.context, &mut self.commands.borrow_mut(), shape)
                        .map_err(error)?;
                    let image = row.image;
                    if let Some(old) = held.insert(key, row) {
                        self.commands.borrow_mut().retire(old);
                    }
                    image
                }
            };
            rows.push(Row {
                buffer,
                offset,
                image,
                count: view.level,
            });
        }
        Ok(rows)
    }

    /// Forgets a released buffer's row.
    pub(super) fn release_row(&self, buffer: Handle) {
        if let Some(row) = self.rows.borrow_mut().remove(&(buffer as usize)) {
            self.commands.borrow_mut().retire(row);
        }
    }

    /// Writes `pixel` to elements `first..first + count` of a native buffer,
    /// or to the spans of them `rectangles` name.
    pub(super) fn clear_row(
        &self,
        buffer: Handle,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool {
        let unit = pixel.len() as u64;
        let Some(((target, start), (_, bytes))) =
            self.buffer_start(buffer).zip(self.native_buffer(buffer))
        else {
            return false;
        };
        let whole = [ThufurClearRect {
            x: 0,
            y: 0,
            width: count,
            height: 1,
        }];
        let spans = if rectangles.is_empty() {
            &whole[..]
        } else {
            rectangles
        };
        if !(1..=16).contains(&unit)
            || count == 0
            || (u64::from(first) + u64::from(count)) * unit > bytes
            || spans.iter().any(|s| {
                s.y != 0
                    || s.height != 1
                    || s.width == 0
                    || u64::from(s.x) + u64::from(s.width) > count.into()
            })
        {
            return false;
        }
        let widest = spans.iter().map(|s| s.width).max().unwrap_or(0) as usize;
        let Some(mut staging) = self.staging(widest * pixel.len()) else {
            return false;
        };
        for element in staging.bytes_mut().chunks_exact_mut(pixel.len()) {
            element.copy_from_slice(pixel);
        }
        let regions: Vec<_> = spans
            .iter()
            .map(|s| vk::BufferCopy {
                src_offset: 0,
                dst_offset: start + (u64::from(first) + u64::from(s.x)) * unit,
                size: u64::from(s.width) * unit,
            })
            .collect();
        let source = staging.buffer;
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the staging lives until it ran.
            unsafe { device.cmd_copy_buffer(commands, source, target, &regions) };
        });
        self.commands.borrow_mut().retire(staging);
        true
    }
}

/// Copies buffer targets' elements into their rows before a draw, or `back`
/// out of them after it, ordered against the draw.
///
/// # Safety
///
/// `commands` is recording, and the rows and their buffers live until it
/// ran.
pub(super) unsafe fn copy_rows(
    device: &ash::Device,
    commands: vk::CommandBuffer,
    rows: &[Row],
    back: bool,
) {
    if back && !rows.is_empty() {
        // SAFETY: The caller's command buffer is recording.
        unsafe { commands::order(device, commands) };
    }
    for row in rows {
        let region = vk::BufferImageCopy::default()
            .buffer_offset(row.offset)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: row.count,
                height: 1,
                depth: 1,
            });
        // SAFETY: The caller's buffer is recording and the row lives.
        unsafe {
            if back {
                device.cmd_copy_image_to_buffer(
                    commands,
                    row.image,
                    vk::ImageLayout::GENERAL,
                    row.buffer,
                    &[region],
                );
            } else {
                device.cmd_copy_buffer_to_image(
                    commands,
                    row.buffer,
                    row.image,
                    vk::ImageLayout::GENERAL,
                    &[region],
                );
            }
        }
    }
    if !back && !rows.is_empty() {
        // SAFETY: The caller's command buffer is still recording.
        unsafe { commands::order(device, commands) };
    }
}
