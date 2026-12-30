use crate::{
    Result,
    bus::Device,
    clock::Clock,
    device::{reply, value},
    irq::Line,
    snapshot::Snapshot,
    timer::{Queue, Timer},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock};

pub const GPE_BATTERY: u8 = 7;
pub const APM: u64 = 0xb2;
pub const APM_SIZE: u64 = 2;
const ACPI_ENABLE: u8 = 0xf1;
const ACPI_DISABLE: u8 = 0xf0;

const STS_TIMER: u16 = 1 << 0;
const STS_POWER_BUTTON: u16 = 1 << 8;
const CNT_SCI: u16 = 1 << 0;
const CNT_SLEEP: u16 = 1 << 13;
const TIMER_HZ: u128 = 3_579_545;
const TIMER_MASK: u64 = 0xff_ffff;
const NANOS: u128 = 1_000_000_000;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    status: u16,
    enable: u16,
    control: u16,
    gpe_status: u16,
    gpe_enable: u16,
    apm: [u8; 2],
}

pub trait Sleep: Send + Sync {
    /// S5, the only state the tables offer.
    fn power_off(&self);
}

pub struct Options {
    pub sci: Box<dyn Line>,
    pub clock: Arc<Clock>,
    pub queue: Arc<Queue>,
    pub sleep: Box<dyn Sleep>,
}

pub struct Power {
    state: Mutex<State>,
    sci: Box<dyn Line>,
    clock: Arc<Clock>,
    sleep: Box<dyn Sleep>,
    timer: OnceLock<Timer>,
}

impl Power {
    pub fn new(options: Options) -> Arc<Self> {
        let power = Arc::new(Self {
            state: Mutex::default(),
            sci: options.sci,
            clock: options.clock,
            sleep: options.sleep,
            timer: OnceLock::new(),
        });
        let weak = Arc::downgrade(&power);
        let timer = options.queue.timer(move || {
            if let Some(power) = weak.upgrade() {
                power.overflow();
            }
        });
        let _ = power.timer.set(timer);
        power
    }

    fn ticks(&self) -> u64 {
        (u128::from(self.clock.nanoseconds()) * TIMER_HZ / NANOS) as u64
    }

    fn update(&self, state: &State) {
        let events = state.status & state.enable & (STS_TIMER | STS_POWER_BUTTON) != 0;
        let general = state.gpe_status & state.gpe_enable != 0;
        self.sci.set(events || general);
    }

    fn schedule(&self, state: &State) {
        let Some(timer) = self.timer.get() else {
            return;
        };
        if state.enable & STS_TIMER == 0 {
            return timer.cancel();
        }
        let next = (self.ticks() | TIMER_MASK) + 1;
        timer.arm((u128::from(next) * NANOS).div_ceil(TIMER_HZ) as u64);
    }

    fn overflow(&self) {
        let mut state = self.state.lock().unwrap();
        state.status |= STS_TIMER;
        self.update(&state);
        self.schedule(&state);
    }

    pub fn power_button(&self) {
        let mut state = self.state.lock().unwrap();
        state.status |= STS_POWER_BUTTON;
        self.update(&state);
    }

    pub fn raise(&self, index: u8) {
        let mut state = self.state.lock().unwrap();
        state.gpe_status |= 1 << index;
        self.update(&state);
    }

    fn write_control(&self, state: &mut State, value: u16) {
        state.control = value & !CNT_SLEEP;
        if value & CNT_SLEEP != 0 && value >> 10 & 7 == 0 {
            self.sleep.power_off();
        }
    }
}

pub struct Registers(pub Arc<Power>);

impl Device for Registers {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        let value = match offset {
            0 => u64::from(state.status),
            2 => state.enable.into(),
            4 => state.control.into(),
            8 => self.0.ticks() & TIMER_MASK,
            _ => 0,
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        let written = value(data) as u16;
        match offset {
            0 => state.status &= !written,
            2 => {
                state.enable = written;
                self.0.schedule(&state);
            }
            4 => self.0.write_control(&mut state, written),
            _ => {}
        }
        self.0.update(&state);
    }
}

/// The general-purpose event block: `half` bytes of status, then enable.
pub struct Gpe {
    pub power: Arc<Power>,
    pub half: u64,
}

impl Device for Gpe {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.power.state.lock().unwrap();
        let value = if offset == 0 {
            state.gpe_status
        } else if offset == self.half {
            state.gpe_enable
        } else {
            0
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.power.state.lock().unwrap();
        let written = value(data) as u16;
        if offset == 0 {
            state.gpe_status &= !written;
        } else if offset == self.half {
            state.gpe_enable = written;
        }
        self.power.update(&state);
    }
}

/// The APM control and status ports: writing the FADT's commands to the
/// first switches SCI_EN, which on hardware an SMI handler does.
pub struct Apm(pub Arc<Power>);

impl Device for Apm {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        reply(data, state.apm[offset as usize & 1].into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        state.apm[offset as usize & 1] = data[0];
        if offset == 0 {
            match data[0] {
                ACPI_ENABLE => state.control |= CNT_SCI,
                ACPI_DISABLE => state.control &= !CNT_SCI,
                _ => {}
            }
        }
    }
}

impl Snapshot for Power {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        *state = saved;
        self.update(&state);
        self.schedule(&state);
        Ok(())
    }
}
