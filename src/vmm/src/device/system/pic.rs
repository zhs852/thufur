//! When `reinject` is enabled and IRQ 0 is unmasked at vector >= 0x20,
//! coalesced timer edges are re-raised on acknowledge up to [`REINJECT_LIMIT`];
//! masking IRQ 0 or resetting forgets them.
use crate::{
    Result,
    bus::Device,
    device::{Platform, reply},
    irq::Line,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const MASTER: u64 = 0x20;
pub const SLAVE: u64 = 0xa0;
pub const ELCR: u64 = 0x4d0;
const REINJECT_LIMIT: u32 = 64;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Chip {
    last_irr: u8,
    irr: u8,
    imr: u8,
    isr: u8,
    priority_add: u8,
    base: u8,
    read_isr: bool,
    poll: bool,
    special_mask: bool,
    init_state: u8,
    auto_eoi: bool,
    rotate_on_auto_eoi: bool,
    fully_nested: bool,
    init4: bool,
    single: bool,
    level_mode: bool,
    elcr: u8,
    elcr_mask: u8,
}

impl Chip {
    fn priority(&self, mask: u8) -> u8 {
        if mask == 0 {
            return 8;
        }
        (0..8)
            .find(|priority| mask & 1 << ((priority + self.priority_add) & 7) != 0)
            .unwrap_or(8)
    }

    fn request(&self, master: bool) -> Option<u8> {
        let priority = self.priority(self.irr & !self.imr);
        if priority == 8 {
            return None;
        }
        let mut service = self.isr;
        if self.special_mask {
            service &= !self.imr;
        }
        if self.fully_nested && master {
            service &= !(1 << 2);
        }
        (priority < self.priority(service)).then_some((priority + self.priority_add) & 7)
    }

    fn input(&mut self, irq: u8, level: bool) {
        let mask = 1 << irq;
        if self.level_mode || self.elcr & mask != 0 {
            if level {
                self.irr |= mask;
                self.last_irr |= mask;
            } else {
                self.irr &= !mask;
                self.last_irr &= !mask;
            }
        } else if level {
            if self.last_irr & mask == 0 {
                self.irr |= mask;
            }
            self.last_irr |= mask;
        } else {
            self.last_irr &= !mask;
        }
    }

    fn acknowledge(&mut self, irq: u8) {
        if self.auto_eoi {
            if self.rotate_on_auto_eoi {
                self.priority_add = (irq + 1) & 7;
            }
        } else {
            self.isr |= 1 << irq;
        }
        if !self.level_mode && self.elcr & 1 << irq == 0 {
            self.irr &= !(1 << irq);
        }
    }

    fn reset(&mut self) {
        *self = Self {
            irr: self.irr & self.elcr,
            level_mode: self.level_mode,
            elcr: self.elcr,
            elcr_mask: self.elcr_mask,
            ..Self::default()
        };
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    chips: [Chip; 2],
    coalesced: u32,
}

pub struct Pic {
    state: Mutex<State>,
    output: Box<dyn Line>,
    reinject: bool,
}

impl Pic {
    pub fn new(output: Box<dyn Line>, reinject: bool) -> Arc<Self> {
        let mut state = State::default();
        // IRQ 0, 1, 2, 8 and 13 are always edge-triggered.
        (state.chips[0].elcr_mask, state.chips[1].elcr_mask) = (0xf8, 0xde);
        Arc::new(Self {
            state: Mutex::new(state),
            output,
            reinject,
        })
    }

    fn update(&self, state: &mut State) {
        let slave = state.chips[1].request(false).is_some();
        state.chips[0].input(2, slave);
        self.output.set(state.chips[0].request(true).is_some());
    }

    pub fn set(&self, irq: u8, level: bool) {
        let mut state = self.state.lock().unwrap();
        let chip = &state.chips[usize::from(irq >= 8)];
        let mask = 1 << (irq & 7);
        if self.reinject
            && irq == 0
            && level
            && chip.last_irr & mask == 0
            && chip.irr & mask != 0
            && chip.imr & mask == 0
            && chip.base >= 0x20
            && state.coalesced < REINJECT_LIMIT
        {
            state.coalesced += 1;
        }
        state.chips[usize::from(irq >= 8)].input(irq & 7, level);
        self.update(&mut state);
    }

    pub fn acknowledge(&self) -> u8 {
        let mut state = self.state.lock().unwrap();
        let vector = match state.chips[0].request(true) {
            Some(2) => {
                let slave = &mut state.chips[1];
                let vector = match slave.request(false) {
                    Some(irq) => {
                        slave.acknowledge(irq);
                        slave.base + irq
                    }
                    None => slave.base + 7,
                };
                state.chips[0].acknowledge(2);
                vector
            }
            Some(irq) => {
                let master = &mut state.chips[0];
                master.acknowledge(irq);
                if irq == 0 && state.coalesced > 0 {
                    state.coalesced -= 1;
                    state.chips[0].irr |= 1;
                }
                state.chips[0].base + irq
            }
            None => state.chips[0].base + 7,
        };
        self.update(&mut state);
        vector
    }

    fn poll(&self, state: &mut State, index: usize) -> u8 {
        let irq = state.chips[index].request(index == 0);
        let answer = match irq {
            Some(irq) => {
                state.chips[index].acknowledge(irq);
                // A cascaded request clears the master's input too.
                if index == 1 {
                    state.chips[0].isr &= !(1 << 2);
                    state.chips[0].irr &= !(1 << 2);
                }
                0x80 | irq
            }
            None => 0,
        };
        self.update(state);
        answer
    }

    fn write_command(&self, state: &mut State, index: usize, value: u8) {
        let chip = &mut state.chips[index];
        if value & 0x10 != 0 {
            chip.reset();
            if index == 0 {
                state.coalesced = 0;
            }
            let chip = &mut state.chips[index];
            chip.init_state = 1;
            chip.init4 = value & 1 != 0;
            chip.single = value & 2 != 0;
            chip.level_mode = value & 8 != 0;
        } else if value & 8 != 0 {
            if value & 4 != 0 {
                chip.poll = true;
            }
            if value & 2 != 0 {
                chip.read_isr = value & 1 != 0;
            }
            if value & 0x40 != 0 {
                chip.special_mask = value & 0x20 != 0;
            }
        } else {
            match value >> 5 {
                0 => chip.rotate_on_auto_eoi = false,
                4 => chip.rotate_on_auto_eoi = true,
                command @ (1 | 5) => {
                    let priority = chip.priority(chip.isr);
                    if priority != 8 {
                        let irq = (priority + chip.priority_add) & 7;
                        chip.isr &= !(1 << irq);
                        if command == 5 {
                            chip.priority_add = (irq + 1) & 7;
                        }
                    }
                }
                3 => chip.isr &= !(1 << (value & 7)),
                6 => chip.priority_add = (value + 1) & 7,
                7 => {
                    let irq = value & 7;
                    chip.isr &= !(1 << irq);
                    chip.priority_add = (irq + 1) & 7;
                }
                _ => {}
            }
        }
        self.update(state);
    }

    fn write_data(&self, state: &mut State, index: usize, value: u8) {
        let chip = &mut state.chips[index];
        match chip.init_state {
            0 => {
                chip.imr = value;
                if index == 0 && value & 1 != 0 {
                    state.coalesced = 0;
                }
            }
            1 => {
                chip.base = value & 0xf8;
                chip.init_state = match (chip.single, chip.init4) {
                    (false, _) => 2,
                    (true, true) => 3,
                    (true, false) => 0,
                };
            }
            2 => chip.init_state = if chip.init4 { 3 } else { 0 },
            _ => {
                chip.fully_nested = value & 0x10 != 0;
                chip.auto_eoi = value & 2 != 0;
                chip.init_state = 0;
            }
        }
        self.update(state);
    }
}

pub struct Ports(pub Arc<Pic>, pub usize);

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.0.state.lock().unwrap();
        let chip = &mut state.chips[self.1];
        let value = if chip.poll {
            chip.poll = false;
            self.0.poll(&mut state, self.1)
        } else if offset & 1 != 0 {
            chip.imr
        } else if chip.read_isr {
            chip.isr
        } else {
            chip.irr
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        if offset & 1 != 0 {
            self.0.write_data(&mut state, self.1, data[0]);
        } else {
            self.0.write_command(&mut state, self.1, data[0]);
        }
    }
}

pub struct Elcr(pub Arc<Pic>);

impl Device for Elcr {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        reply(data, state.chips[offset as usize & 1].elcr.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        let chip = &mut state.chips[offset as usize & 1];
        chip.elcr = data[0] & chip.elcr_mask;
    }
}

impl Snapshot for Pic {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        *state = saved;
        self.update(&mut state);
        Ok(())
    }
}

impl Platform for Pic {
    const NAME: &'static str = "pic";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![
            (0, 2, Arc::new(Ports(Arc::clone(self), 0))),
            (SLAVE - MASTER, 2, Arc::new(Ports(Arc::clone(self), 1))),
            (ELCR - MASTER, 2, Arc::new(Elcr(Arc::clone(self)))),
        ]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
