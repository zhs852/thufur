//! The code cache: one mapping of [code memory](os::Mapping) translations are
//! appended to, each vCPU through a [`Span`] of its own so that translating
//! needs no lock. Instruction writes go through [`os::write`].
//!
//! Past what [`Cache::add`] places for good, the cache is [`REGIONS`]
//! regions that spans come from in turn. Once the last is full the first is
//! used again, and the translations it holds must go first: the oldest
//! code, rather than every translation at once.
use crate::{codegen::Link, os};
use std::{io, ops::Range, ptr};

/// What a span takes of the cache at a time, unless a block needs more.
const SPAN: usize = 1 << 18;
/// The regions spans come from in turn.
const REGIONS: usize = 16;

pub struct Cache {
    code: os::Mapping,
    size: usize,
    /// Where the regions start, past what `add` placed.
    start: usize,
    used: usize,
    /// The region spans come from, and which regions hold code.
    region: usize,
    filled: [bool; REGIONS],
    /// How often code went from where spans were given out, which ends
    /// those spans.
    epoch: u64,
}

/// A part of the cache that one thread appends to.
pub struct Span {
    next: *mut u8,
    end: *mut u8,
    epoch: u64,
}

impl Default for Span {
    fn default() -> Self {
        Self {
            next: ptr::null_mut(),
            end: ptr::null_mut(),
            epoch: 0,
        }
    }
}

// SAFETY: Only its owner writes the bytes it names.
unsafe impl Send for Span {}

/// Copies `code` to `start`, within the mapping.
///
/// # Safety
/// `code.len()` bytes at `start` lie in the mapping and hold no code that
/// runs.
unsafe fn place(start: *mut u8, code: &[u8]) {
    // SAFETY: As the caller promises.
    unsafe {
        os::write(start, code.len(), || {
            ptr::copy_nonoverlapping(code.as_ptr(), start, code.len());
        });
    }
}

impl Span {
    /// Where the next [`Span::add`] places its code.
    pub fn next(&self) -> u64 {
        (self.next as u64).next_multiple_of(16)
    }

    /// Appends `code` at the next 16-byte boundary and returns where it
    /// starts, or `None` if it does not fit.
    pub fn add(&mut self, code: &[u8]) -> Option<u64> {
        let at = self.next();
        let room = (self.end as u64).checked_sub(at)?;
        if self.next.is_null() || room < code.len() as u64 {
            return None;
        }
        // SAFETY: `at` lies `at - next` bytes on in what the cache gave
        // this span, which holds `code.len()` more.
        unsafe {
            let start = self.next.add((at - self.next as u64) as usize);
            place(start, code);
            self.next = start.add(code.len());
        }
        Some(at)
    }

    pub fn current(&self, epoch: u64) -> bool {
        !self.next.is_null() && self.epoch == epoch
    }
}

// SAFETY: The region is only written through `&mut self`.
unsafe impl Send for Cache {}

impl Cache {
    pub fn new(size: usize) -> io::Result<Self> {
        Ok(Self {
            code: os::Mapping::new(size, true)?,
            size,
            start: 0,
            used: 0,
            region: 0,
            filled: [false; REGIONS],
            epoch: 0,
        })
    }

    /// Appends `code`, which stays for good, at the next 16-byte boundary
    /// and returns where it starts, or `None` once full; only before any
    /// span.
    pub fn add(&mut self, code: &[u8]) -> Option<*const u8> {
        let at = self.used.next_multiple_of(16);
        if at + code.len() > self.size {
            return None;
        }
        // SAFETY: `at..at + code.len()` lies within the mapping, past
        // everything added.
        let start = unsafe {
            let start = self.code.base.add(at);
            place(start, code);
            start
        };
        self.used = at + code.len();
        self.start = self.used.next_multiple_of(16);
        Some(start)
    }

    fn bounds(&self, region: usize) -> Range<usize> {
        let len = ((self.size - self.start) / REGIONS) & !15;
        self.start + region * len..self.start + (region + 1) * len
    }

    /// A span holding at least `len` bytes, or `None` once the current
    /// region has no such room.
    pub fn span(&mut self, len: usize) -> Option<Span> {
        let bounds = self.bounds(self.region);
        let at = self.used.max(bounds.start).next_multiple_of(16);
        let room = bounds.end.checked_sub(at)?;
        if room < len + 16 {
            return None;
        }
        let taken = room.min(SPAN.max(len + 16));
        self.used = at + taken;
        self.filled[self.region] = true;
        // SAFETY: `at..at + taken` lies within the mapping.
        let (next, end) = unsafe {
            let next = self.code.base.add(at);
            (next, next.add(taken))
        };
        Some(Span {
            next,
            end,
            epoch: self.epoch,
        })
    }

    /// Whether an empty region has room for a span of `len` bytes.
    pub fn holds(&self, len: usize) -> bool {
        len + 16 <= self.bounds(0).len()
    }

    pub fn fresh(&self) -> bool {
        !self.filled[self.region]
    }

    /// Gives out spans from the next region, ending those given out; returns
    /// the addresses of the code it holds, which must go first.
    pub fn advance(&mut self) -> Option<Range<u64>> {
        self.region = (self.region + 1) % REGIONS;
        let bounds = self.bounds(self.region);
        self.used = bounds.start;
        self.epoch += 1;
        let base = self.code.base as u64;
        std::mem::take(&mut self.filled[self.region])
            .then(|| base + bounds.start as u64..base + bounds.end as u64)
    }

    /// Replaces the link at `at`, which code already added holds;
    /// other threads may be running it.
    pub fn patch(&mut self, at: u64, word: Link) {
        let offset = (at - self.code.base as u64) as usize;
        let bytes = size_of::<Link>();
        assert!(offset.is_multiple_of(bytes) && offset + bytes <= self.size);
        // SAFETY: The word lies within what was added, and an aligned
        // link store is single-copy atomic, so a concurrent fetch sees the
        // old link or the new one.
        unsafe {
            let start = self.code.base.add(offset);
            #[cfg(target_arch = "aarch64")]
            os::write(start, bytes, || {
                ptr::write_volatile(start.cast::<Link>(), word)
            });
            // On x86 only the destination pointer changes, so the instruction cache stays valid.
            #[cfg(target_arch = "x86_64")]
            std::sync::atomic::AtomicU64::from_ptr(start.cast())
                .store(word, std::sync::atomic::Ordering::Release);
        }
    }

    /// Drops the code of every region; nothing may run it.
    pub fn reset(&mut self) {
        self.region = 0;
        self.used = self.start;
        self.filled = [false; REGIONS];
        self.epoch += 1;
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}
