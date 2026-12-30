#![forbid(unsafe_code)]
use std::{ffi::CStr, mem::MaybeUninit};
use zerocopy::FromZeros;

mod planar;
mod reinterpret;
mod screen;
mod stretch;
mod video;
pub use planar::{copy_planes, transfer_planes};
pub use reinterpret::convert_plan;
pub use screen::{
    GmrBlit, GmrFramebuffer, ScreenPlan, gmrfb_plan, present_plan, readback_rects, screen_blit,
    screen_plan,
};
pub use stretch::copy_convert;
pub use stretch::mip;
pub use stretch::{Stretch, StretchBox, stretch_plan, stretch_raw};

pub const RECTS: usize = 64;
const BYTE_BUDGET: u64 = crate::memory::RESOURCE_BYTES as u64;

pub fn image_transfer_regions(
    plan: &Plan,
    count: usize,
    extent: [u32; 3],
    unit: u32,
    bytes: usize,
) -> Result<(), &'static CStr> {
    let [width, height, depth] = extent;
    if !(1..=RECTS).contains(&count)
        || extent.contains(&0)
        || width > crate::mips::DIMENSION
        || height > crate::mips::DIMENSION
        || depth > 2048
        || !matches!(unit, 1 | 2 | 4 | 8 | 12 | 16 | 32 | 64 | 128)
    {
        return Err(c"invalid image transfer dimensions or byte budget");
    }
    let stride = u64::from(width) * u64::from(unit);
    let slice = stride * u64::from(height);
    if u64::from(plan.surface_stride) != stride
        || (depth > 1 && plan.surface_slice != slice)
        || plan.total != bytes as u64
        || plan.total == 0
        || plan.total > crate::memory::TRANSIENT_BYTES
    {
        return Err(c"invalid image transfer dimensions or byte budget");
    }
    let mut total = 0u64;
    for r in &plan.rects[..count] {
        if r.depth == 0
            || r.rows == 0
            || r.row_bytes == 0
            || !r.surface_offset.is_multiple_of(u64::from(unit))
            || !r.row_bytes.is_multiple_of(unit)
            || r.surface_offset % stride + u64::from(r.row_bytes) > stride
            || r.surface_offset % slice / stride + u64::from(r.rows) > u64::from(height)
            || r.surface_offset / slice + u64::from(r.depth) > u64::from(depth)
        {
            return Err(c"image transfer region exceeds its subresource");
        }
        total += u64::from(r.row_bytes) * u64::from(r.rows) * u64::from(r.depth);
    }
    if total != plan.total {
        return Err(c"image transfer byte count does not match its regions");
    }
    Ok(())
}

#[cfg(test)]
mod region_tests {
    use super::*;

    #[test]
    fn raw_volume_regions_validate_each_axis_before_any_transfer() {
        let mut p = Plan {
            total: 2 * 2 * 2 * 12,
            surface_stride: 8 * 12,
            peer_stride: 0,
            surface_slice: 8 * 4 * 12,
            peer_slice: 0,
            rects: [Rect::default(); RECTS],
        };
        p.rects[0] = Rect {
            surface_offset: 8 * 4 * 12 + 8 * 12 + 12,
            row_bytes: 2 * 12,
            rows: 2,
            depth: 2,
            ..Rect::default()
        };
        assert!(image_transfer_regions(&p, 1, [8, 4, 3], 12, p.total as usize).is_ok());
        for offset in [8 * 4 * 12 + 7 * 12, 8 * 4 * 12 + 3 * 8 * 12, 2 * 8 * 4 * 12] {
            let mut bad = p;
            bad.rects[0].surface_offset = offset;
            assert!(image_transfer_regions(&bad, 1, [8, 4, 3], 12, p.total as usize).is_err());
        }
        p.total = crate::memory::TRANSIENT_BYTES + 1;
        assert!(image_transfer_regions(&p, 1, [8, 4, 3], 12, p.total as usize).is_err());
        assert!(image_transfer_regions(&p, 1, [u32::MAX; 3], u32::MAX, 0).is_err());
    }
}

fn depth_format(format: u32) -> Option<u32> {
    match format {
        7 => Some(7),
        8 | 118 => Some(8),
        9 | 120 => Some(9),
        10 => Some(10),
        38 | 119 => Some(38),
        61 | 76 | 80 => Some(format),
        _ => None,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromZeros)]
pub struct Request {
    pub surface: u32,
    pub gmr: u32,
    pub guest_offset: u32,
    pub pitch: u32,
    pub mip: u32,
    pub direction: u32,
    pub limit: u32,
    pub count: u32,
    pub face: u32,
}

pub fn decode(w: &[u32], dma: bool) -> Result<Request, &'static CStr> {
    let mut r = Request {
        surface: 0,
        gmr: u32::MAX,
        guest_offset: 0,
        pitch: 0,
        mip: 0,
        direction: 0,
        limit: u32::MAX,
        count: 0,
        face: 0,
    };
    if dma {
        if w.len() >= 16 && (w.len() - 7).is_multiple_of(9) {
            r.count = ((w.len() - 7) / 9) as u32;
        } else if w.len() >= 19 && (w.len() - 10).is_multiple_of(9) {
            r.count = ((w.len() - 10) / 9) as u32;
            if w[w.len() - 3] != 12 || w[w.len() - 1] & !3 != 0 {
                return Err(c"invalid DMA suffix");
            }
            r.limit = w[w.len() - 2];
        } else {
            return Err(c"invalid transfer command length");
        }
        if w[4] >= crate::mips::ARRAY_LAYERS || !matches!(w[6], 1 | 2) {
            return Err(c"unsupported DMA face, mip or direction");
        }
        r.surface = w[3];
        r.gmr = w[0];
        r.guest_offset = w[1];
        r.pitch = w[2];
        r.mip = w[5];
        r.face = w[4];
        r.direction = w[6];
    } else {
        if w.len() < 7 || !(w.len() - 1).is_multiple_of(6) {
            return Err(c"invalid transfer command length");
        }
        r.count = ((w.len() - 1) / 6) as u32;
        r.surface = w[0];
    }
    if r.count as usize > RECTS {
        return Err(c"invalid transfer surface or rectangle count");
    }
    Ok(r)
}

pub fn copy_plan(w: &[u32], source: &Layout, target: &Layout) -> Result<Plan, &'static CStr> {
    if video::is_planar(source.format) || video::is_planar(target.format) {
        return Err(c"planar COPY requires every transfer plane");
    }
    if !(15..=6 + RECTS * 9).contains(&w.len()) || !(w.len() - 6).is_multiple_of(9) {
        return Err(c"invalid COPY length or box count");
    }
    if w[1] >= crate::mips::ARRAY_LAYERS || w[4] >= crate::mips::ARRAY_LAYERS {
        return Err(c"invalid COPY image face");
    }
    for image in [source, target] {
        if !image.copy_image() {
            return Err(c"invalid COPY image dimensions or format");
        }
    }
    if !thufur_driver_protocol::allocation::resource::copy_compatible(source.format, target.format)
        && !(matches!(source.format, 1 | 2) && matches!(target.format, 1 | 2))
        && !(depth_format(source.format).is_some()
            && depth_format(source.format) == depth_format(target.format))
    {
        return Err(c"COPY requires compatible image formats");
    }
    let mut result = Plan {
        total: 0,
        surface_stride: source.image_width.div_ceil(source.block_width()) * source.unit,
        peer_stride: target.image_width.div_ceil(target.block_width()) * target.unit,
        surface_slice: u64::from(source.image_width.div_ceil(source.block_width()) * source.unit)
            * u64::from(source.image_height.div_ceil(source.block_height())),
        peer_slice: u64::from(target.image_width.div_ceil(target.block_width()) * target.unit)
            * u64::from(target.image_height.div_ceil(target.block_height())),
        rects: [Rect::default(); RECTS],
    };
    for (b, r) in w[6..].as_chunks::<9>().0.iter().zip(&mut result.rects) {
        if b[3] == 0
            || b[4] == 0
            || b[5] == 0
            || u64::from(b[8]) + u64::from(b[5]) > u64::from(source.image_depth)
            || u64::from(b[2]) + u64::from(b[5]) > u64::from(target.image_depth)
            || u64::from(b[6]) + u64::from(b[3]) > u64::from(source.image_width)
            || u64::from(b[7]) + u64::from(b[4]) > u64::from(source.image_height)
            || u64::from(b[0]) + u64::from(b[3]) > u64::from(target.image_width)
            || u64::from(b[1]) + u64::from(b[4]) > u64::from(target.image_height)
        {
            return Err(c"COPY box exceeds source or destination");
        }
        let block = source.block_width();
        let rows = source.block_height();
        if [b[0], b[6]].iter().any(|v| !v.is_multiple_of(block))
            || [b[1], b[7]].iter().any(|v| !v.is_multiple_of(rows))
            || !block_extent(b[6], b[3], source.image_width, block)
            || !block_extent(b[7], b[4], source.image_height, rows)
            || !block_extent(b[0], b[3], target.image_width, block)
            || !block_extent(b[1], b[4], target.image_height, rows)
        {
            return Err(c"COPY box is not block aligned");
        }
        let (width, height) = (b[3].div_ceil(block), b[4].div_ceil(rows));
        let bytes = u64::from(width) * u64::from(height) * u64::from(b[5]) * u64::from(source.unit);
        if bytes > BYTE_BUDGET - result.total {
            return Err(c"COPY work byte budget exceeded");
        }
        result.total += bytes;
        *r = Rect {
            surface_offset: u64::from(b[7] / rows) * u64::from(result.surface_stride)
                + u64::from(b[6] / block) * u64::from(source.unit)
                + u64::from(b[8]) * result.surface_slice,
            peer_offset: u64::from(b[1] / rows) * u64::from(result.peer_stride)
                + u64::from(b[0] / block) * u64::from(target.unit)
                + u64::from(b[2]) * result.peer_slice,
            row_bytes: width * source.unit,
            rows: height,
            depth: b[5],
        };
    }
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CopyStorage {
    Peer,
    Unpack,
    Pack,
}

/// Validate all spans before writing. Pack/unpack concatenate DMA rows;
/// peer copies keep their offsets. Padding may be uninitialized, and
/// rectangles retain command order.
pub fn copy_rows(
    source: &[MaybeUninit<u8>],
    output: &mut [MaybeUninit<u8>],
    plan: &Plan,
    count: usize,
    storage: CopyStorage,
    opaque: bool,
) -> Result<(), &'static CStr> {
    if !(1..=RECTS).contains(&count) || (storage != CopyStorage::Peer && opaque) {
        return Err(c"invalid transfer copy parameters");
    }
    let extent = |offset: u64, stride: u32, slice: u64, r: &Rect| {
        u64::from(r.rows.checked_sub(1)?)
            .checked_mul(u64::from(stride))?
            .checked_add(u64::from(r.depth.checked_sub(1)?).checked_mul(slice)?)?
            .checked_add(offset)?
            .checked_add(u64::from(r.row_bytes))
    };
    let mut total = 0_u64;
    for r in &plan.rects[..count] {
        let bytes = u64::from(r.rows) * u64::from(r.row_bytes);
        let Some(bytes) = bytes.checked_mul(u64::from(r.depth)) else {
            return Err(c"invalid transfer copy dimensions");
        };
        if r.row_bytes == 0 || bytes > BYTE_BUDGET - total || (opaque && r.row_bytes % 4 != 0) {
            return Err(c"invalid transfer copy dimensions");
        }
        let surface_end = extent(r.surface_offset, plan.surface_stride, plan.surface_slice, r);
        let (src_end, dst_end) = match storage {
            CopyStorage::Unpack => (Some(total + bytes), surface_end),
            CopyStorage::Pack => (surface_end, Some(total + bytes)),
            CopyStorage::Peer => (
                surface_end,
                extent(r.peer_offset, plan.peer_stride, plan.peer_slice, r),
            ),
        };
        if src_end.is_none_or(|end| end > source.len() as u64)
            || dst_end.is_none_or(|end| end > output.len() as u64)
        {
            return Err(c"transfer copy exceeds storage");
        }
        total += bytes;
    }
    let mut staged = 0;
    for r in &plan.rects[..count] {
        for z in 0..r.depth as usize {
            for row in 0..r.rows as usize {
                let surface = r.surface_offset as usize
                    + row * plan.surface_stride as usize
                    + z * plan.surface_slice as usize;
                let src = if storage == CopyStorage::Unpack {
                    staged
                } else {
                    surface
                };
                let dst = match storage {
                    CopyStorage::Unpack => surface,
                    CopyStorage::Pack => staged,
                    CopyStorage::Peer => {
                        r.peer_offset as usize
                            + row * plan.peer_stride as usize
                            + z * plan.peer_slice as usize
                    }
                };
                let target = &mut output[dst..dst + r.row_bytes as usize];
                target.copy_from_slice(&source[src..src + r.row_bytes as usize]);
                if opaque {
                    crate::pixels::opaque(target);
                }
                staged += r.row_bytes as usize;
            }
        }
    }
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy, Debug, FromZeros)]
pub struct Layout {
    pub image_width: u32,
    pub image_height: u32,
    pub unit: u32,
    pub dma: u32,
    pub pitch: u32,
    pub limit: u32,
    pub guest_offset: u32,
    pub framebuffer_width: u32,
    pub framebuffer_height: u32,
    pub framebuffer_stride: u32,
    pub format: u32,
    pub image_depth: u32,
    pub slice_pitch: u32,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            image_width: 0,
            image_height: 0,
            unit: 0,
            dma: 0,
            pitch: 0,
            limit: 0,
            guest_offset: 0,
            framebuffer_width: 0,
            framebuffer_height: 0,
            framebuffer_stride: 0,
            format: 0,
            image_depth: 1,
            slice_pitch: 0,
        }
    }
}

impl Layout {
    fn bytes(&self) -> u64 {
        if video::is_planar(self.format) {
            return u64::from(self.image_width.div_ceil(2))
                * u64::from(self.image_height.div_ceil(2))
                * 6;
        }
        u64::from(self.image_width.div_ceil(self.block_width()))
            * u64::from(self.image_height.div_ceil(self.block_height()))
            * u64::from(self.image_depth)
            * u64::from(self.unit)
    }

    fn block_width(&self) -> u32 {
        if crate::pixels::compressed::unit(self.format).is_some() {
            4
        } else if matches!(self.format, 42 | 43 | 99 | 100) {
            2
        } else {
            1
        }
    }
    fn block_height(&self) -> u32 {
        if crate::pixels::compressed::unit(self.format).is_some() {
            4
        } else {
            1
        }
    }
    fn copy_image(&self) -> bool {
        let unit = match self.format {
            1 | 2 | 7 | 9 | 38 | 42 | 43 | 99 | 100 | 119 | 120 => 4,
            3..=6 | 8 | 10 | 118 => 2,
            11 | 32 | 37 | 44 | 121 => 1,
            format if crate::pixels::depth::planes::unit(format) != 0 => {
                crate::pixels::depth::planes::unit(format)
            }
            format if crate::pixels::compressed::unit(format).is_some() => {
                crate::pixels::compressed::unit(format).unwrap()
            }
            format if crate::pixels::texel_unit(format) != 0 => crate::pixels::texel_unit(format),
            _ => return false,
        };
        self.unit == unit
            && (1..=crate::mips::VOLUME_EXTENT).contains(&self.image_depth)
            && (!video::is_video(self.format) || self.image_depth == 1)
            && self.image_width != 0
            && self.image_height != 0
            && (if self.format == 37 {
                self.image_height == 1 && u64::from(self.image_width) <= BYTE_BUDGET
            } else {
                self.image_width <= crate::mips::DIMENSION
                    && self.image_height <= crate::mips::DIMENSION
            })
    }
}

fn block_extent(start: u32, size: u32, end: u32, block: u32) -> bool {
    size.is_multiple_of(block) || u64::from(start) + u64::from(size) == u64::from(end)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromZeros)]
pub struct Rect {
    pub surface_offset: u64,
    pub peer_offset: u64,
    pub row_bytes: u32,
    pub rows: u32,
    pub depth: u32,
}

impl Default for Rect {
    fn default() -> Self {
        Self {
            surface_offset: 0,
            peer_offset: 0,
            row_bytes: 0,
            rows: 0,
            depth: 1,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromZeros)]
pub struct Plan {
    pub total: u64,
    pub surface_stride: u32,
    pub peer_stride: u32,
    pub surface_slice: u64,
    pub peer_slice: u64,
    pub rects: [Rect; RECTS],
}

pub fn plan(boxes: &[u32], layout: &Layout) -> Result<Plan, &'static CStr> {
    if video::is_planar(layout.format) {
        return Err(c"planar DMA requires every transfer plane");
    }
    let dma = match layout.dma {
        0 => false,
        1 => true,
        _ => return Err(c"invalid transfer layout"),
    };
    let words = if dma { 9 } else { 6 };
    if boxes.is_empty() || boxes.len() > RECTS * words || !boxes.len().is_multiple_of(words) {
        return Err(c"invalid transfer command length");
    }
    let block = layout.block_width();
    let rows = layout.block_height();
    if layout.image_width == 0
        || layout.image_height == 0
        || !(1..=crate::mips::VOLUME_EXTENT).contains(&layout.image_depth)
        || !(if block != 1 {
            layout.copy_image()
        } else {
            matches!(layout.unit, 1 | 2 | 4 | 8 | 12 | 16 | 32 | 64 | 128)
        })
        || (!dma && layout.unit != 4)
    {
        return Err(c"invalid transfer layout");
    }
    let Some(surface_stride) = layout.image_width.div_ceil(block).checked_mul(layout.unit) else {
        return Err(c"invalid transfer layout");
    };
    let peer_stride = if dma {
        if layout.pitch == 0 {
            surface_stride
        } else {
            layout.pitch
        }
    } else {
        layout.framebuffer_stride
    };
    if !dma && u64::from(peer_stride) < u64::from(layout.framebuffer_width) * 4 {
        return Err(c"invalid transfer layout");
    }
    let mut result = Plan {
        total: 0,
        surface_stride,
        peer_stride,
        surface_slice: u64::from(surface_stride) * u64::from(layout.image_height.div_ceil(rows)),
        peer_slice: if layout.slice_pitch == 0 {
            u64::from(peer_stride) * u64::from(layout.image_height.div_ceil(rows))
        } else {
            u64::from(layout.slice_pitch)
        },
        rects: [Rect::default(); RECTS],
    };
    for (b, rect) in boxes.chunks_exact(words).zip(&mut result.rects) {
        let (mut x, mut y) = (b[0], b[1]);
        let depth = if dma { b[5] } else { 1 };
        let (width, height, sx, sy) = if dma {
            (b[3], b[4], b[6], b[7])
        } else {
            (b[2], b[3], b[4], b[5])
        };
        if width == 0 || height == 0 || width > layout.image_width || height > layout.image_height {
            return Err(c"invalid transfer dimensions or byte budget");
        }
        if [x, sx].iter().any(|v| !v.is_multiple_of(block))
            || [y, sy].iter().any(|v| !v.is_multiple_of(rows))
            || !block_extent(x, width, layout.image_width, block)
            || !block_extent(y, height, layout.image_height, rows)
        {
            return Err(c"DMA box is not block aligned");
        }
        if dma && (x > layout.image_width - width || y > layout.image_height - height) {
            return Err(c"DMA box exceeds surface or pitch");
        }
        let (width, height, sx, sy) = if dma {
            x /= block;
            y /= rows;
            (
                width.div_ceil(block),
                height.div_ceil(rows),
                sx / block,
                sy / rows,
            )
        } else {
            (width, height, sx, sy)
        };
        if depth == 0
            || (dma && (u64::from(b[2]) + u64::from(depth) > u64::from(layout.image_depth)))
        {
            return Err(c"DMA box exceeds volume depth");
        }
        let bytes =
            u64::from(width) * u64::from(height) * u64::from(depth) * u64::from(layout.unit);
        if bytes > BYTE_BUDGET - result.total {
            return Err(c"invalid transfer dimensions or byte budget");
        }
        result.total += bytes;
        rect.row_bytes = width * layout.unit;
        rect.rows = height;
        rect.depth = depth;
        if dma {
            let end = (u64::from(sx) + u64::from(width)) * u64::from(layout.unit);
            if end > u64::from(peer_stride) {
                return Err(c"DMA box exceeds surface or pitch");
            }
            // The guest-memory source fields have this meaning in both directions.
            let last_row = u64::from(sy) + u64::from(height) - 1;
            if end > u64::from(layout.limit)
                || last_row > (u64::from(layout.limit) - end) / u64::from(peer_stride)
            {
                return Err(c"DMA exceeds maximumOffset");
            }
            let remaining = u64::from(layout.limit) - end - last_row * u64::from(peer_stride);
            if u64::from(b[8]) + u64::from(depth) - 1 > remaining / result.peer_slice {
                return Err(c"DMA exceeds maximumOffset");
            }
            rect.surface_offset = u64::from(y) * u64::from(surface_stride)
                + u64::from(x) * u64::from(layout.unit)
                + u64::from(b[2]) * result.surface_slice;
            rect.peer_offset = u64::from(layout.guest_offset)
                + u64::from(sy) * u64::from(peer_stride)
                + u64::from(sx) * u64::from(layout.unit)
                + u64::from(b[8]) * result.peer_slice;
        } else {
            if sx > layout.image_width - width
                || sy > layout.image_height - height
                || u64::from(x) + u64::from(width) > u64::from(layout.framebuffer_width)
                || u64::from(y) + u64::from(height) > u64::from(layout.framebuffer_height)
            {
                return Err(c"present rectangle exceeds source or framebuffer");
            }
            rect.surface_offset = u64::from(sy) * u64::from(surface_stride) + u64::from(sx) * 4;
            rect.peer_offset = u64::from(y) * u64::from(peer_stride) + u64::from(x) * 4;
        }
    }
    Ok(result)
}
