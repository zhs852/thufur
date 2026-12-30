use crate::registers::PAGE_BYTES;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceMode {
    pub mode: Option<Mode>,
    pub pitch: u64,
}

impl SourceMode {
    pub fn encode(self) -> [u8; crate::registers::DISPLAY_MODE_BYTES] {
        let mut bytes = [0; crate::registers::DISPLAY_MODE_BYTES];
        bytes[..8].copy_from_slice(&self.mode.map_or(0, Mode::encode).to_le_bytes());
        bytes[8..].copy_from_slice(&self.pitch.to_le_bytes());
        bytes
    }
}

pub const MAX_MODE_SIDE: u32 = 8192;

const MILLIHZ_NS: u128 = 1_000_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

impl Mode {
    pub fn decode(word: u64) -> Option<Self> {
        let mode = Self {
            width: word as u32 & 0xffff,
            height: (word >> 16) as u32 & 0xffff,
            refresh: (word >> 32) as u32,
        };
        (mode.width != 0
            && mode.height != 0
            && mode.width <= 8192
            && mode.height <= 8192
            && mode.refresh != 0)
            .then_some(mode)
    }

    pub fn encode(self) -> u64 {
        u64::from(self.width) | (u64::from(self.height) << 16) | (u64::from(self.refresh) << 32)
    }

    pub fn bytes(self, pitch: u64, segment: u64) -> Option<u64> {
        let bytes = pitch.checked_mul(u64::from(self.height))?;
        (pitch & 255 == 0 && pitch >= u64::from(self.width) * 4 && bytes <= segment)
            .then_some(bytes)
    }

    pub fn primary(self, pitch: u64, offset: u64, segment: u64) -> bool {
        offset & (PAGE_BYTES - 1) == 0
            && self
                .bytes(pitch, segment)
                .is_some_and(|bytes| offset <= segment - bytes)
    }

    /// Count whole frames without accumulating the rounding of each period.
    pub fn frames(self, elapsed_ns: u64) -> u64 {
        ((u128::from(elapsed_ns) * u128::from(self.refresh)) / MILLIHZ_NS) as u64
    }

    pub fn next_tick(self, elapsed_ns: u64) -> u64 {
        ((u128::from(self.frames(elapsed_ns)) + 1) * MILLIHZ_NS)
            .div_ceil(u128::from(self.refresh))
            .min(u128::from(u64::MAX)) as u64
    }

    /// One twentieth of the active lines is the virtual vertical blank.
    pub fn scanline(self, elapsed_ns: u64) -> u64 {
        let total = self.total_height();
        let phase = u128::from(elapsed_ns) * u128::from(self.refresh) % MILLIHZ_NS;
        let line = (phase * u128::from(total) / MILLIHZ_NS) as u64;
        if line >= u64::from(self.height) {
            (1 << 63) | line
        } else {
            line
        }
    }

    pub fn total_height(self) -> u32 {
        self.height + self.height.div_ceil(20)
    }
}

/// The name Windows shows for each output; EDID names hold 13 characters.
pub const MONITOR_NAME: &str = "Thufur";
const MANUFACTURER: [u8; 3] = *b"THF";
const PRODUCT: u16 = 1;
/// The model year, as years after 1990.
const YEAR: u8 = 36;
/// sRGB primaries and D65 white as EDID chromaticity bytes.
const SRGB: [u8; 10] = [0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54];
pub const EDID_BYTES: usize = 128;

/// Omits timings because the driver's mode lists follow the host viewport.
pub fn edid(output: u32) -> [u8; EDID_BYTES] {
    let mut edid = [0; EDID_BYTES];
    edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    let letter = |at: usize| u16::from(MANUFACTURER[at] - b'@');
    let manufacturer = letter(0) << 10 | letter(1) << 5 | letter(2);
    edid[8..10].copy_from_slice(&manufacturer.to_be_bytes());
    edid[10..12].copy_from_slice(&PRODUCT.to_le_bytes());
    edid[12..16].copy_from_slice(&(output + 1).to_le_bytes());
    (edid[17], edid[18], edid[19]) = (YEAR, 1, 4);
    // Digital, 8 bits a channel; no physical size; gamma 2.2; sRGB.
    (edid[20], edid[23], edid[24]) = (0xa5, 120, 0x04);
    edid[25..35].copy_from_slice(&SRGB);
    edid[38..54].fill(1);
    let (descriptors, _) = edid[54..126].as_chunks_mut::<18>();
    let (name, empty) = descriptors.split_first_mut().unwrap();
    name[3] = 0xfc;
    name[5..].fill(b' ');
    name[5..5 + MONITOR_NAME.len()].copy_from_slice(MONITOR_NAME.as_bytes());
    name[5 + MONITOR_NAME.len()] = b'\n';
    empty.iter_mut().for_each(|descriptor| descriptor[3] = 0x10);
    let sum = edid[..127]
        .iter()
        .fold(0u8, |sum, &byte| sum.wrapping_add(byte));
    edid[127] = sum.wrapping_neg();
    edid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_clock_does_not_drift_or_replay_missed_ticks() {
        let mode = Mode {
            width: 1920,
            height: 1080,
            refresh: 59940,
        };
        for tick in [1, 2, 5994, 3_600_000] {
            let boundary = (u128::from(tick) * MILLIHZ_NS).div_ceil(59940) as u64;
            assert_eq!(mode.frames(boundary - 1), tick - 1);
            assert_eq!(mode.frames(boundary), tick);
            assert!(mode.next_tick(boundary) > boundary);
        }
        assert_eq!(mode.frames(100_000_000_000), 5994);
        assert_eq!(mode.scanline(0), 0);
        assert_ne!(mode.scanline(16_600_000) >> 63, 0);
    }

    #[test]
    fn mode_and_primary_fit_the_complete_segment_range() {
        let mode = Mode {
            width: 63,
            height: 2,
            refresh: 60000,
        };
        assert_eq!(Mode::decode(mode.encode()), Some(mode));
        assert_eq!(mode.bytes(256, PAGE_BYTES), Some(512));
        assert!(!mode.primary(256, PAGE_BYTES, PAGE_BYTES));
        assert!(!mode.primary(256, 1, PAGE_BYTES));
        assert!(!mode.primary(256, 0, 511));
        assert_eq!(mode.bytes(252, PAGE_BYTES), None);
        assert_eq!(mode.bytes(u64::MAX - 255, u64::MAX), None);
        assert_eq!(Mode::decode(mode.encode() & 0xffff_ffff), None);
    }
}
