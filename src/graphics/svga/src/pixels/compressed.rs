use std::mem::MaybeUninit;
mod encode;
pub(crate) use encode::block as encode_block;

pub fn unit(format: u32) -> Option<u32> {
    match format {
        15 | 108 | 109 => Some(8),
        16..=19 | 111 | 112 | 147 | 148 | 150 => Some(16),
        _ => None,
    }
}

pub fn sample_format(format: u32) -> u32 {
    match format {
        15..=19 => 2,
        108 | 111 => 40,
        109 | 112 => 39,
        147 | 148 | 150 => format,
        _ => 0,
    }
}

pub fn native(format: u32) -> bool {
    matches!(format, 147 | 148 | 150)
}

fn palette(block: &[u8], maximum: u32) -> [u32; 8] {
    let (a, b) = (
        u32::from(block[0]) * maximum / 255,
        u32::from(block[1]) * maximum / 255,
    );
    let mut values = [a, b, 0, 0, 0, 0, 0, maximum];
    let steps = if a > b { 7 } else { 5 };
    for i in 1..steps {
        values[i as usize + 1] = ((steps - i) * a + i * b) / steps;
    }
    values
}

fn rgtc(block: &[u8], signed: bool) -> [[u8; 4]; 16] {
    let mut pixels = [[0; 4]; 16];
    for (channel, block) in block.as_chunks::<8>().0.iter().enumerate() {
        let values = if signed {
            let [a, b] = [block[0], block[1]].map(|v| i32::from((v as i8).max(-127)));
            let mut values = [a * 32767 / 127, b * 32767 / 127, 0, 0, 0, 0, -32767, 32767];
            let steps = if a > b { 7 } else { 5 };
            for i in 1..steps {
                values[i as usize + 1] = ((steps - i) * a + i * b) * 32767 / (steps * 127);
            }
            values.map(|v| v as u32)
        } else {
            palette(block, 65535)
        };
        let indices = u64::from_le_bytes(*block) >> 16;
        for (i, pixel) in pixels.iter_mut().enumerate() {
            let value = values[(indices >> (3 * i) & 7) as usize] as u16;
            pixel[channel * 2..channel * 2 + 2].copy_from_slice(&value.to_le_bytes());
        }
    }
    pixels
}

fn dxt(block: &[u8], format: u32) -> [[u8; 4]; 16] {
    let color = &block[block.len() - 8..];
    let a = u16::from_le_bytes([color[0], color[1]]);
    let b = u16::from_le_bytes([color[2], color[3]]);
    let rgb = |v: u16| {
        let (r, g, b) = ((v >> 11) as u8, ((v >> 5) & 63) as u8, (v & 31) as u8);
        [b << 3 | b >> 2, g << 2 | g >> 4, r << 3 | r >> 2, 255]
    };
    let mut colors = [rgb(a), rgb(b), [0; 4], [0; 4]];
    let transparent = format == 15 && a <= b;
    let endpoints = [colors[0], colors[1]];
    for (channel, (&a, &b)) in endpoints[0][..3].iter().zip(&endpoints[1][..3]).enumerate() {
        let (a, b) = (u16::from(a), u16::from(b));
        colors[2][channel] = if transparent {
            ((a + b) / 2) as u8
        } else {
            ((2 * a + b) / 3) as u8
        };
        if !transparent {
            colors[3][channel] = ((a + 2 * b) / 3) as u8;
        }
    }
    colors[2][3] = 255;
    colors[3][3] = if transparent { 0 } else { 255 };
    let indices = u32::from_le_bytes(color[4..].try_into().unwrap());
    let alpha = if format >= 18 {
        palette(block, 255)
    } else {
        [0; 8]
    };
    let alpha_bits = if format >= 18 {
        u64::from_le_bytes(block[..8].try_into().unwrap()) >> 16
    } else {
        u64::from_le_bytes(block[..8].try_into().unwrap())
    };
    std::array::from_fn(|i| {
        let mut pixel = colors[(indices >> (i * 2) & 3) as usize];
        if matches!(format, 16 | 17) {
            pixel[3] = ((alpha_bits >> (i * 4) & 15) * 17) as u8;
        } else if format >= 18 {
            pixel[3] = alpha[(alpha_bits >> (i * 3) & 7) as usize] as u8;
        }
        pixel
    })
}

pub(crate) fn decode(
    source: &[u8],
    output: &mut [MaybeUninit<[u8; 4]>],
    width: usize,
    height: usize,
    format: u32,
) {
    decode_with(source, width, height, format, |index, pixel| {
        output[index].write(pixel);
    });
}

pub(crate) fn decode_with(
    source: &[u8],
    width: usize,
    height: usize,
    format: u32,
    mut write: impl FnMut(usize, [u8; 4]),
) {
    let unit = unit(format).unwrap() as usize;
    for (index, block) in source.chunks_exact(unit).enumerate() {
        let pixels = if matches!(format, 108 | 109 | 111 | 112) {
            rgtc(block, matches!(format, 109 | 112))
        } else {
            dxt(block, format)
        };
        let columns = width.div_ceil(4);
        let rows = height.div_ceil(4);
        let (bx, by, z) = (
            index % columns * 4,
            index / columns % rows * 4,
            index / (columns * rows),
        );
        for (i, pixel) in pixels.into_iter().enumerate() {
            let (x, y) = (bx + i % 4, by + i / 4);
            if x < width && y < height {
                write((z * height + y) * width + x, pixel);
            }
        }
    }
}
