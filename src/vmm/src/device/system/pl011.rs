//! Without a serial port, the PL011 is listed only in the device tree without
//! an interrupt so firmware can log while guests see no console.
use crate::device::{Platform, primecell_id, reply, value};
use crate::{
    Result,
    bus::Device,
    host::serial::Receiver,
    irq::Line,
    snapshot::Snapshot,
    tree::{Describe, DeviceTree, Dsdt, Section, Snap},
};
use acpi_tables::{
    Aml,
    aml::{Device as AcpiDevice, Interrupt, Memory32Fixed, Name, ResourceTemplate, Scope},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::Write,
    sync::{Arc, Mutex},
};

pub const SIZE: u64 = 0x1000;

const DATA: u64 = 0x00;
const FLAGS: u64 = 0x18;
/// The control registers from IBRD through IMSC, which read back as written.
const CONTROL: std::ops::Range<u64> = 0x24..0x3c;
/// IMSC's place among them.
const MASK: usize = 5;
const RAW_STATUS: u64 = 0x3c;
const MASKED_STATUS: u64 = 0x40;
const CLEAR: u64 = 0x44;
const RECEIVER_EMPTY: u64 = 1 << 4;
const TRANSMITTER_EMPTY: u64 = 1 << 7;
/// Interrupts: received data, with its timeout, and room to transmit.
const RECEIVED: u32 = 1 << 4 | 1 << 6;
const TRANSMITTED: u32 = 1 << 5;
const BACKLOG: usize = 4096;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    control: [u32; 6],
    raised: u32,
    received: VecDeque<u8>,
}

pub struct Pl011 {
    output: Mutex<Box<dyn Write + Send>>,
    state: Mutex<State>,
    line: Option<Box<dyn Line>>,
}

impl Pl011 {
    pub fn new(output: Box<dyn Write + Send>, line: Option<Box<dyn Line>>) -> Self {
        Self {
            output: Mutex::new(output),
            state: Mutex::default(),
            line,
        }
    }

    fn update(&self, state: &State) {
        if let Some(line) = &self.line {
            line.set(state.raised & state.control[MASK] != 0);
        }
    }
}

impl Device for Pl011 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            DATA => {
                let byte = state.received.pop_front().unwrap_or(0);
                if state.received.is_empty() {
                    state.raised &= !RECEIVED;
                }
                self.update(&state);
                byte.into()
            }
            FLAGS if state.received.is_empty() => TRANSMITTER_EMPTY | RECEIVER_EMPTY,
            FLAGS => TRANSMITTER_EMPTY,
            RAW_STATUS => state.raised.into(),
            MASKED_STATUS => (state.raised & state.control[MASK]).into(),
            offset if CONTROL.contains(&offset) => {
                state.control[(offset - CONTROL.start) as usize / 4].into()
            }
            offset => primecell_id(offset, [0x11, 0x10, 0x14, 0x00]).unwrap_or(0),
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        match offset {
            DATA => {
                // Best effort; the guest sees a transmitter that never fails.
                let mut output = self.output.lock().unwrap();
                let _ = output.write_all(&data[..1]).and_then(|()| output.flush());
                state.raised |= TRANSMITTED;
            }
            CLEAR => state.raised &= !(value(data) as u32),
            offset if CONTROL.contains(&offset) => {
                state.control[(offset - CONTROL.start) as usize / 4] = value(data) as u32;
            }
            _ => return,
        }
        // Bytes still waiting keep their interrupt whatever was cleared.
        if !state.received.is_empty() {
            state.raised |= RECEIVED;
        }
        self.update(&state);
    }
}

impl Receiver for Pl011 {
    fn receive(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let room = BACKLOG.saturating_sub(state.received.len());
        state.received.extend(&bytes[..bytes.len().min(room)]);
        if !state.received.is_empty() {
            state.raised |= RECEIVED;
        }
        self.update(&state);
    }
}

impl Snapshot for Pl011 {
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

pub struct Description {
    pub base: u64,
    pub line: Option<u32>,
}

impl Describe for Description {
    fn device_tree(
        &self,
        fdt: &mut vm_fdt::FdtWriter,
        tree: &DeviceTree,
    ) -> std::result::Result<(), vm_fdt::Error> {
        let clocks = ["uartclk", "apb_pclk"];
        // A shared peripheral interrupt, level-triggered and active high.
        let interrupt = self.line.map(|line| [0, line, 4]);
        crate::device::primecell_node(
            fdt,
            ("pl011", "arm,pl011"),
            (self.base, SIZE),
            &clocks,
            tree.clock,
            interrupt,
        )
    }

    fn dsdt(&self, aml: &mut Vec<u8>, dsdt: &Dsdt) {
        let Some(line) = self.line else { return };
        let interrupt = Interrupt::new(true, false, false, false, (dsdt.gsi)(line));
        let registers = Memory32Fixed::new(true, self.base as u32, SIZE as u32);
        Scope::new(
            "\\_SB_".into(),
            vec![&AcpiDevice::new(
                "COM0".into(),
                vec![
                    &Name::new("_HID".into(), &"ARMH0011"),
                    &Name::new("_UID".into(), &0u8),
                    &Name::new(
                        "_CRS".into(),
                        &ResourceTemplate::new(vec![&registers, &interrupt]),
                    ),
                ],
            )],
        )
        .to_aml_bytes(aml);
    }
}

impl Platform for Pl011 {
    const NAME: &'static str = "pl011";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
