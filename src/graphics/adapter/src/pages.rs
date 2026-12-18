use std::sync::{Arc, Mutex};
use thufur_vmm::{
    Result,
    device::{display::Guest, pci::Placed},
    exec::{Log, Protect},
    memory::Memory,
    report::{self, Source},
};

/// The segment's pages, which the library lends once the guest negotiates
/// it and the guest maps at the BAR's address while the BAR decodes, with
/// its writes logged.
pub struct Pages {
    guest: Arc<dyn Guest>,
    state: Mutex<PagesState>,
}

#[derive(Default)]
struct PagesState {
    /// The host pages and their length, once there are any.
    host: Option<(usize, u64)>,
    log: Option<Arc<Log>>,
    address: Option<u64>,
    placed: Option<Memory>,
}

impl Pages {
    pub(crate) fn new(guest: Arc<dyn Guest>) -> Arc<Self> {
        Arc::new(Self {
            guest,
            state: Mutex::default(),
        })
    }

    /// Lends the window `bytes` of host pages at `host`, which stay valid
    /// until [`Pages::detach`].
    pub(crate) fn attach(&self, host: *mut u8, bytes: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.log = Some(Arc::new(Log::new(bytes, self.guest.page())));
        state.host = Some((host as usize, bytes));
        let address = state.address;
        self.update(&mut state, address)
    }

    pub(crate) fn detach(&self) {
        let mut state = self.state.lock().unwrap();
        let address = state.address;
        state.host = None;
        if let Err(error) = self.update(&mut state, address) {
            report::error(
                Source::Graphics,
                format!("Detaching the graphics segment failed: {error}"),
            );
        }
        state.log = None;
    }

    /// Where the pages are now: their guest address, length and host pages.
    pub(crate) fn placed(&self) -> Option<(u64, u64, *mut u8)> {
        let state = self.state.lock().unwrap();
        let (host, bytes) = state.host?;
        Some((state.address?, bytes, host as *mut u8))
    }

    pub(crate) fn log(&self) -> Option<Arc<Log>> {
        self.state.lock().unwrap().log.clone()
    }

    /// Runs `action` on the log with the protection changes it asks for
    /// applied to the current mapping, if any.
    pub(crate) fn with_log<T>(&self, action: impl FnOnce(&Log, Option<Protect>) -> T) -> Option<T> {
        let state = self.state.lock().unwrap();
        let log = state.log.as_ref()?;
        let protect = |offset, bytes, writable| {
            let placed = state.placed.as_ref().expect("a placed mapping");
            self.guest.protect(placed, offset, bytes, writable)
        };
        Some(action(log, state.placed.is_some().then_some(&protect)))
    }

    fn update(&self, state: &mut PagesState, address: Option<u64>) -> Result<()> {
        if let Some(old) = state.placed.take() {
            self.guest.unmap(&old)?;
        }
        state.address = address;
        let (Some(address), Some((host, bytes))) = (address, state.host) else {
            return Ok(());
        };
        // The lent pages outlive their attachment, whose end removes the
        // mapping.
        let memory = raw(host, bytes, address)?;
        self.guest.map(&memory, state.log.as_ref())?;
        state.placed = Some(memory);
        Ok(())
    }

    /// The lent pages as memory at address zero, to save or restore while
    /// the adapter is held.
    pub(crate) fn memory(&self) -> Result<Option<Memory>> {
        let host = self.state.lock().unwrap().host;
        host.map(|(host, bytes)| raw(host, bytes, 0)).transpose()
    }
}

/// Memory over `bytes` of host pages at `host`, placed at `address`; the
/// caller keeps the pages valid while it is used.
#[cfg(unix)]
pub(crate) fn raw(host: usize, bytes: u64, address: u64) -> Result<Memory> {
    use thufur_vmm::{Error, memory::GuestAddress};
    use vm_memory::{GuestRegionMmap, MmapRegion};
    let failed = |e: &dyn std::fmt::Display| Error::Config(format!("placing host pages: {e}"));
    // SAFETY: The caller keeps the pages valid; the region never unmaps them.
    let region = unsafe {
        MmapRegion::build_raw(
            host as *mut u8,
            bytes as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
        )
    }
    .map_err(|e| failed(&e))?;
    let region = GuestRegionMmap::new(region, GuestAddress(address))
        .ok_or_else(|| failed(&"the address overflows"))?;
    Memory::from_regions(vec![region]).map_err(|e| failed(&e))
}

#[cfg(windows)]
pub(crate) fn raw(host: usize, bytes: u64, address: u64) -> Result<Memory> {
    // SAFETY: The adapter holds the segment or VRAM until it removes the mapping.
    unsafe { thufur_vmm::memory::borrowed(host as *mut u8, bytes, address) }
}

impl Placed for Pages {
    fn place(&self, address: Option<u64>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        self.update(&mut state, address)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        let _ = self.place(None);
    }
}
