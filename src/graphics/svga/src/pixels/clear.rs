//! ClearView conversions retain nonfinite values in floating-point targets.
use super::{codec, render_unit, srgb_encode};

// Quantize finite values before the shared nearest-even encoder: ClearView's
// float conversions round toward zero, including at subnormal precision.
fn truncate_float(value: f32, fraction: u32) -> f32 {
    let bits = value.to_bits();
    let exponent = ((bits >> 23) & 255) as i32 - 127;
    let shift = 23 - fraction + (-14 - exponent).max(0) as u32;
    f32::from_bits(if shift > 23 {
        bits & 0x8000_0000
    } else {
        bits & !((1 << shift) - 1)
    })
}

pub fn texel(mut value: [f32; 4], format: u32, srgb: bool) -> Option<([u8; 16], usize)> {
    let unit = render_unit(format) as usize;
    if !(1..=16).contains(&unit) || (srgb && !matches!(format, 1 | 2 | 68)) {
        return None;
    }
    let floating = matches!(format, 24 | 25 | 33..=36 | 66);
    for (c, v) in value.iter_mut().enumerate() {
        let (low, high) = match format {
            24 | 33 | 35 => (-65504.0, 65504.0),
            25 | 34 | 36 => (-f32::MAX, f32::MAX),
            66 => (0.0, if c == 2 { 64512.0 } else { 65024.0 }),
            _ => (-f32::MAX, f32::MAX),
        };
        if !floating || v.is_finite() {
            *v = if v.is_nan() { 0.0 } else { v.clamp(low, high) };
            *v = match format {
                24 | 33 | 35 => truncate_float(*v, 10),
                66 => truncate_float(*v, if c == 2 { 5 } else { 6 }),
                _ => *v,
            };
        }
        if srgb && c < 3 {
            *v = srgb_encode(f64::from(v.clamp(0.0, 1.0))) as f32;
        }
    }
    Some((codec::texel(value, format), unit))
}
