#![forbid(unsafe_code)]
use std::mem::MaybeUninit;
pub mod clear;
mod codec;
pub mod compressed;
pub mod depth;
pub(crate) mod integer;
pub use codec::unit as color_unit;
pub(crate) use codec::{
    border as sampler_border, decode as color_decode, encode as color_encode,
    encode_bits as color_bits, reconstruct_normal,
};
mod texel;
pub use texel::{
    channels as texel_channels, clear_color, component_type as texel_type, render_unit,
    storage_unit as texel_storage_unit, unit as texel_unit,
};
pub(crate) use texel::{
    comparison_precision, expand as texel_expand, native16, packed_rgb_pixels, render_scale,
    srgb_encode, srgb_unit,
};

/// GPU mip generation must update the authoritative native bits, rather than
/// an expanded sampling image with a separately owned packed shadow.
pub fn mip_native_unit(format: u32) -> u32 {
    let unit = color_unit(format);
    if unit != 0 && (matches!(format, 1 | 2) || unit == texel_storage_unit(format)) {
        unit
    } else {
        0
    }
}

/// Fills a rectangle `[x, y, width, height]` of an image's 32-bit pixels,
/// keeping the bits `mask` leaves out; `false` when the rectangle leaves the
/// image.
pub fn fill_rect(
    pixels: &mut [u8],
    size: [u32; 2],
    stride: usize,
    rect: [u32; 4],
    mask: u32,
    value: u32,
) -> bool {
    let ([width, height], [x, y, w, h]) = (size, rect);
    let dimension = 1..=crate::mips::DIMENSION;
    if !dimension.contains(&width)
        || !dimension.contains(&height)
        || stride < width as usize * 4
        || pixels.len() / stride < height as usize
        || u64::from(x) + u64::from(w) > u64::from(width)
        || u64::from(y) + u64::from(h) > u64::from(height)
    {
        return false;
    }
    for row in y as usize..(y + h) as usize {
        let start = row * stride + x as usize * 4;
        fill32(&mut pixels[start..start + w as usize * 4], mask, value);
    }
    true
}

pub(crate) fn fill32(row: &mut [u8], mask: u32, value: u32) {
    for pixel in row.as_chunks_mut::<4>().0 {
        let previous = u32::from_le_bytes(*pixel);
        pixel.copy_from_slice(&((previous & !mask) | (value & mask)).to_le_bytes());
    }
}

/// Copies a rectangle `[sx, sy, dx, dy, width, height]` of 32-bit pixels
/// within an image, overlapping or not; `false` when either rectangle leaves
/// the image.
pub fn copy_rect(pixels: &mut [u8], size: [u32; 2], stride: usize, rect: [u32; 6]) -> bool {
    let [width, height] = size;
    let dimension = 1..=crate::mips::DIMENSION;
    let [sx, sy, dx, dy, w, h] = rect.map(u64::from);
    if !dimension.contains(&width)
        || !dimension.contains(&height)
        || stride < width as usize * 4
        || pixels.len() / stride < height as usize
        || sx.max(dx) + w > u64::from(width)
        || sy.max(dy) + h > u64::from(height)
    {
        return false;
    }
    let [sx, sy, dx, dy, w, h] = rect.map(|v| v as usize);
    for i in 0..h {
        let row = if dy > sy { h - i - 1 } else { i };
        let source = (sy + row) * stride + sx * 4;
        pixels.copy_within(source..source + w * 4, (dy + row) * stride + dx * 4);
    }
    true
}

pub fn depth_unpack(row: &[u8], output: &mut [MaybeUninit<u32>], bits: u32) {
    for (source, output) in row.chunks_exact(if bits == 16 { 2 } else { 4 }).zip(output) {
        output.write(if bits == 16 {
            u32::from(u16::from_le_bytes([source[0], source[1]]))
        } else if bits == 15 {
            ((f32::from_le_bytes(source.try_into().unwrap()) * 32767.0).round() as u32).min(32767)
                << 1
        } else {
            ((f32::from_le_bytes(source.try_into().unwrap()) * 16777215.0).round() as u32)
                .min(0xffffff)
                << 8
        });
    }
}

pub fn depth_pack(
    source: &[u32],
    output: &mut [MaybeUninit<u8>],
    width: usize,
    stride: usize,
    bits: u32,
) -> bool {
    if matches!(bits, 15 | 16) && source.iter().any(|&value| value > u32::from(u16::MAX)) {
        return false;
    }
    for (source, row) in source
        .chunks_exact(width)
        .zip(output.chunks_exact_mut(stride))
    {
        for (value, pixel) in
            source
                .iter()
                .zip(row.chunks_exact_mut(if bits == 16 { 2 } else { 4 }))
        {
            if bits == 16 {
                pixel.copy_from_slice(&(*value as u16).to_le_bytes().map(MaybeUninit::new));
            } else {
                // Float storage holds normalized UNORM values, as rendered
                // depth does; each step stays within half a step, so packing
                // and unpacking round-trip.
                let encoded = if bits == 32 {
                    depth::encode(*value)
                } else if bits == 15 {
                    (value >> 1) as f32 / 32767.0
                } else {
                    (value >> 8) as f32 / 16777215.0
                };
                pixel.copy_from_slice(&encoded.to_le_bytes().map(MaybeUninit::new));
            }
        }
    }
    true
}

pub(crate) fn sample_region(
    source: &[u8],
    stride: usize,
    rect: [usize; 4],
    position: [u32; 4],
    linear: bool,
    alpha: bool,
) -> [u8; 4] {
    let value = sample(rect, position, linear, |x, y| {
        std::array::from_fn(|c| f64::from(source[(y * stride + x) * 4 + c]))
    });
    std::array::from_fn(|c| {
        if c == 3 && !alpha {
            255
        } else {
            value[c].round() as u8
        }
    })
}

pub(crate) fn sample(
    [left, top, sw, sh]: [usize; 4],
    [x, y, dw, dh]: [u32; 4],
    linear: bool,
    mut fetch: impl FnMut(usize, usize) -> [f64; 4],
) -> [f64; 4] {
    let sx = (f64::from(x) + 0.5) * sw as f64 / f64::from(dw);
    let sy = (f64::from(y) + 0.5) * sh as f64 / f64::from(dh);
    if !linear {
        return fetch(left + sx as usize, top + sy as usize);
    }
    let px = (sx - 0.5).clamp(0.0, (sw - 1) as f64);
    let py = (sy - 0.5).clamp(0.0, (sh - 1) as f64);
    let x0 = px as usize;
    let y0 = py as usize;
    let x1 = (x0 + 1).min(sw - 1);
    let y1 = (y0 + 1).min(sh - 1);
    let fx = px - x0 as f64;
    let fy = py - y0 as f64;
    let a = fetch(left + x0, top + y0);
    let b = fetch(left + x1, top + y0);
    let c = fetch(left + x0, top + y1);
    let d = fetch(left + x1, top + y1);
    std::array::from_fn(|i| {
        (a[i] * (1.0 - fx) + b[i] * fx) * (1.0 - fy) + (c[i] * (1.0 - fx) + d[i] * fx) * fy
    })
}

pub(crate) fn sample_volume(
    [left, top, front, sw, sh, sd]: [usize; 6],
    [x, y, z, dw, dh, dd]: [u32; 6],
    linear: bool,
    mut fetch: impl FnMut(usize, usize, usize) -> [f64; 4],
) -> [f64; 4] {
    let sz = (f64::from(z) + 0.5) * sd as f64 / f64::from(dd);
    let mut layer = |z| {
        sample([left, top, sw, sh], [x, y, dw, dh], linear, |x, y| {
            fetch(x, y, z)
        })
    };
    if !linear {
        return layer(front + sz as usize);
    }
    let pz = (sz - 0.5).clamp(0.0, (sd - 1) as f64);
    let z0 = pz as usize;
    let z1 = (z0 + 1).min(sd - 1);
    let a = layer(front + z0);
    if z0 == z1 {
        return a;
    }
    let b = layer(front + z1);
    let fz = pz - z0 as f64;
    std::array::from_fn(|i| a[i] * (1.0 - fz) + b[i] * fz)
}

pub(crate) fn opaque(pixels: &mut [MaybeUninit<u8>]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel[3].write(255);
    }
}

#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum Format {
    Rgb565 = 3,
    Rgb555 = 4,
    Argb1555 = 5,
    Argb4444 = 6,
    Luminance8 = 11,
    Alpha8 = 32,
}

impl Format {
    pub(crate) fn parse(format: u32) -> Option<Self> {
        match format {
            3 => Some(Self::Rgb565),
            4 => Some(Self::Rgb555),
            5 => Some(Self::Argb1555),
            6 => Some(Self::Argb4444),
            11 => Some(Self::Luminance8),
            32 => Some(Self::Alpha8),
            _ => None,
        }
    }
    pub(crate) fn stride(&self) -> usize {
        match self {
            Self::Rgb565 | Self::Rgb555 | Self::Argb1555 | Self::Argb4444 => 2,
            Self::Luminance8 | Self::Alpha8 => 1,
        }
    }
}

pub(crate) fn expand(source: &[u8], format: Format, output: &mut [MaybeUninit<u8>]) {
    for (source, output) in source
        .chunks_exact(format.stride())
        .zip(output.as_chunks_mut::<4>().0.iter_mut())
    {
        let rgba = color_decode(source, format as u32);
        let pixel = [2, 1, 0, 3].map(|c| (rgba[c] * 255.0).round() as u8);
        for (output, value) in output.iter_mut().zip(pixel) {
            output.write(value);
        }
    }
}

pub fn gmrfb(source: &[u8], output: &mut [MaybeUninit<u8>], format: u32, readback: bool) {
    if !readback && matches!(format, 0x1010 | 0x0f10) {
        expand(
            source,
            if format == 0x1010 {
                Format::Rgb565
            } else {
                Format::Rgb555
            },
            output,
        );
        return;
    }
    let unit = match format {
        0x1820 => 4,
        0x1818 => 3,
        _ => 2,
    };
    for (source, output) in source
        .chunks_exact(if readback { 4 } else { unit })
        .zip(output.chunks_exact_mut(if readback { unit } else { 4 }))
    {
        if readback && unit == 2 {
            let (green_shift, red_shift) = if format == 0x1010 { (2, 11) } else { (3, 10) };
            let value = (u16::from(source[0]) >> 3)
                | ((u16::from(source[1]) >> green_shift) << 5)
                | ((u16::from(source[2]) >> 3) << red_shift);
            output.copy_from_slice(&value.to_le_bytes().map(MaybeUninit::new));
        } else {
            for (to, from) in output[..3].iter_mut().zip(&source[..3]) {
                to.write(*from);
            }
            if output.len() == 4 {
                output[3].write(255);
            }
        }
    }
}
