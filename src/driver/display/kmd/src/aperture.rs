//! VidMm-owned DMA aperture. Its page numbers never enter the device protocol.
#![forbid(unsafe_code)]
use crate::{
    mmu::Error,
    protocol::{display::MAX_MODE_SIDE, registers::MAX_DISPLAYS},
};
use core::sync::atomic::{AtomicU64, Ordering};

pub const SEGMENT: u32 = 2;
pub const SEGMENT_SET: u32 = 1 << (SEGMENT - 1);
pub const KIND: u32 = 0x80000004;
const HEADER: usize = 32;
/// A shadow or staging image of the largest mode a source commits.
const IMAGE_BYTES: u64 = MAX_MODE_SIDE as u64 * MAX_MODE_SIDE as u64 * 4;
/// Aperture share reserved for DMA and paging buffers.
const BUFFER_BYTES: u64 = 256 << 20;

/// Shadow and staging image per display source, plus the buffer share.
pub const fn bytes(sources: u32) -> u64 {
    sources as u64 * 2 * IMAGE_BYTES + BUFFER_BYTES
}

/// The largest aperture any adapter has. Journals are checked against it
/// before a table checks them against its own size.
pub const MAX_BYTES: u64 = bytes(MAX_DISPLAYS);
const _: () = assert!(MAX_BYTES / 4096 <= u32::MAX as u64);

/// One entry per page; zero is an uninitialized entry, and bit zero
/// distinguishes a valid PFN of zero.
#[derive(Clone, Copy)]
pub struct Table<'a>(&'a [AtomicU64]);

impl<'a> Table<'a> {
    pub fn new(entries: &'a [AtomicU64]) -> Self {
        assert!(entries.len() as u64 * 4096 <= MAX_BYTES);
        Self(entries)
    }

    pub fn bytes(self) -> u64 {
        self.0.len() as u64 * 4096
    }

    pub fn range(self, first: u64, count: u64) -> Result<(), Error> {
        range(first, count)?;
        if first + count > self.0.len() as u64 {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub fn holds(self, offset: u64, bytes: u64) -> bool {
        offset.is_multiple_of(4096)
            && offset
                .checked_add(bytes)
                .is_some_and(|end| end <= self.bytes())
    }

    pub fn address(self, offset: u64, pending: &[&[u8]]) -> Result<u64, Error> {
        if offset >= self.bytes() {
            return Err(Error::Invalid);
        }
        let index = (offset / 4096) as u32;
        let word = self.0[index as usize].load(Ordering::Acquire);
        let mut page = (word != 0).then_some(word >> 1);
        for data in pending {
            for change in Changes(data) {
                let change = change?;
                if let Some(mapped) = change.page(index) {
                    page = Some(mapped);
                }
            }
        }
        page.filter(|&p| valid_page(p))
            .and_then(|p| p.checked_mul(4096))
            .and_then(|at| at.checked_add(offset & 4095))
            .ok_or(Error::Invalid)
    }

    /// Validate the entire journal before any authoritative store. One ordered
    /// retirement writer may run concurrently with the pinned CPU preparer.
    pub fn apply(self, data: &[u8]) -> Result<(), Error> {
        validate(data)?;
        for change in Changes(data) {
            let change = change?;
            self.range(u64::from(change.first), u64::from(change.count))?;
        }
        for change in Changes(data) {
            let change = change?;
            for i in change.first..change.first + change.count {
                self.0[i as usize].store((change.page(i).unwrap() << 1) | 1, Ordering::Release);
            }
        }
        Ok(())
    }
}

fn range(first: u64, count: u64) -> Result<(), Error> {
    if count == 0
        || first
            .checked_add(count)
            .is_none_or(|end| end > MAX_BYTES / 4096)
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn valid_page(page: u64) -> bool {
    page <= (u64::MAX - 4095) / 4096
}

/// A driver-private instruction and retained retirement journal entry.
pub struct Change<'a> {
    first: u32,
    count: u32,
    repeat: bool,
    pages: &'a [u8],
}

impl<'a> Change<'a> {
    pub fn encode(
        first: u64,
        count: u64,
        pages: impl ExactSizeIterator<Item = u64> + Clone,
        repeat: bool,
        output: &mut [u8],
    ) -> Result<usize, Error> {
        range(first, count)?;
        if pages.len() as u64 != if repeat { 1 } else { count }
            || pages.clone().any(|p| !valid_page(p))
        {
            return Err(Error::Invalid);
        }
        let bytes = (HEADER + pages.len() * 8).div_ceil(32) * 32;
        if output.len() < bytes {
            return Err(Error::Buffer);
        }
        output[..bytes].fill(0);
        for (at, value) in [
            KIND,
            bytes as u32,
            first as u32,
            count as u32,
            u32::from(repeat),
        ]
        .into_iter()
        .enumerate()
        {
            output[at * 4..at * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (word, page) in output[HEADER..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(pages)
        {
            word.copy_from_slice(&page.to_le_bytes());
        }
        Ok(bytes)
    }

    pub fn decode(data: &'a [u8]) -> Result<(Self, usize), Error> {
        let (change, bytes) = Self::header(data)?;
        if change
            .pages
            .as_chunks::<8>()
            .0
            .iter()
            .any(|p| !valid_page(u64::from_le_bytes(*p)))
        {
            return Err(Error::Invalid);
        }
        Ok((change, bytes))
    }

    fn header(data: &'a [u8]) -> Result<(Self, usize), Error> {
        if data.len() < HEADER {
            return Err(Error::Invalid);
        }
        let word = |at| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let (first, count, repeat) = (word(8), word(12), word(16));
        range(u64::from(first), u64::from(count))?;
        let end = HEADER + if repeat == 1 { 8 } else { count as usize * 8 };
        let bytes = end.div_ceil(32) * 32;
        if word(0) != KIND
            || word(4) as usize != bytes
            || repeat > 1
            || data.len() < bytes
            || data[20..HEADER].iter().any(|&b| b != 0)
            || data[end..bytes].iter().any(|&b| b != 0)
        {
            return Err(Error::Invalid);
        }
        Ok((
            Self {
                first,
                count,
                repeat: repeat == 1,
                pages: &data[HEADER..end],
            },
            bytes,
        ))
    }

    fn page(&self, index: u32) -> Option<u64> {
        if index < self.first || index >= self.first + self.count {
            return None;
        }
        let at = if self.repeat {
            0
        } else {
            (index - self.first) as usize * 8
        };
        Some(u64::from_le_bytes(
            self.pages[at..at + 8].try_into().unwrap(),
        ))
    }
}

pub fn validate(data: &[u8]) -> Result<(), Error> {
    for change in Changes(data) {
        let change = change?;
        if change
            .pages
            .as_chunks::<8>()
            .0
            .iter()
            .any(|p| !valid_page(u64::from_le_bytes(*p)))
        {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

struct Changes<'a>(&'a [u8]);
impl<'a> Iterator for Changes<'a> {
    type Item = Result<Change<'a>, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        Some(match Change::header(self.0) {
            Ok((change, n)) => {
                self.0 = &self.0[n..];
                Ok(change)
            }
            Err(e) => {
                self.0 = &[];
                Err(e)
            }
        })
    }
}
