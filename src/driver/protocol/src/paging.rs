//! Paging packets: a 32-byte header followed by little-endian page addresses.
//! System pages are 4 KiB; segment and VA mappings are 64 KiB.
use crate::{registers::*, wide, word};

pub const HEADER_BYTES: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Paging {
    pub offset: u64,
    pub bytes: u64,
    pub command: u32,
    pub packet_bytes: u32,
    pub id: u32,
    pub flags: u32,
    pub pages: u32,
}

fn aligned_range(offset: u64, bytes: u64, alignment: u64, limit: u64) -> bool {
    bytes != 0
        && (offset | bytes) & (alignment - 1) == 0
        && offset.checked_add(bytes).is_some_and(|end| end <= limit)
}

impl Paging {
    pub fn decode(data: &[u8], segment_bytes: u64) -> Result<Self, u32> {
        if data.len() < HEADER_BYTES {
            return Err(FAULT_COMMAND);
        }
        let mut p = Self {
            command: word(data, 0),
            packet_bytes: word(data, 4),
            id: word(data, 8),
            flags: word(data, 12),
            offset: wide(data, 16),
            bytes: wide(data, 24),
            pages: 0,
        };
        if p.packet_bytes < HEADER_BYTES as u32 || p.packet_bytes as usize > data.len() {
            return Err(FAULT_COMMAND);
        }
        let valid = match p.command {
            PAGING_TRANSFER => {
                p.pages = u32::try_from(p.bytes / 4096).map_err(|_| FAULT_COMMAND)?;
                p.id == 0
                    && p.flags <= 1
                    && aligned_range(p.offset, p.bytes, PAGE_BYTES, segment_bytes)
            }
            PAGING_FILL => p.flags == 0 && aligned_range(p.offset, p.bytes, 4, segment_bytes),
            PAGING_DISCARD => {
                p.id == 0
                    && p.flags == 0
                    && aligned_range(p.offset, p.bytes, PAGE_BYTES, segment_bytes)
            }
            PAGING_UPDATE_PAGE_TABLE => {
                p.pages = if p.flags == 0 {
                    0
                } else {
                    u32::try_from(p.bytes / PAGE_BYTES).map_err(|_| FAULT_COMMAND)?
                };
                p.flags & !(MAP_READ | MAP_WRITE) == 0
                    && p.id < MAX_CONTEXTS
                    && aligned_range(p.offset, p.bytes, PAGE_BYTES, u64::MAX)
                    && p.bytes / PAGE_BYTES <= u64::from(MAX_MAPPINGS)
            }
            PAGING_FLUSH_TLB => {
                p.id < MAX_CONTEXTS && p.flags == 0 && p.offset == 0 && p.bytes == 0
            }
            PAGING_REMAP_MOB => {
                // Reuse SVGA's bounded MOB page-table formats and base PPN.
                // The host additionally requires every mapped page to belong
                // to the segment; no new MOB format is added to VMware tables.
                (p.flags == 7 && p.offset == 0 && p.bytes == 0)
                    || (p.flags <= 6
                        && p.offset <= u64::MAX / 4096
                        && aligned_range(0, p.bytes, PAGE_BYTES, segment_bytes))
            }
            PAGING_COPY => {
                p.pages = if p.flags == 0 {
                    1
                } else {
                    u32::try_from(p.bytes / 4096 * 2).map_err(|_| FAULT_COMMAND)?
                };
                p.id == 0
                    && p.flags <= 1
                    && if p.flags == 0 {
                        aligned_range(p.offset, p.bytes, PAGE_BYTES, segment_bytes)
                    } else {
                        p.offset == 0 && aligned_range(0, p.bytes, PAGE_BYTES, u64::MAX)
                    }
            }
            _ => false,
        };
        if !valid
            || p.pages > (MAX_DMA_BYTES - HEADER_BYTES as u32) / 8
            || p.packet_bytes != HEADER_BYTES as u32 + p.pages * 8
        {
            return Err(FAULT_COMMAND);
        }
        for page in data[HEADER_BYTES..p.packet_bytes as usize]
            .as_chunks::<8>()
            .0
        {
            let address = wide(page, 0);
            let (alignment, limit) =
                if p.command == PAGING_TRANSFER || (p.command == PAGING_COPY && p.flags == 1) {
                    (4096, u64::MAX)
                } else {
                    (PAGE_BYTES, segment_bytes)
                };
            if !aligned_range(address, alignment, alignment, limit) {
                return Err(FAULT_MEMORY);
            }
        }
        if p.command == PAGING_COPY && p.flags == 0 {
            let source = wide(data, HEADER_BYTES);
            if !aligned_range(source, p.bytes, PAGE_BYTES, segment_bytes)
                || (source < p.offset + p.bytes && p.offset < source + p.bytes)
            {
                return Err(FAULT_MEMORY);
            }
        }
        Ok(p)
    }

    pub fn encode(self, pages: &[u64], output: &mut [u8]) -> Option<usize> {
        self.encode_pages(pages.iter().copied(), output)
    }

    pub fn encode_pages(
        self,
        pages: impl ExactSizeIterator<Item = u64>,
        output: &mut [u8],
    ) -> Option<usize> {
        let bytes = HEADER_BYTES.checked_add(pages.len().checked_mul(8)?)?;
        if bytes > MAX_DMA_BYTES as usize || output.len() < bytes {
            return None;
        }
        for (i, word) in [self.command, bytes as u32, self.id, self.flags]
            .into_iter()
            .enumerate()
        {
            output[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        output[16..24].copy_from_slice(&self.offset.to_le_bytes());
        output[24..32].copy_from_slice(&self.bytes.to_le_bytes());
        for (i, page) in pages.enumerate() {
            output[HEADER_BYTES + i * 8..HEADER_BYTES + i * 8 + 8]
                .copy_from_slice(&page.to_le_bytes());
        }
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_kind_copy_checks_ranges_and_exact_page_lists() {
        let mut data = [0; 288];
        let mut p = Paging {
            command: PAGING_COPY,
            offset: PAGE_BYTES * 2,
            bytes: PAGE_BYTES * 2,
            ..Paging::default()
        };
        p.encode(&[0], &mut data).unwrap();
        assert_eq!(Paging::decode(&data, PAGE_BYTES * 4).unwrap().pages, 1);
        p.encode(&[PAGE_BYTES], &mut data).unwrap();
        assert_eq!(Paging::decode(&data, PAGE_BYTES * 4), Err(FAULT_MEMORY));
        p.encode(&[PAGE_BYTES * 4], &mut data).unwrap();
        assert_eq!(Paging::decode(&data, PAGE_BYTES * 5), Err(FAULT_MEMORY));
        p.flags = 1;
        p.offset = 0;
        p.bytes = PAGE_BYTES;
        p.encode(&[0x1000; 32], &mut data).unwrap();
        assert_eq!(Paging::decode(&data, PAGE_BYTES).unwrap().pages, 32);
        p.encode(&[0x1000; 31], &mut data).unwrap();
        assert_eq!(Paging::decode(&data, PAGE_BYTES), Err(FAULT_COMMAND));
    }
}
