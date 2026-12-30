use super::{BYTE_BUDGET, Layout, Plan, copy_plan, video};
use crate::pixels;
use std::{ffi::CStr, mem::MaybeUninit};
use zerocopy::FromZeros;

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct StretchBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
}

impl StretchBox {
    fn valid(&self, image: &Layout) -> bool {
        self.width != 0
            && self.height != 0
            && self.depth != 0
            && u64::from(self.x) + u64::from(self.width) <= u64::from(image.image_width)
            && u64::from(self.y) + u64::from(self.height) <= u64::from(image.image_height)
            && u64::from(self.z) + u64::from(self.depth) <= u64::from(image.image_depth)
    }
}

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct Stretch {
    pub source: u32,
    pub source_face: u32,
    pub source_level: u32,
    pub target: u32,
    pub target_face: u32,
    pub target_level: u32,
    pub src: StretchBox,
    pub dst: StretchBox,
    pub filter: u32,
}

pub fn mip(
    source: &[u8],
    output: &mut [MaybeUninit<u8>],
    size: [usize; 3],
    format: u32,
    linear: bool,
) -> Result<(), &'static CStr> {
    let image = |[w, h, d]: [usize; 3]| Layout {
        image_width: w as u32,
        image_height: h as u32,
        image_depth: d as u32,
        format,
        unit: pixels::compressed::unit(format).unwrap_or_else(|| pixels::color_unit(format)),
        ..Layout::default()
    };
    let to = size.map(|v| (v / 2).max(1));
    let region = |[w, h, d]: [usize; 3]| StretchBox {
        x: 0,
        y: 0,
        z: 0,
        width: w as u32,
        height: h as u32,
        depth: d as u32,
    };
    stretch_raw(
        source,
        output,
        &image(size),
        &image(to),
        &Stretch {
            source: 0,
            source_face: 0,
            source_level: 0,
            target: 0,
            target_face: 0,
            target_level: 0,
            src: region(size),
            dst: region(to),
            filter: u32::from(linear),
        },
    )
}

fn formats(source: &Layout, target: &Layout, filter: u32) -> bool {
    if pixels::compressed::native(source.format) || pixels::compressed::native(target.format) {
        return filter == 0 && source.format == target.format;
    }
    if pixels::texel_type(source.format) != 0 || pixels::texel_type(target.format) != 0 {
        return filter == 0
            && (source.format == target.format
                || source.format == 25 && pixels::texel_type(target.format) != 0);
    }
    filter <= 1
        && ((video::is_video(source.format) && video::is_video(target.format))
            || ((pixels::color_unit(source.format) != 0
                || video::is_video(source.format)
                || pixels::compressed::unit(source.format).is_some())
                && (pixels::color_unit(target.format) != 0
                    || video::is_video(target.format)
                    || pixels::compressed::unit(target.format).is_some()))
            || ((super::depth_format(source.format).is_some()
                && super::depth_format(source.format) == super::depth_format(target.format)
                || source.format == target.format
                    && pixels::compressed::unit(source.format).is_some())
                && filter == 0))
}

fn block_copy(b: &Stretch, source: &Layout, target: &Layout) -> Result<Plan, &'static CStr> {
    if [b.src.width, b.src.height, b.src.depth] != [b.dst.width, b.dst.height, b.dst.depth] {
        return Err(c"compressed STRETCHBLT destination requires matching extents");
    }
    copy_plan(
        &[
            0,
            0,
            0,
            0,
            0,
            0,
            b.dst.x,
            b.dst.y,
            b.dst.z,
            b.src.width,
            b.src.height,
            b.src.depth,
            b.src.x,
            b.src.y,
            b.src.z,
        ],
        source,
        target,
    )
}

fn compressed_target(b: &Stretch, target: &Layout) -> bool {
    b.dst.x.is_multiple_of(4)
        && b.dst.y.is_multiple_of(4)
        && super::block_extent(b.dst.x, b.dst.width, target.image_width, 4)
        && super::block_extent(b.dst.y, b.dst.height, target.image_height, 4)
}

pub fn stretch_plan(w: &[u32], source: &Layout, target: &Layout) -> Result<Stretch, &'static CStr> {
    if w.len() != 19
        || w[1] >= crate::mips::ARRAY_LAYERS
        || w[4] >= crate::mips::ARRAY_LAYERS
        || w[18] > 1
        || !source.copy_image()
        || !target.copy_image()
    {
        return Err(c"STRETCHBLT requires defined images and point or linear filtering");
    }
    if !formats(source, target, w[18]) {
        return Err(c"STRETCHBLT format conversion or filter is unsupported");
    }
    let blit = Stretch {
        source: w[0],
        target: w[3],
        src: StretchBox {
            x: w[6],
            y: w[7],
            z: w[8],
            width: w[9],
            height: w[10],
            depth: w[11],
        },
        dst: StretchBox {
            x: w[12],
            y: w[13],
            z: w[14],
            width: w[15],
            height: w[16],
            depth: w[17],
        },
        filter: w[18],
        source_level: w[2],
        target_level: w[5],
        source_face: w[1],
        target_face: w[4],
    };
    if !blit.src.valid(source) || !blit.dst.valid(target) {
        return Err(c"STRETCHBLT box exceeds source or destination");
    }
    for (image, region) in [(source, &blit.src), (target, &blit.dst)] {
        if video::is_video(image.format) {
            video::validate(image, region)?;
        }
    }
    if pixels::compressed::unit(target.format).is_some() && !compressed_target(&blit, target) {
        return Err(c"STRETCHBLT destination is not block aligned");
    }
    Ok(blit)
}

pub fn stretch_raw(
    source: &[u8],
    output: &mut [MaybeUninit<u8>],
    from: &Layout,
    to: &Layout,
    b: &Stretch,
) -> Result<(), &'static CStr> {
    if !from.copy_image()
        || !to.copy_image()
        || !formats(from, to, b.filter)
        || !b.src.valid(from)
        || !b.dst.valid(to)
        || source.len() as u64 != from.bytes()
        || output.len() as u64 != to.bytes()
        || u64::from(b.dst.width.div_ceil(to.block_width()))
            * u64::from(b.dst.height.div_ceil(to.block_height()))
            * u64::from(b.dst.depth)
            * u64::from(to.unit)
            > BYTE_BUDGET
    {
        return Err(c"invalid raw STRETCHBLT layout or spans");
    }
    for (image, region) in [(from, &b.src), (to, &b.dst)] {
        if video::is_video(image.format) {
            video::validate(image, region)?;
        }
    }
    if video::is_planar(from.format) && from.format == to.format {
        let images = super::planar::stretch_images(from, to, b)?;
        // All plane geometry and spans are validated above. Byte color
        // planes need no decoding allocation and cannot fail after validation.
        for p in images.iter().take(if from.format == 121 { 3 } else { 2 }) {
            stretch_raw(
                &source[p.offset[0]..p.offset[0] + p.source.bytes() as usize],
                &mut output[p.offset[1]..p.offset[1] + p.target.bytes() as usize],
                &p.source,
                &p.target,
                &p.blit,
            )?;
        }
        return Ok(());
    }
    if video::is_video(from.format) && video::is_video(to.format) {
        video::stretch(source, output, from, to, b);
        return Ok(());
    }
    let compressed = pixels::compressed::unit(to.format).is_some();
    if compressed && !compressed_target(b, to) {
        return Err(c"STRETCHBLT destination is not block aligned");
    }
    if compressed
        && from.format == to.format
        && b.filter == 0
        && [b.src.width, b.src.height, b.src.depth] == [b.dst.width, b.dst.height, b.dst.depth]
        && b.src.x.is_multiple_of(4)
        && b.src.y.is_multiple_of(4)
        && super::block_extent(b.src.x, b.src.width, from.image_width, 4)
        && super::block_extent(b.src.y, b.src.height, from.image_height, 4)
    {
        let plan = block_copy(b, from, to)?;
        let r = &plan.rects[0];
        for z in 0..r.depth as usize {
            for y in 0..r.rows as usize {
                let src = r.surface_offset as usize
                    + z * plan.surface_slice as usize
                    + y * plan.surface_stride as usize;
                let dst = r.peer_offset as usize
                    + z * plan.peer_slice as usize
                    + y * plan.peer_stride as usize;
                for (out, byte) in output[dst..dst + r.row_bytes as usize]
                    .iter_mut()
                    .zip(&source[src..src + r.row_bytes as usize])
                {
                    out.write(*byte);
                }
            }
        }
        return Ok(());
    }
    if pixels::compressed::native(from.format) || pixels::compressed::native(to.format) {
        return Err(c"native compressed STRETCHBLT requires matching block-aligned extents");
    }
    let decoded = if pixels::compressed::unit(from.format).is_some() {
        let texels =
            from.image_width as usize * from.image_height as usize * from.image_depth as usize;
        if texels as u64 > BYTE_BUDGET / 4 {
            return Err(c"STRETCHBLT decoded image exceeds work budget");
        }
        let mut data = Vec::new();
        data.try_reserve_exact(texels)
            .map_err(|_| c"STRETCHBLT decode allocation failed")?;
        data.resize(texels, [0; 4]);
        pixels::compressed::decode_with(
            source,
            from.image_width as usize,
            from.image_height as usize,
            from.format,
            |index, pixel| data[index] = pixel,
        );
        Some(data)
    } else {
        None
    };
    let unit = from.unit as usize;
    let target_unit = to.unit as usize;
    let sample = |x: u32, y: u32, z: u32| {
        let value = pixels::sample_volume(
            [
                b.src.x,
                b.src.y,
                b.src.z,
                b.src.width,
                b.src.height,
                b.src.depth,
            ]
            .map(|v| v as usize),
            [x, y, z, b.dst.width, b.dst.height, b.dst.depth],
            b.filter == 1,
            |x, y, z| {
                let index = (z * from.image_height as usize + y) * from.image_width as usize + x;
                if let Some(data) = &decoded {
                    return pixels::color_decode(
                        &data[index],
                        pixels::compressed::sample_format(from.format),
                    )
                    .map(f64::from);
                }
                if video::is_video(from.format) {
                    return video::decode(source, from, x, y);
                }
                let start = index * unit;
                pixels::color_decode(&source[start..start + unit], from.format).map(f64::from)
            },
        )
        .map(|v| v as f32);
        if from.format == 29 {
            pixels::reconstruct_normal(value)
        } else {
            value
        }
    };
    if video::is_video(to.format) {
        video::write(output, to, b, sample);
        return Ok(());
    }
    if compressed {
        for z in 0..b.dst.depth {
            for y in (0..b.dst.height).step_by(4) {
                for x in (0..b.dst.width).step_by(4) {
                    let mut mask = 0;
                    let block = std::array::from_fn(|i| {
                        let (dx, dy) = (x + i as u32 % 4, y + i as u32 / 4);
                        if dx < b.dst.width && dy < b.dst.height {
                            mask |= 1 << i;
                            sample(dx, dy, z)
                        } else {
                            [0.; 4]
                        }
                    });
                    let offset = (((b.dst.z + z) * to.image_height.div_ceil(4) + (b.dst.y + y) / 4)
                        * to.image_width.div_ceil(4)
                        + (b.dst.x + x) / 4) as usize
                        * target_unit;
                    for (out, byte) in output[offset..offset + target_unit]
                        .iter_mut()
                        .zip(pixels::compressed::encode_block(block, mask, to.format))
                    {
                        out.write(byte);
                    }
                }
            }
        }
        return Ok(());
    }
    for z in 0..b.dst.depth as usize {
        let sz = b.src.z as usize + (2 * z + 1) * b.src.depth as usize / (2 * b.dst.depth as usize);
        for y in 0..b.dst.height as usize {
            let sy = b.src.y as usize
                + (2 * y + 1) * b.src.height as usize / (2 * b.dst.height as usize);
            for x in 0..b.dst.width as usize {
                let sx = b.src.x as usize
                    + (2 * x + 1) * b.src.width as usize / (2 * b.dst.width as usize);
                let src = ((sz * from.image_height as usize + sy) * from.image_width as usize + sx)
                    * unit;
                let dst =
                    (((b.dst.z as usize + z) * to.image_height as usize + b.dst.y as usize + y)
                        * to.image_width as usize
                        + b.dst.x as usize
                        + x)
                        * target_unit;
                let output = &mut output[dst..dst + target_unit];
                if b.filter == 0
                    && (from.format == to.format
                        || super::depth_format(from.format).is_some()
                            && super::depth_format(from.format) == super::depth_format(to.format))
                {
                    for (byte, value) in output.iter_mut().zip(&source[src..src + unit]) {
                        byte.write(*value);
                    }
                } else {
                    pixels::color_encode(sample(x as u32, y as u32, z as u32), to.format, output);
                }
            }
        }
    }
    Ok(())
}

pub fn copy_convert(
    words: &[u32],
    source: &[u8],
    output: &mut [MaybeUninit<u8>],
    from: &Layout,
    to: &Layout,
) -> Result<(), &'static CStr> {
    if !(15..=6 + super::RECTS * 9).contains(&words.len())
        || !(words.len() - 6).is_multiple_of(9)
        || !from.copy_image()
        || !to.copy_image()
        || source.len() as u64 != from.bytes()
        || output.len() as u64 != to.bytes()
        || [from.format, to.format]
            .iter()
            .any(|&f| pixels::color_unit(f) == 0 && !video::is_video(f))
    {
        return Err(c"COPY conversion requires supported color images and spans");
    }
    let mut blits = Vec::new();
    blits
        .try_reserve_exact((words.len() - 6) / 9)
        .map_err(|_| c"COPY conversion allocation failed")?;
    let mut total = 0;
    for b in words[6..].as_chunks::<9>().0 {
        let mut w = [0; 19];
        w[..6].copy_from_slice(&words[..6]);
        w[6..9].copy_from_slice(&b[6..9]);
        w[9..12].copy_from_slice(&b[3..6]);
        w[12..15].copy_from_slice(&b[..3]);
        w[15..18].copy_from_slice(&b[3..6]);
        blits.push(stretch_plan(&w, from, to)?);
        total += Layout {
            image_width: b[3],
            image_height: b[4],
            image_depth: b[5],
            ..*to
        }
        .bytes();
        if total > BYTE_BUDGET {
            return Err(c"COPY work byte budget exceeded");
        }
    }
    // All spans, boxes and aggregate work are proved before the first write.
    // These uncompressed conversions have no fallible decoding allocation.
    for blit in &blits {
        stretch_raw(source, output, from, to, blit)?;
    }
    Ok(())
}
