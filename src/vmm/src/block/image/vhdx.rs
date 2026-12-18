//! Hyper-V VHDX images without a parent. Two checksummed headers, the
//! newer of which names the log, and a region table locate the block
//! allocation table and the metadata; the table interleaves one sector
//! bitmap entry, unused without a parent, after each chunk of blocks.
use super::{Source, crc32c, invalid, le16, le32, le64, read_vec, split, unsupported};
use std::{fs::File, io};
use thufur_platform::FileExt;

pub const MAGIC: &[u8] = b"vhdxfile";
const KIB: u64 = 1024;

const BAT: [u8; 16] = guid(
    0x2dc2_7766,
    0xf623,
    0x4200,
    [0x9d, 0x64, 0x11, 0x5e, 0x9b, 0xfd, 0x4a, 0x08],
);
const METADATA: [u8; 16] = guid(
    0x8b7c_a206,
    0x4790,
    0x4b9a,
    [0xb8, 0xfe, 0x57, 0x5f, 0x05, 0x0f, 0x88, 0x6e],
);
const FILE_PARAMETERS: [u8; 16] = guid(
    0xcaa1_6737,
    0xfa36,
    0x4d43,
    [0xb3, 0xb6, 0x33, 0xf0, 0xaa, 0x44, 0xe7, 0x6b],
);
const DISK_SIZE: [u8; 16] = guid(
    0x2fa5_4224,
    0xcd1b,
    0x4876,
    [0xb2, 0x11, 0x5d, 0xbe, 0xd8, 0x3b, 0xf4, 0xb8],
);
const LOGICAL_SECTOR: [u8; 16] = guid(
    0x8141_bf1d,
    0xa96f,
    0x4709,
    [0xba, 0x47, 0xf2, 0x33, 0xa8, 0xfa, 0xab, 0x5f],
);
const PHYSICAL_SECTOR: [u8; 16] = guid(
    0xcda3_48c7,
    0x445d,
    0x4471,
    [0x9c, 0xc9, 0xe9, 0x88, 0x52, 0x51, 0xc5, 0x56],
);
const PAGE_83: [u8; 16] = guid(
    0xbeca_12ab,
    0xb2e6,
    0x4523,
    [0x93, 0xef, 0xc3, 0x09, 0xe0, 0x00, 0xc7, 0x46],
);

/// Block states: the four that read as zero without a parent, and data.
const ZERO_STATES: std::ops::Range<u64> = 0..4;
const FULLY_PRESENT: u64 = 6;

/// A GUID as VHDX stores it: the first three fields little-endian.
const fn guid(first: u32, second: u16, third: u16, rest: [u8; 8]) -> [u8; 16] {
    let (a, b, c) = (
        first.to_le_bytes(),
        second.to_le_bytes(),
        third.to_le_bytes(),
    );
    let mut bytes = [0; 16];
    let mut i = 0;
    while i < 8 {
        if i < 4 {
            bytes[i] = a[i];
        }
        if i < 2 {
            bytes[4 + i] = b[i];
            bytes[6 + i] = c[i];
        }
        bytes[8 + i] = rest[i];
        i += 1;
    }
    bytes
}

pub struct Vhdx {
    file: File,
    size: u64,
    block: u64,
    /// Blocks per sector bitmap entry in the table.
    chunk: u64,
    table: Vec<u64>,
}

/// Whether `data` carries a valid checksum at offset 4.
fn checksummed(mut data: Vec<u8>) -> bool {
    let stored = le32(&data, 4);
    data[4..8].fill(0);
    crc32c(&data) == stored
}

impl Vhdx {
    pub fn open(file: File) -> io::Result<Self> {
        let header = [64 * KIB, 128 * KIB]
            .into_iter()
            .map(|at| read_vec(&file, at, 4 * KIB))
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|header| header.starts_with(b"head") && checksummed(header.clone()))
            .max_by_key(|header| le64(header, 8))
            .ok_or_else(|| invalid("the VHDX has no valid header"))?;
        if le16(&header, 66) != 1 {
            return Err(unsupported("only VHDX version 1 images can be imported"));
        }
        if header[48..64].iter().any(|&byte| byte != 0) {
            return Err(unsupported(
                "the VHDX has an unreplayed log; attach and detach it in Windows first",
            ));
        }

        let regions = read_vec(&file, 192 * KIB, 64 * KIB)?;
        if !regions.starts_with(b"regi") || !checksummed(regions.clone()) {
            return Err(invalid("the VHDX region table is damaged"));
        }
        let (mut bat, mut metadata) = (None, None);
        for entry in regions[16..]
            .chunks(32)
            .take(le32(&regions, 8).min(2047) as usize)
        {
            let place = (le64(entry, 16), u64::from(le32(entry, 24)));
            match entry[..16].try_into().unwrap() {
                BAT => bat = Some(place),
                METADATA => metadata = Some(place),
                _ if le32(entry, 28) & 1 != 0 => {
                    return Err(unsupported("the VHDX needs a region this reader lacks"));
                }
                _ => {}
            }
        }
        let ((bat, bat_len), (metadata, _)) = bat
            .zip(metadata)
            .ok_or_else(|| invalid("the VHDX lacks its block table or metadata"))?;

        let items = read_vec(&file, metadata, 64 * KIB)?;
        if !items.starts_with(b"metadata") {
            return Err(invalid("the VHDX metadata table is damaged"));
        }
        let (mut parameters, mut size, mut sector) = (None, None, None);
        for entry in items[32..].chunks(32).take(le16(&items, 10) as usize) {
            let value = read_vec(&file, metadata + u64::from(le32(entry, 16)), 8)?;
            match entry[..16].try_into().unwrap() {
                FILE_PARAMETERS => parameters = Some((le32(&value, 0), le32(&value, 4))),
                DISK_SIZE => size = Some(le64(&value, 0)),
                LOGICAL_SECTOR => sector = Some(le32(&value, 0)),
                PHYSICAL_SECTOR | PAGE_83 => {}
                _ if le32(entry, 24) & 4 != 0 => {
                    return Err(unsupported("the VHDX needs metadata this reader lacks"));
                }
                _ => {}
            }
        }
        let (Some((block, flags)), Some(size), Some(sector)) = (parameters, size, sector) else {
            return Err(invalid("the VHDX metadata is incomplete"));
        };
        if flags & 2 != 0 {
            return Err(unsupported("differencing VHDX images cannot be imported"));
        }
        let block = u64::from(block);
        if !(1 << 20..=256 << 20).contains(&block)
            || !block.is_power_of_two()
            || ![512, 4096].contains(&sector)
        {
            return Err(invalid("the VHDX parameters are out of range"));
        }
        let chunk = (1 << 23) * u64::from(sector) / block;
        let blocks = size.div_ceil(block);
        let entries = blocks + blocks.saturating_sub(1) / chunk;
        if entries * 8 > bat_len {
            return Err(invalid("the VHDX block table is too short"));
        }
        let table = read_vec(&file, bat, entries * 8)?
            .chunks(8)
            .map(|entry| le64(entry, 0))
            .collect();
        Ok(Self {
            file,
            size,
            block,
            chunk,
            table,
        })
    }
}

impl Source for Vhdx {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        split(offset, data, self.block, |block, within, piece| {
            let entry = self.table[(block + block / self.chunk) as usize];
            match entry & 7 {
                state if ZERO_STATES.contains(&state) => piece.fill(0),
                FULLY_PRESENT => self
                    .file
                    .read_exact_at(piece, (entry & !0xf_ffff) + within)?,
                _ => return Err(invalid("the VHDX block table is damaged")),
            }
            Ok(())
        })
    }
}
