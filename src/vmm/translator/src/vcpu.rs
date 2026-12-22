//! A vCPU's context as generated code reaches it, and what its slow paths
//! keep: the TLB entries and jump-cache sets it filled, and its peers.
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
/// The translator's part of a vCPU's context, before the frontend's state.
#[repr(C)]
pub struct Head {
    /// The vCPU's signals, whose exit word generated code checks.
    pub(crate) signals: *const Signals,
    /// What a slow path raised, if anything, with its code and address: a
    /// fault's, or the physical page a store would have changed.
    pub(crate) fault: u32,
    /// The exit the last lookup came from, if it may be chained.
    pub(crate) last: u64,
    pub(crate) fault_code: u64,
    pub(crate) fault_address: u64,
    /// The granules a code write reached on its page.
    pub(crate) fault_granules: u64,
    pub(crate) operation: u64,
    /// Where a slow path's routine returns to.
    pub(crate) link: u64,
    pub(crate) translator: *const (),
    /// The vCPU's memory map, the translator's frontend, and whether every
    /// other vCPU is held while this one runs.
    pub(crate) map: *const Map,
    pub(crate) frontend: *const (),
    pub(crate) alone: bool,
    /// The physical page a store is changing, which it writes even if
    /// another vCPU has translated it again since, and the granules it
    /// reaches there.
    pub(crate) writing: u64,
    pub(crate) writing_granules: u64,
    pub(crate) devices: *mut dyn Devices,
    /// The host's floating-point control word for the frontend's
    /// environment, and the status word generated code left.
    pub(crate) fpcr: u64,
    pub(crate) fpsr: u64,
    /// The last counter value generated code read.
    pub(crate) counter: u64,
    /// Where generated code keeps values it has no register for.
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

/// A vCPU's context: the translator's part, the frontend's state, then the
/// translator's tables, which generated code reaches at offsets in it.
#[repr(C)]
pub struct Vcpu<S> {
    pub(crate) head: Head,
    pub state: S,
    /// A row per index, with an entry of each access mode's TLB.
    pub(crate) tlbs: [[Entry; TLBS]; TLB_ENTRIES],
    pub(crate) jumps: [[Jump; 2]; JUMP_SETS],
    pub(crate) signals: Arc<Signals>,
    pub(crate) map: Arc<Map>,
    pub(crate) shared: Arc<Shared>,
    /// Whether to return after one instruction, and the address where a
    /// breakpoint no longer stops the vCPU, which a debugger left it at.
    pub(crate) stepping: bool,
    pub(crate) passing: Option<u64>,
    /// The last translation is not to be kept; it is one a global page
    /// holds whole may outlast the address space.
    pub(crate) transient: bool,
    pub(crate) lasting: bool,
    pub(crate) environment: Environment,
    pub(crate) filled: Filled,
    /// The large pages the TLBs hold entries of.
    pub(crate) large: Large,
    pub(crate) reached: [[Reached; REACHED]; TLBS],
    pub(crate) span: Span,
    pub(crate) codegen: Codegen,
    /// Exits that returned to the dispatcher for a lookup.
    pub(crate) lookups: u64,
    /// The guest code the last block was translated from, as it read it.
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

    /// Drops what the TLBs and the jump cache hold of the address space,
    /// leaving its global pages.
    pub(crate) fn switch(&mut self) {
        self.reached = [[NOT_REACHED; REACHED]; TLBS];
        let (entries, jumps) = (self.tlbs.as_flattened(), &mut self.jumps);
        self.filled.entries.drain(|entry| entries[entry].clear());
        self.filled.jumps.drain(|set| jumps[set] = [NO_JUMP; 2]);
    }

    /// Drops this vCPU's cached mappings and jumps, including global
    /// entries, when replacing its architectural state.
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

/// A set of indices below 64 times `N`.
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

/// The large pages, as base addresses and log2 sizes, that TLB entries came
/// from since the last flush, or that more did than it keeps.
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

/// The TLB entries and jump-cache sets a vCPU filled, so that dropping them,
/// as most of a guest's context switches and TLB flushes do, touches only
/// those: from pages that stay mapped across a change of address space and
/// from the others.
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

/// What the vCPUs of a translator share beyond its translations.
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

    /// Drops the write tags of every vCPU's TLB entries that map the host
    /// pages in the range starting at `host`.
    pub(crate) fn protect(&self, host: u64, len: u64) {
        for peer in self.peers.lock().unwrap().iter() {
            // SAFETY: The peer's TLBs live until it is removed, which takes
            // this lock.
            let tlbs = unsafe { std::slice::from_raw_parts(peer.tlbs, TLBS * TLB_ENTRIES) };
            tlbs.iter().for_each(|entry| entry.protect(host, len));
        }
    }
}
