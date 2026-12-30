use crate::device::pci::Dma;
use crate::memory::GuestAddress;
use serde::{Deserialize, Serialize};

pub const NORMAL: u32 = 1;
pub const SETUP: u32 = 2;
pub const DATA: u32 = 3;
const STATUS: u32 = 4;
pub const ISOCH: u32 = 5;
const LINK: u32 = 6;
pub const EVENT_DATA: u32 = 7;
pub const NO_OP: u32 = 8;
pub const ENABLE_SLOT: u32 = 9;
pub const DISABLE_SLOT: u32 = 10;
pub const ADDRESS_DEVICE: u32 = 11;
pub const CONFIGURE_ENDPOINT: u32 = 12;
pub const EVALUATE_CONTEXT: u32 = 13;
pub const RESET_ENDPOINT: u32 = 14;
pub const STOP_ENDPOINT: u32 = 15;
pub const SET_DEQUEUE: u32 = 16;
pub const RESET_DEVICE: u32 = 17;
pub const NO_OP_COMMAND: u32 = 23;
pub const TRANSFER_EVENT: u32 = 32;
pub const COMMAND_COMPLETION: u32 = 33;
pub const PORT_STATUS_CHANGE: u32 = 34;

const CYCLE: u32 = 1 << 0;
const TOGGLE: u32 = 1 << 1;
pub const ISP: u32 = 1 << 2;
const CHAIN: u32 = 1 << 4;
pub const IOC: u32 = 1 << 5;
pub const IDT: u32 = 1 << 6;
const LIMIT: usize = 1024;
/// The most Link TRBs one walk follows in a row, as in QEMU: a ring
/// segment ends in one, so a real driver's rings never have two in a row.
/// Past it the ring reads as empty.
const LINKS: usize = 32;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Trb {
    pub parameter: u64,
    pub status: u32,
    pub control: u32,
}

pub type Td = Vec<(u64, Trb)>;

impl Trb {
    pub fn new(kind: u32, parameter: u64, status: u32, control: u32) -> Self {
        Self {
            parameter,
            status,
            control: control | kind << 10,
        }
    }

    pub fn kind(&self) -> u32 {
        self.control >> 10 & 0x3f
    }

    pub fn flag(&self, flag: u32) -> bool {
        self.control & flag != 0
    }

    pub fn length(&self) -> usize {
        (self.status & 0x1_ffff) as usize
    }

    pub fn has_data(&self) -> bool {
        matches!(self.kind(), NORMAL | DATA | ISOCH)
    }

    fn read(memory: &Dma, address: u64) -> Option<Self> {
        let mut bytes = [0u8; 16];
        memory.read_slice(&mut bytes, GuestAddress(address)).ok()?;
        Some(Self {
            parameter: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            control: u32::from_le_bytes(bytes[12..].try_into().unwrap()),
        })
    }

    fn write(&self, memory: &Dma, address: u64) -> bool {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&self.parameter.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.status.to_le_bytes());
        bytes[12..].copy_from_slice(&self.control.to_le_bytes());
        memory.write_slice(&bytes, GuestAddress(address)).is_ok()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Ring {
    pub dequeue: u64,
    pub cycle: bool,
}

impl Ring {
    pub fn at(pointer: u64) -> Self {
        Self {
            dequeue: pointer & !0xf,
            cycle: pointer & 1 != 0,
        }
    }

    pub fn pointer(&self) -> u64 {
        self.dequeue | u64::from(self.cycle)
    }

    fn linked(mut self, memory: &Dma) -> Self {
        for _ in 0..LINKS {
            match Trb::read(memory, self.dequeue) {
                Some(trb) if trb.flag(CYCLE) == self.cycle && trb.kind() == LINK => {
                    self.dequeue = trb.parameter & !0xf;
                    self.cycle ^= trb.flag(TOGGLE);
                }
                _ => break,
            }
        }
        self
    }

    pub fn next(&self, memory: &Dma) -> Option<(u64, Trb, Ring)> {
        let mut ring = self.linked(memory);
        let trb = Trb::read(memory, ring.dequeue)?;
        if trb.flag(CYCLE) != ring.cycle || trb.kind() == LINK {
            return None;
        }
        let address = ring.dequeue;
        ring.dequeue += 16;
        Some((address, trb, ring))
    }

    /// Advances past trailing Link TRBs on completion: FreeBSD ends each
    /// transfer with a Link TRB back to its ring and redirects it when
    /// re-queuing.
    pub fn td(&self, memory: &Dma) -> Option<(Td, Ring)> {
        let mut ring = *self;
        let mut trbs = Vec::new();
        while trbs.len() < LIMIT {
            let (address, trb, next) = ring.next(memory)?;
            trbs.push((address, trb));
            ring = next;
            if !trb.flag(CHAIN) {
                return Some((trbs, ring.linked(memory)));
            }
        }
        None
    }

    /// The next whole control transfer: its Setup, Data and Status stage
    /// TDs, which the chain flag does not join.
    pub fn transfer(&self, memory: &Dma) -> Option<(Td, Ring)> {
        let (mut trbs, mut ring) = self.td(memory)?;
        while trbs.len() < LIMIT {
            if trbs[0].1.kind() != SETUP || trbs.iter().any(|(_, trb)| trb.kind() == STATUS) {
                return Some((trbs, ring));
            }
            let (stage, next) = ring.td(memory)?;
            trbs.extend(stage);
            ring = next;
        }
        None
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct EventRing {
    pub table: u64,
    pub segments: u32,
    segment: u32,
    base: u64,
    size: u64,
    index: u64,
    cycle: bool,
}

impl EventRing {
    pub fn start(&mut self, memory: &Dma) {
        (self.segment, self.index, self.cycle) = (0, 0, true);
        self.load(memory);
    }

    fn load(&mut self, memory: &Dma) {
        let mut entry = [0u8; 16];
        let address = self.table + 16 * u64::from(self.segment);
        (self.base, self.size) =
            if self.segments > 0 && memory.read_slice(&mut entry, GuestAddress(address)).is_ok() {
                (
                    u64::from_le_bytes(entry[..8].try_into().unwrap()) & !0x3f,
                    u64::from(u16::from_le_bytes([entry[8], entry[9]])),
                )
            } else {
                (0, 0)
            };
    }

    fn enqueue(&self) -> u64 {
        self.base + 16 * self.index
    }

    pub fn pending(&self, dequeue: u64) -> bool {
        self.size > 0 && dequeue & !0xf != self.enqueue()
    }

    pub fn push(&mut self, memory: &Dma, mut trb: Trb, dequeue: u64) -> bool {
        // The driver may zero the table's size after the ring started.
        if self.size == 0 || self.segments == 0 {
            return false;
        }
        let mut next = self.clone();
        next.index += 1;
        if next.index == next.size {
            next.segment = (next.segment + 1) % next.segments;
            next.index = 0;
            next.cycle ^= next.segment == 0;
            next.load(memory);
            if next.size == 0 {
                return false;
            }
        }
        // One slot stays free so a full ring differs from an empty one.
        if next.enqueue() == dequeue & !0xf {
            return false;
        }
        trb.control = trb.control & !CYCLE | u32::from(self.cycle);
        if !trb.write(memory, self.enqueue()) {
            return false;
        }
        *self = next;
        true
    }
}
