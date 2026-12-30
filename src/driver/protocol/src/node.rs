use crate::registers::{DISPLAY_STRIDE, MAX_DISPLAYS, NODE_COUNT, NODE_STRIDE, REG_DISPLAY_BASE};

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    Render,
    Copy,
}

impl Node {
    pub const ALL: [Self; NODE_COUNT as usize] = [Self::Render, Self::Copy];

    pub const fn from_ordinal(ordinal: u32) -> Option<Self> {
        match ordinal {
            0 => Some(Self::Render),
            1 => Some(Self::Copy),
            _ => None,
        }
    }

    pub const fn ordinal(self) -> u32 {
        self as u32
    }

    pub const fn register(self, offset: u64) -> u64 {
        assert!(offset < NODE_STRIDE && offset & 7 == 0);
        self.ordinal() as u64 * NODE_STRIDE + offset
    }
}

const _: () = assert!(REG_DISPLAY_BASE + MAX_DISPLAYS as u64 * DISPLAY_STRIDE <= NODE_STRIDE);
const _: () = assert!(NODE_COUNT as u64 * NODE_STRIDE <= 4096);
