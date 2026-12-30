use std::sync::{Arc, Mutex};
use thufur_vmm::{
    Result,
    device::{display::Guest, pci::Placed},
};

pub struct Fifo {
    guest: Arc<dyn Guest>,
    host: usize,
    pub(crate) bytes: u64,
    placed: Mutex<Option<u64>>,
}

impl Fifo {
    pub(crate) fn new(guest: Arc<dyn Guest>, host: *mut u8, bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            guest,
            host: host as usize,
            bytes,
            placed: Mutex::default(),
        })
    }

    fn update(&self, address: Option<u64>) -> Result<()> {
        let mut placed = self.placed.lock().unwrap();
        if let Some(old) = placed.take() {
            self.guest.unmap_host(old)?;
        }
        if let Some(address) = address {
            // SAFETY: The library's FIFO lives as long as the adapter, whose
            // `Fifo` removes the mapping when it goes.
            unsafe {
                self.guest
                    .map_host(self.host as *mut u8, self.bytes, address)?
            };
            *placed = Some(address);
        }
        Ok(())
    }
}

impl Drop for Fifo {
    fn drop(&mut self) {
        let _ = self.update(None);
    }
}

impl Placed for Fifo {
    fn place(&self, address: Option<u64>) -> Result<()> {
        self.update(address)
    }
}
