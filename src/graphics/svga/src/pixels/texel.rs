use std::mem::MaybeUninit;

pub fn component_type(format: u32) -> u32 {
    if matches!(format, 63 | 82) {
        1
    } else {
        super::integer::layout(format).map_or(0, |(_, _, signed)| 1 + u32::from(signed))
    }
}

pub fn channels(format: u32) -> u32 {
    if let Some((n, _, _)) = super::integer::layout(format) {
        return (1 << n) - 1;
    }
    match format {
        63 | 82 => 2,
        7..=10 | 33 | 34 | 88 | 90 | 93 | 95 | 108 | 109 => 1,
        20 | 27 | 35 | 36 | 39 | 40 | 84 | 111 | 112 | 130 | 132 => 3,
        1 | 3 | 4 | 11 | 13 | 21 | 22 | 29 | 31 | 50 | 66 | 98 | 147 | 148 => 7,
        32 => 8,
        2 | 5 | 6 | 12 | 14..=19 | 24 | 25 | 26 | 28 | 30 | 41 | 55 | 68 | 126 | 127 | 150 => 15,
        _ => 0,
    }
}

pub fn unit(format: u32) -> u32 {
    match format {
        12 | 32 | 93 | 95 => 1,
        3..=6 | 13 | 14 | 20 | 21 | 27 | 29 | 33 | 84 | 88 | 90 | 132 => 2,
        22 | 26 | 28 | 30 | 31 | 34 | 35 | 39 | 40 | 66 | 68 | 98 | 126 | 127 | 130 => 4,
        24 | 36 | 41 | 55 => 8,
        50 => 12,
        25 => 16,
        _ => super::integer::unit(format),
    }
}

pub fn storage_unit(format: u32) -> u32 {
    if matches!(format, 12 | 21 | 22 | 30 | 31 | 50 | 51 | 52) {
        16
    } else {
        unit(format)
    }
}

pub fn render_unit(format: u32) -> u32 {
    match format {
        51 | 52 => 0,
        1 | 2 | 68 => 4,
        32 | 55 | 84 | 88 | 90 | 93 | 95 | 126 | 127 | 130 | 132 => unit(format),
        3..=6 | 24..=26 | 33..=36 | 40 | 41 | 66 => unit(format),
        _ => super::integer::unit(format),
    }
}

pub(crate) fn render_scale(format: u32) -> u32 {
    match format {
        1 | 2 | 32 | 68 | 84 | 93 => 255,
        3..=5 => 31,
        6 => 15,
        26 | 126 => 1023,
        40 | 41 | 88 => 65535,
        _ => 0,
    }
}

/// Comparison-reference precision: 0 float32, 1 float16, otherwise normalized
/// bits, with bit 6 selecting signed normalization.
pub(crate) fn comparison_precision(format: u32) -> u32 {
    match format {
        24 | 33 | 35 => 1,
        8 | 13 | 88 => 16,
        9 | 38 | 80 => 24,
        10 => 15,
        11 | 14 => 8,
        12 => 4,
        90 | 132 => 64 + 16,
        95 | 127 => 64 + 8,
        _ => {
            let scale = render_scale(format);
            if scale == 0 { 0 } else { scale.ilog2() + 1 }
        }
    }
}

pub(crate) fn srgb_unit(format: u32) -> u32 {
    match format {
        1 | 2 | 15..=19 | 68 | 150 => 4,
        3..=6 | 12..=14 | 26 | 32 | 40 | 41 | 84 | 88 | 93 | 126 => 16,
        _ => 0,
    }
}

pub(crate) fn native16(pixels: &mut [u8], format: u32, upload: bool) {
    for pixel in pixels.as_chunks_mut::<2>().0 {
        let word = u16::from_le_bytes(*pixel);
        let word = if format == 4 {
            word | 0x8000
        } else if upload {
            word.rotate_left(4)
        } else {
            word.rotate_right(4)
        };
        pixel.copy_from_slice(&word.to_le_bytes());
    }
}

pub(crate) fn srgb_encode(value: f64) -> f64 {
    if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1. / 2.4) - 0.055
    }
}

pub fn clear_color(argb: u32, srgb: bool) -> [f32; 4] {
    [16, 8, 0, 24].map(|shift| {
        let value = f64::from((argb >> shift) & 255) / 255.;
        (if srgb && shift != 24 {
            srgb_encode(value)
        } else {
            value
        }) as f32
    })
}

pub(crate) fn expand(source: &[u8], format: u32, output: &mut [MaybeUninit<[u32; 4]>]) {
    for (pixel, output) in source.chunks_exact(unit(format) as usize).zip(output) {
        output.write(if component_type(format) == 0 {
            super::codec::decode(pixel, format).map(f32::to_bits)
        } else {
            super::integer::decode(pixel, format)
        });
    }
}

pub(crate) fn packed_rgb_pixels(
    source: &[u8],
    width: usize,
    height: usize,
    format: u32,
) -> impl Iterator<Item = [u8; 4]> {
    let pitch = width.div_ceil(2) * 4;
    source
        .chunks_exact(pitch)
        .take(height)
        .flat_map(move |row| {
            (0..width).map(move |x| {
                let pair = &row[x / 2 * 4..][..4];
                let (red, green, blue) = if format == 99 {
                    (pair[0], pair[1 + (x % 2) * 2], pair[2])
                } else {
                    (pair[1], pair[(x % 2) * 2], pair[3])
                };
                [blue, green, red, 255]
            })
        })
}
