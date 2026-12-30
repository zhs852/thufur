use crate::{registers::*, wide, word};

#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BltOperation {
    #[default]
    Copy = BLT_COPY,
    SwapRedBlue = BLT_SWAP_RED_BLUE,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Linear 32-bit blit from `from` to `to` (clamped linear filter when scaled),
/// clipped to the command's rectangles. For system-page images, the command
/// appends 4 KiB guest page lists spanning the touched bytes, source before destination.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blt {
    pub destination: u64,
    pub source: u64,
    pub destination_pitch: u32,
    pub source_pitch: u32,
    pub operation: BltOperation,
    pub source_system: bool,
    pub destination_system: bool,
    pub rectangles: u32,
    pub from: Rect,
    pub to: Rect,
}

#[derive(Clone, Copy, Debug)]
pub struct Pages<'a> {
    offset: u64,
    first: u64,
    list: &'a [u8],
}

impl Pages<'_> {
    pub fn addresses(self) -> impl Iterator<Item = u64> {
        self.list
            .as_chunks::<8>()
            .0
            .iter()
            .map(|page| u64::from_le_bytes(*page))
    }

    pub fn runs(self, at: u64, bytes: u64) -> impl Iterator<Item = (u64, usize)> {
        let mut at = self.offset + at;
        let end = at + bytes;
        core::iter::from_fn(move || {
            (at < end).then(|| {
                let index = (at / BLT_SYSTEM_PAGE - self.first) as usize;
                let page = wide(self.list, index * 8);
                let within = at % BLT_SYSTEM_PAGE;
                let count = (BLT_SYSTEM_PAGE - within).min(end - at);
                at += count;
                (page + within, count as usize)
            })
        })
    }
}

/// Yields `(src0, src1, weight_256)` linear blend taps along one axis.
pub fn taps(
    from: u32,
    length: u32,
    to: u32,
    size: u32,
    pixel: u32,
) -> impl Iterator<Item = (u32, u32, u32)> {
    // The pixel's centre in the source, less half a pixel, in units of half
    // a destination pixel's share: whole source pixels and the rest.
    let unit = 2 * u64::from(size);
    let centre = (2 * i128::from(pixel - to) + 1) * i128::from(length) - i128::from(size);
    let mut whole = centre.div_euclid(unit.into()) as i64;
    let mut part = centre.rem_euclid(unit.into()) as u64;
    let last = i64::from(length) - 1;
    core::iter::repeat_with(move || {
        let first = whole.clamp(0, last);
        let weight = if whole < 0 || first == last {
            0
        } else {
            (part * 256 / unit) as u32
        };
        part += 2 * u64::from(length);
        whole += (part / unit) as i64;
        part %= unit;
        let first = from + first as u32;
        (first, first + u32::from(weight != 0), weight)
    })
}

pub fn rects(data: &[u8]) -> impl Iterator<Item = Rect> {
    data.as_chunks::<BLT_RECT_BYTES>()
        .0
        .iter()
        .map(|row| Rect::decode(row).unwrap())
}

impl Rect {
    pub fn decode(data: &[u8]) -> Option<Self> {
        (data.len() == BLT_RECT_BYTES).then(|| Self {
            x: word(data, 0),
            y: word(data, 4),
            width: word(data, 8),
            height: word(data, 12),
        })
    }

    fn encode(self, output: &mut [u8]) {
        for (value, out) in [self.x, self.y, self.width, self.height]
            .into_iter()
            .zip(output.as_chunks_mut::<4>().0)
        {
            *out = value.to_le_bytes();
        }
    }

    pub fn bytes(self, pitch: u32) -> u64 {
        (u64::from(self.y) + u64::from(self.height) - 1) * u64::from(pitch)
            + (u64::from(self.x) + u64::from(self.width)) * 4
    }

    pub fn inside(self, outer: Rect) -> bool {
        self.x >= outer.x
            && self.y >= outer.y
            && u64::from(self.x) + u64::from(self.width)
                <= u64::from(outer.x) + u64::from(outer.width)
            && u64::from(self.y) + u64::from(self.height)
                <= u64::from(outer.y) + u64::from(outer.height)
    }

    fn span(self, offset: u64, pitch: u32, segment: u64) -> Option<(u64, u64)> {
        if self.width == 0
            || self.height == 0
            || self.x.checked_add(self.width)?.checked_mul(4)? > pitch
        {
            return None;
        }
        let first = offset
            .checked_add(u64::from(self.y) * u64::from(pitch))?
            .checked_add(u64::from(self.x) * 4)?;
        let end = first
            .checked_add(u64::from(self.height - 1) * u64::from(pitch))?
            .checked_add(u64::from(self.width) * 4)?;
        (end <= segment).then_some((first, end))
    }
}

impl Blt {
    pub fn scales(self) -> bool {
        (self.from.width, self.from.height) != (self.to.width, self.to.height)
    }

    pub fn reads(self, r: Rect) -> Rect {
        let axis = |from, length, to, size, first: u32, count: u32| {
            let tap = |pixel| taps(from, length, to, size, pixel).next().unwrap();
            let (start, end) = (tap(first).0, tap(first + count - 1).1);
            (start, end - start + 1)
        };
        let (from, to) = (self.from, self.to);
        let (x, width) = axis(from.x, from.width, to.x, to.width, r.x, r.width);
        let (y, height) = axis(from.y, from.height, to.y, to.height, r.y, r.height);
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub fn extents(self, rectangles: impl Iterator<Item = Rect>) -> Option<[(u64, u64); 2]> {
        let first = |r: Rect, pitch: u32| u64::from(r.y) * u64::from(pitch) + u64::from(r.x) * 4;
        rectangles
            .map(|r| {
                let read = self.reads(r);
                [
                    (
                        first(read, self.source_pitch),
                        read.bytes(self.source_pitch),
                    ),
                    (
                        first(r, self.destination_pitch),
                        r.bytes(self.destination_pitch),
                    ),
                ]
            })
            .reduce(|a, b| core::array::from_fn(|i| (a[i].0.min(b[i].0), a[i].1.max(b[i].1))))
    }

    pub fn span(offset: u64, (start, end): (u64, u64)) -> Option<(u64, u64)> {
        let first = offset.checked_add(start)? / BLT_SYSTEM_PAGE;
        let last = (offset.checked_add(end)? - 1) / BLT_SYSTEM_PAGE;
        Some((first, last - first + 1))
    }

    fn counts(self, extents: [(u64, u64); 2]) -> Option<[u64; 2]> {
        let count = |system, offset, extent| {
            if system {
                Self::span(offset, extent).map(|(_, count)| count)
            } else {
                Some(0)
            }
        };
        Some([
            count(self.source_system, self.source, extents[0])?,
            count(self.destination_system, self.destination, extents[1])?,
        ])
    }

    pub fn layout(self, rectangles: &[Rect]) -> Option<(usize, [u64; 2])> {
        let counts = self.counts(self.extents(rectangles.iter().copied())?)?;
        Some((BLT_HEADER_BYTES + rectangles.len() * BLT_RECT_BYTES, counts))
    }

    pub fn pages(self, data: &[u8]) -> [Option<Pages<'_>>; 2] {
        let mut at = BLT_HEADER_BYTES + self.rectangles as usize * BLT_RECT_BYTES;
        let extents = self
            .extents(rects(&data[BLT_HEADER_BYTES..at]))
            .expect("a decoded command");
        [
            (self.source_system, self.source, extents[0]),
            (self.destination_system, self.destination, extents[1]),
        ]
        .map(|(system, offset, extent)| {
            system.then(|| {
                let (first, count) = Self::span(offset, extent).expect("a decoded command");
                let list = &data[at..at + count as usize * 8];
                at += list.len();
                Pages {
                    offset,
                    first,
                    list,
                }
            })
        })
    }

    /// Conservatively returns true when both images are in system pages since they
    /// may alias arbitrarily.
    pub fn overlaps(self, r: Rect) -> bool {
        if self.source_system != self.destination_system {
            return false;
        }
        if self.source_system {
            return true;
        }
        self.reads(r)
            .span(self.source, self.source_pitch, u64::MAX)
            .zip(r.span(self.destination, self.destination_pitch, u64::MAX))
            .is_some_and(|((a, end_a), (b, end_b))| a < end_b && b < end_a)
    }

    fn validate(self) -> Result<(), u32> {
        if self.rectangles == 0
            || self.rectangles as usize > BLT_RECTS
            || [self.from, self.to]
                .iter()
                .any(|r| r.width == 0 || r.height == 0)
        {
            return Err(FAULT_COMMAND);
        }
        if (self.source
            | self.destination
            | u64::from(self.source_pitch)
            | u64::from(self.destination_pitch))
            & 3
            != 0
            || self.source_pitch == 0
            || self.destination_pitch == 0
        {
            return Err(FAULT_MEMORY);
        }
        Ok(())
    }

    fn validate_rect(self, r: Rect, segment: u64) -> Result<(), u32> {
        // System pages bound an image instead of the segment.
        let bound = |system| if system { u64::MAX } else { segment };
        r.span(
            self.destination,
            self.destination_pitch,
            bound(self.destination_system),
        )
        .ok_or(FAULT_MEMORY)?;
        if !r.inside(self.to) {
            return Err(FAULT_COMMAND);
        }
        self.reads(r)
            .span(self.source, self.source_pitch, bound(self.source_system))
            .ok_or(FAULT_MEMORY)?;
        Ok(())
    }

    pub fn decode(data: &[u8], segment: u64) -> Result<Self, u32> {
        if data.len() < BLT_HEADER_BYTES {
            return Err(FAULT_COMMAND);
        }
        let rect = |at| Rect::decode(&data[at..at + BLT_RECT_BYTES]).unwrap();
        let flags = word(data, 24);
        let p = Self {
            destination: wide(data, 0),
            destination_pitch: word(data, 8),
            source: wide(data, 12),
            source_pitch: word(data, 20),
            operation: match flags & !(BLT_SOURCE_SYSTEM | BLT_DESTINATION_SYSTEM) {
                BLT_COPY => BltOperation::Copy,
                BLT_SWAP_RED_BLUE => BltOperation::SwapRedBlue,
                _ => return Err(FAULT_COMMAND),
            },
            source_system: flags & BLT_SOURCE_SYSTEM != 0,
            destination_system: flags & BLT_DESTINATION_SYSTEM != 0,
            rectangles: word(data, 28),
            from: rect(32),
            to: rect(48),
        };
        p.validate()?;
        let pages = BLT_HEADER_BYTES + p.rectangles as usize * BLT_RECT_BYTES;
        if data.len() < pages {
            return Err(FAULT_COMMAND);
        }
        let rects = || rects(&data[BLT_HEADER_BYTES..pages]);
        for r in rects() {
            p.validate_rect(r, segment)?;
        }
        let [source, destination] = p
            .extents(rects())
            .and_then(|extents| p.counts(extents))
            .ok_or(FAULT_MEMORY)?;
        let count = source.checked_add(destination).ok_or(FAULT_MEMORY)?;
        if (data.len() - pages) as u64 != count.saturating_mul(8) {
            return Err(FAULT_COMMAND);
        }
        if data[pages..]
            .as_chunks::<8>()
            .0
            .iter()
            .any(|page| u64::from_le_bytes(*page) % BLT_SYSTEM_PAGE != 0)
        {
            return Err(FAULT_MEMORY);
        }
        Ok(p)
    }

    /// Encode a complete native SVGA frame, its page lists zero for the
    /// driver to fill at `layout`'s offset; validation precedes any output.
    pub fn encode(self, rectangles: &[Rect], segment: u64, output: &mut [u8]) -> Option<usize> {
        if rectangles.len() != self.rectangles as usize
            || rectangles.is_empty()
            || rectangles.len() > BLT_RECTS
        {
            return None;
        }
        self.validate().ok()?;
        for &r in rectangles {
            self.validate_rect(r, segment).ok()?;
        }
        let (pages, [source, destination]) = self.layout(rectangles)?;
        let listed = usize::try_from(source.checked_add(destination)?.checked_mul(8)?).ok()?;
        let bytes = (8 + pages).checked_add(listed)?;
        if output.len() < bytes || u32::try_from(bytes).is_err() {
            return None;
        }
        output[..4].copy_from_slice(&PRESENT_BLT.to_le_bytes());
        output[4..8].copy_from_slice(&((bytes - 8) as u32).to_le_bytes());
        let data = &mut output[8..bytes];
        data[..8].copy_from_slice(&self.destination.to_le_bytes());
        data[8..12].copy_from_slice(&self.destination_pitch.to_le_bytes());
        data[12..20].copy_from_slice(&self.source.to_le_bytes());
        data[20..24].copy_from_slice(&self.source_pitch.to_le_bytes());
        let flags = self.operation as u32
            | if self.source_system {
                BLT_SOURCE_SYSTEM
            } else {
                0
            }
            | if self.destination_system {
                BLT_DESTINATION_SYSTEM
            } else {
                0
            };
        data[24..28].copy_from_slice(&flags.to_le_bytes());
        data[28..32].copy_from_slice(&self.rectangles.to_le_bytes());
        self.from.encode(&mut data[32..48]);
        self.to.encode(&mut data[48..64]);
        for (r, row) in rectangles
            .iter()
            .zip(data[BLT_HEADER_BYTES..].as_chunks_mut::<BLT_RECT_BYTES>().0)
        {
            r.encode(row);
        }
        data[pages..].fill(0);
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blt(from: Rect, to: Rect) -> Blt {
        Blt {
            source: 0,
            destination: 16,
            source_pitch: 32,
            destination_pitch: 24,
            operation: BltOperation::Copy,
            rectangles: 1,
            from,
            to,
            ..Blt::default()
        }
    }

    #[test]
    fn rectangle_bounds_precede_writes_and_overlap_includes_pitch_aliases() {
        let r = Rect {
            x: 0,
            y: 1,
            width: 4,
            height: 2,
        };
        let p = blt(Rect { x: 1, ..r }, r);
        let mut data = [0xa5; 96];
        assert_eq!(p.encode(&[r], 128, &mut data), Some(88));
        assert_eq!(Blt::decode(&data[8..88], 128), Ok(p));
        assert_eq!(p.reads(r), p.from);
        assert!(p.overlaps(r));
        let before = data;
        assert_eq!(p.encode(&[r], 79, &mut data), None);
        assert_eq!(p.encode(&[Rect { y: 0, ..r }], 128, &mut data), None);
        assert_eq!(data, before);
        data[8 + 64 + 8..8 + 64 + 12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Blt::decode(&data[8..88], 128), Err(FAULT_MEMORY));
    }

    #[test]
    fn a_scaled_rectangle_reads_the_pixels_around_its_centres() {
        let from = Rect {
            x: 1,
            y: 0,
            width: 3,
            height: 2,
        };
        let to = Rect {
            x: 0,
            y: 0,
            width: 6,
            height: 2,
        };
        // Twice as wide: centres fall a quarter and three quarters into each
        // source pixel, and the ends clamp.
        let mut stepped = [(0, 0, 0); 6];
        for (out, tap) in stepped.iter_mut().zip(taps(1, 3, 0, 6, 0)) {
            *out = tap;
        }
        assert_eq!(
            stepped,
            [
                (1, 1, 0),
                (1, 2, 64),
                (1, 2, 192),
                (2, 3, 64),
                (2, 3, 192),
                (3, 3, 0)
            ]
        );
        assert!((0..6).all(|x| taps(1, 3, 0, 6, x).next() == Some(stepped[x as usize])));
        let p = blt(from, to);
        assert!(p.scales());
        let middle = Rect {
            x: 3,
            y: 1,
            width: 2,
            height: 1,
        };
        assert_eq!(
            p.reads(middle),
            Rect {
                x: 2,
                y: 1,
                width: 2,
                height: 1
            }
        );
        assert_eq!(taps(0, 4, 0, 2, 1).next(), Some((2, 3, 128)));
    }
}
