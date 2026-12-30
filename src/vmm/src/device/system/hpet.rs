use crate::{
    Result,
    bus::Device,
    clock::Clock,
    device::{Platform, reply, value},
    snapshot::Snapshot,
    timer::{Queue, Timer},
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock};

pub const BASE: u64 = 0xfed0_0000;
pub const SIZE: u64 = 0x400;
const TIMERS: usize = 3;
const TICK: u64 = 10;
const PERIOD_FS: u64 = TICK * 1_000_000;
/// 64-bit counter, legacy routing, Intel's vendor ID, revision 1.
const CAPABILITIES: u64 =
    PERIOD_FS << 32 | 0x8086 << 16 | 1 << 15 | 1 << 13 | (TIMERS as u64 - 1) << 8 | 1;

const ENABLE: u64 = 1 << 0;
const LEGACY: u64 = 1 << 1;
const LEVEL: u64 = 1 << 1;
const INTERRUPT: u64 = 1 << 2;
const PERIODIC: u64 = 1 << 3;
const PERIODIC_CAPABLE: u64 = 1 << 4;
const WIDE: u64 = 1 << 5;
const SET_VALUE: u64 = 1 << 6;
const NARROW: u64 = 1 << 8;
const ROUTE_SHIFT: u32 = 9;
const ROUTE_MASK: u64 = 0x1f << ROUTE_SHIFT;
const WRITABLE: u64 = LEVEL | INTERRUPT | PERIODIC | SET_VALUE | NARROW | ROUTE_MASK;
/// Minimum periodic interval (100 µs in ticks) so sub-100 µs periods coalesce
/// instead of saturating the timer thread.
const MIN_PERIOD: u64 = 10_000;
/// The pins each comparator may route to: those PCI and ISA leave free.
const ROUTES: u64 = 0x00f0_0000;

pub type Pin = Box<dyn Fn(u8, bool) + Send + Sync>;
pub type Legacy = Box<dyn Fn(bool) + Send + Sync>;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Comparator {
    config: u64,
    comparator: u64,
    period: u64,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    config: u64,
    status: u64,
    /// The counter while stopped, and the guest nanoseconds it started at.
    counter: u64,
    started: u64,
    timers: [Comparator; TIMERS],
}

impl State {
    fn counter_at(&self, nanos: u64) -> u64 {
        if self.config & ENABLE == 0 {
            return self.counter;
        }
        self.counter
            .wrapping_add(nanos.saturating_sub(self.started) / TICK)
    }
}

pub struct Hpet {
    state: Mutex<State>,
    clock: Arc<Clock>,
    pin: Pin,
    legacy: Legacy,
    timers: OnceLock<Vec<Timer>>,
}

impl Hpet {
    pub fn new(clock: Arc<Clock>, queue: &Queue, pin: Pin, legacy: Legacy) -> Arc<Self> {
        let mut state = State::default();
        for timer in &mut state.timers {
            timer.config = PERIODIC_CAPABLE | WIDE | ROUTES << 32;
            timer.comparator = u64::MAX;
        }
        let hpet = Arc::new(Self {
            state: Mutex::new(state),
            clock,
            pin,
            legacy,
            timers: OnceLock::new(),
        });
        let timers = (0..TIMERS)
            .map(|index| {
                let weak = Arc::downgrade(&hpet);
                queue.timer(move || {
                    if let Some(hpet) = weak.upgrade() {
                        hpet.expired(index);
                    }
                })
            })
            .collect();
        let _ = hpet.timers.set(timers);
        hpet
    }

    fn timer(&self, index: usize) -> Option<&Timer> {
        self.timers.get()?.get(index)
    }

    fn route(state: &State, index: usize) -> u8 {
        match (state.config & LEGACY != 0, index) {
            (true, 0) => 2,
            (true, 1) => 8,
            _ => (state.timers[index].config >> ROUTE_SHIFT & 0x1f) as u8,
        }
    }

    fn schedule(&self, state: &State, index: usize, nanos: u64) {
        let Some(timer) = self.timer(index) else {
            return;
        };
        let comparator = &state.timers[index];
        if state.config & ENABLE == 0 || comparator.config & INTERRUPT == 0 {
            return timer.cancel();
        }
        let now = state.counter_at(nanos);
        let wait = if comparator.config & NARROW != 0 {
            u64::from((comparator.comparator as u32).wrapping_sub(now as u32))
        } else {
            comparator.comparator.saturating_sub(now)
        };
        timer.arm(nanos.saturating_add(wait.saturating_mul(TICK)));
    }

    fn expired(&self, index: usize) {
        let mut state = self.state.lock().unwrap();
        let pin = Self::route(&state, index);
        let nanos = self.clock.nanoseconds();
        let now = state.counter_at(nanos);
        let comparator = &mut state.timers[index];
        let level = comparator.config & LEVEL != 0;
        // A period of zero fires once, as in QEMU, and so does one that
        // takes the comparator past the counter's 64 bits.
        let period = comparator.period;
        let next = now.saturating_add(MIN_PERIOD);
        let advanced = (period != 0)
            .then(|| next.saturating_sub(comparator.comparator).div_ceil(period))
            .and_then(|steps| steps.max(1).checked_mul(period))
            .and_then(|advance| comparator.comparator.checked_add(advance));
        if let Some(advanced) = advanced.filter(|_| comparator.config & PERIODIC != 0) {
            comparator.comparator = advanced;
            // Sampling again after the pin fires can turn a missed period
            // into a full counter wrap on a 32-bit comparator.
            self.schedule(&state, index, nanos);
        }
        if level {
            state.status |= 1 << index;
            (self.pin)(pin, true);
        } else {
            (self.pin)(pin, true);
            (self.pin)(pin, false);
        }
    }

    fn set_config(&self, state: &mut State, value: u64) {
        let was = state.config;
        let nanos = self.clock.nanoseconds();
        if value & ENABLE != 0 && was & ENABLE == 0 {
            state.started = nanos;
        } else if value & ENABLE == 0 && was & ENABLE != 0 {
            state.counter = state.counter_at(nanos);
        }
        state.config = value & (ENABLE | LEGACY);
        if (was ^ value) & LEGACY != 0 {
            (self.legacy)(value & LEGACY != 0);
        }
        for index in 0..TIMERS {
            self.schedule(state, index, nanos);
        }
    }

    fn write_comparator(&self, state: &mut State, index: usize, value: u64) {
        let comparator = &mut state.timers[index];
        let value = if comparator.config & NARROW != 0 {
            value & 0xffff_ffff
        } else {
            value
        };
        if comparator.config & PERIODIC != 0 {
            if comparator.config & SET_VALUE != 0 {
                comparator.comparator = value;
                comparator.config &= !SET_VALUE;
            } else {
                comparator.comparator = comparator.comparator.wrapping_add(value);
            }
            comparator.period = value;
        } else {
            comparator.comparator = value;
        }
        self.schedule(state, index, self.clock.nanoseconds());
    }

    fn read_register(&self, state: &State, offset: u64) -> u64 {
        match offset {
            0x00 => CAPABILITIES,
            0x10 => state.config,
            0x20 => state.status,
            0xf0 => state.counter_at(self.clock.nanoseconds()),
            0x100.. => {
                let index = ((offset - 0x100) / 0x20) as usize;
                let Some(comparator) = state.timers.get(index) else {
                    return 0;
                };
                match offset & 0x1f {
                    0x00 => comparator.config,
                    0x08 => comparator.comparator,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn write_register(&self, state: &mut State, offset: u64, value: u64) {
        match offset {
            0x10 => self.set_config(state, value),
            0x20 => {
                for index in 0..TIMERS {
                    if value & state.status & 1 << index != 0 {
                        state.status &= !(1 << index);
                        (self.pin)(Self::route(state, index), false);
                    }
                }
            }
            0xf0 => {
                state.counter = value;
                state.started = self.clock.nanoseconds();
            }
            0x100.. => {
                let index = ((offset - 0x100) / 0x20) as usize;
                if index >= TIMERS {
                    return;
                }
                match offset & 0x1f {
                    0x00 => {
                        let comparator = &mut state.timers[index];
                        comparator.config = comparator.config & !WRITABLE | value & WRITABLE;
                        self.schedule(state, index, self.clock.nanoseconds());
                    }
                    0x08 => self.write_comparator(state, index, value),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Device for Hpet {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let value = self.read_register(&state, offset & !7);
        reply(data, value >> (8 * (offset & 7)));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let base = offset & !7;
        let shift = 8 * (offset & 7);
        let mask = (u64::MAX >> (64 - 8 * data.len())) << shift;
        let old = self.read_register(&state, base);
        let merged = old & !mask | value(data) << shift & mask;
        self.write_register(&mut state, base, merged);
    }
}

impl Snapshot for Hpet {
    type State = State;

    fn save(&self) -> State {
        let mut state = self.state.lock().unwrap().clone();
        state.counter = state.counter_at(self.clock.nanoseconds());
        state
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        *state = saved;
        state.started = self.clock.nanoseconds();
        (self.legacy)(state.config & LEGACY != 0);
        for index in 0..TIMERS {
            self.schedule(&state, index, state.started);
        }
        Ok(())
    }
}

impl Platform for Hpet {
    const NAME: &'static str = "hpet";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::clock::ticks;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn periodic_interrupts_survive_a_late_pin_and_stop_at_zero_period() {
        let clock = Arc::new(Clock::paused_at(0));
        let queue = Queue::new(Arc::clone(&clock)).unwrap();
        let (raised, pulses) = mpsc::channel();
        let time = Arc::clone(&clock);
        let pin: Pin = Box::new(move |_, level| {
            if level {
                // The first pulse takes longer to deliver than a period.
                time.pause_at(ticks(Duration::from_millis(3)));
                raised.send(()).unwrap();
            }
        });
        let hpet = Hpet::new(Arc::clone(&clock), &queue, pin, Box::new(|_| {}));
        let write = |offset: u64, value: u64| hpet.write(offset, &value.to_le_bytes());
        let wait = Duration::from_secs(2);
        write(0x100, NARROW | INTERRUPT | PERIODIC | SET_VALUE);
        write(0x108, 1_000_000 / TICK);
        write(0x10, ENABLE);
        clock.pause_at(ticks(Duration::from_millis(1)));
        pulses.recv_timeout(wait).unwrap();
        pulses.recv_timeout(wait).unwrap();

        write(0x100, INTERRUPT | PERIODIC | SET_VALUE);
        write(0x108, 0);
        pulses.recv_timeout(wait).unwrap();
        pulses.recv_timeout(Duration::from_millis(20)).unwrap_err();
    }
}
