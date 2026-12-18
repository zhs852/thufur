//! Messages for displays backed by shared memory.

pub const FRAME_MESSAGE: u32 = 0x4452_5046;
pub const HEAD_REMOVED: u32 = 0x4452_5052;
pub const POINTER_MESSAGE: u32 = 0x4452_5043;

/// A frame returns as its sequence once its last reader lets go.
/// Pointer messages use x and y for the hot spot and primary for visibility.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Message {
    pub kind: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub sequence: u64,
    pub head: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
    pub off: bool,
}

impl Message {
    pub const SIZE: usize = 40;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        let words = [
            self.kind,
            self.width,
            self.height,
            self.stride,
            self.sequence as u32,
            (self.sequence >> 32) as u32,
            self.head,
            self.x as u32,
            self.y as u32,
            u32::from(self.primary) | u32::from(self.off) << 1,
        ];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    /// The message in `bytes`, or `None` for a malformed one.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::SIZE {
            return None;
        }
        let words = bytes.as_chunks::<4>().0;
        let word = |at: usize| u32::from_le_bytes(words[at]);
        let flags = word(9);
        let message = Self {
            kind: word(0),
            width: word(1),
            height: word(2),
            stride: word(3),
            sequence: u64::from(word(4)) | u64::from(word(5)) << 32,
            head: word(6),
            x: word(7) as i32,
            y: word(8) as i32,
            primary: flags & 1 != 0,
            off: flags & 2 != 0,
        };
        let valid = match message.kind {
            FRAME_MESSAGE => message.sides(super::MAX_DIMENSION),
            POINTER_MESSAGE => {
                message.sides(super::MAX_POINTER)
                    && (message.x as u32) < message.width
                    && (message.y as u32) < message.height
            }
            HEAD_REMOVED => message.width == 0 && message.height == 0 && message.stride == 0,
            _ => false,
        };
        (valid && flags < 4 && message.head < super::HEADS && message.sequence != 0)
            .then_some(message)
    }

    fn sides(&self, max: u32) -> bool {
        (1..=max).contains(&self.width)
            && (1..=max).contains(&self.height)
            && self.stride >= self.width * 4
            && self.stride.is_multiple_of(16)
    }
}
