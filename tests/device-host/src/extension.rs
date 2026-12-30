use crate::guest::{Guest, Rejected, bytes, wait};

const BAR: u64 = 0xf200_0000;
pub const SEGMENT: u64 = 0x1_0000_0000;
const MAGIC: u64 = 0x0031_5255_4655_4854;
const VERSION: u64 = 1;
const KERNEL: u32 = 16;
const NODE_STRIDE: u64 = 2048;
const RING_ENTRIES: u32 = 16;
const RECORD_ENTRIES: u32 = 32;
const SLOT: u64 = 0x8_0000;

const OPERATION: u64 = 56;
const STATUS: u64 = 64;
const ARGUMENTS: u64 = 72;
const RING: u64 = 128;
const TAIL: u64 = 152;
const RECORD_HEAD: u64 = 184;
const RECORD_TAIL: u64 = 192;
const COMPLETED: u64 = 216;
const SUBMITTED: u64 = 224;

struct Node {
    ring: u64,
    fence: u64,
    records: u64,
}

/// Top eighth of RAM, clear of the memory suites lay their objects in.
const PAYLOADS: u64 = 0x380_0000;

const NODES: [Node; 2] = [
    Node {
        ring: 0x30_0000,
        fence: 0x31_0000,
        records: 0x32_0000,
    },
    Node {
        ring: 0xc0_0000,
        fence: 0xc1_0000,
        records: 0xc2_0000,
    },
];

pub fn paging(op: u32, ident: u32, flags: u32, offset: u64, size: u64, pages: &[u64]) -> Vec<u8> {
    let mut packet = bytes(&[op, 32 + pages.len() as u32 * 8, ident, flags]);
    for value in [offset, size].iter().chain(pages) {
        packet.extend(value.to_le_bytes());
    }
    packet
}

#[derive(Debug, PartialEq)]
pub struct Record {
    pub serial: u64,
    pub words: [u32; 6],
}

pub struct Channel {
    serial: u64,
    tail: u32,
}

impl Channel {
    fn of(guest: &Guest) -> Self {
        Self {
            serial: register(guest, SUBMITTED),
            tail: register(guest, TAIL) as u32,
        }
    }

    pub fn submit(&mut self, guest: &Guest, payload: &[u8], cid: u32, flags: u32) -> u64 {
        let node = &NODES[0];
        let at = PAYLOADS + u64::from(self.tail % RING_ENTRIES) * SLOT;
        guest.write(at, payload);
        self.serial += 1;
        let mut entry = self.serial.to_le_bytes().to_vec();
        entry.extend(bytes(&[1, cid, flags, 0]));
        entry.extend(at.to_le_bytes());
        entry.extend((payload.len() as u32).to_le_bytes());
        entry.resize(64, 0);
        guest.write(node.ring + u64::from(self.tail % RING_ENTRIES) * 64, &entry);
        self.tail = self.tail.wrapping_add(1);
        set(guest, TAIL, u64::from(self.tail));
        self.serial
    }

    pub fn run(&mut self, guest: &Guest, commands: &[u32], cid: u32) -> Result<(), Rejected> {
        let serial = self.submit(guest, &bytes(commands), cid, KERNEL);
        let faulted = || register(guest, RECORD_HEAD) != register(guest, RECORD_TAIL);
        wait(|| guest.read64(NODES[0].fence) >= serial || faulted());
        if !faulted() {
            return Ok(());
        }
        let records = records(guest);
        command(guest, 6, &[u64::from(cid)]);
        // The reset leaves its own record.
        self::records(guest);
        Err(Rejected([records[0].words[2], records[0].words[3]]))
    }
}

fn register(guest: &Guest, register: u64) -> u64 {
    guest.read64(BAR + register)
}

fn set(guest: &Guest, register: u64, value: u64) {
    guest.write64(BAR + register, value);
}

fn command(guest: &Guest, op: u64, arguments: &[u64]) -> u64 {
    for (register, &value) in (ARGUMENTS..).step_by(8).zip(arguments) {
        set(guest, register, value);
    }
    set(guest, OPERATION, op);
    assert_eq!(register(guest, STATUS), 0, "operation {op} failed");
    register(guest, ARGUMENTS)
}

fn records(guest: &Guest) -> Vec<Record> {
    let (mut head, tail) = (
        register(guest, RECORD_HEAD) as u32,
        register(guest, RECORD_TAIL) as u32,
    );
    let mut records = Vec::new();
    while head != tail {
        let at = NODES[0].records + u64::from(head % RECORD_ENTRIES) * 32;
        let data = guest.read(at, 32);
        let words = crate::guest::words(&data[8..]);
        records.push(Record {
            serial: u64::from_le_bytes(data[..8].try_into().unwrap()),
            words: words.try_into().unwrap(),
        });
        head = head.wrapping_add(1);
    }
    set(guest, RECORD_HEAD, u64::from(head));
    records
}

/// The negotiated extension; while it lives, the guest's commands go
/// through its first channel.
pub struct Extension<'a> {
    pub guest: &'a Guest,
}

impl Drop for Extension<'_> {
    fn drop(&mut self) {
        self.guest.ring.borrow_mut().take();
    }
}

impl<'a> Extension<'a> {
    pub fn negotiate(guest: &'a Guest) -> Self {
        let slot = guest.slot();
        for (offset, value) in [
            (0x14, BAR as u32),
            (0x20, 12),
            (0x24, (SEGMENT >> 32) as u32),
        ] {
            guest.pci_write(slot, offset, value);
        }
        assert_eq!(register(guest, 0), MAGIC);
        assert_eq!(register(guest, 24), NODES.len() as u64);
        for (bank, node) in (0..).step_by(NODE_STRIDE as usize).zip(&NODES) {
            for (register, value) in [
                (RING, node.ring),
                (RING + 8, u64::from(RING_ENTRIES)),
                (160, node.fence),
                (168, node.records),
                (176, u64::from(RECORD_ENTRIES)),
            ] {
                set(guest, bank + register, value);
            }
        }
        let baselines = [0, NODE_STRIDE].map(|bank| register(guest, bank + SUBMITTED));
        command(guest, 1, &[VERSION, baselines[0], baselines[1], 0]);
        assert_eq!(register(guest, 48), 1, "the extension is negotiated");
        command(guest, 2, &[0, 0, 0]);
        command(guest, 2, &[1, 1, 0]);
        Self::resume(guest)
    }

    pub fn resume(guest: &'a Guest) -> Self {
        *guest.ring.borrow_mut() = Some(Channel::of(guest));
        Self { guest }
    }

    pub fn get(&self, register: u64) -> u64 {
        self::register(self.guest, register)
    }

    pub fn set(&self, register: u64, value: u64) {
        self::set(self.guest, register, value);
    }

    pub fn command(&self, op: u64, arguments: &[u64]) -> u64 {
        command(self.guest, op, arguments)
    }

    /// Preempts node 0 with request `id`: the last serial completed, after
    /// which the packets it returned are resubmitted with new serials.
    pub fn preempt(&self, id: u64) -> u64 {
        self.command(5, &[id]);
        let mut completed = None;
        wait(|| {
            completed = self
                .records()
                .iter()
                .find(|r| r.words[3] == 2 && u64::from(r.words[4]) == id)
                .map(|r| r.serial);
            completed.is_some()
        });
        completed.unwrap()
    }

    /// Flag 1 marks a paging packet.
    pub fn submit(&self, payload: &[u8], cid: u32, flags: u32) -> u64 {
        self.submit_as(payload, cid, flags | KERNEL)
    }

    pub fn submit_user(&self, payload: &[u8], cid: u32) -> u64 {
        self.submit_as(payload, cid, 0)
    }

    fn submit_as(&self, payload: &[u8], cid: u32, flags: u32) -> u64 {
        let mut ring = self.guest.ring.borrow_mut();
        ring.as_mut()
            .unwrap()
            .submit(self.guest, payload, cid, flags)
    }

    pub fn done(&self, serial: u64) {
        wait(|| self.fence() >= serial);
        assert_eq!(self.get(COMPLETED), self.fence());
    }

    pub fn execute(&self, commands: &[u32]) {
        self.done(self.submit(&bytes(commands), 0, 0));
    }

    pub fn page(&self, packet: &[u8]) {
        self.done(self.submit(packet, 0, 1));
    }

    pub fn fence(&self) -> u64 {
        self.guest.read64(NODES[0].fence)
    }

    pub fn serial(&self) -> u64 {
        self.guest.ring.borrow().as_ref().unwrap().serial
    }

    pub fn records(&self) -> Vec<Record> {
        records(self.guest)
    }

    pub fn set_mode(&self, source: usize, mode: u64, pitch: u64) {
        const TABLE: u64 = 0x36_0000;
        let mut entries = [(0, 0); 16];
        entries[source] = (mode, pitch);
        let table: Vec<u8> = entries
            .iter()
            .flat_map(|&(mode, pitch)| [mode, pitch])
            .flat_map(u64::to_le_bytes)
            .collect();
        self.guest.write(TABLE, &table);
        self.command(13, &[TABLE, 1 << source, 0, 0]);
    }
}
