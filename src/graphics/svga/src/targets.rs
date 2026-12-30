use crate::{format, state::BLEND_STATES};
use std::{ffi::c_void, ops::Range};
use zerocopy::FromZeros;

/// DX binds eight views; traditional devices use at most four.
pub const COLOR_TARGETS: usize = 8;

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ColorTarget {
    pub surface: u32,
    pub face: u32,
    pub level: u32,
    pub write_mask: u32,
    pub srgb: u32,
    pub blend: [u32; BLEND_STATES],
    pub view_format: u32,
    pub buffer: *mut c_void,
    pub layers: u32,
}
impl ColorTarget {
    fn bound(&self) -> bool {
        self.surface != u32::MAX
    }
    fn layers(&self) -> Range<u64> {
        let face = u64::from(self.face);
        face..face + u64::from(self.layers.max(1))
    }
    fn overlaps(&self, other: &Self) -> bool {
        let (a, b) = (self.layers(), other.layers());
        self.surface == other.surface
            && self.level == other.level
            && a.start < b.end
            && b.start < a.end
    }
}

pub fn valid(colors: &[ColorTarget; COLOR_TARGETS]) -> bool {
    colors.iter().enumerate().all(|(i, color)| {
        color.write_mask <= 0b1111
            && if color.bound() {
                colors[..i].iter().all(|previous| !previous.overlaps(color))
            } else {
                color.face == 0 && color.level == 0 && color.view_format == 0 && color.layers == 0
            }
    })
}

pub fn write_mask(format: u32, mask: u32) -> u32 {
    mask & match format {
        format::ALPHA8 => 0b1000,
        format::X8R8G8B8 | format::X1R5G5B5 => 0b0111,
        _ => 0b1111,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(surface: u32, face: u32, layers: u32) -> ColorTarget {
        ColorTarget {
            surface,
            face,
            layers,
            write_mask: 0b1111,
            ..ColorTarget::new_zeroed()
        }
    }

    #[test]
    fn views_bind_apart() {
        let unbound = ColorTarget {
            surface: u32::MAX,
            ..ColorTarget::new_zeroed()
        };
        let mut colors = [unbound; COLOR_TARGETS];
        colors[0] = view(1, 0, 2);
        colors[2] = view(1, 2, 0);
        assert!(valid(&colors));
        colors[2].face = 1;
        assert!(!valid(&colors), "layer 1 is bound twice");
        colors[2] = view(2, 1, 0);
        colors[3].layers = 1;
        assert!(!valid(&colors), "an absent view has no layers");
        colors[3].layers = 0;
        colors[1].write_mask = 0b1_0000;
        assert!(!valid(&colors));
    }
}
