use crate::{
    Devices, Environment, FAULTED, Memory, Pc, SPLIT, Signals, WRITTEN,
    cache::Span,
    codegen::{Codegen, JUMP_SETS, PAGE_BITS, SPILLS, TLB_ENTRIES, TLBS, jump_set},
    gate::Gate,
    memory::{Entry, Jump, Map, NO_JUMP, NOT_REACHED, REACHED, Reached},
};
use std::{
    cell::{Cell, RefCell},
    sync::{Arc, Mutex},
};
#[repr(C)]
pub struct Head {
    pub(crate) signals: *const Signals,
    /// What a slow path raised, if anything, with its code and address: a
    /// fault's, or the physical page a store would have changed.
    pub(crate) fault: u32,
    pub(crate) last: u64,
    pub(crate) fault_code: u64,
    pub(crate) fault_address: u64,
    pub(crate) fault_granules: u64,
    pub(crate) operation: u64,
    pub(crate) link: u64,
    pub(crate) translator: *const (),
    pub(crate) map: *const Map,
    pub(crate) frontend: *const (),
    pub(crate) alone: bool,
    /// The physical page a store is changing, which it writes even if
    /// another vCPU has translated it again since, and the granules it
    /// reaches there.
    pub(crate) writing: u64,
    pub(crate) writing_granules: u64,
    pub(crate) devices: *mut dyn Devices,
    pub(crate) fpcr: u64,
    pub(crate) fpsr: u64,
    pub(crate) counter: u64,
    pub(crate) spill: [u64; SPILLS],
}

impl Head {
    pub(crate) fn memory(&self) -> Memory {
        Memory {
            map: self.map,
            devices: self.devices,
            signals: self.signals,
            written: RefCell::default(),
            flushed: Cell::default(),
            deferred: RefCell::default(),
        }
    }

    pub(crate) fn raise(&mut self, fault: u64, address: u64) {
        self.fault = FAULTED;
        self.fault_code = fault;
        self.fault_address = address;
    }

    pub(crate) fn written(&mut self, page: u64, granules: u64) {
        self.fault = WRITTEN;
        self.fault_address = page;
        self.fault_granules = granules;
    }

    pub(crate) fn split(&mut self) {
        self.fault = SPLIT;
    }
}

#[repr(C)]
pub struct Vcpu<S> {
    pub(crate) head: Head,
    pub state: S,
    pub(crate) tlbs: [[Entry; TLBS]; TLB_ENTRIES],
    pub(crate) jumps: [[Jump; 2]; JUMP_SETS],
    pub(crate) signals: Arc<Signals>,
    pub(crate) map: Arc<Map>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) stepping: bool,
    pub(crate) passing: Option<u64>,
    pub(crate) transient: bool,
    pub(crate) lasting: bool,
    pub(crate) environment: Environment,
    pub(crate) filled: Filled,
    pub(crate) large: Large,
    pub(crate) reached: [[Reached; REACHED]; TLBS],
    pub(crate) span: Span,
    pub(crate) codegen: Codegen,
    pub(crate) lookups: u64,
    pub(crate) bytes: Vec<u8>,
}

impl<S> Vcpu<S> {
    pub fn signals(&self) -> &Arc<Signals> {
        &self.signals
    }

    pub fn lookups(&self) -> u64 {
        self.lookups
    }

    /// Lets the vCPU past a breakpoint at its next address, returning
    /// [`EXIT_BREAK`](crate::EXIT_BREAK) after one instruction where `step`.
    pub fn step(&mut self, step: bool)
    where
        S: Pc,
    {
        self.stepping = step;
        self.passing = Some(self.state.pc());
    }

    pub(crate) fn remember(&mut self, jump: Jump) {
        let index = jump_set(jump.pc);
        let set = &mut self.jumps[index];
        if (set[0].pc, set[0].mode) != (jump.pc, jump.mode) {
            set[1] = set[0];
            set[0] = jump;
        }
        let page = jump.pc >> PAGE_BITS;
        let global = self.lasting
            && self.tlbs[page as usize % TLB_ENTRIES]
                .iter()
                .any(|entry| entry.global(page));
        match global {
            true => self.filled.global_jumps.add(index),
            false => self.filled.jumps.add(index),
        }
    }

    pub(crate) fn switch(&mut self) {
        self.reached = [[NOT_REACHED; REACHED]; TLBS];
        let (entries, jumps) = (self.tlbs.as_flattened(), &mut self.jumps);
        self.filled.entries.drain(|entry| entries[entry].clear());
        self.filled.jumps.drain(|set| jumps[set] = [NO_JUMP; 2]);
    }

    pub fn flush(&mut self) {
        self.switch();
        self.large = Large::default();
        let (entries, jumps) = (self.tlbs.as_flattened(), &mut self.jumps);
        self.filled
            .global_entries
            .drain(|entry| entries[entry].clear());
        self.filled
            .global_jumps
            .drain(|set| jumps[set] = [NO_JUMP; 2]);
    }

    pub(crate) fn forget_jumps(&mut self) {
        let jumps = &mut self.jumps;
        self.filled.jumps.drain(|set| jumps[set] = [NO_JUMP; 2]);
        self.filled
            .global_jumps
            .drain(|set| jumps[set] = [NO_JUMP; 2]);
    }
}

impl<S> Drop for Vcpu<S> {
    fn drop(&mut self) {
        let signals = Arc::as_ptr(&self.signals);
        let mut peers = self.shared.peers.lock().unwrap();
        peers.retain(|peer| Arc::as_ptr(&peer.signals) != signals);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Bits<const N: usize>([u64; N]);

impl<const N: usize> Default for Bits<N> {
    fn default() -> Self {
        Self([0; N])
    }
}

impl<const N: usize> Bits<N> {
    pub(crate) fn add(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    fn drain(&mut self, mut drop: impl FnMut(usize)) {
        for (word, bits) in self.0.iter_mut().enumerate() {
            while *bits != 0 {
                drop(64 * word + bits.trailing_zeros() as usize);
                *bits &= *bits - 1;
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Large {
    spans: Vec<(u64, u32)>,
    overflowed: bool,
}

impl Large {
    const KEPT: usize = 64;

    pub(crate) fn add(&mut self, address: u64, size: u32) {
        let span = (address >> size << size, size);
        if !self.spans.contains(&span) {
            if self.spans.len() < Self::KEPT {
                self.spans.push(span);
            } else {
                self.overflowed = true;
            }
        }
    }

    pub(crate) fn holds(&self, address: u64) -> bool {
        self.overflowed
            || self
                .spans
                .iter()
                .any(|&(base, size)| address >> size << size == base)
    }
}

/// Tracks populated TLB entries and jump-cache sets so flushes only clear
/// touched slots.
#[derive(Default)]
pub(crate) struct Filled {
    pub(crate) entries: Bits<{ TLBS * TLB_ENTRIES / 64 }>,
    pub(crate) global_entries: Bits<{ TLBS * TLB_ENTRIES / 64 }>,
    jumps: Bits<{ JUMP_SETS / 64 }>,
    global_jumps: Bits<{ JUMP_SETS / 64 }>,
}

pub(crate) struct Peer {
    pub(crate) signals: Arc<Signals>,
    pub(crate) tlbs: *const Entry,
}

// SAFETY: The entries are atomic, and the vCPU removes its peer before they
// go.
unsafe impl Send for Peer {}

#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) peers: Mutex<Vec<Peer>>,
    pub(crate) gate: Gate,
}

impl Shared {
    pub(crate) fn request(&self, bits: u32) {
        for peer in self.peers.lock().unwrap().iter() {
            peer.signals.request(bits);
        }
    }

    pub(crate) fn protect(&self, host: u64, len: u64) {
        for peer in self.peers.lock().unwrap().iter() {
            // SAFETY: The peer's TLBs live until it is removed, which takes
            // this lock.
            let tlbs = unsafe { std::slice::from_raw_parts(peer.tlbs, TLBS * TLB_ENTRIES) };
            tlbs.iter().for_each(|entry| entry.protect(host, len));
        }
    }
}
