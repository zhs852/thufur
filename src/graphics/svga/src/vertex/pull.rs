#![forbid(unsafe_code)]

#[repr(C)]
#[derive(Default)]
pub struct Format {
    pub unit: u32,
    pub components: u32,
    pub bits: u32,
    pub kind: u32,
    pub flags: u32,
}

pub fn format(value: u32) -> Format {
    let (components, bits, kind, flags) = match value {
        0..=3 => (value + 1, 32, 1, 0),
        4 => (4, 8, 3, 2),
        8 => (4, 8, 3, 0),
        9 | 10 => (if value == 9 { 2 } else { 4 }, 16, 4, 0),
        11 | 12 => (if value == 11 { 2 } else { 4 }, 16, 3, 0),
        15 | 16 => (if value == 15 { 2 } else { 4 }, 16, 2, 0),
        super::VERTEX_ID => (1, 32, 9, 0),
        0x100..=0x1ff => {
            let raw = value & 255;
            if let Some((n, bytes, signed)) = crate::pixels::integer::layout(raw) {
                (
                    n as u32,
                    bytes as u32 * 8,
                    if bytes == 0 { 7 } else { 5 },
                    u32::from(signed),
                )
            } else {
                match raw {
                    1 => (3, 8, 3, 2),
                    33 => (1, 16, 2, 0),
                    66 => (3, 0, 8, 0),
                    84 => (2, 8, 3, 0),
                    88 => (1, 16, 3, 0),
                    90 => (1, 16, 4, 0),
                    93 => (1, 8, 3, 0),
                    95 => (1, 8, 4, 0),
                    126 => (4, 0, 6, 0),
                    127 => (4, 8, 4, 0),
                    132 => (2, 8, 4, 0),
                    _ => return Format::default(),
                }
            }
        }
        _ => return Format::default(),
    };
    Format {
        unit: super::size(value),
        components,
        bits,
        kind,
        flags,
    }
}
