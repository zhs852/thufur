//! Thufur's binary translator, independent of the guest architecture. A
//! [`Frontend`] decodes guest code and lowers it into the [IR](ir), which
//! [`codegen`] compiles through the host backend into the shared [code
//! cache](cache); the [`Translator`]'s dispatcher runs the blocks, patching
//! each exit within a page that returns to it into a direct branch to its
//! target and filling the jump cache that the other exits probe, until one
//! stops. Guest loads and stores look the vCPU's TLB up inline and fill it
//! on a miss through the frontend's page walk ([`memory`]); a fault leaves
//! the block at its instruction's boundary for the frontend to deliver, and
//! a store to a page holding translations invalidates them and runs again
//! alone. Accesses outside RAM reach the machine's [`Devices`], through the
//! frontend's own devices first. Other threads stop a vCPU or raise its
//! interrupt lines through its [`Signals`], which make generated code leave
//! at its next block, and so does the vCPU's alarm; the dispatcher offers
//! raised lines to the frontend between blocks.
//!
//! Generated code runs in the frontend's floating-point [`Environment`],
//! and the dispatcher hands the exceptions it raised back to the frontend
//! whenever a block returns.
//!
//! Each translation belongs to the frontend's mode key it was made in, and
//! its accesses use the TLB of that mode's access mode.
//!
//! Guest memory is regions the machine [maps](Translator::map). The vCPUs of
//! one translator run on their own threads and share its translations, which
//! one lock guards while they change and a vCPU only reads between blocks.
//! What another vCPU must notice waits in its [`Signals`], which it looks at
//! before its next block: a new memory map, a dropped translation its jump
//! cache may name, or a [hold](gate::Gate) that keeps it at a block boundary while
//! one vCPU takes back the code cache's oldest region or runs an atomic
//! access no host atomic can make.
pub mod cache;
pub mod codegen;
mod dispatch;
mod gate;
pub mod ir;
pub mod memory;
mod os;
mod signals;
mod translations;
mod vcpu;

use cache::{Cache, Span};
use codegen::{Codegen, JUMP_SETS, Layout, PAGE_BITS, SPILLS, TLB_ENTRIES, TLBS};
use dispatch::remapped;
pub use memory::{Access, Memory};
use memory::{Entry, Jump, Map, NO_JUMP, NOT_REACHED, REACHED, Region};

pub use signals::Signals;
use signals::{FLUSH, JUMPS, MAP};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    fmt,
    hash::{BuildHasherDefault, Hasher},
    io,
    mem::offset_of,
    ptr,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
};
use vcpu::{Filled, Large, Peer, Shared};
pub use vcpu::{Head, Vcpu};

/// Records a writable span by offset and length within its mapping.
pub type WriteLog = Box<dyn Fn(u64, u64) + Send + Sync>;

#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// The machine's devices, which a vCPU's accesses outside RAM reach, in the
/// address spaces the frontend numbers: [`MEMORY`] is guest physical memory.
pub trait Devices {
    /// Reads `data.len()` bytes at `address` in `space`; where no device
    /// answers, they read as all ones.
    fn read(&mut self, space: u32, address: u64, data: &mut [u8]);
    /// Writes `data` at `address` in `space`; where no device answers, it
    /// is dropped.
    fn write(&mut self, space: u32, address: u64, data: &[u8]);
}

/// Guest physical memory's address space.
pub const MEMORY: u32 = 0;

impl Devices for () {
    fn read(&mut self, _space: u32, _address: u64, data: &mut [u8]) {
        data.fill(0xff);
    }

    fn write(&mut self, _space: u32, _address: u64, _data: &[u8]) {}
}

/// Where a page walk found an address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mapping {
    pub physical: u64,
    /// Whether the page stays mapped across [`Memory::switch`].
    pub global: bool,
    /// The log2 of the bytes the mapping spans: more than a page's for a
    /// large page, whose TLB entries a flush of any address in it drops.
    pub size: u32,
}

/// Decodes a guest architecture and lowers it into the IR.
pub trait Frontend: Sync {
    /// The CPU state generated code reads and writes by offset.
    type State: Default;
    /// The next guest address's offset in the state.
    const PC: u32;
    /// The `u64` fields of the state, most used first, that a host backend
    /// may keep in registers while generated code runs, where reading one
    /// costs nothing; the IR writes them whole.
    const PINNED: &'static [u32];

    /// The mode key of `state`: what a translation's code depends on beyond
    /// its address, without [`SINGLE`]. An instruction that may change it
    /// ends its block with [`ir::Exit::Dispatch`].
    fn mode(state: &Self::State) -> u64;

    /// The TLB, below [`TLBS`], of the access mode `state` reaches memory
    /// in, which its mode key decides.
    fn tlb(state: &Self::State) -> usize;

    /// The pinned fields, as bits by their index in [`Frontend::PINNED`],
    /// that no block in mode key `mode` reaches, whose registers the
    /// backend then gives that code's values; their state stays the truth
    /// for the dispatcher and helpers.
    fn unused(_mode: u64) -> u64 {
        0
    }

    /// How many bytes a block may decode, including at most [`BEYOND`]
    /// bytes after the current page.
    fn fetch_bytes(remaining: usize, _limit: u32) -> usize {
        remaining + BEYOND
    }

    /// Lowers the block at `pc` in mode key `mode` into `block`, ending it
    /// with an exit after at most `limit` instructions, from `code`: the
    /// guest code from `pc` to the end of its page and the first [`BEYOND`]
    /// bytes of the next, as far as they exist.
    fn translate(
        &self,
        pc: u64,
        mode: u64,
        code: &[u8],
        limit: u32,
        block: &mut ir::Block,
    ) -> Result<(), Error>;

    /// Where `address` leads for `access`, through the page tables `memory`
    /// holds, setting the bits a walk sets there; or the fault
    /// [`Frontend::deliver`] takes.
    fn walk(
        state: &Self::State,
        memory: &Memory,
        address: u64,
        access: Access,
    ) -> Result<Mapping, u64>;

    /// Enters the handler of `fault`, which an access to `address` raised,
    /// at the instruction boundary the state holds.
    fn deliver(
        &self,
        state: &mut Self::State,
        memory: &Memory,
        fault: u64,
        address: u64,
    ) -> Result<(), Error>;

    /// Runs system `operation`, which a block's [`ir::Exit::System`] left
    /// for at the instruction boundary the state holds, delivering any fault
    /// it raises there; returns whether it changed address translation,
    /// which drops every TLB entry.
    fn system(
        &self,
        state: &mut Self::State,
        memory: &Memory,
        operation: u64,
    ) -> Result<bool, Error>;

    /// Enters the handler of an interrupt the raised lines `pending`
    /// request, at the instruction boundary the state holds, if the state
    /// accepts one there; returns whether it did. An instruction that may
    /// let an interrupt in ends its block with [`ir::Exit::Dispatch`].
    fn interrupt(
        &self,
        state: &mut Self::State,
        memory: &Memory,
        pending: u64,
    ) -> Result<bool, Error>;

    /// Whether the state left something for [`Frontend::boundary`].
    fn attends(_state: &Self::State) -> bool {
        false
    }

    /// Acts at an instruction boundary on what the state left for one, ahead
    /// of the next block; returns whether it entered a handler.
    fn boundary(&self, _state: &mut Self::State, _memory: &Memory) -> Result<bool, Error> {
        Ok(false)
    }

    /// The floating-point environment generated code runs in for `state`;
    /// an instruction that changes it ends its block with a system
    /// operation.
    fn environment(_state: &Self::State) -> Environment {
        Environment::default()
    }

    /// Records the floating-point `exceptions` that generated code raised.
    fn raised(_state: &mut Self::State, _exceptions: u32) {}

    /// Whether the frontend's own devices cover guest physical `address`,
    /// over any memory there, in `state`.
    fn claims(_state: &Self::State, _address: u64) -> bool {
        false
    }

    /// Reads `data.len()` bytes at guest physical `address`, outside
    /// memory, for generated code in `state`: from the frontend's own
    /// devices, or else the machine's.
    fn read(&self, _state: &mut Self::State, memory: &Memory, address: u64, data: &mut [u8]) {
        memory.load(address, data);
    }

    /// Writes `data` at guest physical `address`, outside memory, for
    /// generated code in `state`, as [`Frontend::read`] reads.
    fn write(&self, _state: &mut Self::State, memory: &Memory, address: u64, data: &[u8]) {
        memory.store(address, data);
    }

    /// The reason to leave the dispatcher with once raised lines have been
    /// offered, while the state runs nothing until it is told to.
    fn stopped(_state: &Self::State) -> Option<u64> {
        None
    }
}

/// A CPU state's next guest address, for a debugger.
pub trait Pc {
    fn pc(&self) -> u64;
}

/// How floating-point operations round, whether they take denormal inputs
/// as zero and flush denormal results to zero, and whether they follow
/// x86's alternate handling where the host has it: a negative default NaN
/// and inputs flushed apart from results.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Environment {
    pub rounding: Rounding,
    pub flush_inputs: bool,
    pub flush_results: bool,
    pub default_nan: bool,
    pub alternate: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Rounding {
    #[default]
    Nearest,
    Down,
    Up,
    Zero,
}

/// Floating-point exceptions, as bits.
pub const INVALID: u32 = 1;
pub const DIVIDE: u32 = 1 << 1;
pub const OVERFLOW: u32 = 1 << 2;
pub const UNDERFLOW: u32 = 1 << 3;
pub const INEXACT: u32 = 1 << 4;
/// A denormal input flushed to zero.
pub const DENORMAL: u32 = 1 << 7;
/// A saturating vector instruction clamped at least one lane.
pub const SATURATED: u32 = 1 << 27;

/// How far an instruction may reach into the next page.
pub const BEYOND: usize = 16;

/// What a slow path raised: a guest fault, a store to a page holding
/// translations, or an atomic access only a vCPU running alone can make.
const FAULTED: u32 = 1;
const WRITTEN: u32 = 2;
const SPLIT: u32 = 3;
/// A key's flag of a translation of one instruction, for a debugger.
pub const SINGLE: u64 = 1 << 31;

/// An anonymous mapping to map as guest memory.
pub struct Ram(os::Mapping);

// SAFETY: The mapping is owned and only reached through its methods or by
// the vCPU that runs on it.
unsafe impl Send for Ram {}

impl Ram {
    pub fn new(len: usize) -> io::Result<Self> {
        os::Mapping::new(len, false).map(Self)
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: The mapping is this RAM's for the life of the slice.
        unsafe { std::slice::from_raw_parts(self.0.base, self.0.size) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: The mapping is exclusively borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.0.base, self.0.size) }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub blocks: u64,
    /// How often the code cache emptied.
    pub resets: u64,
    /// How often a region of the code cache was taken back.
    pub evictions: u64,
    pub guest_instructions: u64,
    pub code_bytes: u64,
    /// Pages whose translations a store invalidated.
    pub invalidations: u64,
}

/// A translation's key: its guest virtual and physical address and its mode
/// key.
type Key = (u64, u64, u64);

/// The translations by key, which every vCPU reads between blocks: keys need
/// no defense against collisions.
type Blocks = HashMap<Key, Translation, BuildHasherDefault<Fold>>;

/// Folds a key's words together by multiplying.
#[derive(Default)]
struct Fold(u64);

impl Hasher for Fold {
    fn write(&mut self, _: &[u8]) {
        unreachable!("keys are words");
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub struct Translator<F: Frontend> {
    /// Boxed, since vCPUs reach it from generated code's slow paths.
    pub frontend: Box<F>,
    inner: Mutex<Inner>,
    /// Changes under `inner` too, so that a vCPU finding its next block
    /// waits for no translation.
    blocks: RwLock<Blocks>,
    /// How often translations went, which a translation made meanwhile
    /// checks before it is kept, and how often the cache emptied.
    drops: AtomicU64,
    epoch: AtomicU64,
    /// What each vCPU's own generator starts from.
    codegen: Codegen,
    shared: Arc<Shared>,
    map: Mutex<Arc<Map>>,
    enter: codegen::Enter,
    /// Whether every translation is one instruction, so that a breakpoint
    /// or a step stops on one, and the breakpoints.
    debugging: AtomicBool,
    breakpoints: Mutex<BTreeSet<u64>>,
}

/// What translating changes, under one lock.
struct Inner {
    cache: Cache,
    /// The translations each physical page holds code of, with the
    /// granules of the page each read.
    pages: HashMap<u64, Vec<(Key, u64)>>,
    /// The exits patched into a branch to a translation of each physical
    /// page, with the code they branch to.
    links: HashMap<u64, Vec<(u64, u64)>>,
    stats: Stats,
}

#[derive(Clone, Copy, PartialEq)]
struct Translation {
    code: u64,
    pages: [u64; 2],
}

impl<F: Frontend> Translator<F> {
    pub fn new(frontend: F, cache: usize) -> Result<Self, Error> {
        let layout = Layout {
            state: offset_of!(Vcpu<F::State>, state),
            state_len: size_of::<F::State>(),
            tlb: offset_of!(Vcpu<F::State>, tlbs),
            jumps: offset_of!(Vcpu<F::State>, jumps),
        };
        let codegen = Codegen::new(layout, F::PC, F::PINNED)?;
        let mut cache = Cache::new(cache).map_err(|e| Error(format!("the code cache: {e}")))?;
        let full = || Error("the code cache is full".into());
        let enter = cache.add(&codegen.enter()).ok_or_else(full)?;
        Ok(Self {
            frontend: Box::new(frontend),
            inner: Mutex::new(Inner {
                cache,
                pages: HashMap::new(),
                links: HashMap::new(),
                stats: Stats::default(),
            }),
            blocks: RwLock::default(),
            drops: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            codegen,
            shared: Arc::default(),
            map: Mutex::default(),
            // SAFETY: The backend emits its entry with this signature.
            enter: unsafe { std::mem::transmute::<*const u8, codegen::Enter>(enter) },
            debugging: AtomicBool::new(false),
            breakpoints: Mutex::default(),
        })
    }

    /// Takes one instruction per translation or stops doing so, while no
    /// vCPU runs; what was chained goes.
    pub fn debug(&self, on: bool) {
        if !self.debugging.swap(on, SeqCst) && on {
            self.clear();
        }
    }

    pub fn breakpoint(&self, address: u64, on: bool) {
        let mut breakpoints = self.breakpoints.lock().unwrap();
        if on {
            breakpoints.insert(address);
        } else {
            breakpoints.remove(&address);
        }
    }

    pub fn breakpoints(&self) -> Vec<u64> {
        self.breakpoints.lock().unwrap().iter().copied().collect()
    }

    /// The guest physical address of `address` in `state`, or `None` where
    /// its walk faults.
    pub fn physical(&self, state: &F::State, address: u64, access: Access) -> Option<u64> {
        let map = Arc::clone(&self.map.lock().unwrap());
        let memory = Memory {
            map: Arc::as_ptr(&map),
            devices: NO_DEVICES,
            signals: ptr::null(),
            written: RefCell::default(),
            flushed: Cell::default(),
            deferred: RefCell::default(),
        };
        F::walk(state, &memory, address, access)
            .ok()
            .map(|mapping| mapping.physical)
    }

    /// Reads guest memory at `address`, if it holds all of `bytes`.
    pub fn peek(&self, address: u64, bytes: &mut [u8]) -> bool {
        let map = Arc::clone(&self.map.lock().unwrap());
        let Some(host) = map.host(address, bytes.len() as u64, false) else {
            return false;
        };
        // SAFETY: The bytes lie in a region, which `map` keeps.
        unsafe { ptr::copy_nonoverlapping(host, bytes.as_mut_ptr(), bytes.len()) };
        true
    }

    /// Writes guest memory at `address`, if it holds all of `bytes`
    /// writably, dropping what was translated from it.
    pub fn poke(&self, address: u64, bytes: &[u8]) -> bool {
        let map = Arc::clone(&self.map.lock().unwrap());
        let Some(host) = map.host(address, bytes.len() as u64, true) else {
            return false;
        };
        // SAFETY: The full range is writable guest RAM, distinct from the borrowed input.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), host, bytes.len()) };
        self.wrote(&map, address, bytes.len() as u64);
        true
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn blocks(&self) -> RwLockReadGuard<'_, Blocks> {
        self.blocks.read().unwrap_or_else(|e| e.into_inner())
    }

    fn blocks_mut(&self) -> RwLockWriteGuard<'_, Blocks> {
        self.blocks.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Tells the translator a device wrote `len` bytes at guest physical
    /// `address`: the translations of the pages they lie in go.
    pub fn device_wrote(&self, address: u64, len: u64) {
        let map = Arc::clone(&self.map.lock().unwrap());
        self.wrote(&map, address, len);
    }

    /// Makes every vCPU forget its TLBs before its next block.
    pub fn flush(&self) {
        self.shared.request(FLUSH);
    }

    /// Maps `len` bytes at `host` at guest physical `base`, which no other
    /// region overlaps; a write to read-only memory reaches the machine.
    /// All three lie on page bounds: a TLB entry and a translation reach
    /// any byte of a page they map, from the page's host address.
    ///
    /// # Safety
    /// The bytes stay mapped until after [`Translator::unmap`] and every
    /// vCPU's next block, or the translator's end.
    pub unsafe fn map(
        &self,
        base: u64,
        host: *mut u8,
        len: u64,
        writable: bool,
    ) -> Result<(), Error> {
        // SAFETY: The same mapping and lifetime are passed through.
        unsafe { self.map_with_log(base, host, len, writable, None) }
    }

    /// Like [`Self::map`], recording writes when a page becomes writable in
    /// a vCPU's TLB and for stores that bypass it.
    ///
    /// # Safety
    /// The caller must meet the lifetime requirements of [`Self::map`].
    pub unsafe fn map_with_log(
        &self,
        base: u64,
        host: *mut u8,
        len: u64,
        writable: bool,
        log: Option<WriteLog>,
    ) -> Result<(), Error> {
        let page = 1 << PAGE_BITS;
        if !(base | len | host as u64).is_multiple_of(page) {
            return Err(Error(format!(
                "memory at {base:#x} of {len:#x} bytes is off page bounds"
            )));
        }
        let Some(end) = base.checked_add(len).filter(|_| len != 0) else {
            return Err(Error(format!(
                "invalid memory range at {base:#x} of {len:#x} bytes"
            )));
        };
        let mut map = self.map.lock().unwrap();
        let index = map.slot(base);
        if map.0.get(index).is_some_and(|r| r.base < end) {
            return Err(Error(format!("memory at {base:#x} overlaps a region")));
        }
        let region = Region::new(base, len, host, writable, log);
        Arc::make_mut(&mut map).0.insert(index, Arc::new(region));
        self.shared.request(MAP);
        Ok(())
    }

    /// Require the next write to the range to reach the log again.
    pub fn rearm(&self, base: u64, len: u64) -> Result<(), Error> {
        let map = self.map.lock().unwrap();
        let host = map
            .host(base, len, true)
            .ok_or_else(|| Error("range outside writable memory".into()))?;
        self.shared.protect(host as u64, len);
        Ok(())
    }

    /// Maps `ram` from guest physical address zero.
    ///
    /// # Safety
    /// `ram` outlives the translator.
    pub unsafe fn map_ram(&self, ram: &mut Ram) -> Result<(), Error> {
        // SAFETY: The caller keeps the RAM until the translator ends.
        unsafe { self.map(0, ram.0.base, ram.0.size as u64, true) }
    }

    /// Removes the region at guest physical `base` with its translations.
    pub fn unmap(&self, base: u64) -> Result<(), Error> {
        let mut map = self.map.lock().unwrap();
        let index = map
            .0
            .binary_search_by_key(&base, |r| r.base)
            .map_err(|_| Error(format!("no memory at {base:#x}")))?;
        let region = Arc::make_mut(&mut map).0.remove(index);
        let mut inner = self.inner();
        for page in region.pages() {
            self.drop_granules(&mut inner, None, page, u64::MAX);
        }
        self.shared.request(MAP | JUMPS);
        Ok(())
    }

    pub fn vcpu(&self) -> Box<Vcpu<F::State>> {
        let signals = Signals::new();
        let map = Arc::clone(&self.map.lock().unwrap());
        let head = Head {
            signals: Arc::as_ptr(&signals),
            fault: 0,
            last: 0,
            fault_code: 0,
            fault_address: 0,
            fault_granules: 0,
            operation: 0,
            link: 0,
            translator: ptr::null(),
            map: Arc::as_ptr(&map),
            frontend: ptr::from_ref::<F>(&self.frontend).cast(),
            alone: false,
            writing: u64::MAX,
            writing_granules: 0,
            devices: NO_DEVICES,
            fpcr: codegen::control(Environment::default()),
            fpsr: 0,
            counter: 0,
            spill: [0; SPILLS],
        };
        // The TLBs and the jump cache take most of a megabyte, more than a
        // thread's stack may hold on the way to the heap, so the vCPU is
        // made in place. This pattern names every field written below.
        let _ = |vcpu: Vcpu<F::State>| {
            let Vcpu {
                head: _,
                state: _,
                tlbs: _,
                jumps: _,
                signals: _,
                map: _,
                shared: _,
                stepping: _,
                passing: _,
                transient: _,
                lasting: _,
                environment: _,
                filled: _,
                large: _,
                reached: _,
                span: _,
                codegen: _,
                lookups: _,
                bytes: _,
            } = vcpu;
        };
        let mut vcpu = Box::<Vcpu<F::State>>::new_uninit();
        let at = vcpu.as_mut_ptr();
        // SAFETY: Each field of the fresh allocation is written once, the
        // tables entry by entry, before it counts as initialized.
        let vcpu = unsafe {
            (&raw mut (*at).head).write(head);
            (&raw mut (*at).state).write(F::State::default());
            let tlbs = (&raw mut (*at).tlbs).cast::<Entry>();
            for entry in 0..TLBS * TLB_ENTRIES {
                tlbs.add(entry).write(Entry::default());
            }
            let jumps = (&raw mut (*at).jumps).cast::<Jump>();
            for way in 0..2 * JUMP_SETS {
                jumps.add(way).write(NO_JUMP);
            }
            (&raw mut (*at).signals).write(Arc::clone(&signals));
            (&raw mut (*at).map).write(map);
            (&raw mut (*at).shared).write(Arc::clone(&self.shared));
            (&raw mut (*at).stepping).write(false);
            (&raw mut (*at).passing).write(None);
            (&raw mut (*at).transient).write(false);
            (&raw mut (*at).lasting).write(false);
            (&raw mut (*at).environment).write(Environment::default());
            (&raw mut (*at).filled).write(Filled::default());
            (&raw mut (*at).large).write(Large::default());
            (&raw mut (*at).reached).write([[NOT_REACHED; REACHED]; TLBS]);
            (&raw mut (*at).span).write(Span::default());
            (&raw mut (*at).codegen).write(self.codegen.fork());
            (&raw mut (*at).lookups).write(0);
            (&raw mut (*at).bytes).write(Vec::new());
            vcpu.assume_init()
        };
        self.shared.peers.lock().unwrap().push(Peer {
            signals,
            tlbs: vcpu.tlbs.as_flattened().as_ptr(),
        });
        vcpu
    }

    pub fn stats(&self) -> Stats {
        self.inner().stats
    }
}

pub use codegen::REQUESTED as EXIT_REQUESTED;
/// What a block returns once it reached a breakpoint, or a step ended.
pub const EXIT_BREAK: u64 = codegen::BREAK;

/// The devices of a vCPU that is not running.
const NO_DEVICES: *mut dyn Devices = ptr::NonNull::<()>::dangling().as_ptr();
