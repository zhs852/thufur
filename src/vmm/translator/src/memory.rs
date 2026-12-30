//! Peer vCPUs clear write tags concurrently when a page gains translations, so
//! TLB entries are atomic. Translation marks the page before reading code and
//! TLB refill rechecks the mark after publishing a write tag; a store already
//! past its tag check on another vCPU may still land (cross-modifying code
//! requires guest synchronization).
use crate::{
    Devices, Frontend, Head, MEMORY, Mapping, Signals, Vcpu,
    codegen::{PAGE_BITS, TLB_ENTRIES, TLBS, jump_page},
    ir::Atomic,
};
use std::{
    cell::{Cell, RefCell},
    ptr,
    sync::{
        Arc,
        atomic::{
            AtomicU8, AtomicU16, AtomicU32, AtomicU64,
            Ordering::{Acquire, Relaxed, Release, SeqCst},
            fence,
        },
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

pub(crate) const GRANULE_BITS: u32 = 6;

pub(crate) fn granules(offset: u64, len: u64) -> u64 {
    let first = offset >> GRANULE_BITS;
    let last = (offset + len.max(1) - 1).min((1 << PAGE_BITS) - 1) >> GRANULE_BITS;
    (u64::MAX >> (63 - (last - first))) << first
}

pub(crate) struct Region {
    pub base: u64,
    pub len: u64,
    pub host: *mut u8,
    pub writable: bool,
    log: Option<crate::WriteLog>,
    code: Box<[AtomicU64]>,
}

// SAFETY: `map` requires the mapping to outlive all translator runs.
unsafe impl Send for Region {}
// SAFETY: Guest memory is accessed through raw pointers and the code bitmap is atomic.
unsafe impl Sync for Region {}

impl Region {
    pub fn new(
        base: u64,
        len: u64,
        host: *mut u8,
        writable: bool,
        log: Option<crate::WriteLog>,
    ) -> Self {
        let pages = len.div_ceil(1 << PAGE_BITS) as usize;
        Self {
            base,
            len,
            host,
            writable,
            log,
            code: (0..pages).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    fn end(&self) -> u64 {
        self.base + self.len
    }

    fn word(&self, page: u64) -> &AtomicU64 {
        &self.code[(page - (self.base >> PAGE_BITS)) as usize]
    }

    pub fn granules(&self, page: u64) -> u64 {
        self.word(page).load(SeqCst)
    }

    pub fn is_code(&self, page: u64) -> bool {
        self.granules(page) != 0
    }

    /// Marks `granules` as translated code; returns `true` if the page
    /// previously had none.
    pub fn mark(&self, page: u64, granules: u64) -> bool {
        self.word(page).fetch_or(granules, SeqCst) == 0
    }

    pub fn set(&self, page: u64, granules: u64) {
        self.word(page).store(granules, SeqCst);
    }

    pub fn clear(&self) {
        self.code.iter().for_each(|word| word.store(0, SeqCst));
    }

    pub fn pages(&self) -> impl Iterator<Item = u64> + '_ {
        let first = self.base >> PAGE_BITS;
        self.code
            .iter()
            .enumerate()
            .filter(|(_, word)| word.load(SeqCst) != 0)
            .map(move |(index, _)| first + index as u64)
    }

    fn at(&self, address: u64) -> *mut u8 {
        // SAFETY: The offset lies within the mapping.
        unsafe { self.host.add((address - self.base) as usize) }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Map(pub Vec<Arc<Region>>);

impl Map {
    /// In a gap the next region's slot is also the insertion point.
    pub(super) fn slot(&self, address: u64) -> usize {
        self.0.partition_point(|region| region.end() <= address)
    }

    fn at_or_after(&self, address: u64) -> Option<&Region> {
        self.0.get(self.slot(address)).map(Arc::as_ref)
    }

    pub fn find(&self, address: u64) -> Option<&Region> {
        self.at_or_after(address)
            .filter(|region| region.base <= address)
    }

    fn whole(&self, address: u64, len: u64, write: bool) -> Option<&Region> {
        let end = address.checked_add(len)?;
        self.find(address)
            .filter(|region| end <= region.end() && (region.writable || !write))
    }

    pub fn host(&self, address: u64, len: u64, write: bool) -> Option<*mut u8> {
        self.whole(address, len, write)
            .map(|region| region.at(address))
    }

    fn physical(&self, host: *mut u8) -> Option<u64> {
        self.0.iter().find_map(|region| {
            let offset = (host as u64).wrapping_sub(region.host as u64);
            (offset < region.len).then(|| region.base + offset)
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Flush {
    #[default]
    None,
    AddressSpace,
    Local,
    All,
}

pub struct Memory {
    pub(crate) map: *const Map,
    pub(crate) devices: *mut dyn Devices,
    pub(crate) signals: *const Signals,
    pub(crate) written: RefCell<Vec<(u64, u64)>>,
    pub(crate) flushed: Cell<Flush>,
    pub(crate) deferred: RefCell<Vec<(u64, Vec<u8>)>>,
}

impl Memory {
    pub fn flush(&self) {
        self.flushed.set(self.flushed.get().max(Flush::Local));
    }

    pub fn broadcast(&self) {
        self.flushed.set(Flush::All);
    }

    pub fn switch(&self) {
        self.flushed
            .set(self.flushed.get().max(Flush::AddressSpace));
    }

    pub fn defer(&self, address: u64, data: &[u8]) {
        self.deferred.borrow_mut().push((address, data.to_vec()));
    }

    pub fn deferred(&self) -> Vec<(u64, Vec<u8>)> {
        self.deferred.take()
    }

    fn map(&self) -> &Map {
        // SAFETY: The vCPU keeps its map for as long as this view exists.
        unsafe { &*self.map }
    }

    fn wrote(&self, region: &Region, address: u64, len: usize) {
        if let Some(log) = &region.log {
            log(address - region.base, len as u64);
        }
        for (page, granules) in reached(address, len as u64) {
            let hit = region.granules(page) & granules;
            if hit != 0 {
                self.written.borrow_mut().push((page, hit));
            }
        }
    }

    pub fn read(&self, address: u64) -> Option<u64> {
        let region = self.map().whole(address, 8, false)?;
        // SAFETY: The bytes lie in the region, which outlives the vCPU.
        Some(unsafe { region.at(address).cast::<u64>().read_unaligned() })
    }

    pub fn read32(&self, address: u64) -> Option<u32> {
        let region = self.map().whole(address, 4, false)?;
        // SAFETY: `whole` found four readable bytes in the region.
        Some(unsafe { region.at(address).cast::<u32>().read_unaligned() })
    }

    fn run(&self, address: u64, len: usize, write: bool) -> (usize, Option<&Region>) {
        let Some(region) = self.map().at_or_after(address) else {
            return (len, None);
        };
        if address < region.base {
            return ((region.base - address).min(len as u64) as usize, None);
        }
        let run = (region.end() - address).min(len as u64) as usize;
        (run, (region.writable || !write).then_some(region))
    }

    pub fn load(&self, mut address: u64, mut bytes: &mut [u8]) {
        while !bytes.is_empty() {
            let (run, region) = self.run(address, bytes.len(), false);
            let (part, rest) = bytes.split_at_mut(run);
            match region {
                // SAFETY: The bytes lie in the region, which outlives the vCPU.
                Some(region) => unsafe { read_ram(region.at(address), part) },
                None => self.input(MEMORY, address, part),
            }
            address += run as u64;
            bytes = rest;
        }
    }

    pub fn store(&self, mut address: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let (run, region) = self.run(address, bytes.len(), true);
            let (part, rest) = bytes.split_at(run);
            match region {
                Some(region) => {
                    // SAFETY: `run` limited `part` to the writable region.
                    unsafe { write_ram(region.at(address), part) };
                    self.wrote(region, address, run);
                }
                None => self.output(MEMORY, address, part),
            }
            address += run as u64;
            bytes = rest;
        }
    }

    pub fn input(&self, space: u32, address: u64, data: &mut [u8]) {
        // SAFETY: The running vCPU's devices outlive its run, and only this
        // vCPU's thread reaches them, one access at a time.
        unsafe { (*self.devices).read(space, address, data) }
    }

    pub fn output(&self, space: u32, address: u64, data: &[u8]) {
        // SAFETY: Only the vCPU's thread accesses the devices, one operation at a time.
        unsafe { (*self.devices).write(space, address, data) }
    }

    pub fn signals(&self) -> &Signals {
        // SAFETY: The vCPU owns its signals for as long as it runs.
        unsafe { &*self.signals }
    }

    pub fn holds(&self, address: u64, len: usize, write: bool) -> bool {
        self.map().whole(address, len as u64, write).is_some()
    }

    pub fn write(&self, address: u64, value: u64) -> bool {
        let Some(region) = self.map().whole(address, 8, true) else {
            return false;
        };
        // SAFETY: `whole` found eight writable bytes in the region.
        unsafe { region.at(address).cast::<u64>().write_unaligned(value) };
        self.wrote(region, address, 8);
        true
    }

    /// Atomic compare-exchange for page-walk accessed/dirty updates so
    /// concurrent peer writes are not overwritten.
    pub fn update(&self, address: u64, expected: u64, new: u64) -> Option<bool> {
        let region = self
            .map()
            .whole(address, 8, true)
            .filter(|_| address & 7 == 0)?;
        // SAFETY: The aligned word lies in the region, which guest code
        // reaches through atomic or plain accesses of its own.
        let word = unsafe { AtomicU64::from_ptr(region.at(address).cast()) };
        let updated = word.compare_exchange(expected, new, SeqCst, SeqCst).is_ok();
        if updated {
            self.wrote(region, address, 8);
        }
        Some(updated)
    }

    pub fn update32(&self, address: u64, expected: u32, new: u32) -> Option<bool> {
        let region = self
            .map()
            .whole(address, 4, true)
            .filter(|_| address & 3 == 0)?;
        // SAFETY: The four-byte word is mapped, writable and aligned.
        let word = unsafe { AtomicU32::from_ptr(region.at(address).cast()) };
        let updated = word.compare_exchange(expected, new, SeqCst, SeqCst).is_ok();
        if updated {
            self.wrote(region, address, 4);
        }
        Some(updated)
    }

    pub fn exchange16(&self, address: u64, expected: u128, new: u128) -> Option<u128> {
        let region = self
            .map()
            .whole(address, 16, true)
            .filter(|_| address & 15 == 0)?;
        let at = region.at(address);
        let held = crate::codegen::exchange16(at, expected, new);
        if held == expected {
            self.wrote(region, address, 16);
        }
        Some(held)
    }
}

/// Pages holding translations omit their write tag so stores trap to the slow
/// path.
#[repr(C)]
pub(crate) struct Entry {
    pub read: AtomicU64,
    pub write: AtomicU64,
    pub code: AtomicU64,
    pub addend: AtomicU64,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            read: AtomicU64::new(u64::MAX),
            write: AtomicU64::new(u64::MAX),
            code: AtomicU64::new(u64::MAX),
            addend: AtomicU64::new(0),
        }
    }
}

/// In a code tag, which generated code never reads: the page is global,
/// so a change of address space leaves what runs from it alone.
const GLOBAL: u64 = 1 << 63;

impl Entry {
    fn tagged(&self, access: Access) -> u64 {
        match access {
            Access::Read => self.read.load(Relaxed),
            Access::Write => self.write.load(Relaxed),
            Access::Execute => match self.code.load(Relaxed) {
                u64::MAX => u64::MAX,
                tag => tag & !GLOBAL,
            },
        }
    }

    fn page(&self) -> Option<u64> {
        [Access::Read, Access::Write, Access::Execute]
            .into_iter()
            .map(|access| self.tagged(access))
            .find(|&tag| tag != u64::MAX)
    }

    pub fn global(&self, page: u64) -> bool {
        self.code.load(Relaxed) == page | GLOBAL
    }

    pub fn clear(&self) {
        for tag in [&self.read, &self.write, &self.code] {
            tag.store(u64::MAX, Relaxed);
        }
        self.addend.store(0, Relaxed);
    }

    pub fn protect(&self, host: u64, len: u64) {
        let tag = self.write.load(SeqCst);
        let mapped = (tag << PAGE_BITS).wrapping_add(self.addend.load(Relaxed));
        if tag != u64::MAX && mapped.wrapping_sub(host) < len {
            self.write.store(u64::MAX, SeqCst);
        }
    }
}

#[repr(C, align(32))]
#[derive(Clone, Copy)]
pub(crate) struct Jump {
    pub pc: u64,
    pub mode: u64,
    pub code: u64,
}

pub(crate) const NO_JUMP: Jump = Jump {
    pc: u64::MAX,
    mode: 0,
    code: 0,
};

/// Small cache of device-page translations (not held in the TLB) because
/// Windows' HAL accesses the local APIC TPR on every IRQL change.
#[derive(Clone, Copy)]
pub(crate) struct Reached {
    read: u64,
    write: u64,
    physical: u64,
}

pub(crate) const NOT_REACHED: Reached = Reached {
    read: u64::MAX,
    write: u64::MAX,
    physical: 0,
};

pub(crate) const REACHED: usize = 8;

impl Reached {
    fn tag(&mut self, access: Access) -> Option<&mut u64> {
        match access {
            Access::Read => Some(&mut self.read),
            Access::Write => Some(&mut self.write),
            Access::Execute => None,
        }
    }

    fn record(&mut self, access: Access, page: u64, physical: u64) {
        if self.physical != physical || (self.read != page && self.write != page) {
            *self = Reached {
                physical,
                ..NOT_REACHED
            };
        }
        if let Some(tag) = self.tag(access) {
            *tag = page;
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Place {
    Ram(*mut u8, u64),
    Device(u64),
}

pub(crate) fn resolve<F: Frontend>(
    vcpu: &mut Vcpu<F::State>,
    address: u64,
    access: Access,
) -> Result<Place, u64> {
    let page = address >> PAGE_BITS;
    let (tlb, index) = (F::tlb(&vcpu.state), page as usize % TLB_ENTRIES);
    let entry = &vcpu.tlbs[index][tlb];
    // SAFETY: The vCPU keeps its map while it runs.
    let map = unsafe { &*vcpu.head.map };
    if entry.tagged(access) == page {
        let host = address.wrapping_add(entry.addend.load(Relaxed)) as *mut u8;
        if let Some(physical) = map.physical(host) {
            return Ok(Place::Ram(host, physical));
        }
    }
    let reached = &mut vcpu.reached[tlb][page as usize % REACHED];
    let offset = address & ((1 << PAGE_BITS) - 1);
    if reached.tag(access).is_some_and(|tag| *tag == page) {
        return Ok(Place::Device(reached.physical << PAGE_BITS | offset));
    }
    let Mapping {
        physical,
        global,
        size,
    } = F::walk(&vcpu.state, &vcpu.head.memory(), address, access)?;
    if size > PAGE_BITS {
        vcpu.large.add(address, size);
    }
    let region = map.find(physical).filter(|region| {
        // A write to read-only memory reaches the machine.
        !F::claims(&vcpu.state, physical) && (region.writable || access != Access::Write)
    });
    let Some(region) = region else {
        let reached = &mut vcpu.reached[tlb][page as usize % REACHED];
        reached.record(access, page, physical >> PAGE_BITS);
        return Ok(Place::Device(physical));
    };
    let entry = &vcpu.tlbs[index][tlb];
    let host = region.at(physical);
    let mask = (1 << PAGE_BITS) - 1;
    let addend = (host as u64 & !mask).wrapping_sub(address & !mask);
    if entry.page() != Some(page) || entry.addend.load(Relaxed) != addend {
        entry.clear();
        entry.addend.store(addend, Relaxed);
    }
    match access {
        Access::Read => entry.read.store(page, Relaxed),
        Access::Execute => {
            let tag = if global { page | GLOBAL } else { page };
            entry.code.store(tag, Relaxed);
        }
        Access::Write => {
            if !region.is_code(physical >> PAGE_BITS) {
                entry.write.store(page, SeqCst);
                // A translation of the page may have started since.
                if region.is_code(physical >> PAGE_BITS) {
                    entry.write.store(u64::MAX, SeqCst);
                }
            }
            // Publish the tag first so a concurrent harvest either revokes
            // it or sees the mark in the next interval.
            if let Some(log) = &region.log {
                log((physical & !mask) - region.base, 1 << PAGE_BITS);
            }
        }
    }
    let filled = index * TLBS + tlb;
    match global {
        true => vcpu.filled.global_entries.add(filled),
        false => vcpu.filled.entries.add(filled),
    }
    Ok(Place::Ram(host, physical))
}

/// # Safety
/// `head` is the running vCPU's, which starts its context.
unsafe fn vcpu<'a, S>(head: *mut Head) -> &'a mut Vcpu<S> {
    // SAFETY: As the caller promises.
    unsafe { &mut *head.cast::<Vcpu<S>>() }
}

fn pieces(address: u64, size: u64) -> [(u64, usize, usize); 2] {
    let first = size.min((1 << PAGE_BITS) - (address & ((1 << PAGE_BITS) - 1)));
    [
        (address, 0, first as usize),
        (address.wrapping_add(first), first as usize, size as usize),
    ]
}

/// Reads guest memory at `host` as a generated load does: an operand in one
/// access, for another vCPU may be writing it, and acquiring. A copy of
/// unknown length gives neither; its parts need not arrive together.
///
/// # Safety
///
/// `bytes.len()` bytes at `host` must lie in guest memory.
unsafe fn read_ram(host: *const u8, bytes: &mut [u8]) {
    // SAFETY: The caller's, and unaligned reads need no alignment.
    unsafe {
        match bytes.len() {
            2 => bytes.copy_from_slice(&host.cast::<u16>().read_unaligned().to_ne_bytes()),
            4 => bytes.copy_from_slice(&host.cast::<u32>().read_unaligned().to_ne_bytes()),
            8 => bytes.copy_from_slice(&host.cast::<u64>().read_unaligned().to_ne_bytes()),
            len => ptr::copy_nonoverlapping(host, bytes.as_mut_ptr(), len),
        }
    }
    fence(Acquire);
}

/// Writes guest memory at `host` as a generated store does: releasing, and an
/// operand in one access.
///
/// # Safety
///
/// `bytes.len()` bytes at `host` must lie in guest memory.
unsafe fn write_ram(host: *mut u8, bytes: &[u8]) {
    fence(Release);
    // SAFETY: The caller's, and unaligned writes need no alignment.
    unsafe {
        if let Ok(bytes) = bytes.try_into() {
            host.cast::<u16>()
                .write_unaligned(u16::from_ne_bytes(bytes));
        } else if let Ok(bytes) = bytes.try_into() {
            host.cast::<u32>()
                .write_unaligned(u32::from_ne_bytes(bytes));
        } else if let Ok(bytes) = bytes.try_into() {
            host.cast::<u64>()
                .write_unaligned(u64::from_ne_bytes(bytes));
        } else {
            ptr::copy_nonoverlapping(bytes.as_ptr(), host, bytes.len());
        }
    }
}

pub(crate) extern "C" fn load<F: Frontend>(head: *mut Head, address: u64, size: u64) -> u64 {
    // SAFETY: Generated code passes the running vCPU's head.
    let vcpu = unsafe { vcpu::<F::State>(head) };
    let mut bytes = [0; 8];
    for (at, start, end) in pieces(address, size) {
        let part = &mut bytes[start..end];
        if part.is_empty() {
            continue;
        }
        match resolve::<F>(vcpu, at, Access::Read) {
            // SAFETY: The part lies in one page of memory, which outlives
            // the vCPU.
            Ok(Place::Ram(host, _)) => unsafe { read_ram(host, part) },
            Ok(Place::Device(physical)) => {
                let memory = vcpu.head.memory();
                frontend::<F>(vcpu).read(&mut vcpu.state, &memory, physical, part);
            }
            Err(fault) => {
                vcpu.head.raise(fault, at);
                return 0;
            }
        }
    }
    u64::from_le_bytes(bytes)
}

fn frontend<'a, F: Frontend>(vcpu: &Vcpu<F::State>) -> &'a F {
    // SAFETY: The translator boxes its frontend and outlives its vCPUs.
    unsafe { &*vcpu.head.frontend.cast() }
}

fn writable<F: Frontend>(
    vcpu: &mut Vcpu<F::State>,
    pieces: &[(u64, usize, usize); 2],
) -> Option<[Option<Place>; 2]> {
    let mut places = [None; 2];
    for (place, &(at, start, end)) in places.iter_mut().zip(pieces) {
        if start == end {
            continue;
        }
        match resolve::<F>(vcpu, at, Access::Write) {
            Ok(Place::Ram(host, physical)) => {
                let page = physical >> PAGE_BITS;
                let offset = physical & ((1 << PAGE_BITS) - 1);
                let hit = vcpu.map.find(physical).map_or(0, |region| {
                    region.granules(page) & granules(offset, (end - start) as u64)
                });
                if hit != 0 && page != vcpu.head.writing {
                    vcpu.head.written(page, hit);
                    return None;
                }
                *place = Some(Place::Ram(host, physical));
            }
            Ok(found) => *place = Some(found),
            Err(fault) => {
                vcpu.head.raise(fault, at);
                return None;
            }
        }
    }
    Some(places)
}

/// Checks every touched page before writing so a faulting or code-writing store
/// leaves memory unchanged.
pub(crate) extern "C" fn store<F: Frontend>(head: *mut Head, address: u64, value: u64, size: u64) {
    // SAFETY: Generated code passes the running vCPU's head.
    let vcpu = unsafe { vcpu::<F::State>(head) };
    let pieces = pieces(address, size);
    let Some(places) = writable::<F>(vcpu, &pieces) else {
        return;
    };
    write::<F>(vcpu, places, pieces, value);
}

fn write<F: Frontend>(
    vcpu: &mut Vcpu<F::State>,
    places: [Option<Place>; 2],
    pieces: [(u64, usize, usize); 2],
    value: u64,
) {
    let bytes = value.to_le_bytes();
    for (place, (_, start, end)) in places.into_iter().zip(pieces) {
        let part = &bytes[start..end];
        match place {
            // SAFETY: As in a load.
            Some(Place::Ram(host, _)) => unsafe { write_ram(host, part) },
            Some(Place::Device(physical)) => {
                let memory = vcpu.head.memory();
                frontend::<F>(vcpu).write(&mut vcpu.state, &memory, physical, part);
                crate::remapped::<F>(vcpu);
            }
            None => {}
        }
    }
}

pub(crate) extern "C" fn exchange<F: Frontend>(
    head: *mut Head,
    address: u64,
    expected: u64,
    new: u64,
    size: u64,
) -> u64 {
    let mask = u64::MAX >> (64 - 8 * size);
    modify::<F>(head, address, size, |old| {
        ((old ^ expected) & mask == 0).then_some(new)
    })
}

pub(crate) extern "C" fn atomic<F: Frontend>(
    head: *mut Head,
    address: u64,
    operand: u64,
    size: u64,
    op: u64,
) -> u64 {
    let op = Atomic::ALL[op as usize];
    modify::<F>(head, address, size, |old| {
        Some(op.apply(old, operand, size))
    })
}

/// Uses hardware atomics within an aligned 16-byte window; split locks across
/// 16-byte boundaries raise [`SPLIT`](crate::SPLIT) so the vCPU retries alone.
fn modify<F: Frontend>(
    head: *mut Head,
    address: u64,
    size: u64,
    change: impl Fn(u64) -> Option<u64>,
) -> u64 {
    // SAFETY: Generated code passes the running vCPU's head.
    let vcpu = unsafe { vcpu::<F::State>(head) };
    let pieces = pieces(address, size);
    let Some(places) = writable::<F>(vcpu, &pieces) else {
        return 0;
    };
    if let [Some(Place::Ram(host, _)), None] = places {
        if address.is_multiple_of(size) {
            return update(host, size, change);
        }
        let offset = address % 16;
        if offset + size <= 16 {
            // Guest pages map to host pages, so the window is aligned too.
            return update_within(host.wrapping_sub(offset as usize), offset, size, change);
        }
    }
    let device = places
        .iter()
        .flatten()
        .all(|place| matches!(place, Place::Device(_)));
    if !vcpu.head.alone && !device {
        vcpu.head.split();
        return 0;
    }
    let old = load::<F>(head, address, size);
    if vcpu.head.fault == 0
        && let Some(new) = change(old)
    {
        write::<F>(vcpu, places, pieces, new);
    }
    old
}

fn update(host: *mut u8, size: u64, change: impl Fn(u64) -> Option<u64>) -> u64 {
    macro_rules! update {
        ($atomic:ty, $int:ty) => {{
            // SAFETY: The aligned bytes lie in guest memory, which outlives
            // the vCPU.
            let atomic = unsafe { <$atomic>::from_ptr(host.cast()) };
            let changed = atomic.try_update(SeqCst, SeqCst, |old| {
                change(u64::from(old)).map(|new| new as $int)
            });
            match changed {
                Ok(old) | Err(old) => u64::from(old),
            }
        }};
    }
    match size {
        1 => update!(AtomicU8, u8),
        2 => update!(AtomicU16, u16),
        4 => update!(AtomicU32, u32),
        _ => update!(AtomicU64, u64),
    }
}

fn update_within(
    window: *mut u8,
    offset: u64,
    size: u64,
    change: impl Fn(u64) -> Option<u64>,
) -> u64 {
    let shift = 8 * offset;
    let mask = (u128::from(u64::MAX) >> (64 - 8 * size)) << shift;
    // A swap that expects zero reads the bytes, storing what they held.
    let mut held = crate::codegen::exchange16(window, 0, 0);
    loop {
        let old = ((held & mask) >> shift) as u64;
        let Some(new) = change(old) else {
            return old;
        };
        let seen = crate::codegen::exchange16(
            window,
            held,
            held & !mask | u128::from(new) << shift & mask,
        );
        if seen == held {
            return old;
        }
        held = seen;
    }
}

pub(crate) extern "C" fn flush<F: Frontend>(head: *mut Head, address: u64) -> u64 {
    // SAFETY: Generated code passes the running vCPU's head.
    let vcpu = unsafe { vcpu::<F::State>(head) };
    // The TLBs hold a large page as entries of its pages, which a flush of
    // any address in it drops together, as a processor drops the page.
    if address == u64::MAX || vcpu.large.holds(address) {
        vcpu.flush();
    } else {
        let page = address >> PAGE_BITS;
        for entry in &vcpu.tlbs[page as usize % TLB_ENTRIES] {
            if entry.page() == Some(page) {
                entry.clear();
            }
        }
        vcpu.reached = [[NOT_REACHED; REACHED]; TLBS];
        vcpu.jumps[jump_page(page)].fill([NO_JUMP; 2]);
    }
    0
}

/// # Safety
/// The bytes at `host` lie in guest memory.
pub(crate) unsafe fn same(host: *const u8, bytes: &[u8]) -> bool {
    let mut now = [0; 64];
    bytes.chunks(now.len()).enumerate().all(|(index, chunk)| {
        let now = &mut now[..chunk.len()];
        // SAFETY: The caller's.
        unsafe { read_ram(host.add(64 * index), now) };
        now == chunk
    })
}

pub(crate) fn reached(address: u64, len: u64) -> impl Iterator<Item = (u64, u64)> {
    let size = 1 << PAGE_BITS;
    let end = address + len.max(1);
    (address >> PAGE_BITS..=(end - 1) >> PAGE_BITS).map(move |page| {
        let (from, to) = (
            address.max(page << PAGE_BITS),
            end.min((page + 1) << PAGE_BITS),
        );
        (page, granules(from & (size - 1), to - from))
    })
}
