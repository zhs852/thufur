//! A CFI01 (Intel command set) flash bank, 32 bits wide as two interleaved
//! 16-bit devices: commands and status repeat in each half. In read-array
//! mode the bank is mapped read-only into the guest, so reads and execution
//! run at memory speed and only writes trap; any other mode unmaps it, so
//! reads reach the device. A writable bank stores every program and erase in
//! its backing file before reporting success.
use crate::device::{Platform, reply, value};
use crate::{
    Result,
    bus::Device,
    memory::{self, Bytes, GuestAddress, Memory},
    snapshot::Snapshot,
    tree::{Describe, DeviceTree, Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    sync::{Arc, Mutex},
};
use thufur_platform::FileExt;

/// A bank's erase block and its width in bytes.
#[derive(Clone, Copy)]
pub struct Geometry {
    pub block: u64,
    pub width: usize,
}

/// What EDK2's ARM firmware and OVMF expect.
pub const ARM: Geometry = Geometry {
    block: 0x4_0000,
    width: 4,
};
pub const PC: Geometry = Geometry {
    block: 0x1000,
    width: 1,
};
/// The write buffer, in words.
const BUFFER_WORDS: usize = 32;

const STATUS_READY: u8 = 1 << 7;
const STATUS_ERASE_ERROR: u8 = 1 << 5;
const STATUS_PROGRAM_ERROR: u8 = 1 << 4;
const STATUS_LOCKED: u8 = 1 << 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Mode {
    Array,
    Status,
    Id,
    Program,
    Erase,
    Lock,
    /// Buffered program: the next write is the word count.
    Count,
    /// Buffered program: words still to arrive, then the confirmation.
    Buffer {
        remaining: usize,
        words: Vec<(u64, u32)>,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    mode: Mode,
    status: u8,
}

/// Maps the bank read-only into the guest (`true`) or unmaps it.
pub type Romd = Box<dyn Fn(bool) -> Result<()> + Send + Sync>;

pub struct Pflash {
    memory: Memory,
    base: u64,
    geometry: Geometry,
    /// The backing file of a writable bank.
    file: Option<File>,
    romd: Romd,
    state: Mutex<State>,
}

impl Pflash {
    /// A bank over `memory`, a single region holding its contents, which
    /// `romd` maps at once.
    pub fn new(
        memory: Memory,
        base: u64,
        geometry: Geometry,
        file: Option<File>,
        romd: Romd,
    ) -> Result<Self> {
        romd(true)?;
        Ok(Self {
            memory,
            base,
            geometry,
            file,
            romd,
            state: Mutex::new(State {
                mode: Mode::Array,
                status: STATUS_READY,
            }),
        })
    }

    /// Changes mode, mapping the bank exactly while it reads as an array.
    fn enter(&self, state: &mut State, mode: Mode) {
        let mapped = mode == Mode::Array;
        if mapped != (state.mode == Mode::Array) {
            // A failed mapping change leaves guest and VMM disagreeing about the bank.
            (self.romd)(mapped).expect("flash mapping");
        }
        state.mode = mode;
    }

    /// Stores `bytes` at `offset` in the bank and its file.
    fn store(&self, offset: u64, bytes: &[u8]) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        file.write_all_at(bytes, offset).is_ok()
            && self
                .memory
                .write_slice(bytes, GuestAddress(self.base + offset))
                .is_ok()
    }

    /// Programs `words`, clearing bits as flash does.
    fn program(&self, words: &[(u64, u32)]) -> u8 {
        let width = self.geometry.width;
        for &(offset, word) in words {
            let mut old = [0; 4];
            let programmed = self
                .memory
                .read_slice(&mut old[..width], GuestAddress(self.base + offset))
                .is_ok()
                && self.store(
                    offset,
                    &(u32::from_le_bytes(old) & word).to_le_bytes()[..width],
                );
            if !programmed {
                return STATUS_PROGRAM_ERROR | self.locked();
            }
        }
        0
    }

    fn erase(&self, offset: u64) -> u8 {
        let size = self.geometry.block;
        if self.store(offset & !(size - 1), &vec![0xff; size as usize]) {
            0
        } else {
            STATUS_ERASE_ERROR | self.locked()
        }
    }

    fn locked(&self) -> u8 {
        if self.file.is_none() {
            STATUS_LOCKED
        } else {
            0
        }
    }

    fn command(&self, state: &mut State, command: u8) {
        let mode = match command {
            0x00 | 0xff => Mode::Array,
            0x70 => Mode::Status,
            // Clearing the status clears the ready bit too and reads the
            // array again: OVMF takes a bank whose status
            // then reads zero for flash, and keeps its variables in memory
            // otherwise. An erase and a buffered write report ready as they
            // begin, since the firmware polls for it before going on, with
            // interrupts off when Windows calls it at run time; every other
            // operation sets it on completion.
            0x50 => {
                state.status = 0;
                Mode::Array
            }
            0x90 => Mode::Id,
            0x10 | 0x40 => Mode::Program,
            0x20 => {
                state.status |= STATUS_READY;
                Mode::Erase
            }
            0x60 => Mode::Lock,
            0xe8 => {
                state.status |= STATUS_READY;
                Mode::Count
            }
            // Unsupported commands, CFI queries among them, are sequence errors.
            _ => {
                state.status |= STATUS_ERASE_ERROR | STATUS_PROGRAM_ERROR;
                Mode::Status
            }
        };
        self.enter(state, mode);
    }
}

/// `byte` in the low byte of each 16-bit half.
fn repeat(byte: u8) -> u64 {
    0x0001_0001_0001_0001 * u64::from(byte)
}

impl Device for Pflash {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        match state.mode {
            Mode::Array => {
                if self
                    .memory
                    .read_slice(data, GuestAddress(self.base + offset))
                    .is_err()
                {
                    data.fill(0xff);
                }
            }
            // Manufacturer, device and the block's lock status, one per word.
            Mode::Id => reply(
                data,
                match offset % self.geometry.block / 4 {
                    0 => repeat(0x89),
                    1 => repeat(0x18),
                    _ => 0,
                },
            ),
            _ => reply(data, repeat(state.status)),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let command = data[0];
        // Data arrives a whole bank-width word at a time.
        let word = (data.len() == self.geometry.width).then(|| value(data) as u32);
        // The placeholder is unmapped like every mode the arms below leave; the
        // last arm puts the mode back before a command changes it.
        match std::mem::replace(&mut state.mode, Mode::Status) {
            Mode::Program => {
                state.status = STATUS_READY
                    | match word {
                        Some(word) => self.program(&[(offset, word)]),
                        None => STATUS_PROGRAM_ERROR,
                    };
            }
            Mode::Erase => {
                state.status = STATUS_READY
                    | if command == 0xd0 {
                        self.erase(offset)
                    } else {
                        STATUS_ERASE_ERROR | STATUS_PROGRAM_ERROR
                    };
            }
            Mode::Lock => state.status |= STATUS_READY,
            Mode::Count => {
                let count = usize::from(command) + 1;
                state.mode = if count <= BUFFER_WORDS {
                    Mode::Buffer {
                        remaining: count,
                        words: Vec::with_capacity(count),
                    }
                } else {
                    state.status |= STATUS_ERASE_ERROR | STATUS_PROGRAM_ERROR;
                    Mode::Status
                };
            }
            Mode::Buffer {
                remaining: 0,
                words,
            } => {
                state.status = STATUS_READY
                    | if command == 0xd0 {
                        self.program(&words)
                    } else {
                        STATUS_ERASE_ERROR | STATUS_PROGRAM_ERROR
                    };
            }
            Mode::Buffer {
                remaining,
                mut words,
            } => match word {
                Some(word) => {
                    words.push((offset, word));
                    state.mode = Mode::Buffer {
                        remaining: remaining - 1,
                        words,
                    };
                }
                None => state.status |= STATUS_PROGRAM_ERROR,
            },
            mode => {
                state.mode = mode;
                self.command(&mut state, command);
            }
        }
    }
}

impl Snapshot for Pflash {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let mode = saved.mode.clone();
        self.enter(&mut state, mode);
        *state = saved;
        Ok(())
    }
}

/// The banks as `(base, size)`, which the device tree lists as one 32-bit
/// wide CFI flash for the firmware.
pub struct Description(pub Vec<(u64, u64)>);

impl Describe for Description {
    fn device_tree(
        &self,
        fdt: &mut vm_fdt::FdtWriter,
        _: &DeviceTree,
    ) -> std::result::Result<(), vm_fdt::Error> {
        let base = self.0.first().map_or(0, |&(base, _)| base);
        let node = fdt.begin_node(&format!("flash@{base:x}"))?;
        fdt.property_string("compatible", "cfi-flash")?;
        let reg: Vec<u64> = self
            .0
            .iter()
            .flat_map(|&(base, size)| [base, size])
            .collect();
        fdt.property_array_u64("reg", &reg)?;
        fdt.property_u32("bank-width", 4)?;
        fdt.end_node(node)
    }
}

impl Platform for Pflash {
    const NAME: &'static str = "flash";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, memory::size(&self.memory), Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory;

    /// OVMF's probe: clear the status, read it as zero, program a byte and
    /// find no error. A bank failing it leaves OVMF's variables in memory.
    /// A buffered write after a clear reports ready at once.
    #[test]
    fn ovmf_detects_a_writable_bank() {
        let path = std::env::temp_dir().join(format!("thufur-pflash-{}", std::process::id()));
        let file = File::options()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        file.set_len(0x1000).unwrap();
        let bank = memory::new(&[(0, 0x1000)]).unwrap();
        bank.write_slice(&[0x5a], GuestAddress(0)).unwrap();
        let flash = Pflash::new(bank, 0, PC, Some(file), Box::new(|_| Ok(()))).unwrap();
        let status = |flash: &Pflash| {
            flash.write(0, &[0x70]);
            let mut byte = [0];
            flash.read(0, &mut byte);
            byte[0]
        };
        flash.write(0, &[0x50]);
        let mut byte = [0];
        flash.read(0, &mut byte);
        assert_eq!(byte, [0x5a]);
        assert_eq!(status(&flash), 0);
        // ArmVirt's firmware polls a buffered write for ready after a clear.
        flash.write(0, &[0x50]);
        flash.write(0, &[0xe8]);
        flash.read(0, &mut byte);
        assert_eq!(byte[0] & STATUS_READY, STATUS_READY);
        flash.write(0, &[0xff]);
        flash.write(0, &[0x50]);
        flash.write(0, &[0x10]);
        flash.write(0, &[0x5a]);
        assert_eq!(status(&flash), STATUS_READY);
        flash.write(0, &[0xff]);
        let mut byte = [0];
        flash.read(0, &mut byte);
        assert_eq!(byte, [0x5a]);
    }
}
