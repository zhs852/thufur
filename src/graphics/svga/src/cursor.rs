#![forbid(unsafe_code)]

pub(crate) const DIMENSION: u32 = 512;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub and_depth: u32,
    pub xor_depth: u32,
}

impl Layout {
    pub fn words(self) -> Option<usize> {
        if !(1..=DIMENSION).contains(&self.width)
            || !(1..=DIMENSION).contains(&self.height)
            || self.hot_x >= self.width
            || self.hot_y >= self.height
        {
            return None;
        }
        let row = match (self.and_depth, self.xor_depth) {
            (0, 0) => self.width,
            (1, 1) => 2 * self.width.div_ceil(32),
            (1, 32) => self.width.div_ceil(32) + self.width,
            _ => return None,
        };
        Some((row * self.height) as usize)
    }
}

pub fn decode(layout: Layout, source: &[u32], output: &mut [u32]) -> bool {
    if layout.words() != Some(source.len())
        || output.len() != (layout.width * layout.height) as usize
    {
        return false;
    }
    let width = layout.width as usize;
    let pitch = width.div_ceil(32);
    let xor_first = pitch * layout.height as usize;
    for (index, output) in output.iter_mut().enumerate() {
        if layout.and_depth == 0 {
            *output = source[index];
            continue;
        }
        let (x, y) = (index % width, index / width);
        // Bitmap bytes are MSB-first; each row is padded to a DWORD.
        let bit = (x % 32 / 8) * 8 + 7 - x % 8;
        let keep = (source[y * pitch + x / 32] >> bit) & 1;
        let color = if layout.xor_depth == 1 {
            0xffffff * ((source[xor_first + y * pitch + x / 32] >> bit) & 1)
        } else {
            source[xor_first + index] & 0xffffff
        };
        // Opaque pixels replace; zero-alpha pixels XOR RGB, including zero
        // for transparency. The native cursor carries the explicit mask mode.
        *output = color | if keep == 0 { 0xff000000 } else { 0 };
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_definition_preserves_shape() {
        let layout = Layout {
            width: 2,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            and_depth: 0,
            xor_depth: 0,
        };
        let mut pixels = [0; 2];
        assert!(decode(layout, &[0x80402010, 0xff123456], &mut pixels));
        for invalid in [
            Layout { hot_x: 2, ..layout },
            Layout {
                and_depth: 1,
                xor_depth: 16,
                ..layout
            },
        ] {
            assert!(!decode(invalid, &[1, 2], &mut pixels));
            assert_eq!(pixels, [0x80402010, 0xff123456]);
        }
    }
}
