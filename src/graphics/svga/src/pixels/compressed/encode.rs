mod color;
mod scalar;

fn signed(values: [f32; 16], mask: u32) -> [u8; 8] {
    let values = values.map(|v| (v.clamp(-1., 1.) * 127.).round() as i32);
    let used = || {
        values
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
    };
    let (a, b) = if mask == 0xffff {
        (*values.iter().max().unwrap(), *values.iter().min().unwrap())
    } else {
        (
            *used().map(|(_, v)| v).max().unwrap(),
            *used().map(|(_, v)| v).min().unwrap(),
        )
    };
    let mut palette = [a * 7, b * 7, 0, 0, 0, 0, 0, 0];
    if a > b {
        for i in 1..7 {
            palette[i + 1] = (7 - i as i32) * a + i as i32 * b;
        }
    }
    let mut bits = 0u64;
    for (i, value) in used() {
        let index = palette
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| (*value * 7 - **p).abs())
            .unwrap()
            .0;
        bits |= (index as u64) << (3 * i);
    }
    let mut output = [0; 8];
    output[0] = a as i8 as u8;
    output[1] = b as i8 as u8;
    output[2..].copy_from_slice(&bits.to_le_bytes()[..6]);
    output
}

pub(crate) fn block(pixels: [[f32; 4]; 16], mask: u32, format: u32) -> [u8; 16] {
    let mut output = [0; 16];
    let mask = mask & 0xffff;
    if mask == 0 {
        return output;
    }
    if matches!(format, 109 | 112) {
        output[..8].copy_from_slice(&signed(pixels.map(|p| p[0]), mask));
        if format == 112 {
            output[8..].copy_from_slice(&signed(pixels.map(|p| p[1]), mask));
        }
        return output;
    }
    if matches!(format, 108 | 111) {
        output[..8].copy_from_slice(&scalar::block(
            pixels.map(|p| (p[0] * 255.).round() as u8),
            mask,
        ));
        if format == 111 {
            output[8..].copy_from_slice(&scalar::block(
                pixels.map(|p| (p[1] * 255.).round() as u8),
                mask,
            ));
        }
        return output;
    }
    let pixels = pixels.map(|p| p.map(|v| (v * 255.).round() as u8));
    match format {
        15 => output[..8].copy_from_slice(&color::block(&pixels, mask, true)),
        16..=19 => {
            if matches!(format, 16 | 17) {
                for (i, pixel) in pixels.iter().enumerate() {
                    if mask & (1 << i) != 0 {
                        let alpha = (u16::from(pixel[3]) * 15 + 127) / 255;
                        output[i / 2] |= (alpha as u8) << (4 * (i % 2));
                    }
                }
            } else {
                output[..8].copy_from_slice(&scalar::block(pixels.map(|p| p[3]), mask));
            }
            output[8..].copy_from_slice(&color::block(&pixels, mask, false));
        }
        _ => unreachable!(),
    }
    output
}
