//! ICH9 AHCI controller (AHCI-only mode). Queued (NCQ) commands clear PxCI as
//! the drive's I/O thread takes them so the guest can keep issuing, and
//! complete via a Set Device Bits FIS.
use crate::device::{
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice},
    reply,
    storage::ata::{self, Drive, Regions, Registers},
    storage::scsi,
    storage::worker::Worker,
    value,
};
use crate::{
    Error, Result,
    bus::Device,
    memory::GuestAddress,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, Weak};

const SIZE: u64 = 0x1000;

const PORTS: usize = 6;
/// Ports, 32 command slots, Gen 1, AHCI only, staggered spin-up, NCQ,
/// 64-bit.
const CAP: u32 = (PORTS as u32 - 1) | 31 << 8 | 1 << 20 | 1 << 18 | 1 << 27 | 1 << 30 | 1 << 31;
const VERSION: u32 = 0x0001_0000;
const GHC_RESET: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_CLO: u32 = 1 << 3;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const CMD_ATAPI: u32 = 1 << 24;
const IS_DHRS: u32 = 1 << 0;
const IS_SDBS: u32 = 1 << 3;
const IS_TFES: u32 = 1 << 30;
/// Present, Gen 1, active.
const SSTS_PRESENT: u32 = 0x113;
const TFD_READY: u32 = (ata::STATUS_DRDY | ata::STATUS_DSC) as u32;
const TFD_BUSY_DRQ: u32 = 0x88;
/// The received D2H Register and Set Device Bits FISes within the FIS area.
const D2H: u64 = 0x40;
const SDB: u64 = 0x58;

#[derive(Clone, Default, Deserialize, Serialize)]
struct Port {
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sig: u32,
    sctl: u32,
    serr: u32,
    sact: u32,
    ci: u32,
    /// Bumped by a reset or a stop, so that a command still running on the
    /// drive's thread then completes without touching the port.
    #[serde(skip)]
    generation: u32,
    /// Whether the drive's thread has been given the issued slots; saves
    /// wait for it, so it is never saved.
    #[serde(skip)]
    serving: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    ghc: u32,
    ports: [Port; PORTS],
    optical: [Option<scsi::State>; PORTS],
}

pub struct Ahci {
    this: Weak<Self>,
    memory: Dma,
    link: Arc<Link>,
    drives: [Option<Drive>; PORTS],
    workers: [Option<Worker>; PORTS],
    state: Mutex<State>,
}

struct Command {
    header: u64,
    registers: Registers,
    packet: [u8; 16],
    entries: Vec<(u64, usize)>,
    tag: Option<u32>,
}

/// Turns READ or WRITE FPDMA QUEUED into the DMA EXT command the drive
/// runs: the sector count is in the features, and the tag in the count's
/// high five bits. Its tag, or none for any other command.
fn queued(registers: &mut Registers) -> Option<u32> {
    let command = match registers.command {
        0x60 => 0x25,
        0x61 => 0x35,
        _ => return None,
    };
    let tag = u32::from(registers.count >> 3 & 0x1f);
    *registers = Registers {
        command,
        count: registers.features,
        features: 0,
        ..*registers
    };
    Some(tag)
}

/// Forced unit access, in a queued command's device register.
const FUA: u8 = 1 << 7;

struct Prdt<'a> {
    memory: &'a Dma,
    entries: &'a [(u64, usize)],
    index: usize,
    offset: usize,
    moved: u32,
}

impl Regions for Prdt<'_> {
    fn walk(
        &mut self,
        len: usize,
        mut each: impl FnMut(&Dma, GuestAddress, usize, usize) -> bool,
    ) -> bool {
        let memory = self.memory;
        let mut done = 0;
        while done < len {
            let Some(&(address, size)) = self.entries.get(self.index) else {
                return false;
            };
            let count = (size - self.offset).min(len - done);
            if !each(
                memory,
                GuestAddress(address + self.offset as u64),
                done,
                count,
            ) {
                return false;
            }
            (done, self.offset) = (done + count, self.offset + count);
            if self.offset == size {
                (self.index, self.offset) = (self.index + 1, 0);
            }
        }
        self.moved += len as u32;
        true
    }
}

impl Ahci {
    pub fn flush(&self) -> std::io::Result<()> {
        self.workers.iter().flatten().for_each(Worker::drain);
        self.drives.iter().flatten().try_for_each(Drive::flush)
    }

    pub fn snapshot(&self, name: &str) -> std::io::Result<()> {
        ata::snapshot(self.drives.iter().flatten(), name)
    }

    pub fn cdrom(&self) -> Option<&scsi::Cdrom> {
        self.drives.iter().flatten().find_map(Drive::cdrom)
    }

    pub fn removable(&self) -> Option<&ata::Removable> {
        self.drives.iter().flatten().find_map(Drive::removable)
    }

    fn new(
        memory: Dma,
        link: Arc<Link>,
        mut drives: [Option<Drive>; PORTS],
    ) -> std::io::Result<Arc<Self>> {
        drives.iter_mut().flatten().for_each(Drive::queue);
        let mut workers: [Option<Worker>; PORTS] = Default::default();
        for (index, worker) in workers.iter_mut().enumerate() {
            if drives[index].is_some() {
                *worker = Some(Worker::new(&format!("ahci{index}"))?);
            }
        }
        let ahci = Arc::new_cyclic(|this| Self {
            this: this.clone(),
            memory,
            link,
            drives,
            workers,
            state: Mutex::default(),
        });
        ahci.reset(&mut ahci.state.lock().unwrap());
        Ok(ahci)
    }

    fn reset(&self, state: &mut State) {
        let ports = std::mem::take(&mut state.ports);
        *state = State::default();
        for ((port, drive), old) in state.ports.iter_mut().zip(&self.drives).zip(ports) {
            (port.generation, port.serving) = (old.generation.wrapping_add(1), old.serving);
            (port.tfd, port.sig) = match drive {
                Some(drive) => (TFD_READY, drive.signature()),
                None => (0x7f, u32::MAX),
            };
        }
        self.link.interrupt(false);
    }

    fn update_interrupt(&self, state: &State) {
        let pending = state.ports.iter().any(|port| port.is & port.ie != 0);
        self.link.interrupt(state.ghc & GHC_IE != 0 && pending);
    }

    fn post(&self, port: &Port, count: u16, lba: u64, device: u8) {
        if port.cmd & CMD_FRE == 0 {
            return;
        }
        let mut fis = [0u8; 20];
        (fis[0], fis[1], fis[2], fis[3]) = (0x34, 0x40, port.tfd as u8, (port.tfd >> 8) as u8);
        fis[4..7].copy_from_slice(&lba.to_le_bytes()[..3]);
        fis[7] = device;
        fis[8..11].copy_from_slice(&lba.to_le_bytes()[3..6]);
        fis[12..14].copy_from_slice(&count.to_le_bytes());
        // An unreachable FIS area leaves only the task-file register.
        let _ = self.memory.write_slice(&fis, GuestAddress(port.fb + D2H));
    }

    fn signal_reset(&self, port: &mut Port, drive: &Drive) {
        port.tfd = TFD_READY;
        port.sig = drive.signature();
        let sig = port.sig;
        self.post(port, sig as u16, u64::from(sig >> 8), 0);
    }

    fn fetch(&self, port: &mut Port, drive: &Drive, slot: u32) -> Option<Command> {
        let mut header = [0u8; 16];
        let mut fis = [0u8; 0x50];
        let address = port.clb + u64::from(slot) * 32;
        let loaded = self
            .memory
            .read_slice(&mut header, GuestAddress(address))
            .is_ok();
        let flags = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let table = u64::from_le_bytes(header[8..16].try_into().unwrap()) & !0x7f;
        if !loaded
            || self
                .memory
                .read_slice(&mut fis, GuestAddress(table))
                .is_err()
            || fis[0] != 0x27
        {
            port.tfd = u32::from(ata::STATUS_ERR | ata::STATUS_DRDY) | 4 << 8;
            port.is |= IS_TFES;
            return None;
        }
        if fis[1] & 0x80 == 0 {
            // A control FIS: releasing SRST resets the device.
            if fis[15] & 4 == 0 {
                self.signal_reset(port, drive);
            }
            return None;
        }
        let mut registers = Registers {
            command: fis[2],
            features: u16::from(fis[3]) | u16::from(fis[11]) << 8,
            lba: u64::from_le_bytes([fis[4], fis[5], fis[6], fis[8], fis[9], fis[10], 0, 0]),
            device: fis[7],
            count: u16::from_le_bytes([fis[12], fis[13]]),
        };
        let tag = queued(&mut registers);
        let mut entries = Vec::new();
        for index in 0..u64::from(flags >> 16) {
            let mut entry = [0u8; 16];
            if self
                .memory
                .read_slice(&mut entry, GuestAddress(table + 0x80 + index * 16))
                .is_err()
            {
                break;
            }
            let base = u64::from_le_bytes(entry[0..8].try_into().unwrap()) & !1;
            let count = (u32::from_le_bytes(entry[12..16].try_into().unwrap()) & 0x3f_ffff) + 1;
            entries.push((base, count as usize));
        }
        Some(Command {
            header: address,
            registers,
            packet: fis[0x40..0x50].try_into().unwrap(),
            entries,
            tag,
        })
    }

    /// Runs outside the controller's lock.
    fn execute(&self, drive: &Drive, command: &Command) -> (ata::Completion, u32) {
        let mut prdt = Prdt {
            memory: &self.memory,
            entries: &command.entries,
            index: 0,
            offset: 0,
            moved: 0,
        };
        let mut completion = if self.link.master() {
            drive.execute(&command.registers, &command.packet, &mut prdt)
        } else {
            ata::Completion::ABORTED
        };
        let forced = command.tag.is_some() && command.registers.device & FUA != 0;
        if completion.status & ata::STATUS_ERR == 0 && forced && drive.flush().is_err() {
            completion = ata::Completion::ABORTED;
        }
        (completion, prdt.moved)
    }

    fn complete(
        &self,
        port: &mut Port,
        command: &Command,
        completion: ata::Completion,
        moved: u32,
    ) {
        let _ = self
            .memory
            .write_slice(&moved.to_le_bytes(), GuestAddress(command.header + 4));
        port.tfd = u32::from(completion.status) | u32::from(completion.error) << 8;
        let registers = &command.registers;
        match command.tag {
            Some(tag) => {
                port.sact &= !(1 << tag);
                if port.cmd & CMD_FRE != 0 {
                    // Interrupt set; the status register's bits but bit 3 and 7.
                    let mut fis = [0u8; 8];
                    (fis[0], fis[1]) = (0xa1, 0x40);
                    (fis[2], fis[3]) = (completion.status & 0x77, completion.error);
                    fis[4..].copy_from_slice(&(1u32 << tag).to_le_bytes());
                    let _ = self.memory.write_slice(&fis, GuestAddress(port.fb + SDB));
                }
                port.is |= IS_SDBS;
            }
            None => {
                self.post(port, completion.count, registers.lba, registers.device);
                port.is |= IS_DHRS;
            }
        }
        if completion.status & ata::STATUS_ERR != 0 {
            port.is |= IS_TFES;
        }
    }

    fn serve(&self, index: usize) {
        let Some(drive) = &self.drives[index] else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        loop {
            let port = &mut state.ports[index];
            if port.cmd & CMD_ST == 0 || port.ci == 0 {
                port.serving = false;
                return;
            }
            let (slot, generation) = (port.ci.trailing_zeros(), port.generation);
            let command = self.fetch(port, drive, slot);
            if command.as_ref().is_none_or(|command| command.tag.is_some()) {
                port.ci &= !(1 << slot);
            }
            if let Some(command) = command {
                drop(state);
                let (completion, moved) = self.execute(drive, &command);
                state = self.state.lock().unwrap();
                let port = &mut state.ports[index];
                if port.generation != generation {
                    continue;
                }
                self.complete(port, &command, completion, moved);
                if command.tag.is_none() {
                    port.ci &= !(1 << slot);
                }
            }
            self.update_interrupt(&state);
        }
    }

    fn issue(&self, index: usize, port: &mut Port) {
        let Some(worker) = &self.workers[index] else {
            port.ci = 0;
            return;
        };
        if port.cmd & CMD_ST != 0 && port.ci != 0 && !port.serving {
            port.serving = true;
            let this = self.this.clone();
            worker.run(move || {
                if let Some(ahci) = this.upgrade() {
                    ahci.serve(index);
                }
            });
        }
    }

    fn read_port(&self, index: usize, port: &Port, offset: u64) -> u32 {
        match offset {
            0x00 => port.clb as u32,
            0x04 => (port.clb >> 32) as u32,
            0x08 => port.fb as u32,
            0x0c => (port.fb >> 32) as u32,
            0x10 => port.is,
            0x14 => port.ie,
            0x18 => {
                // The list runs until a stopped port's last command ends.
                let running = if port.cmd & CMD_ST != 0 || port.serving {
                    CMD_CR
                } else {
                    0
                };
                let receiving = if port.cmd & CMD_FRE != 0 { CMD_FR } else { 0 };
                let atapi = match self.drives[index] {
                    Some(Drive::Optical(_)) => CMD_ATAPI,
                    _ => 0,
                };
                port.cmd | running | receiving | atapi
            }
            0x20 => port.tfd,
            0x24 => port.sig,
            0x28 if self.drives[index].is_some() && port.sctl & 0xf == 0 => SSTS_PRESENT,
            0x2c => port.sctl,
            0x30 => port.serr,
            0x34 => port.sact,
            0x38 => port.ci,
            _ => 0,
        }
    }

    fn write_port(&self, index: usize, port: &mut Port, offset: u64, value: u32) {
        match offset {
            0x00 => port.clb = port.clb & !0xffff_ffff | u64::from(value & !0x3ff),
            0x04 => port.clb = port.clb & 0xffff_ffff | u64::from(value) << 32,
            0x08 => port.fb = port.fb & !0xffff_ffff | u64::from(value & !0xff),
            0x0c => port.fb = port.fb & 0xffff_ffff | u64::from(value) << 32,
            0x10 => port.is &= !value,
            0x14 => port.ie = value & 0xfdc0_00ff,
            0x18 => {
                let starting_fis = value & CMD_FRE != 0 && port.cmd & CMD_FRE == 0;
                port.cmd = value & (CMD_ST | CMD_SUD | CMD_POD | CMD_FRE | 0xf000_0000);
                if value & CMD_CLO != 0 {
                    port.tfd &= !TFD_BUSY_DRQ;
                }
                if port.cmd & CMD_ST == 0 {
                    (port.ci, port.sact) = (0, 0);
                    port.generation = port.generation.wrapping_add(1);
                }
                if starting_fis && let Some(drive) = &self.drives[index] {
                    self.signal_reset(port, drive);
                }
                self.issue(index, port);
            }
            0x2c => {
                let resetting = port.sctl & 0xf == 1;
                port.sctl = value & 0xfff;
                // COMRESET completes once software releases DET.
                if resetting
                    && value & 0xf == 0
                    && let Some(drive) = &self.drives[index]
                {
                    self.signal_reset(port, drive);
                }
            }
            0x30 => port.serr &= !value,
            0x34 => port.sact |= value,
            0x38 => {
                port.ci |= value;
                self.issue(index, port);
            }
            _ => {}
        }
    }
}

impl PciDevice for Ahci {
    type Options = [Option<Drive>; PORTS];
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x2922,
        revision: 0x02,
        class: 0x01_06_01,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };

    fn build(context: Context, drives: Self::Options) -> Result<Arc<Self>> {
        Self::new(context.dma, context.link, drives)
            .map_err(|e| Error::Config(format!("starting the disk threads: {e}")))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(5, Bar::Memory32(SIZE), Arc::clone(self) as _)])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

impl Device for Ahci {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let register = offset & !3;
        let value = match register {
            0x00 => CAP,
            0x04 => state.ghc | GHC_AE,
            0x08 => (0..)
                .zip(&state.ports)
                .filter(|(_, port)| port.is & port.ie != 0)
                .fold(0, |bits, (index, _)| bits | 1 << index),
            0x0c => (1 << PORTS) - 1,
            0x10 => VERSION,
            0x100..0x400 => {
                let index = (register - 0x100) as usize / 0x80;
                match state.ports.get(index) {
                    Some(port) => self.read_port(index, port, register % 0x80),
                    None => 0,
                }
            }
            _ => 0,
        };
        reply(data, u64::from(value) >> (8 * (offset & 3)));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let value = value(data) as u32;
        match offset {
            0x04 if value & GHC_RESET != 0 => self.reset(&mut state),
            0x04 => state.ghc = value & GHC_IE,
            0x100..0x400 => {
                let index = (offset - 0x100) as usize / 0x80;
                if index < PORTS {
                    let mut port = std::mem::take(&mut state.ports[index]);
                    self.write_port(index, &mut port, offset % 0x80, value);
                    state.ports[index] = port;
                }
            }
            _ => {}
        }
        self.update_interrupt(&state);
    }
}

impl Snapshot for Ahci {
    type State = State;

    fn save(&self) -> State {
        let mut state = self.state.lock().unwrap().clone();
        for (slot, drive) in state.optical.iter_mut().zip(&self.drives) {
            *slot = ata::save(drive.as_ref());
        }
        state
    }

    fn restore(&self, state: State) -> Result<()> {
        for (saved, drive) in state.optical.iter().zip(&self.drives) {
            ata::restore(drive.as_ref(), saved.clone())?;
        }
        let mut current = self.state.lock().unwrap();
        *current = state;
        self.update_interrupt(&current);
        Ok(())
    }
}
