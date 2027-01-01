pub mod arm;
mod gdb;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hvf;
#[cfg(target_os = "linux")]
pub mod kvm;
pub mod translated;
#[cfg(windows)]
pub mod whp;
pub mod x86;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub type ArmBackend = hvf::Hvf;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub type ArmBackend = kvm::arm::Kvm;
pub type ArmTranslator = translated::Translated<translated::arm::Arm>;
#[cfg(all(windows, target_arch = "aarch64"))]
pub type ArmBackend = whp::Whp;
#[cfg(target_arch = "x86_64")]
pub type ArmBackend = ArmTranslator;
pub type X86Backend = translated::Translated;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub type X86Accelerator = kvm::x86::Kvm;
#[cfg(all(windows, target_arch = "x86_64"))]
pub type X86Accelerator = whp::Whp;

use crate::{Result, bus::Io, memory::Memory};
use serde::{Serialize, de::DeserializeOwned};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    Requested,
    PowerOff,
    Reset,
}

/// The VM must retain mapped [`Memory`] while a vCPU can access it.
pub trait Vm: Sync {
    const HYPERVISOR: Option<&'static str>;
    const TRANSLATED: bool = Self::HYPERVISOR.is_none();
    type Vcpu<'a>: Vcpu
    where
        Self: 'a;
    type State: Serialize + DeserializeOwned + Send + Sync;

    fn map(&self, memory: &Memory, access: Access) -> Result<()>;
    /// Requires one writable region. The log tracks the first write to each page.
    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()>;
    /// Removes a mapping, so that accesses reach the MMIO bus instead.
    fn unmap(&self, memory: &Memory) -> Result<()>;
    /// Maps writable host memory at a guest physical address without requiring
    /// whole host pages.
    ///
    /// # Safety
    /// The bytes outlive the mapping.
    unsafe fn map_host(&self, _host: *mut u8, _bytes: u64, _at: u64) -> Result<()> {
        Err(crate::Error::Config(
            "the backend maps only whole host pages".into(),
        ))
    }
    fn unmap_host(&self, _at: u64) -> Result<()> {
        Ok(())
    }
    /// Both `offset` and `bytes` must be page-aligned.
    fn protect(&self, memory: &Memory, offset: u64, bytes: u64, writable: bool) -> Result<()>;
    /// The stage-2 page size, which a [`Log`] records.
    fn page(&self) -> u64;
    /// Creates a vCPU bound to the calling thread.
    fn vcpu(&self, index: u32) -> Result<Self::Vcpu<'_>>;
    fn stopper(&self) -> Stopper;
    fn sleep(&self) -> Sleep;
    /// Requires every vCPU to be stopped.
    fn save(&self) -> Result<Self::State>;
    /// Checks the saved VM before loading guest RAM or changing devices.
    fn decode_state(&self, bytes: &[u8]) -> Result<Self::State> {
        crate::snapshot::decode(bytes)
    }
    /// Whether [`Vm::restore`] runs before the devices take their state, for an
    /// interrupt controller that must keep the interrupts they raise.
    const RESTORE_BEFORE_DEVICES: bool = false;
    /// By default this runs after vCPU creation and before per-vCPU restore.
    fn restore(&self, state: &Self::State) -> Result<()>;
}

pub trait Vcpu {
    type State: Serialize + DeserializeOwned;

    fn decode_state(&self, bytes: &[u8]) -> Result<Self::State> {
        crate::snapshot::decode(bytes)
    }

    /// Whether the saved clock counts nanoseconds across hosts. Backends
    /// whose saved timers count host ticks keep the original timebase.
    const SAVES_NANOSECONDS: bool = false;

    /// Converts the stopped clock and any saved timers to this host's ticks.
    fn restore_clock(ticks: u64, _cpus: &mut [Vec<u8>]) -> Result<u64> {
        Ok(ticks)
    }

    /// Requires a running clock. A powered-off vCPU waits here for power-on.
    fn run(&mut self, io: &mut Io) -> Result<Stop>;
    /// The boot vCPU receives `context` as its first argument.
    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()>;
    /// Saves the stopped vCPU, with what it has been sent but not taken in.
    fn save(&mut self) -> Result<Self::State>;
    fn restore(&mut self, state: &Self::State) -> Result<()>;
}

/// Safe to call from a device handler on a vCPU thread. All vCPUs return
/// [`Stop::Requested`] until the request is cleared.
#[derive(Clone)]
pub struct Stopper {
    requested: Arc<AtomicBool>,
    kick: Arc<dyn Fn() + Send + Sync>,
}

impl Stopper {
    pub fn new(kick: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            requested: Arc::default(),
            kick: Arc::new(kick),
        }
    }

    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
        (self.kick)();
    }

    pub fn clear(&self) {
        self.requested.store(false, Ordering::Release);
    }

    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub struct Sleep(Arc<SleepState>);

type Watch = Arc<dyn Fn(bool) + Send + Sync>;

struct SleepState {
    asleep: AtomicBool,
    kick: Box<dyn Fn() + Send + Sync>,
    watch: Mutex<Option<Watch>>,
}

impl Sleep {
    pub fn new(kick: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(SleepState {
            asleep: AtomicBool::new(false),
            kick: Box::new(kick),
            watch: Mutex::default(),
        }))
    }

    pub fn asleep(&self) -> bool {
        self.0.asleep.load(Ordering::Acquire)
    }

    /// Returns whether the guest was asleep.
    pub fn wake(&self) -> bool {
        let woke = self.set(false);
        if woke {
            (self.0.kick)();
        }
        woke
    }

    pub fn set(&self, asleep: bool) -> bool {
        let changed = self.0.asleep.swap(asleep, Ordering::AcqRel) != asleep;
        let watch = self.0.watch.lock().unwrap().clone();
        if changed && let Some(watch) = watch {
            watch(asleep);
        }
        changed
    }

    pub fn watch(&self, watch: impl Fn(bool) + Send + Sync + 'static) {
        *self.0.watch.lock().unwrap() = Some(Arc::new(watch));
    }
}

/// Backends track guest writes by trapping the first write to each page or
/// harvesting a kernel bitmap. Other writers must call [`Log::mark`].
pub struct Log {
    page: u64,
    pages: u64,
    bits: Box<[AtomicU64]>,
    // Serialize protection changes so no write escapes both protection and logging.
    on: Mutex<bool>,
    harvest: Mutex<Option<Harvest>>,
}

/// Merge the requested bitmap words and any others the backend clears.
pub type Harvest = Box<dyn FnMut(&Log, std::ops::Range<usize>) -> Result<()> + Send>;

/// Arguments are byte offset, byte count and writability.
pub type Protect<'a> = &'a dyn Fn(u64, u64, bool) -> Result<()>;

impl Log {
    pub fn new(bytes: u64, page: u64) -> Self {
        let pages = bytes.div_ceil(page);
        Self {
            page,
            pages,
            bits: (0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            on: Mutex::new(false),
            harvest: Mutex::default(),
        }
    }

    pub fn page(&self) -> u64 {
        self.page
    }

    fn pages(&self, offset: u64, bytes: u64) -> std::ops::Range<u64> {
        if bytes == 0 {
            return 0..0;
        }
        let end = self
            .pages
            .min(offset.saturating_add(bytes).div_ceil(self.page));
        (offset / self.page).min(end)..end
    }

    fn set(&self, page: u64) {
        self.bits[(page / 64) as usize].fetch_or(1 << (page % 64), Ordering::AcqRel);
    }

    fn words(&self, pages: std::ops::Range<u64>) -> impl Iterator<Item = (&AtomicU64, u64)> {
        let mut page = pages.start;
        std::iter::from_fn(move || {
            if page == pages.end {
                return None;
            }
            let count = (64 - page % 64).min(pages.end - page);
            let mask = (u64::MAX >> (64 - count)) << (page % 64);
            let word = &self.bits[(page / 64) as usize];
            page += count;
            Some((word, mask))
        })
    }

    /// Records writes that bypass a protection fault.
    pub fn mark(&self, offset: u64, bytes: u64) {
        for (word, mask) in self.words(self.pages(offset, bytes)) {
            if word.load(Ordering::Acquire) & mask != mask {
                word.fetch_or(mask, Ordering::AcqRel);
            }
        }
    }

    pub fn switch(&self, on: bool, protect: Option<Protect>) -> Result<()> {
        let mut state = self.on.lock().unwrap();
        if *state != on {
            if let Some(protect) = protect {
                protect(0, self.pages * self.page, !on)?;
            }
            *state = on;
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows, test))]
    fn merge(&self, first: usize, dirty: &[u64]) {
        for (word, &bits) in self.bits[first..].iter().zip(dirty) {
            if bits != 0 {
                word.fetch_or(bits, Ordering::AcqRel);
            }
        }
    }

    pub fn harvest_with(&self, harvest: Option<Harvest>) {
        *self.harvest.lock().unwrap() = harvest;
    }

    pub fn mapped(&self, protect: Protect) -> Result<()> {
        let on = self.on.lock().unwrap();
        if *on {
            protect(0, self.pages * self.page, false)?;
        }
        Ok(())
    }

    /// Takes the record of the pages covering `bytes` at `offset`, one bit
    /// per page from the page holding `offset`, and protects them again
    /// while the log is on.
    pub fn take(&self, offset: u64, bytes: u64, protect: Option<Protect>) -> Result<Vec<u64>> {
        let pages = self.pages(offset, bytes);
        if pages.is_empty() {
            return Ok(Vec::new());
        }
        let on = self.on.lock().unwrap();
        if let Some(harvest) = self.harvest.lock().unwrap().as_mut() {
            harvest(
                self,
                (pages.start / 64) as usize..pages.end.div_ceil(64) as usize,
            )?;
        }
        // Reprotecting clean pages needlessly invalidates translations.
        if *on
            && let Some(protect) = protect
            && self
                .words(pages.clone())
                .any(|(word, mask)| word.load(Ordering::Acquire) & mask != 0)
        {
            protect(
                pages.start * self.page,
                (pages.end - pages.start) * self.page,
                false,
            )?;
        }
        let mut taken = vec![0u64; (pages.end - pages.start).div_ceil(64) as usize];
        let shift = pages.start % 64;
        for (index, (word, mask)) in self.words(pages).enumerate() {
            if word.load(Ordering::Acquire) & mask == 0 {
                continue;
            }
            // Bit zero of the result names the first requested page, which
            // may fall partway through the first word of the log.
            let bits = word.fetch_and(!mask, Ordering::AcqRel) & mask;
            if shift != 0 && index != 0 {
                taken[index - 1] |= bits << (64 - shift);
            }
            if let Some(out) = taken.get_mut(index) {
                *out |= bits >> shift;
            }
        }
        Ok(taken)
    }

    /// Records a write fault at `offset` and lifts protection for its page.
    pub fn caught(&self, offset: u64, protect: Protect) -> Result<()> {
        let _on = self.on.lock().unwrap();
        let page = offset / self.page;
        if page < self.pages {
            self.set(page);
        }
        protect(page * self.page, self.page, true)
    }
}

#[cfg(test)]
mod tests {
    use super::Log;

    #[test]
    fn clean_logged_ranges_keep_their_protection() {
        let page = 4096;
        let log = Log::new(3 * page, page);
        let changes = std::cell::RefCell::new(Vec::new());
        let protect = |offset, bytes, writable| {
            changes.borrow_mut().push((offset, bytes, writable));
            Ok(())
        };
        log.switch(true, Some(&protect)).unwrap();
        changes.borrow_mut().clear();
        assert_eq!(log.take(0, 3 * page, Some(&protect)).unwrap(), [0]);
        assert!(changes.borrow().is_empty());

        log.caught(page, &protect).unwrap();
        log.mark(2 * page, page);
        changes.borrow_mut().clear();
        assert_eq!(log.take(0, page, Some(&protect)).unwrap(), [0]);
        assert!(changes.borrow().is_empty());
        assert_eq!(log.take(page, 2 * page, Some(&protect)).unwrap(), [3]);
        assert_eq!(*changes.borrow(), [(page, 2 * page, false)]);

        log.caught(page, &protect).unwrap();
        assert!(
            log.take(
                page,
                page,
                Some(&|_, _, _| Err(crate::Error::Config("protection failed".into())))
            )
            .is_err()
        );
        assert_eq!(log.take(page, page, Some(&protect)).unwrap(), [1]);

        let log = Log::new(132 * page, page);
        log.mark(62 * page, 69 * page);
        assert!(log.take(63 * page + 1, 0, None).unwrap().is_empty());
        assert_eq!(log.take(63 * page, 67 * page, None).unwrap(), [u64::MAX, 7]);
        assert_eq!(log.take(0, 132 * page, None).unwrap(), [1 << 62, 0, 4]);

        let mut dirty = [0, 1 | (1 << 63), 1 | (1 << 3)];
        log.harvest_with(Some(Box::new(move |log, words| {
            assert_eq!(words, 1..3);
            log.merge(words.start, &dirty[words.clone()]);
            dirty[words].fill(0);
            Ok(())
        })));
        assert_eq!(log.take(127 * page, 2 * page, None).unwrap(), [3]);
        assert_eq!(log.take(127 * page, 2 * page, None).unwrap(), [0]);
        log.harvest_with(None);
        assert_eq!(log.take(0, 132 * page, None).unwrap(), [0, 1, 8]);
    }
}
