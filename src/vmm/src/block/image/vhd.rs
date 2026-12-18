//! Virtual PC and Hyper-V VHD images, fixed or dynamic. A fixed image is
//! the disk followed by a 512-byte footer; a dynamic one adds a block table
//! whose blocks each start with a bitmap of the sectors that hold data.
use super::{Source, be32, be64, invalid, read_vec, split, unsupported};
use std::{fs::File, io};
use thufur_platform::FileExt;

pub const MAGIC: &[u8] = b"conectix";
const FIXED: u32 = 2;
const DYNAMIC: u32 = 3;
const UNALLOCATED: u32 = u32::MAX;

pub struct Vhd {
    file: File,
    size: u64,
    layout: Layout,
}

enum Layout {
    Fixed,
    Dynamic {
        block: u64,
        bitmap: u64,
        table: Vec<u32>,
    },
}

impl Vhd {
    pub fn open(file: File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        let Some(end) = len.checked_sub(512) else {
            return Err(invalid("the VHD has no footer"));
        };
        let mut footer = read_vec(&file, end, 512)?;
        if !footer.starts_with(MAGIC) {
            // A dynamic image keeps a copy of its footer at the start.
            footer = read_vec(&file, 0, 512)?;
        }
        let size = be64(&footer, 0x30);
        let layout = match be32(&footer, 0x3c) {
            FIXED if size <= end => Layout::Fixed,
            FIXED => return Err(invalid("the VHD is shorter than its disk")),
            DYNAMIC => {
                let header = read_vec(&file, be64(&footer, 0x10), 1024)?;
                if !header.starts_with(b"cxsparse") {
                    return Err(invalid("the VHD's dynamic header is missing"));
                }
                let block = u64::from(be32(&header, 0x20));
                let entries = u64::from(be32(&header, 0x1c));
                if !block.is_power_of_two() || block < 512 || entries * block < size {
                    return Err(invalid("the VHD's dynamic header is inconsistent"));
                }
                let table = read_vec(&file, be64(&header, 0x10), entries * 4)?
                    .chunks(4)
                    .map(|entry| be32(entry, 0))
                    .collect();
                Layout::Dynamic {
                    block,
                    bitmap: (block / 512).div_ceil(8).next_multiple_of(512),
                    table,
                }
            }
            _ => return Err(unsupported("differencing VHD images cannot be imported")),
        };
        Ok(Self { file, size, layout })
    }
}

impl Source for Vhd {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        let Layout::Dynamic {
            block,
            bitmap,
            table,
        } = &self.layout
        else {
            return self.file.read_exact_at(data, offset);
        };
        split(offset, data, *block, |index, within, piece| {
            let entry = table[index as usize];
            if entry == UNALLOCATED {
                piece.fill(0);
                return Ok(());
            }
            let start = u64::from(entry) * 512;
            self.file.read_exact_at(piece, start + bitmap + within)?;
            // Sectors whose bit is clear hold no data and read as zero.
            let present = read_vec(&self.file, start, *bitmap)?;
            split(within, piece, 512, |sector, _, part| {
                if present[(sector / 8) as usize] & 0x80 >> (sector % 8) == 0 {
                    part.fill(0);
                }
                Ok(())
            })
        })
    }
}
