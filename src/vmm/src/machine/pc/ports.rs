use super::interrupts::Irqs;
use crate::{
    bus::Device,
    clock::Clock,
    device::{
        reply,
        system::{i8042, pit::Pit, power::Sleep},
    },
    exec::{Stop, x86::X86Vm},
};
use std::{
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(super) const DEBUG: u64 = 0x402;
const DEBUG_MAGIC: u8 = 0xe9;

/// Port 0x61: the PIT's channel 2 gate and output, and the refresh toggle.
pub(super) struct SystemControl {
    pub(super) pit: Arc<Pit>,
    pub(super) clock: Arc<Clock>,
}

impl Device for SystemControl {
    fn read(&self, _: u64, data: &mut [u8]) {
        let refresh = (self.clock.nanoseconds() / 15_000) & 1;
        let value = u64::from(self.pit.gate2()) | refresh << 4 | u64::from(self.pit.output2()) << 5;
        reply(data, value);
    }

    fn write(&self, _: u64, data: &[u8]) {
        self.pit.set_gate2(data[0] & 1 != 0);
    }
}

pub(super) struct Gates<V> {
    vm: Arc<V>,
    a20: AtomicBool,
}

impl<V> Gates<V> {
    pub(super) fn new(vm: Arc<V>) -> Arc<Self> {
        Arc::new(Self {
            vm,
            a20: AtomicBool::new(true),
        })
    }
}

impl<V: X86Vm> i8042::Outputs for Arc<Gates<V>> {
    fn a20(&self, enabled: bool) {
        self.a20.store(enabled, Ordering::Release);
        self.vm.set_a20(enabled);
    }

    fn reset(&self) {
        self.vm.power(Stop::Reset);
    }
}

/// Port 0x92: the fast A20 gate and reset.
pub(super) struct FastGate<V>(pub(super) Arc<Gates<V>>);

impl<V: X86Vm> Device for FastGate<V> {
    fn read(&self, _: u64, data: &mut [u8]) {
        reply(data, u64::from(self.0.a20.load(Ordering::Acquire)) << 1);
    }

    fn write(&self, _: u64, data: &[u8]) {
        i8042::Outputs::a20(&self.0, data[0] & 2 != 0);
        if data[0] & 1 != 0 {
            i8042::Outputs::reset(&self.0);
        }
    }
}

/// Port 0xf0: clears FERR#'s interrupt.
pub(super) struct Coprocessor(pub(super) Arc<Irqs>);

impl Device for Coprocessor {
    fn read(&self, _: u64, data: &mut [u8]) {
        data.fill(0xff);
    }

    fn write(&self, _: u64, _: &[u8]) {
        self.0.ferr(false);
    }
}

pub(super) struct Debug(pub(super) Mutex<Box<dyn Write + Send>>);

impl Device for Debug {
    fn read(&self, _: u64, data: &mut [u8]) {
        data.fill(DEBUG_MAGIC);
    }

    fn write(&self, _: u64, data: &[u8]) {
        let mut log = self.0.lock().unwrap();
        let _ = log.write_all(data);
        let _ = log.flush();
    }
}

pub(super) struct PowerOff<V>(pub(super) Arc<V>);

impl<V: X86Vm> Sleep for PowerOff<V> {
    fn power_off(&self) {
        self.0.power(Stop::PowerOff);
    }
}
