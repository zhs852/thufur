use crate::adapter::Svga;
use std::sync::{Arc, atomic::Ordering};
use thufur_driver_protocol::registers as ext;
use thufur_svga_device::Interrupts;
use thufur_vmm::{
    bus::Device,
    device,
    memory::{Bytes, GuestAddress},
};

pub(crate) struct Extension(pub(crate) Arc<Svga>);

impl Extension {
    /// The interrupt path, for an access while the extension is attached:
    /// the driver's ISR and DPC must not wait for a decoding slice.
    fn interrupts(&self, offset: u64, len: usize) -> Option<&Interrupts> {
        let attached = self.0.core.host.extension.lock().unwrap().is_some();
        (attached && len == 8 && offset.is_multiple_of(8)).then_some(&*self.0.interrupts)
    }
}

impl Extension {
    /// Guest memory reclaim registers are accessed from the driver's own thread,
    /// independent of the device and its lock.
    fn memory_read(&self, offset: u64) -> Option<u64> {
        let (reclaim, _) = self.0.core.host.reclaim.as_ref()?;
        Some(match offset {
            ext::REG_MEMORY_BASE => reclaim.range().0,
            ext::REG_MEMORY_BYTES => reclaim.range().1,
            ext::REG_MEMORY_PIECE => reclaim.piece(),
            ext::REG_MEMORY_TARGET => reclaim.target(),
            ext::REG_MEMORY_GENERATION => reclaim.generation(),
            _ => return None,
        })
    }

    fn memory_write(&self, offset: u64, value: u64) -> bool {
        let Some((reclaim, window)) = &self.0.core.host.reclaim else {
            return false;
        };
        match offset {
            ext::REG_MEMORY_WINDOW => window.store(value, Ordering::Relaxed),
            // The address of a page whose bits say which pieces from the
            // window's address are out of the guest's use.
            ext::REG_MEMORY_BITMAP => {
                let mut bitmap = [0; (ext::MEMORY_WINDOW_PIECES / 8) as usize];
                if self
                    .0
                    .core
                    .host
                    .ram
                    .read_slice(&mut bitmap, GuestAddress(value))
                    .is_ok()
                {
                    reclaim.report(window.load(Ordering::Relaxed), &bitmap);
                }
            }
            _ => return false,
        }
        true
    }
}

impl Device for Extension {
    fn read(&self, offset: u64, data: &mut [u8]) {
        if data.len() == 8
            && let Some(value) = self.memory_read(offset)
        {
            return device::reply(data, value);
        }
        let fast = self.interrupts(offset, data.len());
        if let Some(value) = fast.and_then(|interrupts| interrupts.read(offset)) {
            return device::reply(data, value);
        }
        let _device = self.0.core.device.guest();
        let io = self.0.core.host.extension.lock().unwrap().map(|(io, _)| io);
        let value = io
            .filter(|_| data.len() == 8 && offset.is_multiple_of(8))
            // SAFETY: The library's own handler, entered under the device lock
            // while the extension is attached.
            .and_then(|io| unsafe { io.get(offset, 8) });
        match value {
            Some(value) => device::reply(data, value),
            None => data.fill(0xff),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if data.len() == 8 && self.memory_write(offset, device::value(data)) {
            return;
        }
        let link = &self.0.core.host.link;
        let fast = self.interrupts(offset, data.len());
        if fast.is_some_and(|interrupts| {
            interrupts.write(offset, device::value(data), |raised| link.interrupt(raised))
        }) {
            return;
        }
        let _device = self.0.core.device.guest();
        let io = self.0.core.host.extension.lock().unwrap().map(|(io, _)| io);
        if let Some(io) = io
            && data.len() == 8
            && offset.is_multiple_of(8)
        {
            // SAFETY: As for reads.
            unsafe { io.set(offset, device::value(data), 8) };
        }
    }
}
