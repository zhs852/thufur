use super::scsi;
use crate::{
    Error, Result, block::Block, device::pci::Dma, memory::GuestAddress, snapshot::Snapshot,
};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub const STATUS_ERR: u8 = 1 << 0;
pub const STATUS_DSC: u8 = 1 << 4;
pub const STATUS_DRDY: u8 = 1 << 6;
const ERROR_ABORTED: u8 = 1 << 2;
const ERROR_NO_MEDIUM: u8 = 1 << 1;
const ERROR_WRITE_PROTECTED: u8 = 1 << 6;
const SECTOR: usize = 512;
const CHUNK: usize = 128 << 10;

pub trait Transfer {
    /// Appends `data` to the guest buffer; false when it does not fit or is
    /// unreachable.
    fn write_guest(&mut self, data: &[u8]) -> bool;
    fn read_guest(&mut self, data: &mut [u8]) -> bool;
}

pub trait Regions {
    /// Walks the next `len` bytes, calling `each` with the guest memory,
    /// each region's address, where its bytes start in the data and how
    /// many it holds; false once the regions run out or `each` fails.
    fn walk(
        &mut self,
        len: usize,
        each: impl FnMut(&Dma, GuestAddress, usize, usize) -> bool,
    ) -> bool;
}

impl<R: Regions> Transfer for R {
    fn write_guest(&mut self, data: &[u8]) -> bool {
        self.walk(data.len(), |memory, address, at, count| {
            memory.write_slice(&data[at..at + count], address).is_ok()
        })
    }

    fn read_guest(&mut self, data: &mut [u8]) -> bool {
        self.walk(data.len(), |memory, address, at, count| {
            memory
                .read_slice(&mut data[at..at + count], address)
                .is_ok()
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Registers {
    pub command: u8,
    pub features: u16,
    pub count: u16,
    pub lba: u64,
    pub device: u8,
}

/// The status and error registers, and the sector count register, which
/// ATAPI uses for its interrupt reason.
#[derive(Clone, Copy, Debug)]
pub struct Completion {
    pub status: u8,
    pub error: u8,
    pub count: u16,
}

impl Completion {
    const OK: Self = Self {
        status: STATUS_DRDY | STATUS_DSC,
        error: 0,
        count: 0,
    };
    pub const ABORTED: Self = Self {
        status: STATUS_DRDY | STATUS_ERR,
        error: ERROR_ABORTED,
        count: 0,
    };
}

pub enum Drive {
    Disk(Disk),
    /// Boxed, as it holds a disk and the identity it keeps without one.
    Removable(Box<Removable>),
    Optical(Optical),
}

impl Drive {
    pub fn flush(&self) -> std::io::Result<()> {
        match self {
            Self::Disk(disk) => disk.block.flush(),
            Self::Removable(removable) => removable.flush(),
            Self::Optical(_) => Ok(()),
        }
    }

    pub fn cdrom(&self) -> Option<&scsi::Cdrom> {
        match self {
            Self::Disk(_) | Self::Removable(_) => None,
            Self::Optical(optical) => Some(&optical.drive),
        }
    }

    pub fn removable(&self) -> Option<&Removable> {
        match self {
            Self::Removable(removable) => Some(removable),
            _ => None,
        }
    }

    /// Reports native command queuing with 32 tags, which a controller
    /// that runs READ and WRITE FPDMA QUEUED enables.
    pub fn queue(&mut self) {
        let disk = match self {
            Self::Disk(disk) => Some(disk),
            Self::Removable(removable) => removable.medium.get_mut().unwrap().as_mut(),
            Self::Optical(_) => None,
        };
        if let Some(disk) = disk {
            disk.identify[75] = 31;
            disk.identify[76] |= 1 << 8;
        }
    }

    pub fn signature(&self) -> u32 {
        match self {
            Self::Disk(_) | Self::Removable(_) => 0x0000_0101,
            Self::Optical(_) => 0xeb14_0101,
        }
    }

    pub fn execute(
        &self,
        registers: &Registers,
        packet: &[u8; 16],
        transfer: &mut dyn Transfer,
    ) -> Completion {
        match (self, registers.command) {
            (Self::Disk(disk), _) => disk.execute(registers, transfer),
            (Self::Removable(removable), _) => removable.execute(registers, transfer),
            (Self::Optical(optical), 0xa0) => optical.packet(packet, transfer),
            (Self::Optical(optical), 0xa1) => identify(&optical.identify, transfer),
            (Self::Optical(_), 0x08 | 0xef | 0xe0..=0xe5) => Completion::OK,
            // An ATA command to an ATAPI device aborts with the signature.
            (Self::Optical(_), _) => Completion {
                count: 1,
                ..Completion::ABORTED
            },
        }
    }
}

/// Snapshots every hard disk in `drives`; removable disks are skipped.
pub fn snapshot<'a>(drives: impl Iterator<Item = &'a Drive>, name: &str) -> std::io::Result<()> {
    let mut disks = drives.filter_map(|drive| match drive {
        Drive::Disk(disk) => Some(disk.block.snapshot(name)),
        Drive::Removable(_) | Drive::Optical(_) => None,
    });
    let first = disks.next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "the machine has no disk")
    })?;
    first.and(disks.collect())
}

pub fn save(drive: Option<&Drive>) -> Option<scsi::State> {
    drive.and_then(Drive::cdrom).map(Snapshot::save)
}

pub fn restore(drive: Option<&Drive>, saved: Option<scsi::State>) -> Result<()> {
    match (saved, drive.and_then(Drive::cdrom)) {
        (Some(saved), Some(cdrom)) => cdrom.restore(saved),
        (None, None) => Ok(()),
        _ => Err(Error::State("saved with other drives".into())),
    }
}

/// `text` padded to `words` words, two characters per word, the first in
/// the high byte.
fn string(identify: &mut [u16], text: &str) {
    let mut bytes = text.bytes().chain(std::iter::repeat(b' '));
    for word in identify {
        *word = u16::from(bytes.next().unwrap()) << 8 | u16::from(bytes.next().unwrap());
    }
}

fn identify(words: &[u16; 256], transfer: &mut dyn Transfer) -> Completion {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    if transfer.write_guest(&bytes) {
        Completion::OK
    } else {
        Completion::ABORTED
    }
}

fn names(words: &mut [u16; 256], model: &str, serial: &str) {
    string(&mut words[10..20], serial);
    string(&mut words[23..27], super::FIRMWARE_REVISION);
    string(&mut words[27..47], model);
}

pub struct Disk {
    block: Box<dyn Block>,
    sectors: u64,
    identify: [u16; 256],
}

impl Disk {
    pub fn new(block: Box<dyn Block>, model: &str, serial: &str) -> Self {
        let sectors = block.size() / SECTOR as u64;
        let mut w = [0u16; 256];
        names(&mut w, model, serial);
        w[0] = 0x0040;
        let cylinders = (sectors / (16 * 63)).min(16383) as u16;
        (w[1], w[3], w[6]) = (cylinders, 16, 63);
        (w[54], w[55], w[56]) = (cylinders, 16, 63);
        let chs = u32::from(cylinders) * 16 * 63;
        (w[57], w[58]) = (chs as u16, (chs >> 16) as u16);
        w[47] = 0x8000;
        // LBA and DMA; words 54–58, 64–70 and 88 are valid.
        w[49] = 0x0300;
        w[50] = 0x4000;
        w[53] = 0x0007;
        let lba28 = sectors.min(0x0fff_ffff) as u32;
        (w[60], w[61]) = (lba28 as u16, (lba28 >> 16) as u16);
        w[63] = 0x0007;
        w[64] = 0x0003;
        w[65..69].fill(120);
        // Reads after TRIM are deterministic.
        w[69] = 0x4000;
        // SATA generations 1–3.
        w[76] = 0x000e;
        w[80] = 0x01f0;
        // Write cache and NOP supported and enabled; 48-bit addressing and both
        // cache flushes.
        (w[82], w[83], w[84]) = (0x4020, 0x7400, 0x4000);
        (w[85], w[86], w[87]) = (0x4020, 0x3400, 0x4000);
        // Ultra DMA modes 0–6, mode 5 selected.
        w[88] = 0x207f;
        for (index, word) in (100..104).enumerate() {
            w[word] = (sectors >> (16 * index)) as u16;
        }
        w[106] = 0x4000;
        // DATA SET MANAGEMENT with TRIM.
        w[169] = 0x0001;
        Self {
            block,
            sectors,
            identify: w,
        }
    }

    fn execute(&self, registers: &Registers, transfer: &mut dyn Transfer) -> Completion {
        let (lba48, write) = match registers.command {
            0xec => return identify(&self.identify, transfer),
            0xc8 => (false, false),
            0x25 => (true, false),
            0xca => (false, true),
            0x35 => (true, true),
            0xe7 | 0xea => {
                return if self.block.flush().is_ok() {
                    Completion::OK
                } else {
                    Completion::ABORTED
                };
            }
            0x06 => return self.trim(registers, transfer),
            // Set features, set multiple, verify and power management.
            0xef | 0xc6 | 0x40 | 0x42 | 0xe0..=0xe3 => return Completion::OK,
            // Check power mode: active.
            0xe5 => {
                return Completion {
                    count: 0xff,
                    ..Completion::OK
                };
            }
            _ => return Completion::ABORTED,
        };
        // A zero count means the most the command can move.
        let (lba, count) = if lba48 {
            let count = match registers.count {
                0 => 0x1_0000,
                count => u64::from(count),
            };
            (registers.lba, count)
        } else {
            let lba = registers.lba & 0xff_ffff | u64::from(registers.device & 0xf) << 24;
            let count = match registers.count & 0xff {
                0 => 0x100,
                count => u64::from(count),
            };
            (lba, count)
        };
        if lba + count > self.sectors || (write && self.block.read_only()) {
            return Completion::ABORTED;
        }
        let (mut offset, end) = (lba * SECTOR as u64, (lba + count) * SECTOR as u64);
        let mut buffer = vec![0; CHUNK.min((end - offset) as usize)];
        while offset < end {
            let chunk = &mut buffer[..CHUNK.min((end - offset) as usize)];
            let moved = if write {
                transfer.read_guest(chunk) && self.block.write(offset, chunk).is_ok()
            } else {
                self.block.read(offset, chunk).is_ok() && transfer.write_guest(chunk)
            };
            if !moved {
                return Completion::ABORTED;
            }
            offset += chunk.len() as u64;
        }
        Completion::OK
    }

    /// DATA SET MANAGEMENT: TRIM discards the ranges its 512-byte blocks of
    /// eight-byte entries list, each a 48-bit LBA and a 16-bit sector count.
    fn trim(&self, registers: &Registers, transfer: &mut dyn Transfer) -> Completion {
        let blocks = match registers.count {
            0 => 0x1_0000,
            count => usize::from(count),
        };
        if registers.features & 1 == 0 || self.block.read_only() {
            return Completion::ABORTED;
        }
        let mut ranges = vec![0; blocks * SECTOR];
        if !transfer.read_guest(&mut ranges) {
            return Completion::ABORTED;
        }
        for entry in ranges.chunks(8) {
            let entry = u64::from_le_bytes(entry.try_into().unwrap());
            let (lba, count) = (entry & 0xffff_ffff_ffff, entry >> 48);
            if count == 0 {
                continue;
            }
            if lba + count > self.sectors
                || self
                    .block
                    .discard(lba * SECTOR as u64, count * SECTOR as u64)
                    .is_err()
            {
                return Completion::ABORTED;
            }
        }
        Completion::OK
    }
}

/// A disk that reports removable media, which Windows lists as a removable
/// drive and searches for an answer file, until the guest ejects it.
pub struct Removable {
    medium: Mutex<Option<Disk>>,
    empty: [u16; 256],
    ejected: Mutex<Option<scsi::Ejected>>,
}

impl Removable {
    pub fn new(block: Option<Box<dyn Block>>, model: &str, serial: &str) -> Self {
        let mut empty = [0u16; 256];
        names(&mut empty, model, serial);
        // Keep GET MEDIA STATUS available after ejection.
        (empty[0], empty[49], empty[127]) = (0x0080, 0x0200, 1);
        let medium = block.map(|block| {
            let mut disk = Disk::new(block, model, serial);
            disk.identify[0] = empty[0];
            disk.identify[127] = empty[127];
            disk
        });
        Self {
            medium: Mutex::new(medium),
            empty,
            ejected: Mutex::default(),
        }
    }

    pub fn on_eject(&self, ejected: scsi::Ejected) {
        *self.ejected.lock().unwrap() = Some(ejected);
    }

    fn flush(&self) -> std::io::Result<()> {
        self.medium
            .lock()
            .unwrap()
            .as_ref()
            .map_or(Ok(()), |disk| disk.block.flush())
    }

    fn execute(&self, registers: &Registers, transfer: &mut dyn Transfer) -> Completion {
        let mut medium = self.medium.lock().unwrap();
        match (registers.command, medium.as_ref()) {
            (0xda, Some(disk)) if disk.block.read_only() => Completion {
                error: ERROR_WRITE_PROTECTED,
                ..Completion::ABORTED
            },
            (0xda, Some(_)) => Completion::OK,
            // Door lock and unlock: the medium stays until the guest ejects it.
            (0xde | 0xdf, _) => Completion::OK,
            // MEDIA EJECT.
            (0xed, Some(_)) => {
                if let Some(disk) = medium.take() {
                    let _ = disk.block.flush();
                }
                drop(medium);
                if let Some(ejected) = self.ejected.lock().unwrap().clone() {
                    ejected();
                }
                Completion::OK
            }
            (_, Some(disk)) => disk.execute(registers, transfer),
            (0xec, None) => identify(&self.empty, transfer),
            (0xed | 0xef | 0xe0..=0xe5, None) => Completion::OK,
            // No medium.
            (_, None) => Completion {
                error: ERROR_NO_MEDIUM,
                ..Completion::ABORTED
            },
        }
    }
}

pub struct Optical {
    drive: scsi::Cdrom,
    identify: [u16; 256],
}

impl Optical {
    pub fn new(drive: scsi::Cdrom, model: &str, serial: &str) -> Self {
        let mut w = [0u16; 256];
        names(&mut w, model, serial);
        // ATAPI CD-ROM, removable, DRQ within 50 µs, 12-byte packets.
        w[0] = 0x85c0;
        w[49] = 0x0300;
        w[53] = 0x0007;
        (w[63], w[64]) = (0x0007, 0x0003);
        w[65..69].fill(120);
        w[76] = 0x000e;
        w[80] = 0x001e;
        // PACKET command set.
        (w[82], w[83], w[84]) = (0x4010, 0x4000, 0x4000);
        (w[85], w[86], w[87]) = (0x4010, 0x0000, 0x4000);
        w[88] = 0x203f;
        Self { drive, identify: w }
    }

    fn packet(&self, packet: &[u8; 16], transfer: &mut dyn Transfer) -> Completion {
        // The interrupt reason: command complete, to the host.
        const COMPLETE: u16 = 0b11;
        match self
            .drive
            .command(&packet[..12], &mut |data| transfer.write_guest(data))
        {
            Ok(true) => Completion {
                count: COMPLETE,
                ..Completion::OK
            },
            Ok(false) => Completion {
                count: COMPLETE,
                ..Completion::ABORTED
            },
            Err(sense) => Completion {
                status: STATUS_DRDY | STATUS_ERR,
                error: sense << 4,
                count: COMPLETE,
            },
        }
    }
}
