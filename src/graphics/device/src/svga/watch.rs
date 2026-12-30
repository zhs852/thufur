//! SVGA II's FIFO as the device thread watches it. The guest writes the FIFO
//! as plain memory and tells the device nothing, so the thread looks at NEXT
//! itself: closely while the guest produces, and only on its timers once the
//! guest has gone quiet. The doorbell and BUSY are answered here too, without
//! the device lock, since the thread may hold that for a whole decoding slice.
use crate::{Timers, Waker, protocol::*};
use std::{
    hint,
    ptr::NonNull,
    sync::{
        RwLock,
        atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering},
    },
};

/// How long the producer must leave NEXT alone before the queue decodes: a
/// guest waiting on a fence stops writing, while one still writing makes a
/// larger batch by waiting.
const QUIET_NS: i64 = 20_000;
/// The queued bytes that decode without waiting for a pause.
const BURST: u32 = 4096;
/// How often NEXT is read, as each read takes the producer's cache line.
const POLL_NS: i64 = 5_000;
/// How long the thread keeps looking at NEXT after it last changed.
const SPIN_NS: i64 = 500_000;
/// Then it looks this often, for frames with a gap between them.
const NAP_NS: i64 = 1_000_000;
/// And after this long it leaves the FIFO to its timers and the doorbell.
const LIVELY_NS: i64 = 20_000_000;

const INDEX_PORT: u32 = SVGA_IO_MUL * SVGA_INDEX_PORT;
const VALUE_PORT: u32 = SVGA_IO_MUL * SVGA_VALUE_PORT;

pub(crate) enum Look {
    Ready,
    Nap(Option<i64>),
}

/// The FIFO's watcher and the registers it answers. The device owns it; a host
/// keeps a clone to answer the ports without the device lock.
pub struct Watch {
    /// The FIFO's registers on SVGA II, cleared under the lock before the
    /// FIFO goes.
    registers: RwLock<Option<NonNull<AtomicU32>>>,
    index: AtomicI32,
    rung: AtomicBool,
    busy: AtomicBool,
    again: AtomicBool,
    /// NEXT as the decoder last took it, which it need not see twice when a
    /// partial command is all that remains.
    taken: AtomicU32,
    seen: AtomicU32,
    changed: AtomicI64,
    waker: Waker,
}

// SAFETY: The pointer stays valid until `clear` takes the write lock.
unsafe impl Send for Watch {}
// SAFETY: Every access holds a read lock and the registers themselves are atomic.
unsafe impl Sync for Watch {}

impl Watch {
    pub(crate) fn new(waker: Waker) -> Self {
        Self {
            registers: RwLock::new(None),
            index: AtomicI32::new(0),
            rung: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            again: AtomicBool::new(false),
            taken: AtomicU32::new(0),
            seen: AtomicU32::new(0),
            changed: AtomicI64::new(i64::MIN / 2),
            waker,
        }
    }

    pub(crate) fn watch(&self, registers: NonNull<AtomicU32>) {
        *self.registers.write().unwrap() = Some(registers);
    }

    pub(crate) fn clear(&self) {
        *self.registers.write().unwrap() = None;
    }

    pub(crate) fn index(&self) -> i32 {
        self.index.load(Ordering::Relaxed)
    }

    pub(crate) fn set_index(&self, index: i32) {
        self.index.store(index, Ordering::Relaxed);
    }

    /// What the guest sees in BUSY: set from its doorbell until the decoder
    /// has run out of commands.
    pub(crate) fn busy(&self) -> bool {
        self.rung.load(Ordering::SeqCst) || self.busy.load(Ordering::SeqCst)
    }

    pub(crate) fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::SeqCst);
    }

    pub(crate) fn ring(&self) {
        if !self.rung.swap(true, Ordering::SeqCst) {
            self.waker.wake();
        }
    }

    /// `busy` rises before `rung` clears so BUSY stays up across an earlier
    /// ring while a later one leaves `rung` set.
    pub(crate) fn begin(&self, next: u32) {
        self.busy.store(true, Ordering::SeqCst);
        self.rung.store(false, Ordering::SeqCst);
        self.again.store(false, Ordering::Relaxed);
        self.taken.store(next, Ordering::Relaxed);
    }

    pub(crate) fn repeat(&self) {
        self.again.store(true, Ordering::Relaxed);
    }

    pub fn port_read(&self, address: u32) -> Option<u32> {
        match address {
            INDEX_PORT => Some(self.index() as u32),
            VALUE_PORT if matches!(self.index() as u32, SVGA_REG_SYNC | SVGA_REG_BUSY) => {
                Some(self.busy().into())
            }
            _ => None,
        }
    }

    pub fn port_write(&self, address: u32, value: u32) -> bool {
        match address {
            INDEX_PORT => self.set_index(value as i32),
            VALUE_PORT if self.index() as u32 == SVGA_REG_SYNC => self.ring(),
            _ => return false,
        }
        true
    }

    pub(crate) fn look(&self, timers: &Timers, due: i64) -> Look {
        let registers = self.registers.read().unwrap();
        let Some(registers) = *registers else {
            return Look::Nap(None);
        };
        // SAFETY: The registers live while the read lock is held, and the
        // indices lie within the FIFO's first page.
        let register = |index: u32| unsafe { registers.add(index as usize).as_ref() };
        let (next, stop) = (register(SVGA_FIFO_NEXT), register(SVGA_FIFO_STOP));
        let mut seen = self.seen.load(Ordering::Relaxed);
        let mut changed = self.changed.load(Ordering::Relaxed);
        let taken = self.taken.load(Ordering::Relaxed);
        let look = loop {
            let now = timers.now();
            let queued_to = next.load(Ordering::Acquire);
            if queued_to != seen {
                (seen, changed) = (queued_to, now);
            }
            let from = stop.load(Ordering::Relaxed);
            // A ring that wrapped is decoded at once rather than measured.
            let burst = queued_to < from || queued_to - from >= BURST;
            let queued = queued_to != from && queued_to != taken;
            if self.rung.load(Ordering::SeqCst)
                || self.again.load(Ordering::Relaxed)
                || queued && (burst || now - changed >= QUIET_NS)
            {
                self.waker.wake();
                break Look::Ready;
            }
            let idle = now - changed;
            if now >= due {
                break Look::Nap(Some(0));
            }
            if idle >= SPIN_NS {
                break Look::Nap((idle < LIVELY_NS).then_some(NAP_NS));
            }
            // Keeps off NEXT's cache line, which the guest is writing.
            let until = now + POLL_NS;
            while timers.now() < until {
                hint::spin_loop();
            }
        };
        self.seen.store(seen, Ordering::Relaxed);
        self.changed.store(changed, Ordering::Relaxed);
        look
    }
}
