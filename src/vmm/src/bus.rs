//! MMIO and port I/O dispatch. Each bus publishes an immutable range map; a
//! vCPU's [`View`] keeps its own copy and refreshes it only when the bus
//! generation changes, so an access costs one atomic load and a binary search.
use crate::{Error, Result};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

/// A register window. Devices take `&self` and hold their own lock; no global
/// lock exists. Offsets are relative to the window and accesses never cross it.
pub trait Device: Send + Sync {
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(&self, offset: u64, data: &[u8]);
}

#[derive(Clone)]
struct Window {
    base: u64,
    end: u64,
    device: Arc<dyn Device>,
}

#[derive(Default)]
pub struct Bus {
    map: Mutex<Arc<Vec<Window>>>,
    generation: AtomicU64,
    aborts: Mutex<Vec<Range<u64>>>,
}

impl Bus {
    /// Completes accesses within `len` bytes at `base` that no device
    /// decodes, as a PCI master abort does: reads return all ones and writes
    /// are dropped. A guest may touch a BAR while its decoding is off.
    pub fn abort(&self, base: u64, len: u64) {
        self.aborts.lock().unwrap().push(base..base + len);
    }

    fn aborted(&self, address: u64, len: usize) -> bool {
        let end = address.saturating_add(len as u64);
        let aborts = self.aborts.lock().unwrap();
        aborts
            .iter()
            .any(|range| range.start <= address && end <= range.end)
    }

    pub fn insert(&self, base: u64, len: u64, device: Arc<dyn Device>) -> Result<()> {
        let end = base
            .checked_add(len)
            .filter(|_| len != 0)
            .ok_or_else(|| Error::Config(format!("invalid window {base:#x}+{len:#x}")))?;
        let mut map = self.map.lock().unwrap();
        let index = map.partition_point(|window| window.end <= base);
        if map.get(index).is_some_and(|window| window.base < end) {
            return Err(Error::Config(format!(
                "window {base:#x}+{len:#x} overlaps another device"
            )));
        }
        let mut next = Vec::clone(&map);
        next.insert(index, Window { base, end, device });
        *map = Arc::new(next);
        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    pub fn remove(&self, base: u64) -> Result<()> {
        let mut map = self.map.lock().unwrap();
        let index = map
            .iter()
            .position(|window| window.base == base)
            .ok_or_else(|| Error::Config(format!("no window at {base:#x}")))?;
        let mut next = Vec::clone(&map);
        next.remove(index);
        *map = Arc::new(next);
        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    pub fn view(self: &Arc<Self>) -> View {
        View {
            map: Arc::clone(&self.map.lock().unwrap()),
            generation: self.generation.load(Ordering::Acquire),
            bus: Arc::clone(self),
        }
    }
}

/// A window a chipset register moves about a bus, which the bus's devices
/// may hold since it holds the bus weakly.
pub struct Placed {
    bus: Weak<Bus>,
    at: Mutex<Option<u64>>,
}

impl Placed {
    pub fn new(bus: &Arc<Bus>) -> Self {
        Self {
            bus: Arc::downgrade(bus),
            at: Mutex::default(),
        }
    }

    pub fn set(&self, wanted: Option<u64>, len: u64, device: impl FnOnce() -> Arc<dyn Device>) {
        let mut at = self.at.lock().unwrap();
        let Some(bus) = self.bus.upgrade().filter(|_| *at != wanted) else {
            return;
        };
        if let Some(old) = at.take() {
            let _ = bus.remove(old);
        }
        if let Some(base) = wanted
            && bus.insert(base, len, device()).is_ok()
        {
            *at = Some(base);
        }
    }
}

pub struct View {
    bus: Arc<Bus>,
    map: Arc<Vec<Window>>,
    generation: u64,
}

impl View {
    fn window(&mut self, address: u64, len: usize) -> Option<(&Window, u64)> {
        let generation = self.bus.generation.load(Ordering::Acquire);
        if generation != self.generation {
            self.map = Arc::clone(&self.bus.map.lock().unwrap());
            self.generation = generation;
        }
        let end = address.checked_add(len as u64)?;
        let window = self
            .map
            .get(self.map.partition_point(|w| w.end <= address))?;
        (window.base <= address && end <= window.end).then(|| (window, address - window.base))
    }

    pub fn decodes(&mut self, address: u64) -> bool {
        self.window(address, 1).is_some() || self.bus.aborted(address, 1)
    }

    /// Returns false when no device decodes the whole access, outside the
    /// bus's aborting ranges.
    pub fn read(&mut self, address: u64, data: &mut [u8]) -> bool {
        if let Some((window, offset)) = self.window(address, data.len()) {
            window.device.read(offset, data);
        } else if self.bus.aborted(address, data.len()) {
            data.fill(0xff);
        } else {
            return false;
        }
        true
    }

    pub fn write(&mut self, address: u64, data: &[u8]) -> bool {
        if let Some((window, offset)) = self.window(address, data.len()) {
            window.device.write(offset, data);
            return true;
        }
        self.bus.aborted(address, data.len())
    }
}

/// The VMware backdoor: answers a call in x0–x7 in place, or returns false
/// when they hold none.
pub type Backdoor = Arc<dyn Fn(&mut [u64; 8]) -> bool + Send + Sync>;

pub struct Io {
    pub mmio: View,
    pub pio: View,
    pub backdoor: Option<Backdoor>,
}

impl Io {
    pub fn new(mmio: &Arc<Bus>, pio: &Arc<Bus>) -> Self {
        Self {
            mmio: mmio.view(),
            pio: pio.view(),
            backdoor: None,
        }
    }
}
