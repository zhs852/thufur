use crate::device::{
    pci::{self, Bar, Context, Dma, Identity, PciDevice, Vendor},
    reply,
    storage::ata::{self, Drive, Regions, Registers, Transfer},
    storage::scsi,
    storage::worker::Worker,
    system::piix::Space,
    value,
};
use crate::{
    Error, Result,
    bus::Device,
    irq::Line,
    memory::GuestAddress,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, Weak};

pub const PORTS: [u64; 2] = [0x1f0, 0x170];
pub const PORTS_SIZE: u64 = 8;
pub const CONTROL: [u64; 2] = [0x3f6, 0x376];
const BUS_MASTER_SIZE: u64 = 16;
const SECTOR: usize = 512;
/// The most bytes of an ATAPI READ a channel holds for PIO at once: more
/// than the largest DRQ block, so one more part always covers the next.
/// The drive reads the rest as the guest takes it, as one READ (12) may ask
/// for the whole disc.
const PACKET_PART: usize = 128 << 10;

const STATUS_ERR: u8 = ata::STATUS_ERR;
const STATUS_DRQ: u8 = 1 << 3;
const STATUS_READY: u8 = ata::STATUS_DRDY | ata::STATUS_DSC;
const CONTROL_NIEN: u8 = 1 << 1;
const CONTROL_SRST: u8 = 1 << 2;
const CONTROL_HOB: u8 = 1 << 7;
const SELECT_LBA: u8 = 1 << 6;
const ERROR_ABORTED: u8 = 1 << 2;

const BM_START: u8 = 1 << 0;
const BM_READ: u8 = 1 << 3;
const BM_ACTIVE: u8 = 1 << 0;
const BM_ERROR: u8 = 1 << 1;
const BM_INTERRUPT: u8 = 1 << 2;
/// The drive-capable bits the guest keeps.
const BM_KEPT: u8 = 0x60;

const REASON_COMMAND: u8 = 1;
const REASON_IO: u8 = 2;

/// The sectors a CHS address counts on, as the identify data reports.
const HEADS: u64 = 16;
const SECTORS: u64 = 63;
const MAX_MULTIPLE: u16 = 16;

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
enum Pio {
    #[default]
    None,
    Read {
        block: usize,
    },
    Write {
        block: usize,
        registers: Registers,
    },
    Packet {
        dma: bool,
    },
    /// ATAPI data, in DRQ blocks of at most `limit` bytes, which the buffer
    /// holds from the current block's start, and the READ for what it does
    /// not hold yet.
    PacketData {
        limit: usize,
        left: usize,
        rest: Option<[u8; 12]>,
    },
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Channel {
    feature: [u8; 2],
    count: [u8; 2],
    sector: [u8; 2],
    cylinder_low: [u8; 2],
    cylinder_high: [u8; 2],
    select: u8,
    status: u8,
    error: u8,
    control: u8,
    multiple: u16,
    buffer: Vec<u8>,
    position: usize,
    pio: Pio,
    dma: Option<(Registers, [u8; 16])>,
    interrupt: bool,
    bm_command: u8,
    bm_status: u8,
    bm_table: u32,
    /// A DMA command runs on the channel's thread; saves wait for it.
    #[serde(skip)]
    running: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    channels: [Channel; 2],
    optical: [[Option<scsi::State>; 2]; 2],
    vendor: Space,
}

pub struct Options {
    pub drives: [[Option<Drive>; 2]; 2],
    pub lines: [Box<dyn Line>; 2],
}

pub struct Ide {
    this: Weak<Self>,
    memory: Dma,
    drives: [[Option<Drive>; 2]; 2],
    lines: [Box<dyn Line>; 2],
    workers: [Worker; 2],
    state: Mutex<State>,
}

struct Buffer<'a> {
    data: &'a mut Vec<u8>,
    position: usize,
    room: usize,
}

fn execute(
    drive: &Drive,
    registers: &Registers,
    packet: &[u8; 16],
    data: &mut Vec<u8>,
) -> ata::Completion {
    let mut buffer = Buffer {
        data,
        position: 0,
        room: usize::MAX,
    };
    drive.execute(registers, packet, &mut buffer)
}

fn packet_part(
    drive: &Drive,
    packet: &[u8; 16],
    data: &mut Vec<u8>,
) -> (ata::Completion, Option<([u8; 12], usize)>) {
    let registers = Registers {
        command: 0xa0,
        ..Registers::default()
    };
    let start = data.len();
    let room = start + PACKET_PART;
    let completion = drive.execute(
        &registers,
        packet,
        &mut Buffer {
            data,
            position: 0,
            room,
        },
    );
    if data.len() < room {
        return (completion, None);
    }
    // The full buffer stopped the READ, which goes on from there.
    let going = ata::Completion {
        status: STATUS_READY,
        error: 0,
        count: 0,
    };
    (going, scsi::rest_of_read(&packet[..12], data.len() - start))
}

impl Transfer for Buffer<'_> {
    fn write_guest(&mut self, data: &[u8]) -> bool {
        self.data.extend_from_slice(data);
        self.data.len() < self.room
    }

    fn read_guest(&mut self, data: &mut [u8]) -> bool {
        let end = self.position + data.len();
        match self.data.get(self.position..end) {
            Some(bytes) => {
                data.copy_from_slice(bytes);
                self.position = end;
                true
            }
            None => false,
        }
    }
}

struct Table<'a> {
    memory: &'a Dma,
    next: Option<u64>,
    region: (u64, usize),
}

impl Table<'_> {
    fn advance(&mut self) -> bool {
        while self.region.1 == 0 {
            let Some(next) = self.next else {
                return false;
            };
            let mut entry = [0u8; 8];
            if self
                .memory
                .read_slice(&mut entry, GuestAddress(next))
                .is_err()
            {
                return false;
            }
            let address = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            let bytes = u16::from_le_bytes(entry[4..6].try_into().unwrap());
            let last = entry[7] & 0x80 != 0;
            self.region = (
                u64::from(address & !1),
                match bytes & !1 {
                    0 => 0x1_0000,
                    bytes => usize::from(bytes),
                },
            );
            self.next = (!last).then_some(next + 8);
        }
        true
    }
}

impl Regions for Table<'_> {
    fn walk(
        &mut self,
        len: usize,
        mut each: impl FnMut(&Dma, GuestAddress, usize, usize) -> bool,
    ) -> bool {
        let memory = self.memory;
        let mut done = 0;
        while done < len {
            if !self.advance() {
                return false;
            }
            let count = self.region.1.min(len - done);
            if !each(memory, GuestAddress(self.region.0), done, count) {
                return false;
            }
            self.region.0 += count as u64;
            self.region.1 -= count;
            done += count;
        }
        true
    }
}

impl Channel {
    fn selected(&self) -> usize {
        usize::from(self.select >> 4 & 1)
    }

    fn interrupts(&self) -> bool {
        self.control & CONTROL_NIEN == 0
    }

    /// Latches a task-file write, keeping the previous byte for LBA48.
    fn latch(register: &mut [u8; 2], value: u8) {
        *register = [value, register[0]];
    }

    fn lba48(&self) -> u64 {
        u64::from_le_bytes([
            self.sector[0],
            self.cylinder_low[0],
            self.cylinder_high[0],
            self.sector[1],
            self.cylinder_low[1],
            self.cylinder_high[1],
            0,
            0,
        ])
    }

    fn lba28(&self) -> u64 {
        let high = u64::from(self.select & 0xf);
        let cylinder = u64::from(self.cylinder_high[0]) << 8 | u64::from(self.cylinder_low[0]);
        if self.select & SELECT_LBA != 0 {
            high << 24 | cylinder << 8 | u64::from(self.sector[0])
        } else {
            (cylinder * HEADS + high) * SECTORS + u64::from(self.sector[0]).saturating_sub(1)
        }
    }

    fn registers(&self, command: u8, wide: bool) -> Registers {
        if wide {
            Registers {
                command,
                features: u16::from_le_bytes(self.feature),
                count: u16::from_le_bytes(self.count),
                lba: self.lba48(),
                device: self.select,
            }
        } else {
            let lba = self.lba28();
            Registers {
                command,
                features: self.feature[0].into(),
                count: self.count[0].into(),
                lba: lba & 0xff_ffff,
                device: self.select & 0xf0 | (lba >> 24 & 0xf) as u8,
            }
        }
    }

    fn set_signature(&mut self, signature: u32) {
        self.count = [signature as u8; 2];
        self.sector = [(signature >> 8) as u8; 2];
        self.cylinder_low = [(signature >> 16) as u8; 2];
        self.cylinder_high = [(signature >> 24) as u8; 2];
    }

    fn fail(&mut self) {
        self.status = STATUS_READY | STATUS_ERR;
        self.error = ERROR_ABORTED;
        self.pio = Pio::None;
    }
}

impl Ide {
    fn drive(&self, index: usize, channel: &Channel) -> Option<&Drive> {
        self.drives[index][channel.selected()].as_ref()
    }

    fn update(&self, index: usize, channel: &Channel) {
        self.lines[index].set(channel.interrupt && channel.interrupts());
    }

    fn raise(&self, index: usize, channel: &mut Channel) {
        channel.interrupt = true;
        self.update(index, channel);
    }

    fn start_read(&self, index: usize, channel: &mut Channel, registers: Registers, block: usize) {
        let Some(drive) = self.drive(index, channel) else {
            return channel.fail();
        };
        let mut data = Vec::new();
        let completion = execute(drive, &registers, &[0; 16], &mut data);
        if completion.status & STATUS_ERR != 0 {
            return self.finish(index, channel, completion);
        }
        channel.buffer = data;
        channel.position = 0;
        channel.pio = Pio::Read { block };
        channel.status = STATUS_READY | STATUS_DRQ;
        self.raise(index, channel);
    }

    fn start_write(
        &self,
        channel: &mut Channel,
        registers: Registers,
        sectors: usize,
        block: usize,
    ) {
        channel.buffer = vec![0; sectors * SECTOR];
        channel.position = 0;
        channel.pio = Pio::Write { block, registers };
        channel.status = STATUS_READY | STATUS_DRQ;
    }

    fn sectors(registers: &Registers, wide: bool) -> usize {
        match (wide, registers.count) {
            (true, 0) => 0x1_0000,
            (false, count) if count & 0xff == 0 => 0x100,
            (_, count) => usize::from(count),
        }
    }

    fn finish(&self, index: usize, channel: &mut Channel, completion: ata::Completion) {
        channel.status = completion.status;
        channel.error = completion.error;
        channel.pio = Pio::None;
        self.raise(index, channel);
    }

    fn run_plain(&self, index: usize, channel: &mut Channel, command: u8) {
        let Some(drive) = self.drive(index, channel) else {
            return channel.fail();
        };
        let registers = channel.registers(command, false);
        let completion = execute(drive, &registers, &[0; 16], &mut Vec::new());
        self.finish(index, channel, completion);
    }

    fn command(&self, index: usize, channel: &mut Channel, command: u8) {
        let Some(drive) = self.drive(index, channel) else {
            return;
        };
        let optical = matches!(drive, Drive::Optical(_));
        channel.error = 0;
        channel.interrupt = false;
        self.update(index, channel);
        let multiple = usize::from(channel.multiple.max(1)) * SECTOR;
        match command {
            0xec if optical => {
                channel.set_signature(drive.signature());
                channel.fail();
                self.raise(index, channel);
            }
            0xec | 0xa1 => {
                let registers = channel.registers(command, false);
                self.start_read(index, channel, registers, SECTOR);
            }
            0xa0 if optical => {
                channel.count = [REASON_COMMAND; 2];
                channel.buffer = vec![0; 12];
                channel.position = 0;
                channel.pio = Pio::Packet {
                    dma: channel.feature[0] & 1 != 0,
                };
                channel.status = STATUS_READY | STATUS_DRQ;
            }
            0x08 if optical => {
                channel.set_signature(drive.signature());
                channel.status = 0;
                channel.error = 1;
                channel.pio = Pio::None;
            }
            // READ SECTORS and READ MULTIPLE, with their 48-bit forms.
            0x20 | 0x21 | 0xc4 | 0x24 | 0x29 if !optical => {
                let wide = matches!(command, 0x24 | 0x29);
                let block = if matches!(command, 0xc4 | 0x29) {
                    multiple
                } else {
                    SECTOR
                };
                let registers = channel.registers(if wide { 0x25 } else { 0xc8 }, wide);
                self.start_read(index, channel, registers, block);
            }
            // WRITE SECTORS and WRITE MULTIPLE, likewise.
            0x30 | 0x31 | 0xc5 | 0x34 | 0x39 if !optical => {
                let wide = matches!(command, 0x34 | 0x39);
                let block = if matches!(command, 0xc5 | 0x39) {
                    multiple
                } else {
                    SECTOR
                };
                let registers = channel.registers(if wide { 0x35 } else { 0xca }, wide);
                let sectors = Self::sectors(&registers, wide);
                self.start_write(channel, registers, sectors, block);
            }
            0xc8 | 0xca | 0x25 | 0x35 if !optical => {
                let registers = channel.registers(command, matches!(command, 0x25 | 0x35));
                channel.dma = Some((registers, [0; 16]));
                channel.status = STATUS_READY | STATUS_DRQ;
                self.run_dma(index, channel);
            }
            0xc6 if !optical => {
                let count = u16::from(channel.count[0]);
                if count <= MAX_MULTIPLE && (count == 0 || count.is_power_of_two()) {
                    channel.multiple = count;
                    channel.status = STATUS_READY;
                    self.raise(index, channel);
                } else {
                    channel.fail();
                    self.raise(index, channel);
                }
            }
            // Execute device diagnostic.
            0x90 => {
                channel.set_signature(drive.signature());
                channel.status = if optical { 0 } else { STATUS_READY };
                channel.error = 1;
                self.raise(index, channel);
            }
            // Recalibrate, seek and initialize parameters.
            0x10..=0x1f | 0x70..=0x7f | 0x91 if !optical => {
                channel.status = STATUS_READY;
                self.raise(index, channel);
            }
            0x40..=0x42 | 0xda | 0xe0..=0xe7 | 0xea | 0xed | 0xef | 0x06 => {
                self.run_plain(index, channel, command);
            }
            _ => {
                channel.fail();
                self.raise(index, channel);
            }
        }
    }

    fn packet(&self, index: usize, channel: &mut Channel, dma: bool) {
        let mut packet = [0u8; 16];
        packet[..12].copy_from_slice(&channel.buffer[..12]);
        let registers = Registers {
            command: 0xa0,
            ..Registers::default()
        };
        if dma {
            channel.dma = Some((registers, packet));
            channel.pio = Pio::None;
            channel.status = STATUS_READY | STATUS_DRQ;
            return self.run_dma(index, channel);
        }
        let Some(drive) = self.drive(index, channel) else {
            return channel.fail();
        };
        let mut data = Vec::new();
        let (completion, rest) = packet_part(drive, &packet, &mut data);
        channel.position = 0;
        channel.buffer = data;
        let left = channel.buffer.len() + rest.map_or(0, |(_, bytes)| bytes);
        if completion.status & STATUS_ERR != 0 || left == 0 {
            channel.count = [REASON_COMMAND | REASON_IO; 2];
            return self.finish(index, channel, completion);
        }
        let limit = match u16::from_le_bytes([channel.cylinder_low[0], channel.cylinder_high[0]]) {
            0 | 0xffff => 0xfffe,
            limit => usize::from(limit & !1),
        };
        let rest = rest.map(|(cdb, _)| cdb);
        channel.pio = Pio::PacketData { limit, left, rest };
        self.packet_chunk(index, channel);
    }

    fn packet_chunk(&self, index: usize, channel: &mut Channel) {
        let Pio::PacketData { limit, left, .. } = channel.pio else {
            return;
        };
        let chunk = left.min(limit);
        channel.cylinder_low = [chunk as u8; 2];
        channel.cylinder_high = [(chunk >> 8) as u8; 2];
        channel.count = [REASON_IO; 2];
        channel.status = STATUS_READY | STATUS_DRQ;
        self.raise(index, channel);
    }

    fn run_dma(&self, index: usize, channel: &mut Channel) {
        if channel.bm_command & BM_START == 0 || channel.dma.is_none() || channel.running {
            return;
        }
        channel.running = true;
        let this = self.this.clone();
        self.workers[index].run(move || {
            if let Some(ide) = this.upgrade() {
                ide.serve(index);
            }
        });
    }

    fn serve(&self, index: usize) {
        let (registers, packet, table, select) = {
            let state = self.state.lock().unwrap();
            let channel = &state.channels[index];
            let Some((registers, packet)) = channel.dma else {
                return;
            };
            (registers, packet, channel.bm_table, channel.selected())
        };
        let mut transfer = Table {
            memory: &self.memory,
            next: Some(u64::from(table)),
            region: (0, 0),
        };
        let completion = match &self.drives[index][select] {
            Some(drive) => drive.execute(&registers, &packet, &mut transfer),
            None => ata::Completion {
                status: STATUS_READY | STATUS_ERR,
                error: ERROR_ABORTED,
                count: 0,
            },
        };
        let mut state = self.state.lock().unwrap();
        let channel = &mut state.channels[index];
        channel.running = false;
        channel.dma = None;
        if registers.command == 0xa0 {
            channel.count = [REASON_COMMAND | REASON_IO; 2];
        }
        channel.bm_status &= !BM_ACTIVE;
        channel.bm_status |= BM_INTERRUPT;
        if completion.status & STATUS_ERR != 0 {
            channel.bm_status |= BM_ERROR;
        }
        self.finish(index, channel, completion);
    }

    fn block_done(&self, index: usize, channel: &mut Channel) {
        match channel.pio {
            Pio::Read { block } => {
                if channel.position >= channel.buffer.len() {
                    channel.pio = Pio::None;
                    channel.status = STATUS_READY;
                    channel.buffer = Vec::new();
                } else if channel.position.is_multiple_of(block) {
                    self.raise(index, channel);
                }
            }
            Pio::Write { block, registers } => {
                if channel.position >= channel.buffer.len() {
                    let Some(drive) = self.drive(index, channel) else {
                        return channel.fail();
                    };
                    let mut data = std::mem::take(&mut channel.buffer);
                    let completion = execute(drive, &registers, &[0; 16], &mut data);
                    self.finish(index, channel, completion);
                } else if channel.position.is_multiple_of(block) {
                    self.raise(index, channel);
                }
            }
            Pio::Packet { dma } => {
                if channel.position >= 12 {
                    self.packet(index, channel, dma);
                }
            }
            Pio::PacketData {
                limit,
                left,
                mut rest,
            } => {
                let chunk = left.min(limit);
                if channel.position < chunk {
                    return;
                }
                channel.buffer.drain(..chunk.min(channel.buffer.len()));
                channel.position -= chunk;
                let left = left - chunk;
                if left == 0 {
                    channel.pio = Pio::None;
                    channel.status = STATUS_READY;
                    channel.count = [REASON_COMMAND | REASON_IO; 2];
                    channel.buffer = Vec::new();
                    return self.raise(index, channel);
                }
                if channel.buffer.len() < left.min(limit)
                    && let Some(cdb) = rest
                {
                    let Some(drive) = self.drive(index, channel) else {
                        return channel.fail();
                    };
                    let mut packet = [0; 16];
                    packet[..12].copy_from_slice(&cdb);
                    let (completion, next) = packet_part(drive, &packet, &mut channel.buffer);
                    if completion.status & STATUS_ERR != 0 {
                        channel.count = [REASON_COMMAND | REASON_IO; 2];
                        return self.finish(index, channel, completion);
                    }
                    rest = next.map(|(cdb, _)| cdb);
                }
                channel.pio = Pio::PacketData { limit, left, rest };
                self.packet_chunk(index, channel);
            }
            Pio::None => {}
        }
    }

    fn read_data(&self, index: usize, channel: &mut Channel, data: &mut [u8]) {
        let readable = matches!(channel.pio, Pio::Read { .. } | Pio::PacketData { .. });
        if !readable {
            return data.fill(0);
        }
        for byte in data.iter_mut() {
            *byte = channel.buffer.get(channel.position).copied().unwrap_or(0);
            channel.position += 1;
        }
        self.block_done(index, channel);
    }

    fn write_data(&self, index: usize, channel: &mut Channel, data: &[u8]) {
        if !matches!(channel.pio, Pio::Write { .. } | Pio::Packet { .. }) {
            return;
        }
        for &byte in data {
            if let Some(slot) = channel.buffer.get_mut(channel.position) {
                *slot = byte;
            }
            channel.position += 1;
        }
        self.block_done(index, channel);
    }

    fn reset_channel(&self, index: usize, channel: &mut Channel) {
        channel.pio = Pio::None;
        channel.dma = None;
        channel.error = 1;
        channel.select &= 0xa0 | SELECT_LBA;
        match &self.drives[index][0] {
            Some(drive) => {
                channel.set_signature(drive.signature());
                channel.status = match drive {
                    Drive::Disk(_) | Drive::Removable(_) => STATUS_READY,
                    Drive::Optical(_) => 0,
                };
            }
            None => channel.status = 0,
        }
    }

    pub fn flush(&self) -> std::io::Result<()> {
        self.workers.iter().for_each(Worker::drain);
        self.drives
            .iter()
            .flatten()
            .flatten()
            .try_for_each(Drive::flush)
    }

    pub fn snapshot(&self, name: &str) -> std::io::Result<()> {
        ata::snapshot(self.drives.iter().flatten().flatten(), name)
    }

    pub fn cdrom(&self) -> Option<&scsi::Cdrom> {
        self.drives
            .iter()
            .flatten()
            .flatten()
            .find_map(Drive::cdrom)
    }

    pub fn removable(&self) -> Option<&ata::Removable> {
        self.drives
            .iter()
            .flatten()
            .flatten()
            .find_map(Drive::removable)
    }
}

pub struct Ports(pub Arc<Ide>, pub usize);

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.0.state.lock().unwrap();
        let channel = &mut state.channels[self.1];
        if offset == 0 {
            return self.0.read_data(self.1, channel, data);
        }
        let hob = usize::from(channel.control & CONTROL_HOB != 0);
        let present = self.0.drive(self.1, channel).is_some();
        let value = match offset {
            1 if present => channel.error,
            2 if present => channel.count[hob],
            3 if present => channel.sector[hob],
            4 if present => channel.cylinder_low[hob],
            5 if present => channel.cylinder_high[hob],
            6 => channel.select,
            7 if present => {
                channel.interrupt = false;
                self.0.update(self.1, channel);
                channel.status
            }
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        let channel = &mut state.channels[self.1];
        if offset == 0 {
            return self.0.write_data(self.1, channel, data);
        }
        let value = data[0];
        channel.control &= !CONTROL_HOB;
        match offset {
            1 => Channel::latch(&mut channel.feature, value),
            2 => Channel::latch(&mut channel.count, value),
            3 => Channel::latch(&mut channel.sector, value),
            4 => Channel::latch(&mut channel.cylinder_low, value),
            5 => Channel::latch(&mut channel.cylinder_high, value),
            6 => channel.select = value,
            _ => self.0.command(self.1, channel, value),
        }
    }
}

pub struct ControlPort(pub Arc<Ide>, pub usize);

impl Device for ControlPort {
    fn read(&self, _: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        let channel = &state.channels[self.1];
        let present = self.0.drive(self.1, channel).is_some();
        reply(data, if present { channel.status.into() } else { 0 });
    }

    fn write(&self, _: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        let channel = &mut state.channels[self.1];
        let was = channel.control;
        channel.control = data[0];
        if was & CONTROL_SRST != 0 && data[0] & CONTROL_SRST == 0 {
            self.0.reset_channel(self.1, channel);
        }
        self.0.update(self.1, channel);
    }
}

struct BusMaster(Arc<Ide>);

impl Device for BusMaster {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        let channel = &state.channels[usize::from(offset >= 8)];
        let value = match offset & 7 {
            0 => u64::from(channel.bm_command),
            2 => channel.bm_status.into(),
            at @ 4..=7 => u64::from(channel.bm_table) >> (8 * (at - 4)),
            _ => 0,
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        let index = usize::from(offset >= 8);
        let channel = &mut state.channels[index];
        match offset & 7 {
            0 => {
                let was = channel.bm_command;
                channel.bm_command = data[0] & (BM_START | BM_READ);
                if channel.bm_command & BM_START != 0 && was & BM_START == 0 {
                    channel.bm_status |= BM_ACTIVE;
                    self.0.run_dma(index, channel);
                } else if channel.bm_command & BM_START == 0 {
                    channel.bm_status &= !BM_ACTIVE;
                }
            }
            2 => {
                let value = data[0];
                let cleared = value & (BM_ERROR | BM_INTERRUPT);
                channel.bm_status = channel.bm_status & !(cleared | BM_KEPT) | value & BM_KEPT;
            }
            at @ 4..=7 => {
                let shift = 8 * (at - 4);
                let mask = (u64::MAX >> (64 - 8 * data.len())) as u32;
                let value = value(data) as u32;
                let table = &mut channel.bm_table;
                *table = *table & !(mask << shift) | value << shift;
                *table &= !3;
            }
            _ => {}
        }
    }
}

impl Vendor for Ide {
    fn read_vendor(&self, offset: u16) -> u32 {
        self.state.lock().unwrap().vendor.dword(offset)
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        let mut state = self.state.lock().unwrap();
        state.vendor.write(offset, value, mask);
    }
}

impl PciDevice for Ide {
    type Options = Options;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x7010,
        revision: 0,
        class: 0x01_0180,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };
    const PIN: u8 = 0;

    fn build(context: Context, options: Options) -> Result<Arc<Self>> {
        let worker = |index: usize| {
            Worker::new(&format!("ide{index}"))
                .map_err(|e| Error::Config(format!("starting the disk thread: {e}")))
        };
        let workers = [worker(0)?, worker(1)?];
        let mut state = State::default();
        for channel in &mut state.channels {
            channel.status = STATUS_READY;
        }
        let ide = Arc::new_cyclic(|this| Self {
            this: this.clone(),
            memory: context.dma,
            drives: options.drives,
            lines: options.lines,
            workers,
            state: Mutex::new(state),
        });
        {
            let mut state = ide.state.lock().unwrap();
            for index in 0..2 {
                ide.reset_channel(index, &mut state.channels[index]);
            }
        }
        Ok(ide)
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(
            4,
            Bar::Io(BUS_MASTER_SIZE),
            Arc::new(BusMaster(Arc::clone(self))),
        )])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }
}

impl Snapshot for Ide {
    type State = State;

    fn save(&self) -> State {
        self.workers.iter().for_each(Worker::drain);
        let mut state = self.state.lock().unwrap().clone();
        for (drives, saved) in self.drives.iter().zip(&mut state.optical) {
            for (drive, saved) in drives.iter().zip(saved) {
                *saved = ata::save(drive.as_ref());
            }
        }
        state
    }

    fn restore(&self, saved: State) -> Result<()> {
        for (drives, optical) in self.drives.iter().zip(&saved.optical) {
            for (drive, optical) in drives.iter().zip(optical) {
                ata::restore(drive.as_ref(), optical.clone())?;
            }
        }
        let mut state = self.state.lock().unwrap();
        *state = saved;
        for index in 0..2 {
            self.update(index, &state.channels[index]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{block::Block, clock::Clock, device::pci::Link};

    struct Quiet;

    impl Line for Quiet {
        fn set(&self, _: bool) {}
    }

    struct Disc(u64);

    impl Block for Disc {
        fn size(&self) -> u64 {
            self.0 * 2048
        }
        fn read_only(&self) -> bool {
            true
        }
        fn read(&self, offset: u64, data: &mut [u8]) -> std::io::Result<()> {
            for (at, byte) in (offset..).zip(data) {
                *byte = (at / 2048) as u8;
            }
            Ok(())
        }
        fn write(&self, _: u64, _: &[u8]) -> std::io::Result<()> {
            Err(std::io::ErrorKind::PermissionDenied.into())
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn controller(drive: Drive) -> Arc<Ide> {
        let ram = crate::memory::new(&[(0, 0x1000)]).unwrap();
        let link = Link::new(Box::new(Quiet), None);
        let context = Context {
            dma: Dma::new(ram, Arc::clone(&link)),
            link,
            clock: Arc::new(Clock::paused_at(0)),
            ram: None,
        };
        let options = Options {
            drives: [[Some(drive), None], [None, None]],
            lines: [Box::new(Quiet), Box::new(Quiet)],
        };
        Ide::build(context, options).unwrap()
    }

    #[test]
    fn media_status_distinguishes_a_read_only_disk_from_an_empty_drive() {
        let disk = ata::Removable::new(Some(Box::new(Disc(1))), "Disk", "1");
        let ports = Ports(controller(Drive::Removable(Box::new(disk))), 0);
        let check = |expected| {
            ports.write(7, &[0xec]);
            let mut id = [0; SECTOR];
            ports.read(0, &mut id);
            assert_eq!(id[127 * 2] & 3, 1);
            ports.write(7, &[0xda]);
            let mut byte = [0];
            ports.read(7, &mut byte);
            assert_ne!(byte[0] & STATUS_ERR, 0);
            ports.read(1, &mut byte);
            assert_eq!(byte[0], expected);
        };
        check(0x40);
        ports.write(7, &[0xed]);
        check(0x02);
    }

    #[test]
    fn a_pio_read_streams_through_the_data_port() {
        const BLOCKS: u32 = 300;
        const LIMIT: usize = 0x7ffe;
        let cdrom = scsi::Cdrom::new(Some(Box::new(Disc(400))));
        let ide = controller(Drive::Optical(ata::Optical::new(cdrom, "DVD", "1")));
        let ports = Ports(Arc::clone(&ide), 0);
        let status = || {
            let mut value = [0];
            ports.read(7, &mut value);
            value[0]
        };
        ports.write(4, &[LIMIT as u8]);
        ports.write(5, &[(LIMIT >> 8) as u8]);
        ports.write(7, &[0xa0]);
        let mut packet = [0xa8, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0];
        packet[6..10].copy_from_slice(&BLOCKS.to_be_bytes());
        for word in packet.chunks(2) {
            ports.write(0, word);
        }
        let mut data = Vec::new();
        while status() & STATUS_DRQ != 0 {
            let mut count = [0; 2];
            ports.read(4, &mut count[..1]);
            ports.read(5, &mut count[1..]);
            let count = usize::from(u16::from_le_bytes(count));
            assert!(count <= LIMIT);
            for _ in 0..count / 2 {
                let mut word = [0; 2];
                ports.read(0, &mut word);
                data.extend(word);
            }
            let held = ide.state.lock().unwrap().channels[0].buffer.len();
            assert!(held <= PACKET_PART + LIMIT);
        }
        assert_eq!(status() & STATUS_ERR, 0);
        assert_eq!(data.len(), BLOCKS as usize * 2048);
        let expected = (10..10 + BLOCKS).flat_map(|block| [block as u8; 2048]);
        assert!(data.into_iter().eq(expected));
    }
}
