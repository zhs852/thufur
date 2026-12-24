//! The execution interface. A backend owns the vCPU run loop and services MMIO
//! and port I/O synchronously through the machine's [`Io`]; no hypervisor type
//! crosses this interface. Machines are generic over [`Vm`], so dispatch to the
//! backend is static. A board takes its VM from the backend of its
//! architecture's interface, [`arm`] or [`x86`]. Both use translation when
//! the host has no suitable hardware backend.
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

/// The backend of ARM64 machines on this host.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub type ArmBackend = hvf::Hvf;
/// The backend of ARM64 machines on this host.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub type ArmBackend = kvm::arm::Kvm;
/// The A64 translator with a software GIC.
pub type ArmTranslator = translated::Translated<translated::arm::Arm>;
#[cfg(all(windows, target_arch = "aarch64"))]
pub type ArmBackend = whp::Whp;
#[cfg(target_arch = "x86_64")]
pub type ArmBackend = ArmTranslator;
/// The backend of x86 machines on every host.
pub type X86Backend = translated::Translated;
/// The hardware backend of the x86 machines this host can run natively.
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

/// Why [`Vcpu::run`] returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    /// [`Stopper::request`] was called.
    Requested,
    PowerOff,
    Reset,
}

/// One VM. Its vCPUs borrow it, so none outlives the VM, and the VM keeps
/// every mapped [`Memory`] alive until it is destroyed.
pub trait Vm: Sync {
    const HYPERVISOR: Option<&'static str>;
    const TRANSLATED: bool = Self::HYPERVISOR.is_none();
    type Vcpu<'a>: Vcpu
    where
        Self: 'a;
    /// State shared by all vCPUs.
    type State: Serialize + DeserializeOwned + Send + Sync;

    fn map(&self, memory: &Memory, access: Access) -> Result<()>;
    /// Maps `memory`, one region, read-write; while `log` is on, the guest's
    /// first write to each protected page is recorded in it.
    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()>;
    /// Removes a mapping, so that accesses reach the MMIO bus instead.
    fn unmap(&self, memory: &Memory) -> Result<()>;
    /// Maps `bytes` of host memory at `host`, read-write, at guest physical
    /// `at`, whatever the host's page size; a backend with stage-2 pages
    /// has none to give. Removed by [`Vm::unmap_host`].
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
    /// Protects pages of a logged mapping from guest writes (`writable`
    /// false) or lifts the protection; `offset` and `bytes` are whole pages.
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

    /// Whether the saved clock counts nanoseconds across hosts. Backends
    /// whose saved timers count host ticks keep the original timebase.
    const SAVES_NANOSECONDS: bool = false;

    /// Converts the stopped clock and any saved timers to this host's ticks.
    fn restore_clock(ticks: u64, _cpus: &mut [Vec<u8>]) -> Result<u64> {
        Ok(ticks)
    }

    /// Runs the guest until it stops; the clock must be running. A vCPU that
    /// is powered off waits here until the guest turns it on.
    fn run(&mut self, io: &mut Io) -> Result<Stop>;
    /// Starts the boot vCPU at `pc` with `context` as its first argument, as
    /// a board's entry gives them.
    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()>;
    /// Saves the stopped vCPU, with what it has been sent but not taken in.
    fn save(&mut self) -> Result<Self::State>;
    fn restore(&mut self, state: &Self::State) -> Result<()>;
}

/// Stops every vCPU of one VM from any thread, including from a device
/// handler on a vCPU thread; each [`Vcpu::run`] then returns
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

/// The machine's sleep: the guest enters it through its platform's suspend
/// call and the host ends it, as a PC's firmware wakes on the keyboard, the
/// pointer's buttons and the power button. Whoever watches hears each change.
#[derive(Clone)]
pub struct Sleep(Arc<SleepState>);

type Watch = Arc<dyn Fn(bool) + Send + Sync>;

struct SleepState {
    asleep: AtomicBool,
    kick: Box<dyn Fn() + Send + Sync>,
    watch: Mutex<Option<Watch>>,
}

impl Sleep {
    /// A sleep that `kick` ends for the sleeping vCPU.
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

    /// Wakes the machine; whether it slept.
    pub fn wake(&self) -> bool {
        let woke = self.set(false);
        if woke {
            (self.0.kick)();
        }
        woke
    }

    /// The backend's sleeping vCPU falls asleep, or leaves sleep for a stop
    /// or an interrupt.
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

/// Which pages of logged memory were written, one bit per stage-2 page. While
/// the log is on, written pages are writable and the others protected, so the
/// guest's first write to a page reaches the backend, which records it before
/// lifting the protection; a backend whose kernel keeps its own record of
/// written pages hands it over as the log is taken instead. Writes the guest
/// does not make are marked.
pub struct Log {
    page: u64,
    pages: u64,
    bits: Box<[AtomicU64]>,
    /// Whether the log is on. It is held while pages change protection, so a
    /// write is never both unrecorded and unprotected.
    on: Mutex<bool>,
    harvest: Mutex<Option<Harvest>>,
}

/// Marks in the log the pages the backend's own record holds, clearing it.
pub type Harvest = Box<dyn FnMut(&Log) -> Result<()> + Send>;

/// Changes the protection of `bytes` at `offset`: writable or not.
pub type Protect<'a> = &'a dyn Fn(u64, u64, bool) -> Result<()>;

impl Log {
    /// A clear, stopped log of `bytes` in pages of `page` bytes.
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

    /// The pages covering `bytes` at `offset`, clipped to the log.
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

    /// Records writes that bypass a protection fault. A word already
    /// marked is only read.
    pub fn mark(&self, offset: u64, bytes: u64) {
        for (word, mask) in self.words(self.pages(offset, bytes)) {
            if word.load(Ordering::Acquire) & mask != mask {
                word.fetch_or(mask, Ordering::AcqRel);
            }
        }
    }

    /// Turns the log on, protecting every page of the mapping if there is
    /// one, or off, lifting the protection.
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

    #[cfg(any(target_os = "linux", windows))]
    fn merge(&self, dirty: &[u64]) {
        for (word, &bits) in self.bits.iter().zip(dirty) {
            if bits != 0 {
                word.fetch_or(bits, Ordering::AcqRel);
            }
        }
    }

    /// Sets or clears the backend's own record of written pages.
    pub fn harvest_with(&self, harvest: Option<Harvest>) {
        *self.harvest.lock().unwrap() = harvest;
    }

    /// Applies the log's state to a new mapping of every page.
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
            harvest(self)?;
        }
        // Clean pages are already protected; rearming them still makes the
        // hypervisor update its mappings and invalidate translations.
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

    /// Records the guest's write to the page holding `offset`, which faulted
    /// on its protection, and lifts it for that page.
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

    /// A dirty log takes each page once and protects again only what it
    /// takes, and a failed protection keeps the page for the next take.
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
    }
}
