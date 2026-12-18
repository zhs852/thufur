//! Disk images in the formats Thufur imports besides qcow2 and raw: VMDK,
//! VHDX, VHD and VDI, read only. Each maps its blocks to file offsets or to
//! zeros. Images that depend on a parent, need a log replayed or use a
//! feature this reader lacks are refused rather than read wrongly.
mod vdi;
mod vhd;
mod vhdx;
mod vmdk;

use super::{Block, Raw, qcow2::Qcow2};
use std::{fs::File, io, path::Path};
use thufur_platform::FileExt;

/// Opens `path` for import, recognizing its format from its contents.
pub fn open(path: &Path) -> io::Result<Box<dyn Block>> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut head = [0; 512];
    let read = read_up_to(&file, &mut head, 0)?;
    let head = &head[..read];
    let mut tail = [0; 512];
    let tail = match len.checked_sub(512) {
        Some(at) => {
            file.read_exact_at(&mut tail, at)?;
            &tail[..]
        }
        None => &[],
    };
    if Qcow2::is_qcow2(head) {
        return Ok(Box::new(Qcow2::open(path, true)?));
    }
    if head.starts_with(vmdk::MAGIC) || head.starts_with(vmdk::DESCRIPTOR) {
        return Ok(Box::new(ReadOnly(vmdk::Vmdk::open(path)?)));
    }
    if head.starts_with(vhdx::MAGIC) {
        return Ok(Box::new(ReadOnly(vhdx::Vhdx::open(file)?)));
    }
    if head.starts_with(vhd::MAGIC) || tail.starts_with(vhd::MAGIC) {
        return Ok(Box::new(ReadOnly(vhd::Vhd::open(file)?)));
    }
    if head.len() >= 0x48 && le32(head, 0x40) == vdi::SIGNATURE {
        return Ok(Box::new(ReadOnly(vdi::Vdi::open(file)?)));
    }
    let foreign = [
        (&b"QED\0"[..], "QED"),
        (b"COWD", "VMware COWD"),
        (b"WithoutFreeSpace", "Parallels"),
        (b"WithouFreSpacExt", "Parallels"),
    ];
    if let Some((_, name)) = foreign.iter().find(|(magic, _)| head.starts_with(magic)) {
        return Err(unsupported(&format!("{name} images cannot be imported")));
    }
    if tail.starts_with(b"koly") {
        return Err(unsupported("Apple disk images cannot be imported"));
    }
    Ok(Box::new(Raw::open(path, true)?))
}

/// An image read through a format's block map.
trait Source: Send + Sync {
    fn size(&self) -> u64;
    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()>;
}

struct ReadOnly<T>(T);

impl<T: Source> Block for ReadOnly<T> {
    fn size(&self) -> u64 {
        self.0.size()
    }

    fn read_only(&self) -> bool {
        true
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > self.0.size())
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.0.read(offset, data)
    }

    fn write(&self, _: u64, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Calls `piece` with each unit index, the offset within that unit and the
/// part of `data`, read at `offset`, that falls in it.
fn split(
    offset: u64,
    data: &mut [u8],
    unit: u64,
    mut piece: impl FnMut(u64, u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut done = 0;
    while done < data.len() {
        let at = offset + done as u64;
        let within = at % unit;
        let len = ((unit - within) as usize).min(data.len() - done);
        piece(at / unit, within, &mut data[done..done + len])?;
        done += len;
    }
    Ok(())
}

/// Reads as much of `data` as the file holds at `offset`.
fn read_up_to(file: &File, data: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < data.len() {
        match file.read_at(&mut data[done..], offset + done as u64)? {
            0 => break,
            read => done += read,
        }
    }
    Ok(done)
}

fn read_vec(file: &File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    if len > 1 << 30 {
        return Err(invalid("a table is implausibly large"));
    }
    let mut data = vec![0; len as usize];
    file.read_exact_at(&mut data, offset)?;
    Ok(data)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, what.to_string())
}

fn le16(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}

fn le32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn le64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn be32(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
}

fn be64(data: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(data[at..at + 8].try_into().unwrap())
}

/// CRC-32C (Castagnoli), which VHDX checksums its headers with.
pub fn crc32c(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 1 != 0 {
                    crc >> 1 ^ 0x82f6_3b78
                } else {
                    crc >> 1
                };
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    !data.iter().fold(!0, |crc, &byte| {
        TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ crc >> 8
    })
}
