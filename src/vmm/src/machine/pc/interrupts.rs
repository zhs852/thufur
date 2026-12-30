use crate::{
    Result,
    device::system::{ioapic::Ioapic, pic::Pic},
    exec::x86::{Interrupts, Message},
    irq::{Line, Msi},
};
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};

const ISA_SOURCE: u32 = 0;
const SCI_SOURCE: u32 = 2;
const SCI_IRQ: u8 = 9;
const FERR_IRQ: u8 = 13;

pub(super) struct Irqs {
    pic: Arc<Pic>,
    ioapic: Arc<Ioapic>,
    levels: Mutex<[u32; 16]>,
}

impl Irqs {
    pub(super) fn new(pic: Arc<Pic>, ioapic: Arc<Ioapic>) -> Arc<Self> {
        Arc::new(Self {
            pic,
            ioapic,
            levels: Mutex::default(),
        })
    }

    pub(super) fn set(&self, irq: u8, source: u32, level: bool) {
        let level = self.hold(irq, source, level);
        self.pic.set(irq, level);
        // IRQ 0 reaches pin 2, which the cascade leaves free.
        self.ioapic
            .set(if irq == 0 { 2 } else { irq.into() }, level);
    }

    /// Drives the PICs alone, for a source with I/O APIC pins of its own.
    pub(super) fn set_pic(&self, irq: u8, source: u32, level: bool) {
        let level = self.hold(irq, source, level);
        self.pic.set(irq, level);
    }

    pub(super) fn ferr(&self, level: bool) {
        self.set(FERR_IRQ, ISA_SOURCE, level);
    }

    fn hold(&self, irq: u8, source: u32, level: bool) -> bool {
        let mut levels = self.levels.lock().unwrap();
        let held = &mut levels[usize::from(irq)];
        let bit = 1 << source;
        *held = if level { *held | bit } else { *held & !bit };
        *held != 0
    }
}

struct IsaLine {
    irqs: Arc<Irqs>,
    irq: u8,
    source: u32,
    /// Keeps the line low when set (used by HPET legacy mode).
    gate: Option<Arc<AtomicBool>>,
}

impl Line for IsaLine {
    fn set(&self, level: bool) {
        let shut = self
            .gate
            .as_ref()
            .is_some_and(|gate| gate.load(Ordering::Acquire));
        self.irqs.set(self.irq, self.source, level && !shut);
    }
}

impl IsaLine {
    fn boxed(
        irqs: &Arc<Irqs>,
        irq: u8,
        source: u32,
        gate: Option<&Arc<AtomicBool>>,
    ) -> Box<dyn Line> {
        Box::new(Self {
            irqs: Arc::clone(irqs),
            irq,
            source,
            gate: gate.cloned(),
        })
    }
}

pub(super) fn isa(irqs: &Arc<Irqs>, irq: u8) -> Box<dyn Line> {
    IsaLine::boxed(irqs, irq, ISA_SOURCE, None)
}

pub(super) fn gated(irqs: &Arc<Irqs>, irq: u8, gate: &Arc<AtomicBool>) -> Box<dyn Line> {
    IsaLine::boxed(irqs, irq, ISA_SOURCE, Some(gate))
}

pub(super) fn sci(irqs: &Arc<Irqs>) -> Box<dyn Line> {
    IsaLine::boxed(irqs, SCI_IRQ, SCI_SOURCE, None)
}

/// Deferred chipset interrupt router, populated once the chipset attaches.
pub(super) type Route = Box<dyn Fn(u8, u8, u32) -> Box<dyn Line> + Send + Sync>;

pub(super) fn lines(
    route: &Arc<OnceLock<Route>>,
) -> impl Fn(u8, u8) -> Result<Box<dyn Line>> + use<> {
    let route = Arc::clone(route);
    let source = Mutex::new(16u32);
    move |slot: u8, pin: u8| -> Result<Box<dyn Line>> {
        let mut next = source.lock().unwrap();
        *next = 3 + (*next - 2) % 28;
        Ok(Box::new(LateLine {
            route: Arc::clone(&route),
            slot,
            pin,
            source: *next,
            line: OnceLock::new(),
        }))
    }
}

struct LateLine {
    route: Arc<OnceLock<Route>>,
    slot: u8,
    pin: u8,
    source: u32,
    line: OnceLock<Box<dyn Line>>,
}

impl Line for LateLine {
    fn set(&self, level: bool) {
        if let Some(route) = self.route.get() {
            let line = self
                .line
                .get_or_init(|| route(self.slot, self.pin, self.source));
            line.set(level);
        }
    }
}

pub(super) struct Messages<V>(pub(super) Weak<V>);

impl<V: Interrupts> Msi for Messages<V> {
    fn send(&self, address: u64, data: u32) {
        let mode = data >> 8 & 7;
        if address >> 20 != 0xfee || !matches!(mode, 0 | 1 | 4 | 5) {
            return;
        }
        if let Some(vm) = self.0.upgrade() {
            vm.message(Message {
                destination: (address >> 12 & 0xff) as u32,
                logical: address & 1 << 2 != 0,
                mode,
                vector: data as u8,
                level: false,
            });
        }
    }
}
