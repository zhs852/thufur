//! VirtualBox VDI images, version 1.1, dynamic or fixed: a header, a map
//! of blocks to their places in the file, then the blocks.
use super::{Source, invalid, le32, le64, read_vec, split, unsupported};
use std::{fs::File, io};
use thufur_platform::FileExt;

pub const SIGNATURE: u32 = 0xbeda_107f;
const VERSION: u32 = 0x0001_0001;
const DYNAMIC: u32 = 1;
const FIXED: u32 = 2;
/// Map entries for blocks that were never written or were discarded.
const DISCARDED: u32 = 0xffff_fffe;

pub struct Vdi {
    file: File,
    size: u64,
    block: u64,
    data: u64,
    map: Vec<u32>,
}

impl Vdi {
    pub fn open(file: File) -> io::Result<Self> {
        let header = read_vec(&file, 0, 0x1c8)?;
        if le32(&header, 0x44) != VERSION {
            return Err(unsupported("only VDI version 1.1 images can be imported"));
        }
        if ![DYNAMIC, FIXED].contains(&le32(&header, 0x4c))
            || header[0x1b8..0x1c8].iter().any(|&byte| byte != 0)
        {
            return Err(unsupported("differencing VDI images cannot be imported"));
        }
        let (map, data) = (
            u64::from(le32(&header, 0x154)),
            u64::from(le32(&header, 0x158)),
        );
        let size = le64(&header, 0x170);
        let block = u64::from(le32(&header, 0x178));
        let blocks = u64::from(le32(&header, 0x180));
        if le32(&header, 0x168) != 512 || le32(&header, 0x17c) != 0 {
            return Err(unsupported("this VDI layout cannot be imported"));
        }
        if !block.is_power_of_two() || block < 512 || blocks * block < size {
            return Err(invalid("the VDI header is inconsistent"));
        }
        let map = read_vec(&file, map, blocks * 4)?
            .chunks(4)
            .map(|entry| le32(entry, 0))
            .collect();
        Ok(Self {
            file,
            size,
            block,
            data,
            map,
        })
    }
}

impl Source for Vdi {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        split(offset, data, self.block, |block, within, piece| {
            match self.map[block as usize] {
                entry if entry >= DISCARDED => piece.fill(0),
                entry => self
                    .file
                    .read_exact_at(piece, self.data + u64::from(entry) * self.block + within)?,
            }
            Ok(())
        })
    }
}
