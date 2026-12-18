//! The TPM's TIS 1.3 FIFO interface for TPM 2.0 on MMIO: five localities of
//! 4 KiB, of which one at a time owns the command interface. A command is
//! written byte by byte to the data FIFO, executed on `tpmGo` and read back
//! the same way; status reports what the FIFO expects or holds. Execution
//! is synchronous, and the interface raises no interrupts: the platform
//! describes none, so drivers poll.
use crate::device::{Platform, reply, value};
use crate::{
    Error, Result,
    bus::Device,
    host::tpm::Engine,
    memory::Memory,
    snapshot::{self, Snapshot},
    tree::{Describe, DeviceTree, Dsdt, Saved, Section},
};
use acpi_tables::{
    Aml,
    aml::{Device as AcpiDevice, Memory32Fixed, Name, ResourceTemplate, Scope},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const SIZE: u64 = 0x5000;

const LOCALITIES: usize = 5;
const ACCESS: u64 = 0x00;
const INTERRUPT_ENABLE: u64 = 0x08;
const INTERRUPT_VECTOR: u64 = 0x0c;
const INTERRUPT_STATUS: u64 = 0x10;
const CAPABILITY: u64 = 0x14;
const STATUS: u64 = 0x18;
const FIFO: u64 = 0x24;
const INTERFACE: u64 = 0x30;
const EXTENDED_FIFO: u64 = 0x80;
const IDENTITY: u64 = 0xf00;
const REVISION: u64 = 0xf04;

/// Access bits.
const VALID: u8 = 1 << 7;
const ACTIVE: u8 = 1 << 5;
const SEIZED: u8 = 1 << 4;
const SEIZE: u8 = 1 << 3;
const PENDING: u8 = 1 << 2;
const REQUEST: u8 = 1 << 1;
const ESTABLISHMENT: u8 = 1 << 0;
/// Status bits.
const FAMILY_2: u32 = 1 << 26;
const STATUS_VALID: u32 = 1 << 7;
const COMMAND_READY: u32 = 1 << 6;
const GO: u32 = 1 << 5;
const DATA_AVAILABLE: u32 = 1 << 4;
const EXPECT: u32 = 1 << 3;
const SELF_TEST_DONE: u32 = 1 << 2;
const RETRY: u32 = 1 << 1;
/// Low-level interrupts, dynamic burst counts, 64-byte transfers, TIS 1.3
/// for TPM 2.0, and the interrupt sources.
const CAPABILITIES: u32 = 1 << 4 | 3 << 9 | 3 << 28 | 0x87;
/// The FIFO interface with five localities and TIS compatibility.
const INTERFACE_ID: u32 = 1 << 8 | 1 << 13;
/// IBM's vendor ID with device 1, revision 1.
const DEVICE: u32 = 0x0001_1014;
const BUFFER: usize = 4096;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Ready,
    Reception,
    Completion,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct State {
    active: Option<u8>,
    pending: [bool; LOCALITIES],
    seized: [bool; LOCALITIES],
    interrupts: [u32; LOCALITIES],
    vectors: [u8; LOCALITIES],
    phase: Phase,
    buffer: Vec<u8>,
    /// How much of a response the driver has read.
    read: usize,
}

impl State {
    /// The command's length from its header once that has arrived.
    fn expected(&self) -> Option<usize> {
        (self.buffer.len() >= 6)
            .then(|| u32::from_be_bytes(self.buffer[2..6].try_into().unwrap()) as usize)
    }

    fn status(&self) -> u32 {
        let mut status = FAMILY_2 | STATUS_VALID | SELF_TEST_DONE;
        let burst = match self.phase {
            Phase::Idle => 0,
            Phase::Ready => {
                status |= COMMAND_READY;
                BUFFER
            }
            Phase::Reception => {
                if self.expected().is_none_or(|len| self.buffer.len() < len) {
                    status |= EXPECT;
                }
                BUFFER - self.buffer.len()
            }
            Phase::Completion => {
                let remaining = self.buffer.len() - self.read;
                if remaining > 0 {
                    status |= DATA_AVAILABLE;
                }
                remaining
            }
        };
        status | (burst.min(0xffff) as u32) << 8
    }

    /// Grants the interface to the highest locality waiting for it.
    fn grant_pending(&mut self) {
        if let Some(locality) = (0..LOCALITIES)
            .rev()
            .find(|&locality| self.pending[locality])
        {
            self.pending[locality] = false;
            self.active = Some(locality as u8);
        }
    }
}

pub struct TpmTis {
    engine: Engine,
    state: Mutex<State>,
}

impl TpmTis {
    fn decode(section: &[u8]) -> Result<(State, &[u8])> {
        let (state, volatile): (State, &[u8]) = snapshot::decode(section)?;
        if state.active.is_some_and(|n| usize::from(n) >= LOCALITIES)
            || state.read > state.buffer.len()
            || (matches!(state.phase, Phase::Ready | Phase::Reception)
                && state.buffer.len() > BUFFER)
        {
            return Err(Error::State("invalid saved TPM interface".into()));
        }
        Ok((state, volatile))
    }

    pub(crate) fn validate(path: &std::path::Path, section: &[u8]) -> Result<()> {
        let (_, volatile) = Self::decode(section)?;
        Engine::validate(path, volatile.to_vec())
    }

    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            state: Mutex::default(),
        }
    }

    fn write_access(state: &mut State, locality: usize, value: u8) {
        let current = state.active;
        if value & SEIZE != 0 && current.is_some_and(|active| usize::from(active) < locality) {
            if let Some(active) = current {
                state.seized[usize::from(active)] = true;
            }
            state.active = Some(locality as u8);
            state.phase = Phase::Idle;
            return;
        }
        if value & ACTIVE != 0 && current == Some(locality as u8) {
            // Relinquishing hands the interface on.
            state.active = None;
            state.phase = Phase::Idle;
            state.grant_pending();
            return;
        }
        if value & REQUEST != 0 {
            match current {
                None => {
                    state.active = Some(locality as u8);
                    state.seized[locality] = false;
                }
                Some(active) if usize::from(active) != locality => state.pending[locality] = true,
                Some(_) => {}
            }
        }
    }

    fn read_access(state: &State, locality: usize) -> u8 {
        let mut access = VALID | ESTABLISHMENT;
        if state.active == Some(locality as u8) {
            access |= ACTIVE;
        }
        if state.seized[locality] {
            access |= SEIZED;
        }
        if (0..LOCALITIES).any(|other| other != locality && state.pending[other]) {
            access |= PENDING;
        }
        access
    }

    fn write_status(&self, state: &mut State, locality: u8, value: u32) {
        if value & COMMAND_READY != 0 {
            state.buffer.clear();
            state.read = 0;
            state.phase = Phase::Ready;
        } else if value & GO != 0
            && state.phase == Phase::Reception
            && state.expected() == Some(state.buffer.len())
        {
            state.buffer = self.engine.execute(locality, &state.buffer);
            state.read = 0;
            state.phase = Phase::Completion;
        } else if value & RETRY != 0 && state.phase == Phase::Completion {
            state.read = 0;
        }
    }
}

impl Device for TpmTis {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let locality = (offset >> 12) as usize;
        let register = offset & 0xfff;
        let owner = state.active == Some(locality as u8);
        let value: u64 = match register {
            ACCESS => Self::read_access(&state, locality).into(),
            INTERRUPT_ENABLE..0x0c => state.interrupts[locality].into(),
            INTERRUPT_VECTOR => state.vectors[locality].into(),
            INTERRUPT_STATUS..0x14 => 0,
            CAPABILITY..0x18 => CAPABILITIES.into(),
            STATUS..0x1c if owner => state.status().into(),
            FIFO..0x28 | EXTENDED_FIFO..0xc0 if owner => {
                // Each byte read takes the next response byte; past the end,
                // or outside completion, it reads as all ones.
                let mut bytes = 0u64;
                for index in 0..data.len() {
                    let byte =
                        if state.phase == Phase::Completion && state.read < state.buffer.len() {
                            state.read += 1;
                            state.buffer[state.read - 1]
                        } else {
                            0xff
                        };
                    bytes |= u64::from(byte) << (8 * index);
                }
                bytes
            }
            INTERFACE..0x34 => INTERFACE_ID.into(),
            IDENTITY..0xf04 => DEVICE.into(),
            REVISION => 1,
            _ => !0,
        };
        // Narrow reads of a wider register take its bytes from the offset.
        let shift = match register {
            FIFO..0x28 | EXTENDED_FIFO..0xc0 => 0,
            _ => 8 * (register & 3),
        };
        reply(data, value >> shift);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let locality = (offset >> 12) as usize;
        let register = offset & 0xfff;
        let value = value(data);
        if register == ACCESS {
            Self::write_access(&mut state, locality, value as u8);
            return;
        }
        if state.active != Some(locality as u8) {
            return;
        }
        match register {
            INTERRUPT_ENABLE => state.interrupts[locality] = value as u32,
            INTERRUPT_VECTOR => state.vectors[locality] = value as u8 & 0xf,
            STATUS => self.write_status(&mut state, locality as u8, value as u32),
            FIFO..0x28 | EXTENDED_FIFO..0xc0 => {
                if state.phase == Phase::Ready {
                    state.phase = Phase::Reception;
                }
                if state.phase == Phase::Reception {
                    let room = BUFFER - state.buffer.len();
                    state.buffer.extend(&data[..data.len().min(room)]);
                }
            }
            _ => {}
        }
    }
}

impl Snapshot for TpmTis {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

/// The interface's section: its state, then the TPM's volatile state, which
/// a restore loads first.
impl Section for TpmTis {
    fn save(&self) -> Result<Saved<'_>> {
        let state = (Snapshot::save(self), self.engine.save()?);
        Ok(Saved::state(snapshot::encode(&state)?))
    }

    fn restore(&self, state: &[u8], _: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        let (interface, engine) = Self::decode(state)?;
        self.engine.restore(engine)?;
        Snapshot::restore(self, interface)
    }
}

/// The interface at its base: the device tree's node for the firmware and,
/// for the guest, a TPM 2.0 device without an interrupt, so drivers poll.
pub struct Description(pub u64);

impl Describe for Description {
    fn device_tree(
        &self,
        fdt: &mut vm_fdt::FdtWriter,
        _: &DeviceTree,
    ) -> std::result::Result<(), vm_fdt::Error> {
        let node = fdt.begin_node(&format!("tpm@{:x}", self.0))?;
        fdt.property_string("compatible", "tcg,tpm-tis-mmio")?;
        fdt.property_array_u64("reg", &[self.0, SIZE])?;
        fdt.end_node(node)
    }

    fn dsdt(&self, aml: &mut Vec<u8>, _: &Dsdt) {
        let window = Memory32Fixed::new(true, self.0 as u32, SIZE as u32);
        let resources = ResourceTemplate::new(vec![&window]);
        Scope::new(
            "\\_SB_".into(),
            vec![&AcpiDevice::new(
                "TPM0".into(),
                vec![
                    &Name::new("_HID".into(), &"MSFT0101"),
                    &Name::new("_STR".into(), &"TPM 2.0 Device"),
                    &Name::new("_UID".into(), &1u8),
                    &Name::new("_STA".into(), &0xfu8),
                    &Name::new("_CRS".into(), &resources),
                ],
            )],
        )
        .to_aml_bytes(aml);
    }
}

impl Platform for TpmTis {
    const NAME: &'static str = "tpm";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::clone(self) as _
    }

    fn description(&self, base: u64) -> Option<Arc<dyn Describe>> {
        Some(Arc::new(Description(base)))
    }
}
