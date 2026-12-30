//! EL1 physical and virtual timers share the guest counter. With no EL2
//! counter offset, a single alarm can wake either one.
use super::*;
use std::sync::LazyLock;
use thufur_translator::{Signals, codegen};

pub(super) const EXPIRED: u64 = 2;
pub(super) const FREQUENCY: u64 = 1_000_000_000;
const ENABLE: u64 = 1;
const MASK: u64 = 2;
const STATUS: u64 = 4;

// Nanoseconds per host tick in 64.64 fixed point. Splitting the integer
// and fractional parts keeps long uptimes out of the JIT's 64-bit multiply.
static RATE: LazyLock<u128> = LazyLock::new(|| {
    (u128::from(FREQUENCY) << 64).div_ceil(u128::from(codegen::counter_frequency()))
});

fn nanoseconds(ticks: u64) -> u64 {
    (u128::from(ticks).wrapping_mul(*RATE) >> 64) as u64
}

fn host_ticks(ns: u64) -> u64 {
    let ticks =
        (u128::from(ns) * u128::from(codegen::counter_frequency())).div_ceil(u128::from(FREQUENCY));
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

impl Lower<'_> {
    pub(super) fn counter(&mut self) -> Value {
        let now = self.block.counter();
        let offset = self.block.get(Type::I64, offset_of!(State, offset) as u32);
        let ticks = self.block.binary(Binary::Sub, now, offset);
        let rate = *RATE;
        let (whole, fraction) = ((rate >> 64) as u64, rate as u64);
        let ns = if whole == 1 {
            ticks
        } else {
            self.imm(Binary::Mul, ticks, whole)
        };
        if fraction == 0 {
            return ns;
        }
        let extra = self.imm(Binary::MulHighUnsigned, ticks, fraction);
        self.block.binary(Binary::Add, ns, extra)
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Timer {
    compare: u64,
    control: u64,
}

impl State {
    pub(super) fn counter(&self) -> u64 {
        nanoseconds(codegen::counter().wrapping_sub(self.offset))
    }

    pub(super) fn read_timer(&self, reg: u16) -> u64 {
        let timer = &self.timers[usize::from(reg >> 3 & 1)];
        match reg & 7 {
            0 => timer.compare.wrapping_sub(self.counter()) & u64::from(u32::MAX),
            1 => {
                timer.control
                    | if timer.control & ENABLE != 0 && self.counter() >= timer.compare {
                        STATUS
                    } else {
                        0
                    }
            }
            _ => timer.compare,
        }
    }

    pub(super) fn write_timer(&mut self, reg: u16, value: u64) {
        let index = usize::from(reg >> 3 & 1);
        match reg & 7 {
            0 => self.timers[index].compare = self.counter().wrapping_add(value as i32 as u64),
            1 => self.timers[index].control = value & (ENABLE | MASK),
            _ => self.timers[index].compare = value,
        }
    }
}

impl Arm64 {
    pub fn offset(guest_ns: u64) -> u64 {
        codegen::counter().wrapping_sub(host_ticks(guest_ns))
    }

    /// A powered-down CPU must leave no timer line or wakeup armed.
    pub fn power_off(&self, state: &mut State, signals: &Signals) {
        state.timers = Default::default();
        self.update_timers(state, signals);
    }

    pub fn resume(&self, state: &mut State, signals: &Signals, offset: u64) {
        state.offset = offset;
        self.update_timers(state, signals);
    }

    pub(super) fn update_timers(&self, state: &State, signals: &Signals) {
        let Some(controller) = &self.controller else {
            return;
        };
        signals.set(EXPIRED, false);
        let host = codegen::counter();
        let elapsed = host.wrapping_sub(state.offset);
        let now = nanoseconds(elapsed);
        let mut deadline = None;
        for (index, timer) in state.timers.iter().enumerate() {
            let enabled = timer.control == ENABLE;
            controller.timer(state.cpu, index == 1, enabled && now >= timer.compare);
            if enabled && timer.compare > now {
                deadline = Some(deadline.unwrap_or(u64::MAX).min(timer.compare));
            }
        }
        // A restored guest may be older than its host, wrapping the offset.
        let at = deadline.map(|ns| host.saturating_add(host_ticks(ns).saturating_sub(elapsed)));
        signals.alarm(at, EXPIRED);
    }
}
