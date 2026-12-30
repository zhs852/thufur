// Components, bytes per component, signed; zero width denotes packed 10:10:10:2.
pub(crate) fn layout(format: u32) -> Option<(usize, usize, bool)> {
    Some(match format {
        47 | 48 => (4, 4, format == 48),
        51 | 52 => (3, 4, format == 52),
        54 | 56 => (4, 2, format == 56),
        58 | 59 => (2, 4, format == 59),
        65 => (4, 0, false),
        70 | 71 => (4, 1, format == 71),
        73 | 74 => (2, 2, format == 74),
        77 | 78 => (1, 4, format == 78),
        85 | 86 => (2, 1, format == 86),
        89 | 91 => (1, 2, format == 91),
        94 | 96 => (1, 1, format == 96),
        _ => return None,
    })
}

pub(crate) fn unit(format: u32) -> u32 {
    layout(format).map_or(
        0,
        |(n, width, _)| if width == 0 { 4 } else { (n * width) as u32 },
    )
}

pub(crate) fn decode(pixel: &[u8], format: u32) -> [u32; 4] {
    let (n, width, signed) = layout(format).unwrap();
    let mut value = [0, 0, 0, 1];
    if width == 0 {
        let word = u32::from_le_bytes(pixel.try_into().unwrap());
        return [
            word & 1023,
            (word >> 10) & 1023,
            (word >> 20) & 1023,
            word >> 30,
        ];
    }
    for (component, raw) in value[..n].iter_mut().zip(pixel.chunks_exact(width)) {
        *component = match (width, signed) {
            (1, false) => u32::from(raw[0]),
            (1, true) => raw[0] as i8 as i32 as u32,
            (2, false) => u32::from(u16::from_le_bytes(raw.try_into().unwrap())),
            (2, true) => i16::from_le_bytes(raw.try_into().unwrap()) as i32 as u32,
            _ => u32::from_le_bytes(raw.try_into().unwrap()),
        };
    }
    value
}

pub(crate) fn encode(value: [f32; 4], format: u32) -> [u8; 16] {
    let mut bytes = [0; 16];
    let (_, width, signed) = layout(format).unwrap();
    if width == 0 {
        let word = value.into_iter().enumerate().fold(0, |word, (i, v)| {
            word | ((v as u32).min(if i == 3 { 3 } else { 1023 }) << (i * 10))
        });
        bytes[..4].copy_from_slice(&word.to_le_bytes());
        return bytes;
    }
    for (raw, v) in bytes.chunks_exact_mut(width).zip(value) {
        let bits = match (width, signed) {
            (1, false) => u32::from(v as u8),
            (1, true) => v as i8 as i32 as u32,
            (2, false) => u32::from(v as u16),
            (2, true) => v as i16 as i32 as u32,
            (4, false) => v as u32,
            _ => v as i32 as u32,
        };
        raw.copy_from_slice(&bits.to_le_bytes()[..width]);
    }
    bytes
}
