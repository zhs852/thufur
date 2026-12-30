//! Cooperative guest memory reclaim. Target is all memory while the host is
//! short, and otherwise capped at what is already out so pages the guest takes
//! back stay with it until the host is short again.
use crate::{
    host::reclaim::{self, Pressure},
    memory::{self, Memory},
};
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

const PERIOD: Duration = Duration::from_secs(5);
/// Free-memory percentage hysteresis thresholds to avoid target oscillation.
const SHORT: u32 = 50;
const AMPLE: u32 = 60;

pub struct Reclaim {
    ram: Memory,
    base: u64,
    bytes: u64,
    piece: u64,
    target: AtomicU64,
    generation: u64,
    out: Mutex<Vec<u64>>,
    gone: AtomicU64,
    following: Mutex<Following>,
}

struct Following {
    held: Option<u64>,
    short: bool,
}

impl Reclaim {
    pub fn new(ram: &Memory) -> Option<Arc<Self>> {
        let piece = reclaim::page()?;
        let mut regions = ram.iter();
        let (region, None) = (regions.next()?, regions.next()) else {
            return None;
        };
        let (base, bytes) = (region.start_addr().0, memory::size(ram));
        if !base.is_multiple_of(piece) || !bytes.is_multiple_of(piece) {
            return None;
        }
        // A new value for every machine built, so a driver that outlives one,
        // as across a restored state, says again what it has out.
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let reclaim = Arc::new(Self {
            ram: ram.clone(),
            base,
            bytes,
            piece,
            target: AtomicU64::new(0),
            generation: GENERATION.fetch_add(1, Ordering::Relaxed) << 32
                | u64::from(std::process::id()),
            out: Mutex::new(vec![0; (bytes / piece).div_ceil(64) as usize]),
            gone: AtomicU64::new(0),
            following: Mutex::new(Following {
                held: None,
                short: false,
            }),
        });
        // Before the guest runs: a restored one's driver has memory out,
        // which a target of nothing would have it add back at once.
        reclaim.look();
        let weak = Arc::downgrade(&reclaim);
        thread::Builder::new()
            .name("reclaim".into())
            .spawn(move || follow(&weak))
            .ok()?;
        Some(reclaim)
    }

    pub fn range(&self) -> (u64, u64) {
        (self.base, self.bytes)
    }

    pub fn piece(&self) -> u64 {
        self.piece
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn target(&self) -> u64 {
        self.target.load(Ordering::Relaxed)
    }

    pub fn hold(&self, bytes: Option<u64>) {
        let mut following = self.following.lock().unwrap();
        following.held = bytes.map(|bytes| bytes.min(self.bytes));
        if let Some(bytes) = following.held {
            self.target.store(bytes, Ordering::Relaxed);
        }
    }

    fn look(&self) {
        let Some(pressure) = reclaim::pressure() else {
            return;
        };
        let mut following = self.following.lock().unwrap();
        following.short = short(following.short, pressure);
        if following.held.is_none() {
            let gone = self.gone.load(Ordering::Relaxed);
            let target = followed(following.short, self.target(), gone, self.bytes);
            self.target.store(target, Ordering::Relaxed);
        }
    }

    pub fn report(&self, address: u64, bitmap: &[u8]) -> bool {
        if address < self.base
            || address >= self.base + self.bytes
            || !(address - self.base).is_multiple_of(self.piece)
        {
            return false;
        }
        let first = ((address - self.base) / self.piece) as usize;
        let pieces = (self.bytes / self.piece) as usize;
        let mut out = self.out.lock().unwrap();
        for (start, count, gone) in changes(&mut out, first, bitmap, pieces) {
            let (address, bytes) = (
                self.base + start as u64 * self.piece,
                count as u64 * self.piece,
            );
            if gone {
                reclaim::release(&self.ram, address, bytes);
                self.gone.fetch_add(bytes, Ordering::Relaxed);
            } else {
                reclaim::retake(&self.ram, address, bytes);
                self.gone.fetch_sub(bytes, Ordering::Relaxed);
            }
        }
        true
    }
}

fn follow(reclaim: &Weak<Reclaim>) {
    loop {
        thread::sleep(PERIOD);
        let Some(reclaim) = reclaim.upgrade() else {
            return;
        };
        reclaim.look();
    }
}

fn followed(short: bool, target: u64, gone: u64, all: u64) -> u64 {
    if short { all } else { target.min(gone) }
}

fn short(was: bool, pressure: Pressure) -> bool {
    pressure.warned || pressure.free < if was { AMPLE } else { SHORT }
}

fn changes(
    out: &mut [u64],
    first: usize,
    bitmap: &[u8],
    pieces: usize,
) -> Vec<(usize, usize, bool)> {
    let mut runs: Vec<(usize, usize, bool)> = Vec::new();
    let count = (bitmap.len() * 8).min(pieces.saturating_sub(first));
    for index in 0..count {
        let piece = first + index;
        let gone = bitmap[index / 8] >> (index % 8) & 1 != 0;
        let (word, bit) = (piece / 64, 1u64 << (piece % 64));
        if (out[word] & bit != 0) == gone {
            continue;
        }
        out[word] ^= bit;
        match runs.last_mut() {
            Some((start, count, same)) if *same == gone && *start + *count == piece => *count += 1,
            _ => runs.push((piece, 1, gone)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::{Pressure, changes, followed, short};

    #[test]
    fn the_target_follows_the_host() {
        assert_eq!(followed(true, 0, 0, 4096), 4096);
        assert_eq!(followed(false, 4096, 1024, 4096), 1024);
        assert_eq!(followed(false, 1024, 512, 4096), 512);

        let at = |free| Pressure {
            free,
            warned: false,
        };
        assert!(!short(false, at(55)));
        assert!(short(false, at(49)));
        assert!(short(true, at(55)));
        assert!(!short(true, at(60)));
        assert!(short(
            false,
            Pressure {
                free: 90,
                warned: true
            }
        ));
    }

    #[test]
    fn a_report_changes_only_what_differs() {
        let mut out = vec![0u64; 2];
        assert_eq!(
            changes(&mut out, 60, &[0, 0b0001_0111], 128),
            [(68, 3, true), (72, 1, true)]
        );
        assert_eq!(changes(&mut out, 60, &[0, 0b0001_0111], 128), []);
        assert_eq!(
            changes(&mut out, 60, &[0, 0b0001_0101], 128),
            [(69, 1, false)]
        );
        assert_eq!(changes(&mut out, 120, &[0xff, 0xff], 124), [(120, 4, true)]);
    }
}
