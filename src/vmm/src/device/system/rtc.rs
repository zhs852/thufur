//! The MC146818 real-time clock and its CMOS memory at ports 0x70 and 0x71,
//! on IRQ 8. The date follows the host's, with the zone the machine asks for
//! and whatever offset the guest set; the periodic, alarm and update
//! interrupts run on the virtual clock.
//!
//! A machine may ask periodic interrupts the guest has not yet taken to be
//! remembered and raised again, as Windows keeps its time by them, up to a
//! backlog of [`BACKLOG`], so that a stall never replays seconds of ticks.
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
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

pub const BASE: u64 = 0x70;
pub const SIZE: u64 = 2;
const SECOND: u64 = 1_000_000_000;
/// How long before each second's update UIP reads as set.
const UPDATE: u64 = 244_000;
const BACKLOG: u64 = 20_000_000;

const SECONDS: u8 = 0;
const ALARM_SECONDS: u8 = 1;
const MINUTES: u8 = 2;
const ALARM_MINUTES: u8 = 3;
const HOURS: u8 = 4;
const ALARM_HOURS: u8 = 5;
const WEEKDAY: u8 = 6;
const DAY: u8 = 7;
const MONTH: u8 = 8;
const YEAR: u8 = 9;
const REGISTER_A: u8 = 0x0a;
const REGISTER_B: u8 = 0x0b;
const REGISTER_C: u8 = 0x0c;
const REGISTER_D: u8 = 0x0d;
const CENTURY: u8 = 0x32;

const UIP: u8 = 0x80;
const B_SET: u8 = 0x80;
const B_PIE: u8 = 0x40;
const B_AIE: u8 = 0x20;
const B_UIE: u8 = 0x10;
const B_BINARY: u8 = 0x04;
const B_24H: u8 = 0x02;
const C_IRQF: u8 = 0x80;
const C_PF: u8 = 0x40;
const C_AF: u8 = 0x20;
const C_UF: u8 = 0x10;

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    index: u8,
    cmos: Vec<u8>,
    /// Seconds the guest moved its clock from the host's.
    offset: i64,
    /// The guest second the last update ran for.
    updated: i64,
    /// When the periodic interrupt last ran, in guest nanoseconds.
    periodic: u64,
    /// Periodic interrupts to raise again, and the set date while the guest
    /// holds the clock stopped.
    coalesced: u64,
    held: Option<i64>,
}

pub struct Rtc {
    state: Mutex<State>,
    line: Box<dyn Line>,
    clock: Arc<Clock>,
    zone: i64,
    reinject: bool,
    timer: OnceLock<Timer>,
}

/// Days from 1970-01-01 to the civil date, proleptically.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// The civil date of `days` from 1970-01-01: year, month and day.
pub fn date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

impl Rtc {
    /// A clock keeping `zone` seconds east of UTC on `line`.
    pub fn new(
        line: Box<dyn Line>,
        clock: Arc<Clock>,
        queue: &Queue,
        zone: i64,
        reinject: bool,
    ) -> Arc<Self> {
        let mut cmos = vec![0; 128];
        cmos[usize::from(REGISTER_A)] = 0x26;
        cmos[usize::from(REGISTER_B)] = B_24H;
        cmos[usize::from(REGISTER_D)] = 0x80;
        let rtc = Arc::new(Self {
            state: Mutex::new(State {
                index: 0,
                cmos,
                offset: 0,
                updated: 0,
                periodic: 0,
                coalesced: 0,
                held: None,
            }),
            line,
            clock,
            zone,
            reinject,
            timer: OnceLock::new(),
        });
        let weak = Arc::downgrade(&rtc);
        let timer = queue.timer(move || {
            if let Some(rtc) = weak.upgrade() {
                rtc.expired();
            }
        });
        let _ = rtc.timer.set(timer);
        rtc
    }

    /// Sets CMOS byte `index`, as a board fills in the machine's description.
    pub fn set(&self, index: u8, value: u8) {
        self.state.lock().unwrap().cmos[usize::from(index)] = value;
    }

    /// The guest's date in seconds since 1970, and the nanoseconds within
    /// the second.
    fn now(&self, state: &State) -> (i64, u64) {
        if let Some(held) = state.held {
            return (held, 0);
        }
        let host = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (
            host.as_secs() as i64 + self.zone + state.offset,
            u64::from(host.subsec_nanos()),
        )
    }

    fn encode(state: &State, value: i64) -> u8 {
        let value = value as u8;
        if state.cmos[usize::from(REGISTER_B)] & B_BINARY != 0 {
            value
        } else {
            ((value / 10) << 4) | (value % 10)
        }
    }

    fn decode(state: &State, value: u8) -> i64 {
        if state.cmos[usize::from(REGISTER_B)] & B_BINARY != 0 {
            value.into()
        } else {
            i64::from(value >> 4) * 10 + i64::from(value & 0xf)
        }
    }

    fn hours(state: &State, hour: i64) -> u8 {
        if state.cmos[usize::from(REGISTER_B)] & B_24H != 0 {
            return Self::encode(state, hour);
        }
        let shown = match hour % 12 {
            0 => 12,
            hour => hour,
        };
        Self::encode(state, shown) | if hour >= 12 { 0x80 } else { 0 }
    }

    fn time_register(&self, state: &State, index: u8) -> u8 {
        let (now, _) = self.now(state);
        let (day, second) = (now.div_euclid(86_400), now.rem_euclid(86_400));
        let (year, month, of_month) = date(day);
        match index {
            SECONDS => Self::encode(state, second % 60),
            MINUTES => Self::encode(state, second / 60 % 60),
            HOURS => Self::hours(state, second / 3600),
            WEEKDAY => Self::encode(state, (day + 4).rem_euclid(7) + 1),
            DAY => Self::encode(state, of_month),
            MONTH => Self::encode(state, month),
            YEAR => Self::encode(state, year % 100),
            _ => Self::encode(state, year / 100),
        }
    }

    /// Writes one field of the date, which moves the guest's clock.
    fn set_time(&self, state: &mut State, index: u8, value: u8) {
        let (now, _) = self.now(state);
        let (day, second) = (now.div_euclid(86_400), now.rem_euclid(86_400));
        let (year, month, of_month) = date(day);
        let (mut hour, mut minute, mut sec) = (second / 3600, second / 60 % 60, second % 60);
        let (mut year, mut month, mut of_month) = (year, month, of_month);
        match index {
            SECONDS => sec = Self::decode(state, value),
            MINUTES => minute = Self::decode(state, value),
            HOURS => {
                hour = Self::decode(state, value & 0x7f);
                if state.cmos[usize::from(REGISTER_B)] & B_24H == 0 {
                    hour = hour % 12 + if value & 0x80 != 0 { 12 } else { 0 };
                }
            }
            DAY => of_month = Self::decode(state, value),
            MONTH => month = Self::decode(state, value),
            YEAR => year = year / 100 * 100 + Self::decode(state, value),
            CENTURY => year = Self::decode(state, value) * 100 + year % 100,
            _ => return,
        }
        let moved = days(year, month.clamp(1, 12), of_month.clamp(1, 31)) * 86_400
            + hour * 3600
            + minute * 60
            + sec;
        match &mut state.held {
            Some(held) => *held = moved,
            None => state.offset += moved - now,
        }
    }

    fn period(state: &State) -> Option<u64> {
        let a = state.cmos[usize::from(REGISTER_A)];
        let rate = match a & 0xf {
            0 => return None,
            rate @ 1..=2 => rate + 7,
            rate => rate,
        };
        (a >> 4 & 7 == 2).then(|| (1u64 << (rate - 1)) * SECOND / 32_768)
    }

    fn raise(&self, state: &mut State, flags: u8) {
        let c = usize::from(REGISTER_C);
        state.cmos[c] |= flags;
        let enabled = state.cmos[usize::from(REGISTER_B)] & (B_PIE | B_AIE | B_UIE);
        // Register C's flags share the bits of register B's enables.
        if state.cmos[c] & enabled != 0 && state.cmos[c] & C_IRQF == 0 {
            state.cmos[c] |= C_IRQF;
            self.line.set(true);
        }
    }

    fn alarm_matches(&self, state: &State, now: i64) -> bool {
        let second = now.rem_euclid(86_400);
        let matches = |alarm: u8, value: u8| {
            let alarm = state.cmos[usize::from(alarm)];
            alarm & 0xc0 == 0xc0 || alarm == value
        };
        matches(ALARM_SECONDS, Self::encode(state, second % 60))
            && matches(ALARM_MINUTES, Self::encode(state, second / 60 % 60))
            && matches(ALARM_HOURS, Self::hours(state, second / 3600))
    }

    /// Runs the updates due since the last, setting their flags.
    fn advance(&self, state: &mut State) {
        let b = state.cmos[usize::from(REGISTER_B)];
        let (now, _) = self.now(state);
        if b & B_SET == 0 && now != state.updated {
            state.updated = now;
            let mut flags = C_UF;
            if self.alarm_matches(state, now) {
                flags |= C_AF;
            }
            self.raise(state, flags);
        }
        let Some(period) = Self::period(state) else {
            return;
        };
        let guest = self.clock.nanoseconds();
        let due = guest.saturating_sub(state.periodic) / period;
        if due == 0 {
            return;
        }
        state.periodic += due * period;
        let unseen = state.cmos[usize::from(REGISTER_C)] & C_IRQF != 0;
        if self.reinject && b & B_PIE != 0 {
            let missed = due - u64::from(!unseen);
            state.coalesced = (state.coalesced + missed).min(BACKLOG / period);
        }
        self.raise(state, C_PF);
    }

    /// Arms the timer for the next interrupt the guest enabled.
    fn schedule(&self, state: &State) {
        let Some(timer) = self.timer.get() else {
            return;
        };
        let b = state.cmos[usize::from(REGISTER_B)];
        let guest = self.clock.nanoseconds();
        let periodic = (b & B_PIE != 0)
            .then(|| Self::period(state))
            .flatten()
            .map(|period| state.periodic + period);
        let update = (b & (B_AIE | B_UIE) != 0 && b & B_SET == 0).then(|| {
            let (_, within) = self.now(state);
            guest + (SECOND - within)
        });
        match periodic.into_iter().chain(update).min() {
            Some(at) => timer.arm(at),
            None => timer.cancel(),
        }
    }

    fn expired(&self) {
        let mut state = self.state.lock().unwrap();
        self.advance(&mut state);
        self.schedule(&state);
    }

    fn read_c(&self, state: &mut State) -> u8 {
        self.advance(state);
        let c = usize::from(REGISTER_C);
        let value = state.cmos[c];
        state.cmos[c] = 0;
        self.line.set(false);
        if state.coalesced > 0 && state.cmos[usize::from(REGISTER_B)] & B_PIE != 0 {
            state.coalesced -= 1;
            self.raise(state, C_PF);
        }
        self.schedule(state);
        value
    }

    fn read_register(&self, state: &mut State) -> u8 {
        let index = state.index;
        match index {
            SECONDS | MINUTES | HOURS | WEEKDAY | DAY | MONTH | YEAR | CENTURY => {
                self.time_register(state, index)
            }
            REGISTER_A => {
                let (_, within) = self.now(state);
                let a = state.cmos[usize::from(index)];
                let held = state.cmos[usize::from(REGISTER_B)] & B_SET != 0;
                if !held && within >= SECOND - UPDATE {
                    a | UIP
                } else {
                    a & !UIP
                }
            }
            REGISTER_C => self.read_c(state),
            index => state.cmos[usize::from(index)],
        }
    }

    fn write_register(&self, state: &mut State, value: u8) {
        let index = state.index;
        match index {
            SECONDS | MINUTES | HOURS | DAY | MONTH | YEAR | CENTURY => {
                self.set_time(state, index, value);
                state.cmos[usize::from(index)] = value;
            }
            REGISTER_A => {
                let a = usize::from(REGISTER_A);
                state.cmos[a] = value & !UIP;
                state.periodic = self.clock.nanoseconds();
                state.coalesced = 0;
            }
            REGISTER_B => {
                let b = usize::from(REGISTER_B);
                let (now, _) = self.now(state);
                let was = state.cmos[b];
                if value & B_SET != 0 && was & B_SET == 0 {
                    state.held = Some(now);
                } else if value & B_SET == 0
                    && let Some(held) = state.held.take()
                {
                    let (host, _) = self.now(state);
                    state.offset += held - host;
                }
                state.cmos[b] = value;
                if value & B_PIE != 0 && was & B_PIE == 0 {
                    state.periodic = self.clock.nanoseconds();
                }
                let c = usize::from(REGISTER_C);
                let pending = state.cmos[c] & value & (C_PF | C_AF | C_UF);
                if pending != 0 {
                    self.raise(state, 0);
                }
            }
            REGISTER_C | REGISTER_D => {}
            index => state.cmos[usize::from(index)] = value,
        }
        self.schedule(state);
    }
}

impl Device for Rtc {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            1 => self.read_register(&mut state),
            _ => 0xff,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        match offset {
            0 => state.index = data[0] & 0x7f,
            _ => self.write_register(&mut state, data[0]),
        }
    }
}

impl Snapshot for Rtc {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        *state = saved;
        self.line
            .set(state.cmos[usize::from(REGISTER_C)] & C_IRQF != 0);
        self.schedule(&state);
        Ok(())
    }
}

impl Platform for Rtc {
    const NAME: &'static str = "rtc";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
