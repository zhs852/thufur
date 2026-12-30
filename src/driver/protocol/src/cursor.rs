use crate::registers::{CURSOR_DIMENSION, CURSOR_HEADER_BYTES};

#[derive(Clone, Copy)]
pub struct Shape {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub hot_x: u32,
    pub hot_y: u32,
}

impl Shape {
    pub fn source_bytes(self) -> Option<usize> {
        if self.width == 0
            || self.height == 0
            || self.width > CURSOR_DIMENSION
            || self.height > CURSOR_DIMENSION
        {
            return None;
        }
        let row = match self.format {
            1 => self.width.div_ceil(8),
            2 | 4 => self.width * 4,
            _ => return None,
        };
        if self.pitch < row || self.pitch > CURSOR_DIMENSION * 4 {
            return None;
        }
        Some((self.pitch * self.height * if self.format == 1 { 2 } else { 1 }) as usize)
    }

    pub fn encode(self, source: &[u8], output: &mut [u8]) -> Option<usize> {
        if self.source_bytes()? != source.len()
            || self.hot_x >= self.width
            || self.hot_y >= self.height
        {
            return None;
        }
        let bytes = CURSOR_HEADER_BYTES + (self.width * self.height * 4) as usize;
        if output.len() < bytes {
            return None;
        }
        if self.format == 4
            && (0..self.height as usize).any(|y| {
                (0..self.width as usize)
                    .any(|x| !matches!(source[y * self.pitch as usize + x * 4 + 3], 0 | 255))
            })
        {
            return None;
        }
        output[..CURSOR_HEADER_BYTES].fill(0);
        output[..4].copy_from_slice(&self.width.to_le_bytes());
        output[4..8].copy_from_slice(&self.height.to_le_bytes());
        output[8..12].copy_from_slice(&u32::from(self.format != 2).to_le_bytes());
        output[12..16].copy_from_slice(&(self.hot_x | self.hot_y << 16).to_le_bytes());
        for y in 0..self.height as usize {
            for x in 0..self.width as usize {
                let row = y * self.pitch as usize;
                let pixel = if self.format == 1 {
                    let mask = 0x80 >> (x % 8);
                    let and = source[row + x / 8] & mask != 0;
                    let xor = source[(self.pitch * self.height) as usize + row + x / 8] & mask != 0;
                    (if and { 0 } else { 0xff000000 }) | if xor { 0xffffff } else { 0 }
                } else {
                    let offset = row + x * 4;
                    let value = u32::from_le_bytes(source[offset..offset + 4].try_into().unwrap());
                    if self.format == 4 {
                        value ^ 0xff000000
                    } else {
                        value
                    }
                };
                let offset = CURSOR_HEADER_BYTES + (y * self.width as usize + x) * 4;
                output[offset..offset + 4].copy_from_slice(&pixel.to_le_bytes());
            }
        }
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_masks_pitch_and_atomic_rejection() {
        let mut out = [0xa5; 32];
        let mono = Shape {
            width: 4,
            height: 1,
            pitch: 4,
            format: 1,
            hot_x: 3,
            hot_y: 0,
        };
        assert_eq!(
            mono.encode(&[0x30, 0, 0, 0, 0x50, 0, 0, 0], &mut out),
            Some(32)
        );
        let pixels: [u32; 4] = core::array::from_fn(|i| {
            u32::from_le_bytes(out[16 + i * 4..20 + i * 4].try_into().unwrap())
        });
        assert_eq!(pixels, [0xff000000, 0xffffffff, 0, 0xffffff]);
        assert_eq!(&out[12..16], &[3, 0, 0, 0]);
        let beyond = Shape { hot_x: 4, ..mono };
        assert_eq!(
            beyond.encode(&[0x30, 0, 0, 0, 0x50, 0, 0, 0], &mut out),
            None
        );
        let color = Shape {
            width: 1,
            height: 1,
            pitch: 8,
            format: 2,
            hot_x: 0,
            hot_y: 0,
        };
        assert_eq!(
            color.encode(&[1, 2, 3, 128, 9, 9, 9, 9], &mut out),
            Some(20)
        );
        assert_eq!(&out[16..20], &[1, 2, 3, 128]);
        let masked = Shape { format: 4, ..color };
        let before = out;
        assert_eq!(masked.encode(&[1, 2, 3, 128, 0, 0, 0, 0], &mut out), None);
        assert_eq!(out, before);
        assert_eq!(
            masked.encode(&[1, 2, 3, 255, 0, 0, 0, 0], &mut out),
            Some(20)
        );
        assert_eq!(&out[16..20], &[1, 2, 3, 0]);
    }
}
