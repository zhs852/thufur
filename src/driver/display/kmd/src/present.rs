//! Private KMD Present DMA prefixes each native Blt with its address kinds.
//! Only the OS's kernel Present submission selects this compiler.
#![forbid(unsafe_code)]
use crate::{
    mmu::Error,
    protocol::{
        kernel::{Blt, Rect, rects},
        registers::*,
    },
};

pub const PREFIX_BYTES: usize = 4;
pub const SOURCE_VIRTUAL: u32 = 1;
pub const DESTINATION_VIRTUAL: u32 = 2;

/// A Present's progress across DMA buffers: whole rectangles in the low
/// bits, and the band of one whose system pages overflow a DMA buffer alone.
const BAND_SHIFT: u32 = 24;
const BANDS: u32 = 255;

pub fn frames(
    p: Blt,
    kinds: u32,
    count: u32,
    rect: impl Fn(u32) -> Rect,
    progress: u32,
    output: &mut [u8],
) -> Result<(usize, Option<u32>), Error> {
    let frame = |rects: &[Rect]| {
        let p = Blt {
            rectangles: rects.len() as u32,
            ..p
        };
        let (head, [source, destination]) = p.layout(rects)?;
        let pages = usize::try_from(source.checked_add(destination)?.checked_mul(8)?).ok()?;
        (PREFIX_BYTES + 8 + head).checked_add(pages)
    };
    let banded = |r| frame(&[r]).is_none_or(|bytes| bytes > MAX_DMA_BYTES as usize);
    let band_rows = |r: Rect| r.height.div_ceil(BANDS);
    let (mut next, mut band) = (progress & ((1 << BAND_SHIFT) - 1), progress >> BAND_SHIFT);
    if count == 0
        || count > 1 << BAND_SHIFT
        || next >= count
        || band != 0 && (!banded(rect(next)) || band * band_rows(rect(next)) >= rect(next).height)
    {
        return Err(Error::Invalid);
    }
    let mut used = 0;
    let emit = |rects: &[Rect], output: &mut [u8]| -> Result<usize, Error> {
        let p = Blt {
            rectangles: rects.len() as u32,
            ..p
        };
        output[..PREFIX_BYTES].copy_from_slice(&kinds.to_le_bytes());
        let bytes = p
            .encode(rects, u64::MAX, &mut output[PREFIX_BYTES..])
            .ok_or(Error::Invalid)?;
        Ok(PREFIX_BYTES + bytes)
    };
    while next < count {
        let available = output.len() - used;
        let r = rect(next);
        if banded(r) {
            let rows = band_rows(r);
            let piece = Rect {
                y: r.y + band * rows,
                height: rows.min(r.height - band * rows),
                ..r
            };
            let bytes = frame(&[piece]).ok_or(Error::Invalid)?;
            if bytes > MAX_DMA_BYTES as usize {
                return Err(Error::Invalid);
            }
            if bytes > available {
                break;
            }
            used += emit(&[piece], &mut output[used..])?;
            band += 1;
            if band * rows >= r.height {
                (next, band) = (next + 1, 0);
            }
            continue;
        }
        let mut rects = [Rect::default(); BLT_RECTS];
        let room = available.saturating_sub(PREFIX_BYTES + 8 + BLT_HEADER_BYTES) / BLT_RECT_BYTES;
        let mut n = 0;
        while n < room.min(BLT_RECTS) && next + (n as u32) < count {
            let r = rect(next + n as u32);
            if banded(r) {
                break;
            }
            rects[n] = r;
            n += 1;
        }
        while n > 1 && frame(&rects[..n]).is_none_or(|bytes| bytes > available) {
            n /= 2;
        }
        if n == 0 || frame(&rects[..n]).is_none_or(|bytes| bytes > available) {
            break;
        }
        used += emit(&rects[..n], &mut output[used..])?;
        next += n as u32;
    }
    Ok((used, (next < count).then_some(next | band << BAND_SHIFT)))
}

pub trait Resolve {
    fn local(&mut self, va: u64, bytes: u64, write: bool) -> Result<u64, Error>;
    fn system(
        &mut self,
        first: u64,
        count: u64,
        write: bool,
        output: &mut [u8],
    ) -> Result<(), Error>;
}

pub fn compile(
    input: &[u8],
    segment: u64,
    output: &mut [u8],
    resolve: &mut impl Resolve,
) -> Result<usize, Error> {
    let mut at = 0;
    let mut used = 0;
    while at < input.len() {
        let data = &input[at..];
        if data.len() < PREFIX_BYTES + 8 + BLT_HEADER_BYTES {
            return Err(Error::Invalid);
        }
        let word = |at| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let flags = word(0);
        let bytes = 8usize.checked_add(word(8) as usize).ok_or(Error::Invalid)?;
        if flags & !(SOURCE_VIRTUAL | DESTINATION_VIRTUAL) != 0
            || word(4) != PRESENT_BLT
            || bytes > data.len() - PREFIX_BYTES
        {
            return Err(Error::Invalid);
        }
        let frame = &data[PREFIX_BYTES..PREFIX_BYTES + bytes];
        let mut p = Blt::decode(&frame[8..], u64::MAX).map_err(|_| Error::Invalid)?;
        let rects = rects(&frame[8 + BLT_HEADER_BYTES..][..p.rectangles as usize * BLT_RECT_BYTES]);
        let [source, destination] = p.extents(rects).ok_or(Error::Invalid)?;
        let target = output.get_mut(used..used + bytes).ok_or(Error::Buffer)?;
        target.copy_from_slice(frame);
        let mut pages = 8 + BLT_HEADER_BYTES + p.rectangles as usize * BLT_RECT_BYTES;
        for (kind, system, address, (start, end), write) in [
            (
                SOURCE_VIRTUAL,
                p.source_system,
                &mut p.source,
                source,
                false,
            ),
            (
                DESTINATION_VIRTUAL,
                p.destination_system,
                &mut p.destination,
                destination,
                true,
            ),
        ] {
            if flags & kind == 0 {
                // Only a GPU virtual address reaches a system image.
                if system {
                    return Err(Error::Invalid);
                }
                continue;
            }
            if system {
                let (first, count) = Blt::span(*address, (start, end)).ok_or(Error::Invalid)?;
                let listed = count as usize * 8;
                resolve.system(first, count, write, &mut target[pages..pages + listed])?;
                pages += listed;
            } else {
                *address = resolve.local(*address, end, write)?;
            }
        }
        target[8..16].copy_from_slice(&p.destination.to_le_bytes());
        target[20..28].copy_from_slice(&p.source.to_le_bytes());
        Blt::decode(&target[8..], segment).map_err(|_| Error::Invalid)?;
        used += bytes;
        at += PREFIX_BYTES + bytes;
    }
    Ok(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        calls: [Option<(u64, u64, bool)>; 2],
        fail: bool,
    }

    impl Resolve for Fake {
        fn local(&mut self, va: u64, bytes: u64, write: bool) -> Result<u64, Error> {
            self.calls[0] = Some((va, bytes, write));
            if self.fail {
                Err(Error::Invalid)
            } else {
                Ok(0)
            }
        }

        fn system(
            &mut self,
            first: u64,
            count: u64,
            write: bool,
            output: &mut [u8],
        ) -> Result<(), Error> {
            self.calls[1] = Some((first, count, write));
            for (i, out) in output.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                *out = (0x1000_0000 + i as u64 * 4096).to_le_bytes();
            }
            Ok(())
        }
    }

    #[test]
    fn a_present_too_large_for_one_buffer_resumes_by_rectangle_and_band() {
        // A whole 8192-row system image lists 512 KiB of pages, more than
        // a DMA buffer, so its rectangle goes in bands of 8192 / 255 rows; the
        // small one after it goes whole.
        let image = Rect {
            x: 0,
            y: 0,
            width: 8192,
            height: 8192,
        };
        let small = Rect {
            width: 4,
            height: 4,
            ..image
        };
        let p = Blt {
            source: 0x1_0000_0000,
            source_pitch: 32768,
            source_system: true,
            destination: 0,
            destination_pitch: 32768,
            from: image,
            to: image,
            ..Blt::default()
        };
        let rect = |i| [image, small][i as usize];
        let mut output = vec![0; MAX_DMA_BYTES as usize];
        let (mut progress, mut rows, mut buffers) = (0, Vec::new(), 0);
        loop {
            let (used, next) = frames(p, SOURCE_VIRTUAL, 2, rect, progress, &mut output).unwrap();
            buffers += 1;
            let mut at = 0;
            while at < used {
                let bytes = 8 + u32::from_le_bytes(output[at + 8..at + 12].try_into().unwrap());
                let frame = &output[at + PREFIX_BYTES..at + PREFIX_BYTES + bytes as usize];
                let q = Blt::decode(&frame[8..], u64::MAX).unwrap();
                rows.extend(rects(
                    &frame[8 + BLT_HEADER_BYTES..][..q.rectangles as usize * 16],
                ));
                at += PREFIX_BYTES + bytes as usize;
            }
            assert_eq!(at, used);
            match next {
                Some(next) => progress = next,
                None => break,
            }
        }
        assert!(buffers > 1);
        assert_eq!(rows.len(), 250);
        assert_eq!(rows[249], small);
        let mut y = 0;
        for r in &rows[..249] {
            assert_eq!(
                (r.x, r.y, r.width, r.height),
                (0, y, 8192, r.height.min(33))
            );
            y += r.height;
        }
        assert_eq!(y, 8192);
        // A band past the rectangle's rows, or one of a rectangle that
        // fits whole, is no progress of this Present.
        for progress in [249 << 24, 1 | 1 << 24] {
            assert_eq!(
                frames(p, SOURCE_VIRTUAL, 2, rect, progress, &mut output),
                Err(Error::Invalid)
            );
        }
    }

    #[test]
    fn kernel_present_resolves_addresses_and_emits_only_valid_native_blts() {
        let r = Rect {
            x: 2,
            y: 3,
            width: 4,
            height: 2,
        };
        let p = Blt {
            source: 0x100000000,
            destination: 65536,
            source_pitch: 256,
            destination_pitch: 256,
            operation: crate::protocol::kernel::BltOperation::SwapRedBlue,
            rectangles: 1,
            from: Rect { x: 1, y: 2, ..r },
            to: r,
            ..Blt::default()
        };
        let mut data = [0u8; 112];
        data[..4].copy_from_slice(&SOURCE_VIRTUAL.to_le_bytes());
        let n = p.encode(&[r], u64::MAX, &mut data[4..]).unwrap() + 4;
        let mut output = [0xa5; 112];
        let mut fake = Fake::default();
        let bytes = compile(&data[..n], 131072, &mut output, &mut fake).unwrap();
        assert_eq!(fake.calls, [Some((p.source, 788, false)), None]);
        assert_eq!(
            Blt::decode(&output[8..bytes], 131072),
            Ok(Blt { source: 0, ..p })
        );
        data[..4].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            compile(&data[..n], 131072, &mut output, &mut Fake::default()),
            Err(Error::Invalid)
        );
        data[..4].copy_from_slice(&SOURCE_VIRTUAL.to_le_bytes());
        let mut fake = Fake {
            fail: true,
            ..Fake::default()
        };
        assert_eq!(
            compile(&data[..n], 131072, &mut output, &mut fake),
            Err(Error::Invalid)
        );

        // A system source lists the guest pages of the rows it reads: bytes
        // 516..788 of an image 600 bytes below a page boundary, in two pages.
        let system = Blt {
            source: 0x1_0000_0000 - 600,
            source_system: true,
            ..p
        };
        let n = system.encode(&[r], u64::MAX, &mut data[4..]).unwrap() + 4;
        assert_eq!(n, 4 + 8 + 80 + 16);
        let mut fake = Fake::default();
        let bytes = compile(&data[..n], 131072, &mut output, &mut fake).unwrap();
        assert_eq!(fake.calls, [None, Some((0xf_ffff, 2, false))]);
        let decoded = Blt::decode(&output[8..bytes], 131072).unwrap();
        assert_eq!(decoded, system);
        assert_eq!(
            output[88..104],
            [0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0x10, 0, 0x10, 0, 0, 0, 0]
        );
        data[..4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            compile(&data[..n], 131072, &mut output, &mut Fake::default()),
            Err(Error::Invalid)
        );
    }
}
