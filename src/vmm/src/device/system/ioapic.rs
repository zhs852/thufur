use crate::{
    Result,
    bus::Device,
    device::{Platform, reply},
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const BASE: u64 = 0xfec0_0000;
pub const SIZE: u64 = 0x1000;
pub const PINS: usize = 24;

const SELECT: u64 = 0x00;
const WINDOW: u64 = 0x10;
const EOI: u64 = 0x40;
const VERSION: u32 = 0x20 | (PINS as u32 - 1) << 16;

const MASKED: u64 = 1 << 16;
const LEVEL: u64 = 1 << 15;
const REMOTE_IRR: u64 = 1 << 14;
const LOGICAL: u64 = 1 << 11;
/// The bits the guest writes: all but the delivery status and remote IRR.
const WRITABLE: u64 = !(1 << 12 | REMOTE_IRR);

/// Delivers an interrupt: the pin, destination, whether it is logical, the
/// delivery mode, the vector and whether it is level-triggered.
pub type Deliver = Box<dyn Fn(usize, u32, bool, u32, u8, bool) + Send + Sync>;

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    select: u8,
    id: u32,
    entries: Vec<u64>,
    irr: u32,
    levels: u32,
    #[serde(skip)]
    restoring: Option<(usize, [u32; 8])>,
}

pub struct Ioapic {
    state: Mutex<State>,
    deliver: Deliver,
}

impl Ioapic {
    pub fn new(deliver: Deliver) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                select: 0,
                id: 0,
                entries: vec![MASKED; PINS],
                irr: 0,
                levels: 0,
                restoring: None,
            }),
            deliver,
        })
    }

    fn service(&self, state: &mut State) {
        if state.restoring.is_some() {
            return;
        }
        for pin in 0..PINS {
            let mask = 1 << pin;
            let entry = state.entries[pin];
            if state.irr & mask == 0 || entry & MASKED != 0 {
                continue;
            }
            let level = entry & LEVEL != 0;
            if level {
                if entry & REMOTE_IRR != 0 {
                    continue;
                }
                state.entries[pin] |= REMOTE_IRR;
            } else {
                state.irr &= !mask;
            }
            (self.deliver)(
                pin,
                (entry >> 56) as u32,
                entry & LOGICAL != 0,
                (entry >> 8 & 7) as u32,
                entry as u8,
                level,
            );
        }
    }

    /// Wait for every local APIC's logical address. A pin raised between
    /// saving the vCPUs and saving the board can have remote IRR set but
    /// no local APIC to send its EOI. Only those pins need redelivery.
    pub fn apic_restored(&self, levels: &[u32; 8], cpus: usize) {
        let mut state = self.state.lock().unwrap();
        let Some((count, mut pending)) = state.restoring else {
            return;
        };
        for (word, level) in pending.iter_mut().zip(levels) {
            *word |= level;
        }
        if count + 1 < cpus {
            state.restoring = Some((count + 1, pending));
            return;
        }
        for entry in &mut state.entries {
            let vector = *entry as u8;
            if pending[usize::from(vector) / 32] & (1 << (vector % 32)) == 0 {
                *entry &= !REMOTE_IRR;
            }
        }
        state.restoring = None;
        self.service(&mut state);
    }

    pub fn set(&self, pin: usize, level: bool) {
        let mut state = self.state.lock().unwrap();
        let mask = 1 << pin;
        let rose = level && state.levels & mask == 0;
        state.levels = state.levels & !mask | u32::from(level) << pin;
        if state.entries[pin] & LEVEL != 0 {
            state.irr = state.irr & !mask | u32::from(level) << pin;
        } else if rose {
            state.irr |= mask;
        }
        self.service(&mut state);
    }

    pub fn eoi(&self, vector: u8) {
        let mut state = self.state.lock().unwrap();
        for entry in &mut state.entries {
            if *entry as u8 == vector && *entry & LEVEL != 0 {
                *entry &= !REMOTE_IRR;
            }
        }
        self.service(&mut state);
    }

    fn read_window(state: &State) -> u32 {
        match state.select {
            0 => state.id << 24,
            1 => VERSION,
            select @ 0x10.. => {
                let index = usize::from(select - 0x10) / 2;
                match state.entries.get(index) {
                    Some(entry) if select & 1 != 0 => (*entry >> 32) as u32,
                    Some(entry) => *entry as u32,
                    None => 0,
                }
            }
            _ => 0,
        }
    }

    fn write_window(&self, state: &mut State, value: u32) {
        let select = state.select;
        if select == 0 {
            state.id = value >> 24 & 0xf;
        } else if select >= 0x10 {
            let index = usize::from(select - 0x10) / 2;
            let Some(entry) = state.entries.get_mut(index) else {
                return;
            };
            let (low, high) = if select & 1 != 0 {
                (*entry as u32, value)
            } else {
                (value, (*entry >> 32) as u32)
            };
            let new = u64::from(high) << 32 | u64::from(low);
            *entry = *entry & !WRITABLE | new & WRITABLE;
            // An edge-triggered pin holds no remote IRR.
            if *entry & LEVEL == 0 {
                *entry &= !REMOTE_IRR;
            } else if state.levels & 1 << index != 0 {
                state.irr |= 1 << index;
            }
            self.service(state);
        }
    }
}

impl Device for Ioapic {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let value = match offset {
            SELECT => state.select.into(),
            WINDOW => Self::read_window(&state),
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        match offset {
            SELECT => state.select = data[0],
            WINDOW => self.write_window(&mut state, crate::device::value(data) as u32),
            EOI => {
                drop(state);
                self.eoi(data[0]);
            }
            _ => {}
        }
    }
}

impl Snapshot for Ioapic {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, mut state: State) -> Result<()> {
        state.restoring = Some((0, [0; 8]));
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

impl Platform for Ioapic {
    const NAME: &'static str = "ioapic";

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

    #[test]
    fn restore_reissues_only_unreceived_interrupts() {
        let (send, received) = std::sync::mpsc::channel();
        let io = Ioapic::new(Box::new(move |_, _, _, _, vector, _| {
            send.send(vector).unwrap()
        }));
        let mut saved = io.save();
        saved.entries[0] = LEVEL | REMOTE_IRR | 32;
        saved.entries[1] = LEVEL | REMOTE_IRR | 33;
        saved.entries[2] = LEVEL | 34;
        saved.irr = 3;
        saved.levels = 3;
        io.restore(saved).unwrap();
        io.set(2, true);
        let mut levels = [0; 8];
        levels[1] = 1;
        io.apic_restored(&levels, 2);
        assert!(received.try_recv().is_err());
        io.apic_restored(&[0; 8], 2);
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [33, 34]);
    }
}
