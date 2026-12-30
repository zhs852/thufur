use crate::{
    Result,
    bus::Device,
    device::Platform,
    host::serial::Receiver,
    irq::Line,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::Write,
    sync::{Arc, Mutex},
};

pub const COM1: u64 = 0x3f8;
pub const COM1_IRQ: u8 = 4;
pub const SIZE: u64 = 8;
const BACKLOG: usize = 4096;

const IER_RECEIVED: u8 = 1 << 0;
const IER_EMPTY: u8 = 1 << 1;
const IIR_NONE: u8 = 0x01;
const IIR_EMPTY: u8 = 0x02;
const IIR_RECEIVED: u8 = 0x04;
const IIR_FIFOS: u8 = 0xc0;
const FCR_ENABLE: u8 = 1 << 0;
const FCR_CLEAR_RECEIVER: u8 = 1 << 1;
const LCR_DIVISOR: u8 = 1 << 7;
const MCR_OUT2: u8 = 1 << 3;
const MCR_LOOP: u8 = 1 << 4;
const LSR_READY: u8 = 1 << 0;
const LSR_IDLE: u8 = 1 << 5 | 1 << 6;
/// MSR: clear to send, data set ready and carrier detect.
const MSR_CONNECTED: u8 = 0xb0;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    enabled: u8,
    fifos: bool,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    divisor: u16,
    /// The transmitter emptied since the guest last read the cause or
    /// wrote a byte.
    emptied: bool,
    received: VecDeque<u8>,
}

impl State {
    fn cause(&self) -> u8 {
        if self.enabled & IER_RECEIVED != 0 && !self.received.is_empty() {
            IIR_RECEIVED
        } else if self.enabled & IER_EMPTY != 0 && self.emptied {
            IIR_EMPTY
        } else {
            IIR_NONE
        }
    }
}

pub struct Uart {
    state: Mutex<State>,
    line: Box<dyn Line>,
    output: Mutex<Box<dyn Write + Send>>,
}

impl Uart {
    pub fn new(line: Box<dyn Line>, output: Box<dyn Write + Send>) -> Self {
        Self {
            state: Mutex::default(),
            line,
            output: Mutex::new(output),
        }
    }

    fn update(&self, state: &State) {
        let raised = state.cause() != IIR_NONE && state.modem_control & MCR_OUT2 != 0;
        self.line.set(raised);
    }
}

impl Device for Uart {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let divisor = state.line_control & LCR_DIVISOR != 0;
        let value = match offset {
            0 if divisor => state.divisor as u8,
            0 => state.received.pop_front().unwrap_or(0),
            1 if divisor => (state.divisor >> 8) as u8,
            1 => state.enabled,
            2 => {
                let cause = state.cause();
                // Reading the cause acknowledges an empty transmitter.
                if cause == IIR_EMPTY {
                    state.emptied = false;
                }
                cause | if state.fifos { IIR_FIFOS } else { 0 }
            }
            3 => state.line_control,
            4 => state.modem_control,
            5 if state.received.is_empty() => LSR_IDLE,
            5 => LSR_IDLE | LSR_READY,
            // In loopback the modem's inputs are its own outputs.
            6 if state.modem_control & MCR_LOOP != 0 => {
                let control = state.modem_control;
                (control & 0x0c) << 4 | (control & 0x02) << 3 | (control & 0x01) << 5
            }
            6 => MSR_CONNECTED,
            _ => state.scratch,
        };
        self.update(&state);
        data.fill(0);
        data[0] = value;
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = data[0];
        let mut state = self.state.lock().unwrap();
        let divisor = state.line_control & LCR_DIVISOR != 0;
        match offset {
            0 if divisor => state.divisor = state.divisor & 0xff00 | u16::from(value),
            0 if state.modem_control & MCR_LOOP != 0 => {
                if state.received.len() < BACKLOG {
                    state.received.push_back(value);
                }
            }
            0 => {
                let _ = self.output.lock().unwrap().write_all(&[value]);
                state.emptied = true;
            }
            1 if divisor => state.divisor = state.divisor & 0x00ff | u16::from(value) << 8,
            1 => {
                // An idle transmitter interrupts as soon as it is asked to.
                if value & !state.enabled & IER_EMPTY != 0 {
                    state.emptied = true;
                }
                state.enabled = value & 0x0f;
            }
            2 => {
                state.fifos = value & FCR_ENABLE != 0;
                if value & FCR_CLEAR_RECEIVER != 0 {
                    state.received.clear();
                }
            }
            3 => state.line_control = value,
            4 => state.modem_control = value & 0x1f,
            7 => state.scratch = value,
            _ => {}
        }
        self.update(&state);
    }
}

impl Receiver for Uart {
    fn receive(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let room = BACKLOG.saturating_sub(state.received.len());
        state.received.extend(&bytes[..bytes.len().min(room)]);
        self.update(&state);
    }
}

impl Snapshot for Uart {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        self.update(&state);
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

impl Platform for Uart {
    const NAME: &'static str = "serial";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
