use crate::{
    bus::Device,
    device::{Platform, reply},
    memory::{Bytes, GuestAddress, Memory},
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, Weak};

pub const FIRST: u64 = 0x00;
pub const FIRST_SIZE: u64 = 0x10;
/// Second 8237 controller; registers sit on even ports only.
pub const SECOND: u64 = 0xc0;
pub const SECOND_SIZE: u64 = 0x20;
pub const PAGES: u64 = 0x80;
pub const PAGES_SIZE: u64 = 0x10;
/// Each channel's page register in the page block, channel 4's refreshing
/// nothing.
const PAGE_OF: [usize; 8] = [7, 3, 1, 2, 0xf, 0xb, 9, 0xa];

const MODE_TYPE: u8 = 0x0c;
const MODE_TO_MEMORY: u8 = 0x04;
const MODE_FROM_MEMORY: u8 = 0x08;
const MODE_AUTOINIT: u8 = 0x10;
const MODE_DECREMENT: u8 = 0x20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    ToMemory,
    FromMemory,
}

pub trait Requester: Send + Sync {
    fn service(&self);
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Channel {
    base_address: u16,
    base_count: u16,
    address: u16,
    count: u16,
    mode: u8,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    channels: [Channel; 8],
    pages: [u8; 16],
    mask: u8,
    terminal: u8,
    request: u8,
    /// Each controller's byte flip-flop, set for the high byte.
    high: [bool; 2],
    command: [u8; 2],
}

pub struct Dma {
    ram: Memory,
    state: Mutex<State>,
    requesters: Mutex<[Option<Weak<dyn Requester>>; 8]>,
}

impl Dma {
    pub fn new(ram: Memory) -> Arc<Self> {
        Arc::new(Self {
            ram,
            state: Mutex::new(State {
                mask: 0xff,
                ..State::default()
            }),
            requesters: Mutex::default(),
        })
    }

    pub fn attach(&self, channel: usize, device: Weak<dyn Requester>) {
        self.requesters.lock().unwrap()[channel] = Some(device);
    }

    pub fn transfer(&self, channel: usize, direction: Direction, data: &mut [u8]) -> (usize, bool) {
        let mut state = self.state.lock().unwrap();
        let mode = state.channels[channel].mode;
        let expected = match direction {
            Direction::ToMemory => MODE_TO_MEMORY,
            Direction::FromMemory => MODE_FROM_MEMORY,
        };
        if state.mask & (1 << channel) != 0 || mode & MODE_TYPE != expected {
            return (0, false);
        }
        let width = if channel < 4 { 1 } else { 2 };
        let page = u64::from(state.pages[PAGE_OF[channel]]);
        let mut moved = 0;
        let mut terminal = false;
        while moved + width <= data.len() && !terminal {
            let unit = &mut state.channels[channel];
            // A word channel addresses words within a 128 KiB page.
            let address = if width == 1 {
                page << 16 | u64::from(unit.address)
            } else {
                (page & 0xfe) << 16 | u64::from(unit.address) << 1
            };
            let bytes = &mut data[moved..moved + width];
            // An access outside RAM reads as all ones and goes nowhere, as
            // the bus leaves it.
            match direction {
                Direction::ToMemory => {
                    let _ = self.ram.write_slice(bytes, GuestAddress(address));
                }
                Direction::FromMemory => {
                    if self.ram.read_slice(bytes, GuestAddress(address)).is_err() {
                        bytes.fill(0xff);
                    }
                }
            }
            unit.address = if mode & MODE_DECREMENT != 0 {
                unit.address.wrapping_sub(1)
            } else {
                unit.address.wrapping_add(1)
            };
            (unit.count, terminal) = unit.count.overflowing_sub(1);
            moved += width;
        }
        if terminal {
            state.terminal |= 1 << channel;
            state.request &= !(1 << channel);
            let unit = &mut state.channels[channel];
            if mode & MODE_AUTOINIT != 0 {
                (unit.address, unit.count) = (unit.base_address, unit.base_count);
            } else {
                state.mask |= 1 << channel;
            }
        }
        (moved, terminal)
    }

    /// Must be called with no lock held: requesters call back into `transfer`.
    fn serve(&self, unmasked: u8) {
        let devices: Vec<_> = {
            let requesters = self.requesters.lock().unwrap();
            (0..8)
                .filter(|channel| unmasked & (1 << channel) != 0)
                .filter_map(|channel| requesters[channel].as_ref()?.upgrade())
                .collect()
        };
        for device in devices {
            device.service();
        }
    }

    fn write_register(state: &mut State, controller: usize, register: u64, value: u8) -> u8 {
        let first = controller * 4;
        let before = state.mask;
        match register {
            0..=7 => {
                let high = state.high[controller];
                state.high[controller] = !high;
                let unit = &mut state.channels[first + register as usize / 2];
                let set = |word: &mut u16| {
                    *word = if high {
                        *word & 0x00ff | u16::from(value) << 8
                    } else {
                        *word & 0xff00 | u16::from(value)
                    };
                };
                if register.is_multiple_of(2) {
                    set(&mut unit.base_address);
                    unit.address = unit.base_address;
                } else {
                    set(&mut unit.base_count);
                    unit.count = unit.base_count;
                }
            }
            8 => state.command[controller] = value,
            9 => {
                let bit = 1 << (first + usize::from(value & 3));
                if value & 4 != 0 {
                    state.request |= bit;
                } else {
                    state.request &= !bit;
                }
            }
            10 => {
                let bit = 1 << (first + usize::from(value & 3));
                if value & 4 != 0 {
                    state.mask |= bit;
                } else {
                    state.mask &= !bit;
                }
            }
            11 => state.channels[first + usize::from(value & 3)].mode = value,
            12 => state.high[controller] = false,
            13 => {
                state.command[controller] = 0;
                state.high[controller] = false;
                state.mask |= 0xf << first;
                state.terminal &= !(0xf << first);
                state.request &= !(0xf << first);
            }
            14 => state.mask &= !(0xf << first),
            _ => state.mask = state.mask & !(0xf << first) | (value & 0xf) << first,
        }
        before & !state.mask
    }

    fn read_register(state: &mut State, controller: usize, register: u64) -> u8 {
        let first = controller * 4;
        match register {
            0..=7 => {
                let unit = state.channels[first + register as usize / 2];
                let word = if register.is_multiple_of(2) {
                    unit.address
                } else {
                    unit.count
                };
                let high = state.high[controller];
                state.high[controller] = !high;
                (if high { word >> 8 } else { word }) as u8
            }
            8 => {
                let status = (state.terminal >> first & 0xf) | (state.request >> first & 0xf) << 4;
                state.terminal &= !(0xf << first);
                status
            }
            15 => state.mask >> first & 0xf,
            _ => 0xff,
        }
    }
}

pub struct Controller(pub Arc<Dma>, pub usize);

impl crate::bus::Device for Controller {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let Self(dma, controller) = self;
        let register = offset >> controller;
        let value = if offset & (*controller as u64) != 0 {
            0xff
        } else {
            Dma::read_register(&mut dma.state.lock().unwrap(), *controller, register)
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let Self(dma, controller) = self;
        if offset & (*controller as u64) != 0 {
            return;
        }
        let unmasked = Dma::write_register(
            &mut dma.state.lock().unwrap(),
            *controller,
            offset >> controller,
            data[0],
        );
        dma.serve(unmasked);
    }
}

/// Page registers and spare ports (including port 0x80, used by guests for POST codes/delays).
pub struct Pages(pub Arc<Dma>);

impl crate::bus::Device for Pages {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let value = self.0.state.lock().unwrap().pages[offset as usize];
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.0.state.lock().unwrap().pages[offset as usize] = data[0];
    }
}

impl Snapshot for Dma {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> crate::Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

impl Platform for Dma {
    const NAME: &'static str = "dma";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![
            (0, FIRST_SIZE, Arc::new(Controller(Arc::clone(self), 0))),
            (
                SECOND - FIRST,
                SECOND_SIZE,
                Arc::new(Controller(Arc::clone(self), 1)),
            ),
            (PAGES - FIRST, PAGES_SIZE, Arc::new(Pages(Arc::clone(self)))),
        ]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
