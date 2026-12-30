//! 82077AA floppy controller (ports 0x3f0–0x3f5 and 0x3f7; 0x3f6 belongs to
//! IDE). A disk reads only at its own data rate and in a compatible drive, as
//! BIOS media sense expects.
use crate::{
    Error, Result,
    block::Block,
    bus::Device,
    device::{
        Platform, reply,
        system::dma::{Direction, Dma, Requester},
    },
    irq::Line,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use thufur_vmm_protocol::{FloppyDrive, FloppyMedia};

pub const BASE: u64 = 0x3f0;
pub const SIZE: u64 = 6;
/// The digital input register, and the configuration control register.
pub const DIR: u64 = 0x3f7;
pub const IRQ: u8 = 6;
const DMA_CHANNEL: usize = 2;
const SECTOR: usize = 512;
/// The sector size code of 512 bytes.
const SECTOR_CODE: u8 = 2;

const RQM: u8 = 0x80;
const DIO: u8 = 0x40;
const NDMA: u8 = 0x20;
const BUSY: u8 = 0x10;

const DOR_RESET: u8 = 0x04;
const DOR_DMA: u8 = 0x08;
const DSR_RESET: u8 = 0x80;

const ST0_INVALID: u8 = 0x80;
const ST0_ABNORMAL: u8 = 0x40;
const ST0_SEEK_END: u8 = 0x20;
const ST0_EQUIPMENT: u8 = 0x10;
const ST0_NOT_READY: u8 = 0x08;
/// Polling's answer for each drive after a reset.
const ST0_READY_CHANGE: u8 = 0xc0;

const ST1_END_OF_CYLINDER: u8 = 0x80;
const ST1_OVERRUN: u8 = 0x10;
const ST1_NO_DATA: u8 = 0x04;
const ST1_WRITE_PROTECTED: u8 = 0x02;
const ST1_MISSING_ADDRESS: u8 = 0x01;

const ST2_WRONG_CYLINDER: u8 = 0x10;
const ST2_BAD_CYLINDER: u8 = 0x02;

const ST3_WRITE_PROTECTED: u8 = 0x40;
const ST3_READY: u8 = 0x20;
const ST3_TRACK0: u8 = 0x10;
const ST3_TWO_SIDED: u8 = 0x08;

/// The command opcodes, in their low five bits.
const READ_DATA: u8 = 0x06;
const WRITE_DATA: u8 = 0x05;
const VERIFY: u8 = 0x16;
const READ_ID: u8 = 0x0a;
const FORMAT_TRACK: u8 = 0x0d;
const SPECIFY: u8 = 0x03;
const SENSE_DRIVE: u8 = 0x04;
const RECALIBRATE: u8 = 0x07;
const SENSE_INTERRUPT: u8 = 0x08;
const DUMP_REGISTERS: u8 = 0x0e;
const SEEK: u8 = 0x0f;
const VERSION: u8 = 0x10;
const PERPENDICULAR: u8 = 0x12;
const CONFIGURE: u8 = 0x13;
const LOCK: u8 = 0x14;

fn shape(opcode: u8) -> Option<(u8, usize)> {
    Some(match opcode & 0x1f {
        READ_DATA => (0xe0, 9),
        WRITE_DATA => (0xc0, 9),
        VERIFY => (0xe0, 9),
        READ_ID => (0x40, 2),
        FORMAT_TRACK => (0x40, 6),
        SPECIFY => (0, 3),
        SENSE_DRIVE => (0, 2),
        RECALIBRATE => (0, 2),
        SENSE_INTERRUPT | DUMP_REGISTERS | VERSION => (0, 1),
        // A relative seek sets the top bit, and its direction the next.
        SEEK => (0xc0, 3),
        PERPENDICULAR => (0, 2),
        CONFIGURE => (0, 4),
        LOCK => (0x80, 1),
        _ => return None,
    })
    .filter(|&(allowed, _)| opcode & 0xe0 & !allowed == 0)
}

fn dma(state: &State) -> bool {
    state.specify[1] & 1 == 0
}

fn rate(media: FloppyMedia, drive: FloppyDrive) -> u8 {
    const KBPS_500: u8 = 0;
    const KBPS_300: u8 = 1;
    const KBPS_250: u8 = 2;
    const MBPS_1: u8 = 3;
    match media {
        FloppyMedia::Dd525 if drive == FloppyDrive::Hd525 => KBPS_300,
        FloppyMedia::Dd525 | FloppyMedia::Dd35 => KBPS_250,
        FloppyMedia::Hd525 | FloppyMedia::Hd35 | FloppyMedia::Dmf35 => KBPS_500,
        FloppyMedia::Ed35 => MBPS_1,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Kind {
    Read,
    Write,
    Verify,
    Format,
}

#[derive(Clone, Deserialize, Serialize)]
struct Transfer {
    kind: Kind,
    drive: u8,
    head: u8,
    cylinder: u8,
    head_id: u8,
    sector: u8,
    size: u8,
    end: u8,
    multitrack: bool,
    sectors: u8,
    fill: u8,
    buffer: Vec<u8>,
    at: usize,
}

#[derive(Clone, Deserialize, Serialize)]
enum Phase {
    Command,
    Execution(Transfer),
    Result,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    dor: u8,
    tdr: u8,
    rate: u8,
    phase: Phase,
    command: Vec<u8>,
    result: Vec<u8>,
    read: usize,
    cylinder: u8,
    sense: Vec<(u8, u8)>,
    interrupt: bool,
    /// The disk change line, set from power-on and each change of disk
    /// until the head steps with a disk in.
    changed: bool,
    specify: [u8; 2],
    configure: u8,
    pretrack: u8,
    locked: bool,
    perpendicular: u8,
    end: u8,
}

struct Disk {
    image: Arc<dyn Block>,
    media: FloppyMedia,
}

/// Why a sector cannot be found: ST0's extra bits, ST1 and ST2.
type Fault = (u8, u8, u8);
type Found<T> = std::result::Result<T, Fault>;

pub struct Fdc {
    state: Mutex<State>,
    disk: Mutex<Option<Disk>>,
    drive: FloppyDrive,
    line: Box<dyn Line>,
    dma: Arc<Dma>,
}

impl Fdc {
    pub fn new(drive: FloppyDrive, line: Box<dyn Line>, dma: &Arc<Dma>) -> Arc<Self> {
        let fdc = Arc::new(Self {
            state: Mutex::new(State {
                dor: 0,
                tdr: 0,
                rate: 2,
                phase: Phase::Command,
                command: Vec::new(),
                result: Vec::new(),
                read: 0,
                cylinder: 0,
                sense: Vec::new(),
                interrupt: false,
                changed: true,
                specify: [0; 2],
                configure: 0x20,
                pretrack: 0,
                locked: false,
                perpendicular: 0,
                end: 0,
            }),
            disk: Mutex::new(None),
            drive,
            line,
            dma: Arc::clone(dma),
        });
        let requester: Arc<dyn Requester> = Arc::clone(&fdc) as _;
        dma.attach(DMA_CHANNEL, Arc::downgrade(&requester));
        fdc
    }

    pub fn cmos_type(drive: FloppyDrive) -> u8 {
        match drive {
            FloppyDrive::Dd525 => 1,
            FloppyDrive::Hd525 => 2,
            FloppyDrive::Hd35 => 4,
            FloppyDrive::Ed35 => 5,
        }
    }

    pub fn change(&self, image: Option<Box<dyn Block>>) -> Result<()> {
        let disk = image
            .map(|image| {
                let media = FloppyMedia::of_size(image.size())
                    .filter(|&media| self.drive.takes(media))
                    .ok_or_else(|| {
                        Error::Config(format!(
                            "a {} byte image is no disk for this floppy drive",
                            image.size()
                        ))
                    })?;
                Ok::<_, Error>(Disk {
                    image: Arc::from(image),
                    media,
                })
            })
            .transpose()?;
        *self.disk.lock().unwrap() = disk;
        self.state.lock().unwrap().changed = true;
        Ok(())
    }

    pub fn flush(&self) -> std::io::Result<()> {
        match &*self.disk.lock().unwrap() {
            Some(disk) => disk.image.flush(),
            None => Ok(()),
        }
    }

    fn update_line(&self, state: &State) {
        self.line.set(state.interrupt && state.dor & DOR_DMA != 0);
    }

    fn reset(&self, state: &mut State) {
        state.phase = Phase::Command;
        state.command.clear();
        (state.result, state.read) = (Vec::new(), 0);
        state.rate = 2;
        if !state.locked {
            (state.configure, state.pretrack) = (0x20, 0);
        }
        // With polling on, each drive reports a ready change.
        const POLLING_OFF: u8 = 0x10;
        state.sense = match state.configure & POLLING_OFF {
            0 => (0..4)
                .map(|drive| (ST0_READY_CHANGE | drive, state.cylinder))
                .collect(),
            _ => Vec::new(),
        };
        state.interrupt = !state.sense.is_empty();
    }

    fn status(&self, state: &State) -> u8 {
        if state.dor & DOR_RESET == 0 {
            return 0;
        }
        match &state.phase {
            Phase::Command if state.command.is_empty() => RQM,
            Phase::Command => RQM | BUSY,
            Phase::Result => RQM | DIO | BUSY,
            Phase::Execution(_) if dma(state) => BUSY,
            Phase::Execution(transfer) => {
                let direction = if transfer.kind == Kind::Read { DIO } else { 0 };
                RQM | NDMA | BUSY | direction
            }
        }
    }

    fn finish(&self, state: &mut State, result: Vec<u8>, interrupt: bool) {
        state.phase = Phase::Result;
        (state.result, state.read) = (result, 0);
        if interrupt {
            state.interrupt = true;
        }
    }

    fn write_data(&self, state: &mut State, byte: u8) {
        let fifo = !dma(state);
        if let Phase::Execution(transfer) = &mut state.phase {
            if fifo && matches!(transfer.kind, Kind::Write | Kind::Format) {
                transfer.buffer.push(byte);
                let needed = match transfer.kind {
                    Kind::Format => 4 * usize::from(transfer.sectors),
                    _ => SECTOR,
                };
                if transfer.buffer.len() == needed {
                    let transfer = transfer.clone();
                    self.proceed(state, transfer);
                }
            }
            return;
        }
        if !matches!(state.phase, Phase::Command) {
            return;
        }
        if state.command.is_empty() {
            // A new command takes the interrupt down.
            state.interrupt = false;
            if shape(byte).is_none() {
                return self.finish(state, vec![ST0_INVALID], false);
            }
        }
        state.command.push(byte);
        let (_, length) = shape(state.command[0]).unwrap();
        if state.command.len() == length {
            let command = std::mem::take(&mut state.command);
            self.execute(state, &command);
        }
    }

    fn read_data(&self, state: &mut State) -> u8 {
        let fifo = !dma(state);
        match &mut state.phase {
            Phase::Result => {
                state.interrupt = false;
                let byte = state.result[state.read];
                state.read += 1;
                if state.read == state.result.len() {
                    state.phase = Phase::Command;
                }
                byte
            }
            Phase::Execution(transfer) if fifo && transfer.kind == Kind::Read => {
                let byte = transfer.buffer[transfer.at];
                transfer.at += 1;
                if transfer.at == transfer.buffer.len() {
                    let transfer = transfer.clone();
                    self.proceed(state, transfer);
                }
                byte
            }
            Phase::Command | Phase::Execution(_) => 0,
        }
    }

    fn execute(&self, state: &mut State, command: &[u8]) {
        let opcode = command[0];
        let drive = command.get(1).map_or(0, |select| select & 3);
        let head = command.get(1).map_or(0, |select| select >> 2 & 1);
        match opcode & 0x1f {
            READ_DATA | WRITE_DATA | VERIFY => {
                let kind = match opcode & 0x1f {
                    READ_DATA => Kind::Read,
                    WRITE_DATA => Kind::Write,
                    _ => Kind::Verify,
                };
                state.end = command[6];
                let transfer = Transfer {
                    kind,
                    drive,
                    head,
                    cylinder: command[2],
                    head_id: command[3],
                    sector: command[4],
                    size: command[5],
                    end: command[6],
                    multitrack: opcode & 0x80 != 0,
                    sectors: 0,
                    fill: 0,
                    buffer: Vec::new(),
                    at: 0,
                };
                self.start(state, transfer);
            }
            FORMAT_TRACK => {
                let transfer = Transfer {
                    kind: Kind::Format,
                    drive,
                    head,
                    cylinder: state.cylinder,
                    head_id: head,
                    sector: 1,
                    size: command[2],
                    end: command[3],
                    multitrack: false,
                    sectors: command[3],
                    fill: command[5],
                    buffer: Vec::new(),
                    at: 0,
                };
                self.start(state, transfer);
            }
            READ_ID => {
                let disk = self.disk.lock().unwrap();
                let st0 = head << 2 | drive;
                let result = match self.track(state, drive, disk.as_ref()) {
                    Ok(_) => vec![st0, 0, 0, state.cylinder, head, 1, SECTOR_CODE],
                    Err((extra, st1, st2)) => {
                        let st0 = st0 | ST0_ABNORMAL | extra;
                        vec![st0, st1, st2, state.cylinder, head, 1, SECTOR_CODE]
                    }
                };
                self.finish(state, result, true);
            }
            SPECIFY => state.specify = [command[1], command[2]],
            SENSE_DRIVE => {
                let disk = self.disk.lock().unwrap();
                let mut st3 = command[1] & 7 | ST3_READY | ST3_TWO_SIDED;
                if drive == 0 && state.cylinder == 0 {
                    st3 |= ST3_TRACK0;
                }
                if disk.as_ref().is_some_and(|disk| disk.image.read_only()) {
                    st3 |= ST3_WRITE_PROTECTED;
                }
                self.finish(state, vec![st3], false);
            }
            RECALIBRATE => self.seek(state, drive, 0),
            SEEK => {
                let target = match opcode & 0x80 {
                    0 => command[2],
                    // A relative seek steps outward or inward.
                    _ if opcode & 0x40 != 0 => state.cylinder.saturating_add(command[2]),
                    _ => state.cylinder.saturating_sub(command[2]),
                };
                self.seek(state, drive, target);
            }
            SENSE_INTERRUPT => {
                let result = match state.sense.is_empty() {
                    true => vec![ST0_INVALID],
                    false => {
                        let (st0, cylinder) = state.sense.remove(0);
                        vec![st0, cylinder]
                    }
                };
                state.interrupt = false;
                self.finish(state, result, false);
            }
            DUMP_REGISTERS => {
                let lock = u8::from(state.locked) << 7;
                let result = vec![
                    state.cylinder,
                    0,
                    0,
                    0,
                    state.specify[0],
                    state.specify[1],
                    state.end,
                    lock | state.perpendicular & 0x7f,
                    state.configure,
                    state.pretrack,
                ];
                self.finish(state, result, false);
            }
            VERSION => self.finish(state, vec![0x90], false),
            PERPENDICULAR => state.perpendicular = command[1],
            CONFIGURE => (state.configure, state.pretrack) = (command[2], command[3]),
            LOCK => {
                state.locked = opcode & 0x80 != 0;
                let lock = u8::from(state.locked) << 4;
                self.finish(state, vec![lock], false);
            }
            _ => self.finish(state, vec![ST0_INVALID], false),
        }
    }

    fn seek(&self, state: &mut State, drive: u8, cylinder: u8) {
        let st0 = if drive != 0 {
            ST0_ABNORMAL | ST0_SEEK_END | ST0_EQUIPMENT | drive
        } else {
            if cylinder != state.cylinder && self.disk.lock().unwrap().is_some() {
                state.changed = false;
            }
            state.cylinder = cylinder;
            ST0_SEEK_END
        };
        state.sense = vec![(st0, state.cylinder)];
        state.interrupt = true;
    }

    fn track<'a>(&self, state: &State, drive: u8, disk: Option<&'a Disk>) -> Found<&'a Disk> {
        let Some(disk) = disk.filter(|_| drive == 0) else {
            return Err((ST0_NOT_READY, ST1_MISSING_ADDRESS, 0));
        };
        let (tracks, _) = disk.media.geometry();
        if state.rate != rate(disk.media, self.drive) || state.cylinder >= tracks {
            return Err((0, ST1_MISSING_ADDRESS, 0));
        }
        Ok(disk)
    }

    fn locate(&self, state: &State, transfer: &Transfer, disk: &Disk) -> Found<u64> {
        let (_, sectors) = disk.media.geometry();
        if transfer.cylinder != state.cylinder {
            let bad = if transfer.cylinder == 0xff {
                ST2_BAD_CYLINDER
            } else {
                0
            };
            return Err((0, ST1_NO_DATA, ST2_WRONG_CYLINDER | bad));
        }
        if transfer.head_id != transfer.head
            || transfer.size != SECTOR_CODE
            || !(1..=sectors).contains(&transfer.sector)
        {
            return Err((0, ST1_NO_DATA, 0));
        }
        let track = u64::from(state.cylinder) * 2 + u64::from(transfer.head);
        Ok((track * u64::from(sectors) + u64::from(transfer.sector) - 1) * SECTOR as u64)
    }

    fn start(&self, state: &mut State, mut transfer: Transfer) {
        let fault = {
            let disk = self.disk.lock().unwrap();
            match self.track(state, transfer.drive, disk.as_ref()) {
                Err(fault) => Some(fault),
                Ok(disk)
                    if matches!(transfer.kind, Kind::Write | Kind::Format)
                        && disk.image.read_only() =>
                {
                    Some((0, ST1_WRITE_PROTECTED, 0))
                }
                Ok(disk) if transfer.kind == Kind::Format => {
                    let (_, sectors) = disk.media.geometry();
                    (transfer.size != SECTOR_CODE || transfer.sectors != sectors).then_some((
                        0,
                        ST1_NO_DATA,
                        0,
                    ))
                }
                Ok(_) => None,
            }
        };
        if let Some(fault) = fault {
            self.end(state, &transfer, fault);
            return;
        }
        // A verify moves no data, so it runs at once in either mode.
        if dma(state) || transfer.kind == Kind::Verify {
            return self.run(state, transfer);
        }
        if transfer.kind == Kind::Read {
            match self.read_sector(state, &transfer) {
                Ok(data) => transfer.buffer = data,
                Err(fault) => return self.end(state, &transfer, fault),
            }
        }
        // Non-DMA mode asks for its bytes by interrupt.
        state.phase = Phase::Execution(transfer);
        state.interrupt = true;
    }

    fn read_sector(&self, state: &State, transfer: &Transfer) -> Found<Vec<u8>> {
        let disk = self.disk.lock().unwrap();
        let disk = self.track(state, transfer.drive, disk.as_ref())?;
        let offset = self.locate(state, transfer, disk)?;
        let mut data = vec![0; SECTOR];
        disk.image
            .read(offset, &mut data)
            .map_err(|_| (0, ST1_NO_DATA, 0))?;
        Ok(data)
    }

    fn run(&self, state: &mut State, mut transfer: Transfer) {
        loop {
            let step = {
                let disk = self.disk.lock().unwrap();
                let disk = match self.track(state, transfer.drive, disk.as_ref()) {
                    Ok(disk) => disk,
                    Err(fault) => return self.end(state, &transfer, fault),
                };
                self.move_sector(state, &transfer, disk)
            };
            match step {
                Step::Wait => {
                    state.phase = Phase::Execution(transfer);
                    return;
                }
                Step::Fault(fault) => return self.end(state, &transfer, fault),
                Step::Moved { terminal } => {
                    if transfer.kind == Kind::Format || terminal {
                        let next = transfer.next();
                        return self.end(state, &next, (0, 0, 0));
                    }
                    match transfer.advance() {
                        Some(next) => transfer = next,
                        // The track ended before the count did.
                        None if transfer.kind == Kind::Verify => {
                            return self.end(state, &transfer.next(), (0, 0, 0));
                        }
                        None => {
                            let fault = (0, ST1_END_OF_CYLINDER, 0);
                            return self.end(state, &transfer.next(), fault);
                        }
                    }
                }
            }
        }
    }

    fn move_sector(&self, state: &State, transfer: &Transfer, disk: &Disk) -> Step {
        if transfer.kind == Kind::Format {
            let mut ids = vec![0; 4 * usize::from(transfer.sectors)];
            match self
                .dma
                .transfer(DMA_CHANNEL, Direction::FromMemory, &mut ids)
            {
                (0, _) => return Step::Wait,
                (moved, _) if moved < ids.len() => return Step::Fault((0, ST1_OVERRUN, 0)),
                _ => {}
            }
            return match self.format(state, transfer, disk, &ids) {
                Ok(()) => Step::Moved { terminal: true },
                Err(fault) => Step::Fault(fault),
            };
        }
        let offset = match self.locate(state, transfer, disk) {
            Ok(offset) => offset,
            Err(fault) => return Step::Fault(fault),
        };
        let mut data = vec![0; SECTOR];
        match transfer.kind {
            Kind::Read => {
                if disk.image.read(offset, &mut data).is_err() {
                    return Step::Fault((0, ST1_NO_DATA, 0));
                }
                match self
                    .dma
                    .transfer(DMA_CHANNEL, Direction::ToMemory, &mut data)
                {
                    (0, _) => Step::Wait,
                    (moved, false) if moved < SECTOR => Step::Fault((0, ST1_OVERRUN, 0)),
                    (_, terminal) => Step::Moved { terminal },
                }
            }
            Kind::Write => {
                let (moved, terminal) =
                    self.dma
                        .transfer(DMA_CHANNEL, Direction::FromMemory, &mut data);
                match (moved, terminal) {
                    (0, _) => return Step::Wait,
                    (moved, false) if moved < SECTOR => return Step::Fault((0, ST1_OVERRUN, 0)),
                    // The rest of a sector the count cut short is zeros.
                    (moved, _) => data[moved..].fill(0),
                }
                match disk.image.write(offset, &data) {
                    Ok(()) => Step::Moved { terminal },
                    Err(_) => Step::Fault((0, ST1_NO_DATA, 0)),
                }
            }
            Kind::Verify => Step::Moved { terminal: false },
            Kind::Format => unreachable!(),
        }
    }

    fn format(&self, state: &State, transfer: &Transfer, disk: &Disk, ids: &[u8]) -> Found<()> {
        let fill = vec![transfer.fill; SECTOR];
        for id in ids.chunks(4) {
            let sector = Transfer {
                cylinder: id[0],
                head_id: id[1],
                sector: id[2],
                size: id[3],
                ..transfer.clone()
            };
            let offset = self.locate(state, &sector, disk)?;
            disk.image
                .write(offset, &fill)
                .map_err(|_| (0, ST1_NO_DATA, 0))?;
        }
        Ok(())
    }

    fn end(&self, state: &mut State, transfer: &Transfer, (extra, st1, st2): Fault) {
        let abnormal = if st1 | st2 | extra != 0 {
            ST0_ABNORMAL
        } else {
            0
        };
        let st0 = abnormal | extra | transfer.head << 2 | transfer.drive;
        let result = vec![
            st0,
            st1,
            st2,
            transfer.cylinder,
            transfer.head_id,
            transfer.sector,
            transfer.size,
        ];
        self.finish(state, result, true);
    }

    fn proceed(&self, state: &mut State, mut transfer: Transfer) {
        if matches!(transfer.kind, Kind::Write | Kind::Format) {
            let result = {
                let disk = self.disk.lock().unwrap();
                match self.track(state, transfer.drive, disk.as_ref()) {
                    Err(fault) => Err(fault),
                    Ok(disk) if transfer.kind == Kind::Format => {
                        self.format(state, &transfer, disk, &transfer.buffer)
                    }
                    Ok(disk) => self.locate(state, &transfer, disk).and_then(|offset| {
                        disk.image
                            .write(offset, &transfer.buffer)
                            .map_err(|_| (0, ST1_NO_DATA, 0))
                    }),
                }
            };
            if let Err(fault) = result {
                return self.end(state, &transfer, fault);
            }
            if transfer.kind == Kind::Format {
                return self.end(state, &transfer, (0, 0, 0));
            }
        }
        (transfer.buffer, transfer.at) = (Vec::new(), 0);
        let Some(mut next) = transfer.advance() else {
            // Non-DMA mode has no terminal count: the track's end stops it.
            let fault = (0, ST1_END_OF_CYLINDER, 0);
            return self.end(state, &transfer.next(), fault);
        };
        if next.kind == Kind::Read {
            match self.read_sector(state, &next) {
                Ok(data) => next.buffer = data,
                Err(fault) => return self.end(state, &next, fault),
            }
        }
        state.phase = Phase::Execution(next);
        state.interrupt = true;
    }
}

enum Step {
    Wait,
    Moved { terminal: bool },
    Fault(Fault),
}

impl Transfer {
    fn advance(&self) -> Option<Self> {
        if self.sector < self.end {
            return Some(Self {
                sector: self.sector + 1,
                ..self.clone()
            });
        }
        (self.multitrack && self.head == 0).then(|| Self {
            head: 1,
            head_id: self.head_id ^ 1,
            sector: 1,
            ..self.clone()
        })
    }

    /// The ID a result reports after this sector: the next one, past the
    /// track's end the first of the next side or cylinder.
    fn next(&self) -> Self {
        if self.sector < self.end {
            return Self {
                sector: self.sector + 1,
                ..self.clone()
            };
        }
        if self.multitrack && self.head == 0 {
            return Self {
                head_id: self.head_id ^ 1,
                sector: 1,
                ..self.clone()
            };
        }
        Self {
            cylinder: self.cylinder.wrapping_add(1),
            head_id: if self.multitrack {
                self.head_id ^ 1
            } else {
                self.head_id
            },
            sector: 1,
            ..self.clone()
        }
    }
}

impl Requester for Fdc {
    fn service(&self) {
        let mut state = self.state.lock().unwrap();
        if let Phase::Execution(transfer) = &state.phase
            && dma(&state)
        {
            let transfer = transfer.clone();
            self.run(&mut state, transfer);
            self.update_line(&state);
        }
    }
}

impl Device for Fdc {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            2 => state.dor,
            3 => state.tdr,
            4 => self.status(&state),
            5 => self.read_data(&mut state),
            // The PS/2 status registers, which an AT controller leaves
            // undriven.
            _ => 0xff,
        };
        self.update_line(&state);
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let value = data[0];
        match offset {
            2 => {
                let leaving = state.dor & DOR_RESET == 0 && value & DOR_RESET != 0;
                if value & DOR_RESET == 0 {
                    state.interrupt = false;
                    state.phase = Phase::Command;
                    state.command.clear();
                }
                state.dor = value;
                if leaving {
                    self.reset(&mut state);
                }
            }
            3 => state.tdr = value,
            4 => {
                state.rate = value & 3;
                if value & DSR_RESET != 0 && state.dor & DOR_RESET != 0 {
                    self.reset(&mut state);
                }
            }
            5 if state.dor & DOR_RESET != 0 => self.write_data(&mut state, value),
            _ => {}
        }
        self.update_line(&state);
    }
}

pub struct Control(pub Arc<Fdc>);

impl Device for Control {
    fn read(&self, _: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        let selected = state.dor & 3 == 0;
        reply(data, u64::from(u8::from(selected && state.changed) << 7));
    }

    fn write(&self, _: u64, data: &[u8]) {
        self.0.state.lock().unwrap().rate = data[0] & 3;
    }
}

impl Snapshot for Fdc {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        let mut current = self.state.lock().unwrap();
        *current = state;
        self.update_line(&current);
        Ok(())
    }
}

impl Platform for Fdc {
    const NAME: &'static str = "fdc";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![
            (0, SIZE, Arc::clone(self) as _),
            (DIR - BASE, 1, Arc::new(Control(Arc::clone(self)))),
        ]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::system::dma::{Controller, Pages};
    use crate::memory::{Bytes, GuestAddress, Memory};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Level(Arc<AtomicBool>);

    impl Line for Level {
        fn set(&self, level: bool) {
            self.0.store(level, Ordering::Release);
        }
    }

    struct Image(Mutex<Vec<u8>>);

    impl Block for Image {
        fn size(&self) -> u64 {
            self.0.lock().unwrap().len() as u64
        }
        fn read_only(&self) -> bool {
            false
        }
        fn read(&self, offset: u64, data: &mut [u8]) -> std::io::Result<()> {
            let image = self.0.lock().unwrap();
            data.copy_from_slice(&image[offset as usize..offset as usize + data.len()]);
            Ok(())
        }
        fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
            let mut image = self.0.lock().unwrap();
            image[offset as usize..offset as usize + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Rig {
        fdc: Arc<Fdc>,
        dma: Arc<Dma>,
        ram: Memory,
        irq: Arc<AtomicBool>,
    }

    impl Rig {
        fn new() -> Self {
            let ram = crate::memory::new(&[(0, 0x10000)]).unwrap();
            let dma = Dma::new(ram.clone());
            let irq = Arc::<AtomicBool>::default();
            let fdc = Fdc::new(FloppyDrive::Hd35, Box::new(Level(Arc::clone(&irq))), &dma);
            let sectors = (0..2880)
                .flat_map(|sector| [sector as u8; SECTOR])
                .collect();
            fdc.change(Some(Box::new(Image(Mutex::new(sectors)))))
                .unwrap();
            Self { fdc, dma, ram, irq }
        }

        fn out(&self, port: u64, value: u8) {
            match port {
                DIR => Control(Arc::clone(&self.fdc)).write(0, &[value]),
                _ => self.fdc.write(port - BASE, &[value]),
            }
        }

        fn input(&self, port: u64) -> u8 {
            let mut data = [0];
            match port {
                DIR => Control(Arc::clone(&self.fdc)).read(0, &mut data),
                _ => self.fdc.read(port - BASE, &mut data),
            }
            data[0]
        }

        fn command(&self, bytes: &[u8]) -> Vec<u8> {
            for &byte in bytes {
                assert_eq!(self.input(0x3f4) & (RQM | DIO), RQM);
                self.out(0x3f5, byte);
            }
            let mut result = Vec::new();
            while self.input(0x3f4) & (RQM | DIO) == RQM | DIO {
                result.push(self.input(0x3f5));
            }
            result
        }

        fn interrupted(&self) -> bool {
            self.irq.load(Ordering::Acquire)
        }

        fn channel(&self, address: u16, bytes: u16, mode: u8) {
            let (first, pages) = (
                Controller(Arc::clone(&self.dma), 0),
                Pages(Arc::clone(&self.dma)),
            );
            for (port, value) in [
                (0x0a, 0x06),
                (0x0c, 0),
                (0x04, address as u8),
                (0x04, (address >> 8) as u8),
                (0x05, (bytes - 1) as u8),
                (0x05, ((bytes - 1) >> 8) as u8),
                (0x0b, mode),
                (0x0a, 0x02),
            ] {
                first.write(port, &[value]);
            }
            pages.write(1, &[0]);
        }
    }

    #[test]
    fn commands_run_through_their_phases() {
        let rig = Rig::new();
        assert_eq!(rig.input(0x3f4), 0);
        rig.out(0x3f2, 0x0c);
        assert!(rig.interrupted());
        for drive in 0..4 {
            assert_eq!(rig.command(&[SENSE_INTERRUPT]), [0xc0 | drive, 0]);
        }
        assert!(!rig.interrupted());
        assert_eq!(rig.command(&[SENSE_INTERRUPT]), [ST0_INVALID]);
        assert_eq!(rig.command(&[VERSION]), [0x90]);
        assert_eq!(rig.command(&[0x1f]), [ST0_INVALID]);
        assert_eq!(rig.command(&[SPECIFY, 0xaf, 0x02]), Vec::<u8>::new());
        assert_eq!(rig.command(&[0x94]), [0x10]);
        assert_eq!(rig.command(&[DUMP_REGISTERS])[4..6], [0xaf, 0x02]);
        assert_eq!(rig.input(DIR) & 0x80, 0x80);
        assert_eq!(rig.command(&[SEEK, 0, 1]), Vec::<u8>::new());
        assert!(rig.interrupted());
        assert_eq!(rig.command(&[SENSE_INTERRUPT]), [ST0_SEEK_END, 1]);
        assert_eq!(rig.input(DIR) & 0x80, 0);
        assert_eq!(rig.command(&[SENSE_DRIVE, 0]), [ST3_READY | ST3_TWO_SIDED]);
        // A reset leaves the controller at 250 kb/s, too slow for 1.44 MB.
        assert_eq!(
            rig.command(&[0x4a, 0])[..2],
            [ST0_ABNORMAL, ST1_MISSING_ADDRESS]
        );
        rig.out(DIR, 0);
        assert_eq!(rig.command(&[0x4a, 4]), [4, 0, 0, 1, 1, 1, 2]);
        rig.fdc.change(None).unwrap();
        assert_eq!(rig.input(DIR) & 0x80, 0x80);
        assert_eq!(rig.command(&[0x4a, 0])[0], ST0_ABNORMAL | ST0_NOT_READY);
        assert!(
            rig.fdc
                .change(Some(Box::new(Image(Mutex::new(vec![0; 1000])))))
                .is_err()
        );
    }

    #[test]
    fn data_moves_through_dma() {
        let rig = Rig::new();
        rig.out(0x3f2, 0x0c);
        for _ in 0..4 {
            rig.command(&[SENSE_INTERRUPT]);
        }
        rig.out(DIR, 0);
        rig.command(&[RECALIBRATE, 0]);
        rig.command(&[SENSE_INTERRUPT]);
        rig.channel(0x1000, 3 * SECTOR as u16, 0x46);
        let result = rig.command(&[0xe6, 0, 0, 0, 17, 2, 18, 0x1b, 0xff]);
        assert_eq!(result, [4, 0, 0, 0, 1, 2, 2]);
        let mut memory = vec![0; 3 * SECTOR];
        rig.ram
            .read_slice(&mut memory, GuestAddress(0x1000))
            .unwrap();
        for (index, sector) in memory.chunks(SECTOR).enumerate() {
            assert!(sector.iter().all(|&byte| byte == [16, 17, 18][index]));
        }
        rig.channel(0x1000, 4 * SECTOR as u16, 0x46);
        let result = rig.command(&[0x66, 4, 0, 1, 18, 2, 18, 0x1b, 0xff]);
        assert_eq!(result[..3], [ST0_ABNORMAL | 4, ST1_END_OF_CYLINDER, 0]);
        rig.ram
            .write_slice(&[0xa5; SECTOR], GuestAddress(0x2000))
            .unwrap();
        rig.channel(0x2000, SECTOR as u16, 0x4a);
        let result = rig.command(&[0xc5, 0, 0, 0, 5, 2, 5, 0x1b, 0xff]);
        assert_eq!(result, [0, 0, 0, 0, 1, 1, 2]);
        rig.channel(0x3000, SECTOR as u16, 0x46);
        rig.command(&[0xe6, 0, 0, 0, 5, 2, 5, 0x1b, 0xff]);
        let mut sector = [0; SECTOR];
        rig.ram
            .read_slice(&mut sector, GuestAddress(0x3000))
            .unwrap();
        assert_eq!(sector, [0xa5; SECTOR]);
    }
}
