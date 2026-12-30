//! Answered without the device lock (held for whole decoding slices) so the
//! guest ISR/DPC never blocks on decoding or stalls other interrupts. The local
//! lock is held only for a register access and driving the IRQ line.
use super::{ENGINES, RENDER};
use crate::base::{trace_clock, trace_vmware_ext_register, tracing_vmware_ext_register};
use std::sync::Mutex;
use thufur_driver_protocol::registers as ext;

#[derive(Default)]
pub(crate) struct Causes {
    pub status: [u32; ENGINES],
    pub mask: [u32; ENGINES],
    pub tails: [u32; ENGINES],
    svga: bool,
}

impl Causes {
    pub fn clear(&mut self) {
        (self.status, self.mask, self.tails) = Default::default();
    }

    fn raised(&self) -> bool {
        self.svga || (0..ENGINES).any(|node| self.status[node] & self.mask[node] != 0)
    }

    fn read(&self, node: usize, register: u64) -> Option<u64> {
        match register {
            ext::REG_IRQ_STATUS => Some(self.status[node].into()),
            ext::REG_IRQ_MASK => Some(self.mask[node].into()),
            ext::REG_RECORD_TAIL => Some(self.tails[node].into()),
            _ => None,
        }
    }

    fn write(&mut self, node: usize, register: u64, value: u64) -> bool {
        match register {
            ext::REG_IRQ_MASK => {
                if value & !u64::from(sources(node)) == 0 {
                    self.mask[node] = value as u32;
                }
            }
            ext::REG_IRQ_STATUS => self.status[node] &= !(value as u32),
            _ => return false,
        }
        true
    }
}

pub(crate) fn sources(node: usize) -> u32 {
    if node == RENDER { 63 } else { 15 }
}

fn register(offset: u64) -> Option<(usize, u64)> {
    let node = (offset / ext::NODE_STRIDE) as usize;
    (node < ENGINES).then_some((node, offset % ext::NODE_STRIDE))
}

#[derive(Default)]
pub struct Interrupts {
    causes: Mutex<Causes>,
}

impl Interrupts {
    pub fn read(&self, offset: u64) -> Option<u64> {
        let (node, register) = register(offset)?;
        let value = self.causes.lock().unwrap().read(node, register)?;
        trace_register(false, offset, value);
        Some(value)
    }

    pub fn write(&self, offset: u64, value: u64, line: impl FnOnce(bool)) -> bool {
        let Some((node, register)) = register(offset) else {
            return false;
        };
        let mut causes = self.causes.lock().unwrap();
        let written = causes.write(node, register, value);
        if written {
            trace_register(true, offset, value);
            line(causes.raised());
        }
        written
    }

    pub(crate) fn with<R>(&self, change: impl FnOnce(&mut Causes) -> R) -> R {
        change(&mut self.causes.lock().unwrap())
    }

    /// Drives the line under the lock so it never lags a concurrent driver write.
    pub(crate) fn drive(&self, svga: bool, line: impl FnOnce(bool)) {
        let mut causes = self.causes.lock().unwrap();
        causes.svga = svga;
        line(causes.raised());
    }
}

pub(crate) fn trace_register(write: bool, offset: u64, value: u64) {
    if tracing_vmware_ext_register() {
        trace_vmware_ext_register(trace_clock(), write.into(), offset, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::COPY;
    use std::cell::Cell;

    #[test]
    fn driver_writes_drive_the_line() {
        let interrupts = Interrupts::default();
        let at = |register| COPY as u64 * ext::NODE_STRIDE + register;
        let line = Cell::new(None);
        let set = |raised| line.set(Some(raised));
        assert!(interrupts.write(at(ext::REG_IRQ_MASK), 16, set));
        assert_eq!(interrupts.read(at(ext::REG_IRQ_MASK)), Some(0));
        assert!(interrupts.write(at(ext::REG_IRQ_MASK), 1, set));
        interrupts.with(|c| (c.status[COPY], c.tails[COPY]) = (3, 7));
        interrupts.drive(false, set);
        assert_eq!(line.get(), Some(true));
        assert_eq!(interrupts.read(at(ext::REG_RECORD_TAIL)), Some(7));
        assert!(interrupts.write(at(ext::REG_IRQ_STATUS), 1, set));
        assert_eq!(line.get(), Some(false));
        assert_eq!(interrupts.read(at(ext::REG_IRQ_STATUS)), Some(2));
        interrupts.drive(true, set);
        assert_eq!(line.get(), Some(true));
        assert!(!interrupts.write(at(ext::REG_RING_TAIL), 1, set));
        assert_eq!(interrupts.read(ENGINES as u64 * ext::NODE_STRIDE), None);
    }
}
