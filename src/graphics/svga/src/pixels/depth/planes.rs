use std::mem::MaybeUninit;

pub fn storage_format(format: u32) -> u32 {
    match format {
        7..=10 | 61 | 76 | 80 => format,
        118 => 8,
        38 | 119 | 120 => 9,
        _ => 0,
    }
}

pub fn unit(format: u32) -> u32 {
    match storage_format(format) {
        8 | 10 => 2,
        61 => 8,
        7 | 9 | 76 | 80 => 4,
        _ => 0,
    }
}

pub(crate) fn spans(
    width: u32,
    height: u32,
    format: u32,
    pitch: usize,
    stencil: bool,
) -> Option<(usize, usize)> {
    let format = storage_format(format);
    let raw = unit(format) as usize;
    let plane = if stencil {
        1
    } else if format == 8 {
        2
    } else {
        4
    };
    if raw == 0
        || !(1..=crate::mips::DIMENSION).contains(&width)
        || !(1..=crate::mips::DIMENSION).contains(&height)
        || stencil && !matches!(format, 9 | 10 | 61 | 80)
        || pitch < width as usize * plane
        || pitch > crate::mips::DIMENSION as usize * 8 + 256
    {
        return None;
    }
    Some((
        width as usize * height as usize * raw,
        pitch.checked_mul(height as usize)?,
    ))
}

pub(crate) fn pack(
    source: &[u8],
    output: &mut [MaybeUninit<u8>],
    width: usize,
    height: usize,
    format: u32,
    pitch: usize,
    stencil: bool,
) {
    let format = storage_format(format);
    let raw = unit(format) as usize;
    let plane = if stencil {
        1
    } else if format == 8 {
        2
    } else {
        4
    };
    for y in 0..height {
        for x in 0..width {
            let source = &source[(y * width + x) * raw..][..raw];
            let mut value = [0; 4];
            if stencil {
                value[0] = match format {
                    9 => source[0],
                    10 => source[0] & 1,
                    61 => source[4],
                    _ => source[3],
                };
            } else if format == 7 {
                value = super::encode(u32::from_le_bytes(source.try_into().unwrap())).to_le_bytes();
            } else if format == 9 {
                let depth = u32::from_le_bytes(source.try_into().unwrap()) >> 8;
                value = (depth as f32 / 16777215.).to_le_bytes();
            } else if format == 10 {
                let depth = u16::from_le_bytes(source.try_into().unwrap()) >> 1;
                value = (f32::from(depth) / 32767.).to_le_bytes();
            } else if format == 80 {
                let depth = u32::from_le_bytes(source.try_into().unwrap()) & 0xffffff;
                value = (depth as f32 / 16777215.).to_le_bytes();
            } else {
                value[..plane].copy_from_slice(&source[..plane]);
            }
            for (out, byte) in output[y * pitch + x * plane..][..plane]
                .iter_mut()
                .zip(value)
            {
                out.write(byte);
            }
        }
    }
}

pub(crate) fn unpack(
    source: &[u8],
    output: &mut [u8],
    width: usize,
    height: usize,
    format: u32,
    pitch: usize,
    stencil: bool,
) -> bool {
    let format = storage_format(format);
    let raw = unit(format) as usize;
    let plane = if stencil {
        1
    } else if format == 8 {
        2
    } else {
        4
    };
    for y in 0..height {
        for x in 0..width {
            let source = &source[y * pitch + x * plane..][..plane];
            let output = &mut output[(y * width + x) * raw..][..raw];
            if stencil {
                match format {
                    9 => output[0] = source[0],
                    10 => output[0] = (output[0] & !1) | (source[0] & 1),
                    61 => output[4..].copy_from_slice(&u32::from(source[0]).to_le_bytes()),
                    _ => output[3] = source[0],
                }
            } else if format == 7 {
                let Some(word) = super::merge(
                    u32::from_le_bytes(source.try_into().unwrap()),
                    u32::from_le_bytes(output.as_ref().try_into().unwrap()),
                ) else {
                    return false;
                };
                output.copy_from_slice(&word.to_le_bytes());
            } else if format == 9 {
                let depth =
                    (f32::from_le_bytes(source.try_into().unwrap()) * 16777215.).round() as u32;
                output[1..].copy_from_slice(&depth.min(0xffffff).to_le_bytes()[..3]);
            } else if format == 10 {
                let depth =
                    (f32::from_le_bytes(source.try_into().unwrap()) * 32767.).round() as u16;
                let word = (depth.min(32767) << 1) | u16::from(output[0] & 1);
                output.copy_from_slice(&word.to_le_bytes());
            } else if format == 80 {
                let depth =
                    (f32::from_le_bytes(source.try_into().unwrap()) * 16777215.).round() as u32;
                output[..3].copy_from_slice(&depth.min(0xffffff).to_le_bytes()[..3]);
            } else {
                output[..plane].copy_from_slice(source);
            }
        }
    }
    true
}
