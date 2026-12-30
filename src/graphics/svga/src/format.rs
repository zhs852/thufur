use crate::{pixels, transfer::Layout};

pub(crate) const X8R8G8B8: u32 = 1;
pub(crate) const R5G6B5: u32 = 3;
pub(crate) const X1R5G5B5: u32 = 4;
const Z_D32: u32 = 7;
const Z_D16: u32 = 8;
const Z_D24S8: u32 = 9;
const Z_D15S1: u32 = 10;
pub(crate) const ALPHA8: u32 = 32;
const Z_D24X8: u32 = 38;
const UYVY: u32 = 42;
const YUY2: u32 = 43;
const NV12: u32 = 44;
const Z_DF16: u32 = 118;
const Z_DF24: u32 = 119;
const Z_D24S8_INT: u32 = 120;
const YV12: u32 = 121;

pub fn video(format: u32) -> bool {
    (UYVY..=NV12).contains(&format) || format == YV12
}

pub fn srgb(format: u32) -> bool {
    matches!(format, 69 | 102 | 104 | 106 | 115 | 117 | 151)
}

pub fn packed_rgb(format: u32) -> bool {
    matches!(format, 99 | 100)
}

pub fn planes(format: u32) -> u32 {
    match format {
        YV12 => 3,
        NV12 => 2,
        _ => 1,
    }
}

pub fn packed_depth(format: u32) -> bool {
    matches!(
        format,
        61 | 76 | 80 | Z_D32 | Z_D15S1 | Z_D24S8 | Z_D24X8 | Z_DF24 | Z_D24S8_INT
    )
}

pub fn depth16(format: u32) -> bool {
    matches!(format, Z_D16 | Z_DF16)
}

pub fn stencil(format: u32) -> bool {
    matches!(format, 61 | 80 | Z_D15S1 | Z_D24S8 | Z_D24S8_INT)
}

pub fn stencil_view(format: u32) -> bool {
    matches!(format, 63 | 82)
}

pub fn raw_depth(format: u32) -> bool {
    (Z_DF16..=Z_D24S8_INT).contains(&format)
}

pub fn depth_alias(format: u32) -> u32 {
    match format {
        Z_DF16 => Z_D16,
        Z_DF24 => Z_D24X8,
        Z_D24S8_INT => Z_D24S8,
        _ => format,
    }
}

pub fn image_bytes(layout: &Layout) -> u64 {
    if planes(layout.format) > 1 {
        let columns = u64::from(layout.image_width.div_ceil(2));
        return columns * u64::from(layout.image_height.div_ceil(2)) * 6;
    }
    let rows = if pixels::compressed::unit(layout.format).is_some() {
        4
    } else {
        1
    };
    let paired = matches!(layout.format, UYVY | YUY2) || packed_rgb(layout.format);
    let columns = if paired { 2 } else { rows };
    u64::from(layout.image_width.div_ceil(columns))
        * u64::from(layout.image_height.div_ceil(rows))
        * u64::from(layout.image_depth)
        * u64::from(layout.unit)
}

pub fn depth_mask(depth: i32, channel: u32) -> u32 {
    let masks: [u32; 3] = match depth {
        15 => [0x7c00, 0x03e0, 0x001f],
        16 => [0xf800, 0x07e0, 0x001f],
        24 | 32 => [0xff0000, 0x00ff00, 0x0000ff],
        _ => return 0,
    };
    masks[channel as usize]
}
