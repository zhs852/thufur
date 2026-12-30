use crate::{
    Result,
    bus::Device,
    clock::Clock,
    device::{Platform, reply},
    irq::Line,
    snapshot::Snapshot,
    timer::{Queue, Timer},
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock};

pub const BASE: u64 = 0x40;
pub const SIZE: u64 = 4;
const HZ: u128 = 1_193_182;
const NANOS: u128 = 1_000_000_000;
/// The most edges one late expiry raises.
const CATCH_UP: u64 = 8;

const LSB: u8 = 1;
const MSB: u8 = 2;
const WORD: u8 = 3;
const SECOND: u8 = 4;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Channel {
    /// The initial count; zero stands for 65536.
    count: u32,
    loaded: u64,
    latched: Option<u16>,
    latched_half: bool,
    status: Option<u8>,
    read_state: u8,
    write_state: u8,
    write_low: u8,
    access: u8,
    mode: u8,
    bcd: bool,
    gate: bool,
    pulsed: u64,
}

impl Channel {
    fn elapsed(&self, now: u64) -> u64 {
        now.saturating_sub(self.loaded)
    }

    fn value(&self, now: u64) -> u16 {
        let (elapsed, count) = (self.elapsed(now), u64::from(self.count.max(1)));
        let value = match self.mode {
            0 | 1 | 4 | 5 => count.wrapping_sub(elapsed) & 0xffff,
            3 => count - (2 * elapsed) % count,
            _ => count - elapsed % count,
        };
        value as u16
    }

    fn output(&self, now: u64) -> bool {
        let (elapsed, count) = (self.elapsed(now), u64::from(self.count.max(1)));
        match self.mode {
            0 | 1 => elapsed >= count,
            2 => elapsed % count != count - 1,
            3 => elapsed % count < count.div_ceil(2),
            _ => elapsed != count,
        }
    }

    fn periodic(&self) -> bool {
        matches!(self.mode, 2 | 3)
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    channels: [Channel; 3],
}

pub struct Pit {
    state: Mutex<State>,
    line: Box<dyn Line>,
    clock: Arc<Clock>,
    timer: OnceLock<Timer>,
}

fn ticks(nanos: u64) -> u64 {
    (u128::from(nanos) * HZ / NANOS) as u64
}

fn nanos(ticks: u64) -> u64 {
    (u128::from(ticks) * NANOS).div_ceil(HZ) as u64
}

impl Pit {
    pub fn new(line: Box<dyn Line>, clock: Arc<Clock>, queue: &Queue) -> Arc<Self> {
        let mut state = State::default();
        for (index, channel) in state.channels.iter_mut().enumerate() {
            channel.mode = 3;
            channel.gate = index != 2;
            channel.count = 0x1_0000;
        }
        let pit = Arc::new(Self {
            state: Mutex::new(state),
            line,
            clock,
            timer: OnceLock::new(),
        });
        let weak = Arc::downgrade(&pit);
        let timer = queue.timer(move || {
            if let Some(pit) = weak.upgrade() {
                pit.expired();
            }
        });
        let _ = pit.timer.set(timer);
        pit
    }

    fn now(&self) -> u64 {
        ticks(self.clock.nanoseconds())
    }

    fn schedule(&self, state: &State, now: u64) {
        let channel = &state.channels[0];
        let Some(timer) = self.timer.get() else {
            return;
        };
        let count = u64::from(channel.count.max(1));
        let elapsed = channel.elapsed(now);
        let next = if channel.periodic() {
            (elapsed / count + 1) * count
        } else if elapsed < count {
            count
        } else {
            return timer.cancel();
        };
        timer.arm(nanos(channel.loaded + next));
    }

    fn expired(&self) {
        let mut state = self.state.lock().unwrap();
        let now = self.now();
        let channel = &mut state.channels[0];
        if channel.periodic() {
            let count = u64::from(channel.count.max(1));
            let done = channel.elapsed(now) / count;
            let last = channel.elapsed(channel.pulsed) / count;
            for _ in 0..done.saturating_sub(last).clamp(1, CATCH_UP) {
                self.line.set(true);
                self.line.set(false);
            }
            channel.pulsed = now;
        } else {
            self.line.set(channel.output(now));
        }
        self.schedule(&state, now);
    }

    fn load(&self, state: &mut State, index: usize, value: u32) {
        let now = self.now();
        let channel = &mut state.channels[index];
        channel.count = if value == 0 { 0x1_0000 } else { value };
        channel.loaded = now;
        channel.pulsed = now;
        if index == 0 {
            if !channel.periodic() {
                self.line.set(false);
            }
            self.schedule(state, now);
        }
    }

    fn latch(channel: &mut Channel, now: u64) {
        if channel.latched.is_none() {
            channel.latched = Some(channel.value(now));
            channel.latched_half = false;
        }
    }

    fn write_control(&self, state: &mut State, value: u8) {
        let now = self.now();
        let index = usize::from(value >> 6);
        if index == 3 {
            // Read-back: bits 1–3 choose the channels.
            for (index, channel) in state.channels.iter_mut().enumerate() {
                if value & 2 << index == 0 {
                    continue;
                }
                if value & 0x20 == 0 {
                    Self::latch(channel, now);
                }
                if value & 0x10 == 0 && channel.status.is_none() {
                    channel.status = Some(
                        u8::from(channel.output(now)) << 7
                            | channel.access << 4
                            | channel.mode << 1
                            | u8::from(channel.bcd),
                    );
                }
            }
            return;
        }
        let channel = &mut state.channels[index];
        let access = value >> 4 & 3;
        if access == 0 {
            Self::latch(channel, now);
            return;
        }
        channel.access = access;
        channel.read_state = access;
        channel.write_state = access;
        channel.mode = match value >> 1 & 7 {
            mode @ (6 | 7) => mode - 4,
            mode => mode,
        };
        channel.bcd = value & 1 != 0;
        channel.latched = None;
        if index == 0 && channel.mode == 0 {
            self.line.set(false);
        }
    }

    fn write_counter(&self, state: &mut State, index: usize, value: u8) {
        let channel = &mut state.channels[index];
        match channel.write_state {
            LSB => self.load(state, index, value.into()),
            MSB => self.load(state, index, u32::from(value) << 8),
            WORD => {
                channel.write_low = value;
                channel.write_state = WORD | SECOND;
            }
            _ => {
                channel.write_state = WORD;
                let low = channel.write_low;
                self.load(state, index, u32::from(value) << 8 | u32::from(low));
            }
        }
    }

    fn read_counter(&self, state: &mut State, index: usize) -> u8 {
        let now = self.now();
        let channel = &mut state.channels[index];
        if let Some(status) = channel.status.take() {
            return status;
        }
        if let Some(latched) = channel.latched {
            let half = channel.latched_half;
            let (low, high) = (latched as u8, (latched >> 8) as u8);
            return match channel.access {
                LSB => {
                    channel.latched = None;
                    low
                }
                MSB => {
                    channel.latched = None;
                    high
                }
                _ if half => {
                    channel.latched = None;
                    high
                }
                _ => {
                    channel.latched_half = true;
                    low
                }
            };
        }
        let value = channel.value(now);
        match channel.read_state {
            LSB => value as u8,
            MSB => (value >> 8) as u8,
            WORD => {
                channel.read_state = WORD | SECOND;
                value as u8
            }
            _ => {
                channel.read_state = WORD;
                (value >> 8) as u8
            }
        }
    }

    pub fn set_gate2(&self, gate: bool) {
        let mut state = self.state.lock().unwrap();
        let now = self.now();
        let channel = &mut state.channels[2];
        if gate && !channel.gate && matches!(channel.mode, 1 | 2 | 3 | 5) {
            channel.loaded = now;
        }
        channel.gate = gate;
    }

    pub fn gate2(&self) -> bool {
        self.state.lock().unwrap().channels[2].gate
    }

    pub fn output2(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.channels[2].output(self.now())
    }
}

impl Device for Pit {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            0..3 => self.read_counter(&mut state, offset as usize),
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        match offset {
            3 => self.write_control(&mut state, data[0]),
            _ => self.write_counter(&mut state, offset as usize, data[0]),
        }
    }
}

impl Snapshot for Pit {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        *state = saved;
        self.schedule(&state, self.now());
        Ok(())
    }
}

impl Platform for Pit {
    const NAME: &'static str = "pit";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
