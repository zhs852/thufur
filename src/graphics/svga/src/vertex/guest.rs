use super::formats::size;
use std::ffi::CStr;
use zerocopy::FromZeros;

pub(crate) fn divisor_instances(value: u32) -> u32 {
    let count = value & 0x3fff_ffff;
    if count == 0 || value >> 30 == 3 {
        0
    } else if value >> 30 == 1 {
        count
    } else {
        1
    }
}

#[repr(C)]
#[derive(Clone, Default, FromZeros)]
pub struct GuestState {
    pub counts: [u32; 3],
    pub streams: [[u32; 3]; 32],
    pub declarations: [[u32; 2]; 32],
    pub divisors: [u32; 32],
}

fn element_stream(word: u32, element: usize) -> usize {
    let stream = (word >> 16) as usize & 255;
    if stream & 128 != 0 {
        stream & 127
    } else {
        element
    }
}

pub fn guest_state(kind: u32, words: &[u32]) -> Result<(), &'static CStr> {
    let unit = match kind {
        0 => 3,
        1 => 2,
        2 => 1,
        _ => return Err(c"invalid vertex state kind"),
    };
    if words.len() < 2 || words[1] > 32 || words.len() != 2 + words[1] as usize * unit {
        return Err(c"invalid vertex state length or count");
    }
    for (i, entry) in words[2..].chunks_exact(unit).enumerate() {
        if kind == 1
            && (element_stream(entry[0], i) >= 32
                || size(entry[0] >> 24) == 0
                || entry[1] & 255 != 0
                || (entry[1] >> 8) & 255 >= 13
                || entry[1] >> 24 != 0)
        {
            return Err(c"unsupported vertex declaration type, method or stream");
        }
        if kind == 2 && divisor_instances(entry[0]) == 0 {
            return Err(c"invalid vertex divisor");
        }
    }
    Ok(())
}

pub struct GuestDraw {
    pub first: u32,
    pub count: u32,
    pub words: [u32; 3 + 16 * 10 + 7],
}

pub fn guest_draw(
    state: &GuestState,
    indexed: bool,
    words: &[u32],
) -> Result<GuestDraw, &'static CStr> {
    if words.len() != if indexed { 7 } else { 4 } {
        return Err(c"invalid guest-backed draw length");
    }
    let declarations = state.counts[1] as usize;
    if !(1..=16).contains(&declarations) || state.counts[0] > 32 || state.counts[2] > 32 {
        return Err(c"guest-backed draw requires bounded vertex state");
    }
    let mut draw = GuestDraw {
        first: if indexed { 0 } else { words[2] },
        count: (3 + declarations * 10 + 7) as u32,
        words: [0; 3 + 16 * 10 + 7],
    };
    draw.words[..3].copy_from_slice(&[words[0], declarations as u32, 1]);
    let range = 3 + declarations * 9;
    for (i, element) in state.declarations[..declarations].iter().enumerate() {
        let stream = element_stream(element[0], i);
        if stream >= state.counts[0] as usize {
            return Err(c"vertex declaration names an unbound stream");
        }
        let binding = state.streams[stream];
        let divisor = if stream < state.counts[2] as usize {
            state.divisors[stream]
        } else {
            1
        };
        if divisor_instances(divisor) == 0 {
            return Err(c"invalid vertex divisor");
        }
        let offset = binding[2]
            .checked_add(element[0] & 0xffff)
            .ok_or(c"vertex stream offset exceeds its address range")?;
        draw.words[3 + i * 9..3 + (i + 1) * 9].copy_from_slice(&[
            element[0] >> 24,
            element[1] & 255,
            (element[1] >> 8) & 255,
            (element[1] >> 16) & 255,
            binding[0],
            offset,
            binding[1],
            0,
            0,
        ]);
        draw.words[range + 7 + i] = divisor;
    }
    if indexed {
        // Public DRAW_INDEXED byte fields separate unaligned little-endian words.
        let mut packed = [0; 28];
        for (word, bytes) in words.iter().zip(packed.as_chunks_mut::<4>().0.iter_mut()) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        let word = |at| u32::from_le_bytes(packed[at..at + 4].try_into().unwrap());
        if word(5) == u32::MAX || packed[22..].iter().any(|&byte| byte != 0) {
            return Err(c"indexed draw requires an index buffer and zero padding");
        }
        draw.words[range..range + 7].copy_from_slice(&[
            packed[4].into(),
            word(18),
            word(5),
            word(9),
            packed[13].into(),
            packed[13].into(),
            word(14),
        ]);
    } else {
        if words[3] & !255 != 0 {
            return Err(c"guest-backed draw padding must be zero");
        }
        draw.words[range..range + 3].copy_from_slice(&[words[3], words[1], u32::MAX]);
    }
    Ok(draw)
}
