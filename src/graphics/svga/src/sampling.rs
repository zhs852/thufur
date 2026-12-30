use crate::{
    memory::RESOURCE_BYTES,
    mips::{DIMENSION, VOLUME_EXTENT},
    pixels::{self, Format},
};
use std::mem::MaybeUninit;

fn extent(width: u32, height: u32, depth: u32) -> bool {
    (1..=DIMENSION).contains(&width)
        && (1..=DIMENSION).contains(&height)
        && (1..=VOLUME_EXTENT).contains(&depth)
        && (depth == 1 || width <= VOLUME_EXTENT && height <= VOLUME_EXTENT)
}

pub(crate) fn packed_rgb_extent(
    width: u32,
    height: u32,
    depth: u32,
    format: u32,
) -> Option<(usize, usize)> {
    let texels = u64::from(width) * u64::from(height) * u64::from(depth);
    (matches!(format, 99 | 100)
        && extent(width, height, depth)
        && texels * 4 <= u64::from(RESOURCE_BYTES))
    .then(|| {
        (
            (width.div_ceil(2) * height * depth * 4) as usize,
            texels as usize,
        )
    })
}

pub(crate) fn compressed_extent(
    width: u32,
    height: u32,
    depth: u32,
    format: u32,
) -> Option<(usize, usize)> {
    let unit = pixels::compressed::unit(format).filter(|_| !pixels::compressed::native(format))?;
    if !extent(width, height, depth) {
        return None;
    }
    let [w, h, d] = [width, height, depth].map(u64::from);
    let input = usize::try_from(w.div_ceil(4) * h.div_ceil(4) * d * u64::from(unit)).ok()?;
    let texels = usize::try_from(w * h * d)
        .ok()
        .filter(|&texels| isize::try_from(texels * 4).is_ok())?;
    Some((input, texels))
}

pub(crate) fn expand_extent(texels: u32, format: u32) -> Option<(Format, usize)> {
    let format = Format::parse(format)?;
    (1..=DIMENSION * DIMENSION)
        .contains(&texels)
        .then(|| (format, texels as usize * format.stride()))
}

fn pixels_of(texels: usize, fill: impl FnOnce(&mut [MaybeUninit<[u8; 4]>])) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    output.try_reserve_exact(texels).ok()?;
    fill(&mut output.spare_capacity_mut()[..texels]);
    // SAFETY: Each kernel here writes every pixel of its output.
    unsafe { output.set_len(texels) };
    Some(output.into_flattened())
}

pub fn packed_rgb(
    source: &[u8],
    width: u32,
    height: u32,
    depth: u32,
    format: u32,
) -> Option<Vec<u8>> {
    let (input, texels) = packed_rgb_extent(width, height, depth, format)?;
    let source = source.get(..input)?;
    let rows = (height * depth) as usize;
    pixels_of(texels, |output| {
        let pixels = pixels::packed_rgb_pixels(source, width as usize, rows, format);
        for (output, pixel) in output.iter_mut().zip(pixels) {
            output.write(pixel);
        }
    })
}

pub fn packed_rgb_into(
    source: &[u8],
    width: u32,
    height: u32,
    format: u32,
    output: &mut [u8],
) -> bool {
    let Some((input, texels)) = packed_rgb_extent(width, height, 1, format) else {
        return false;
    };
    let (Some(source), Some(output)) = (source.get(..input), output.get_mut(..texels * 4)) else {
        return false;
    };
    let pixels = pixels::packed_rgb_pixels(source, width as usize, height as usize, format);
    for (output, pixel) in output.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
        *output = pixel;
    }
    true
}

pub fn compressed(
    source: &[u8],
    width: u32,
    height: u32,
    depth: u32,
    format: u32,
) -> Option<Vec<u8>> {
    let (input, texels) = compressed_extent(width, height, depth, format)?;
    let source = source.get(..input)?;
    pixels_of(texels, |output| {
        pixels::compressed::decode(source, output, width as usize, height as usize, format);
    })
}

pub fn expand(source: &[u8], texels: u32, format: u32) -> Option<Vec<u8>> {
    let (format, input) = expand_extent(texels, format)?;
    let source = source.get(..input)?;
    let bytes = texels as usize * 4;
    let mut output = Vec::new();
    output.try_reserve_exact(bytes).ok()?;
    pixels::expand(source, format, &mut output.spare_capacity_mut()[..bytes]);
    // SAFETY: `expand` writes four bytes for each texel.
    unsafe { output.set_len(bytes) };
    Some(output)
}
