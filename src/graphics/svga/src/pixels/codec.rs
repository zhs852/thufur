use std::mem::MaybeUninit;

pub fn unit(format: u32) -> u32 {
    if super::texel::component_type(format) != 0 {
        return 0;
    }
    match format {
        1 | 2 => 4,
        11 | 32 => 1,
        _ => super::texel::unit(format),
    }
}

fn packed_channels(format: u32) -> [(u32, u32); 4] {
    match format {
        3 => [(11, 31), (5, 63), (0, 31), (0, 0)],
        4 | 5 => [(10, 31), (5, 31), (0, 31), (15, u32::from(format == 5))],
        6 => [(8, 15), (4, 15), (0, 15), (12, 15)],
        26 => [(20, 1023), (10, 1023), (0, 1023), (30, 3)],
        126 => [(0, 1023), (10, 1023), (20, 1023), (30, 3)],
        _ => unreachable!(),
    }
}

pub(crate) fn reconstruct_normal(mut value: [f32; 4]) -> [f32; 4] {
    value[2] = (1.0 - value[0] * value[0] - value[1] * value[1])
        .max(0.0)
        .sqrt();
    value
}

pub(crate) fn decode(pixel: &[u8], format: u32) -> [f32; 4] {
    let mut value = [0.0, 0.0, 0.0, 1.0];
    match format {
        68 => value = std::array::from_fn(|c| f32::from(pixel[c]) / 255.0),
        1 | 2 => {
            value = [2, 1, 0, 3].map(|c| f32::from(pixel[c]) / 255.0);
            if format == 1 {
                value[3] = 1.0;
            }
        }
        3..=6 | 26 | 126 => {
            let word = if matches!(format, 26 | 126) {
                u32::from_le_bytes(pixel.try_into().unwrap())
            } else {
                u32::from(u16::from_le_bytes(pixel.try_into().unwrap()))
            };
            value = packed_channels(format).map(|(shift, mask)| {
                if mask == 0 {
                    1.0
                } else {
                    ((word >> shift) & mask) as f32 / mask as f32
                }
            });
        }
        11..=14 => {
            let (luminance, alpha) = match format {
                11 => (f32::from(pixel[0]) / 255.0, 1.0),
                12 => (
                    f32::from(pixel[0] & 15) / 15.0,
                    f32::from(pixel[0] >> 4) / 15.0,
                ),
                13 => (
                    f32::from(u16::from_le_bytes(pixel.try_into().unwrap())) / 65535.0,
                    1.0,
                ),
                _ => (f32::from(pixel[0]) / 255.0, f32::from(pixel[1]) / 255.0),
            };
            value = [luminance, luminance, luminance, alpha];
        }
        21 => {
            let word = u16::from_le_bytes(pixel.try_into().unwrap());
            for (i, component) in value[..2].iter_mut().enumerate() {
                *component = (f32::from(((word >> (5 * i)) as i8) << 3 >> 3) / 15.0).max(-1.0);
            }
            value[2] = f32::from(word >> 10) / 63.0;
        }
        24 | 33 | 35 => {
            for (component, word) in value.iter_mut().zip(pixel.as_chunks::<2>().0.iter()) {
                *component = crate::vertex::half(u16::from_le_bytes(*word));
            }
        }
        25 | 34 | 36 | 50 => {
            for (component, word) in value.iter_mut().zip(pixel.as_chunks::<4>().0.iter()) {
                *component = f32::from_le_bytes(*word);
            }
        }
        66 | 98 => {
            let word = u32::from_le_bytes(pixel.try_into().unwrap());
            for (c, component) in value[..3].iter_mut().enumerate() {
                *component = if format == 66 {
                    let (shift, mask, padding) = [(0, 2047, 4), (11, 2047, 4), (22, 1023, 5)][c];
                    crate::vertex::half((((word >> shift) & mask) << padding) as u16)
                } else {
                    ((word >> (c * 9)) & 511) as f32 * 2f32.powi((word >> 27) as i32 - 24)
                };
            }
        }
        32 => value = [0.0, 0.0, 0.0, f32::from(pixel[0]) / 255.0],
        31 => {
            let word = u32::from_le_bytes(pixel.try_into().unwrap());
            for (i, component) in value[..3].iter_mut().enumerate() {
                *component = (((word << (22 - 10 * i)) as i32 >> 22) as f32 / 511.0).max(-1.0);
            }
            value[3] = (word >> 30) as f32 / 3.0;
        }
        39..=41 | 55 | 88 | 90 | 130 => {
            for (component, word) in value.iter_mut().zip(pixel.as_chunks::<2>().0.iter()) {
                let word = u16::from_le_bytes(*word);
                *component = if matches!(format, 39 | 55 | 90 | 130) {
                    (f32::from(word as i16) / 32767.0).max(-1.0)
                } else {
                    f32::from(word) / 65535.0
                };
            }
        }
        84 | 93 => {
            for (component, &byte) in value.iter_mut().zip(pixel) {
                *component = f32::from(byte) / 255.0;
            }
        }
        20 | 22 | 27..=30 | 95 | 127 | 132 => {
            for (component, byte) in value.iter_mut().zip(pixel) {
                *component = (f32::from(*byte as i8) / 127.0).max(-1.0);
            }
            if matches!(format, 22 | 30) {
                value[2] = f32::from(pixel[2]) / 255.0;
                value[3] = 1.0;
            }
            if format == 29 {
                value = reconstruct_normal(value);
            }
        }
        _ => unreachable!(),
    }
    value
}

fn unorm(value: f32, mask: u32) -> u32 {
    (value.clamp(0.0, 1.0) * mask as f32).round() as u32
}

fn snorm(value: f32, maximum: i32) -> i32 {
    (value.clamp(-1.0, 1.0) * maximum as f32).round() as i32
}

fn small_float(value: f32, fraction: u32, signed: bool) -> u16 {
    let bits = value.to_bits();
    let sign = if signed {
        ((bits >> 31) << (fraction + 5)) as u16
    } else {
        0
    };
    let exponent = ((bits >> 23) & 255) as i32 - 127;
    let mantissa = bits & 0x7fffff;
    if exponent == 128 {
        if !signed && bits >> 31 != 0 && mantissa == 0 {
            return 0;
        }
        return sign
            | (31 << fraction) as u16
            | if mantissa == 0 {
                0
            } else {
                (mantissa >> (23 - fraction)) as u16 | (1 << (fraction - 1))
            };
    }
    if !signed && bits >> 31 != 0 {
        return 0;
    }
    let maximum = (31 << fraction) - 1;
    if exponent > 15 {
        return sign
            | if signed {
                (31 << fraction) as u16
            } else {
                maximum as u16
            };
    }
    if exponent < -15 - fraction as i32 {
        return sign;
    }
    let (mantissa, shift, base) = if exponent < -14 {
        (
            mantissa | 0x800000,
            (9 - fraction as i32 - exponent) as u32,
            0,
        )
    } else {
        (
            mantissa,
            23 - fraction,
            ((exponent + 15) as u32) << fraction,
        )
    };
    // Round to nearest, ties to even, including carries into the next exponent.
    let result = base + ((mantissa + (1 << (shift - 1)) - 1 + ((mantissa >> shift) & 1)) >> shift);
    sign | if signed { result } else { result.min(maximum) } as u16
}

fn shared_exponent(value: [f32; 4]) -> u32 {
    let rgb =
        [value[0], value[1], value[2]].map(|v| if v.is_nan() { 0. } else { v.clamp(0., 65408.) });
    let maximum = rgb.into_iter().fold(2f32.powi(-16), f32::max);
    let exponent = (maximum.to_bits() + 0x4000) >> 23;
    let scale = f32::from_bits(0x83000000 - (exponent << 23));
    rgb.into_iter()
        .enumerate()
        .fold((exponent - 111) << 27, |word, (c, v)| {
            word | ((v * scale).round_ties_even() as u32) << (c * 9)
        })
}

pub(crate) fn encode(value: [f32; 4], format: u32, output: &mut [MaybeUninit<u8>]) {
    for (out, byte) in output.iter_mut().zip(texel(value, format)) {
        out.write(byte);
    }
}

pub(crate) fn texel(value: [f32; 4], format: u32) -> [u8; 16] {
    match super::texel::component_type(format) {
        0 => encode_bits(value, format),
        _ => super::integer::encode(value, format),
    }
}

pub(crate) fn encode_bits(value: [f32; 4], format: u32) -> [u8; 16] {
    let mut bytes = [0; 16];
    match format {
        68 => bytes[..4].copy_from_slice(&value.map(|v| unorm(v, 255) as u8)),
        1 | 2 => {
            bytes[..4].copy_from_slice(&[2, 1, 0, 3].map(|c| unorm(value[c], 255) as u8));
            if format == 1 {
                bytes[3] = 255;
            }
        }
        3..=6 | 26 | 126 => {
            let word = packed_channels(format).into_iter().zip(value).fold(
                if format == 4 { 0x8000 } else { 0 },
                |word, ((shift, mask), v)| word | (unorm(v, mask) << shift),
            );
            bytes[..4].copy_from_slice(&word.to_le_bytes());
        }
        11..=14 => match format {
            11 => bytes[0] = unorm(value[0], 255) as u8,
            12 => bytes[0] = (unorm(value[0], 15) | unorm(value[3], 15) << 4) as u8,
            13 => bytes[..2].copy_from_slice(&(unorm(value[0], 65535) as u16).to_le_bytes()),
            _ => {
                bytes[0] = unorm(value[0], 255) as u8;
                bytes[1] = unorm(value[3], 255) as u8;
            }
        },
        21 => {
            let word = (snorm(value[0], 15) as u16 & 31)
                | (snorm(value[1], 15) as u16 & 31) << 5
                | (unorm(value[2], 63) as u16) << 10;
            bytes[..2].copy_from_slice(&word.to_le_bytes());
        }
        24 | 33 | 35 | 39..=41 | 55 | 88 | 90 | 130 => {
            for (word, v) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(value) {
                let encoded = if matches!(format, 24 | 33 | 35) {
                    small_float(v, 10, true)
                } else if matches!(format, 39 | 55 | 90 | 130) {
                    snorm(v, 32767) as u16
                } else {
                    unorm(v, 65535) as u16
                };
                word.copy_from_slice(&encoded.to_le_bytes());
            }
        }
        25 | 34 | 36 | 50 => {
            for (word, v) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(value) {
                word.copy_from_slice(&v.to_le_bytes());
            }
        }
        66 => {
            let word = u32::from(small_float(value[0], 6, false))
                | u32::from(small_float(value[1], 6, false)) << 11
                | u32::from(small_float(value[2], 5, false)) << 22;
            bytes[..4].copy_from_slice(&word.to_le_bytes());
        }
        98 => bytes[..4].copy_from_slice(&shared_exponent(value).to_le_bytes()),
        32 => bytes[0] = unorm(value[3], 255) as u8,
        31 => {
            let word = value[..3]
                .iter()
                .enumerate()
                .fold(unorm(value[3], 3) << 30, |word, (i, &v)| {
                    word | (snorm(v, 511) as u32 & 1023) << (10 * i)
                });
            bytes[..4].copy_from_slice(&word.to_le_bytes());
        }
        84 | 93 => {
            for (byte, v) in bytes.iter_mut().zip(value) {
                *byte = unorm(v, 255) as u8;
            }
        }
        20 | 22 | 27..=30 | 95 | 127 | 132 => {
            for (byte, v) in bytes.iter_mut().zip(value) {
                *byte = snorm(v, 127) as u8;
            }
            if matches!(format, 22 | 30) {
                bytes[2] = unorm(value[2], 255) as u8;
                bytes[3] = 255;
            }
        }
        _ => unreachable!(),
    }
    bytes
}

pub(crate) fn border(value: [f32; 4], mut format: u32) -> Option<[f32; 4]> {
    if matches!(format, 147 | 148) {
        return Some(std::array::from_fn(|c| {
            if c == 3 {
                1.
            } else {
                value[c].clamp(if format == 147 { 0. } else { -65504. }, 65504.)
            }
        }));
    }
    if format == 150 {
        return Some(value.map(|v| v.clamp(0., 1.)));
    }
    let sampled = super::compressed::sample_format(format);
    let channels = super::texel::channels(format);
    if sampled != 0 {
        format = sampled;
    }
    match format {
        7..=10 | 38 | 62 | 80 => return Some([value[0].clamp(0., 1.), 0., 0., 1.]),
        61 | 76 | 131 => return Some([value[0], 0., 0., 1.]),
        _ => {}
    }
    let unit = unit(format) as usize;
    if unit == 0 {
        return None;
    }
    // Border values enter the filter, so keep float precision even when the
    // texture's stored components have fewer bits than filtering requires.
    let low = decode(&encode_bits([f32::NEG_INFINITY; 4], format)[..unit], format);
    let high = decode(&encode_bits([f32::INFINITY; 4], format)[..unit], format);
    Some(std::array::from_fn(|c| {
        if channels & (1 << c) == 0 {
            if c == 3 { 1. } else { 0. }
        } else if low[c] == high[c] {
            low[c]
        } else {
            value[c].clamp(low[c], high[c])
        }
    }))
}

#[test]
fn compressed_borders_apply_the_view_channels_after_range_conversion() {
    let color = [-2., 0.125, 2., 70000.];
    assert_eq!(border(color, 108), Some([0., 0., 0., 1.]));
    assert_eq!(border(color, 109), Some([-1., 0., 0., 1.]));
    assert_eq!(border(color, 111), Some([0., 0.125, 0., 1.]));
}
