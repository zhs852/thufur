use crate::{base::*, host::Access};
use std::sync::Arc;
use thufur_svga::{memory, staging};

const PAGE: u64 = SVGA_GMR_PAGE_SIZE as u64;
const BUDGET: u64 = (SVGA_GMRS_MAX_PAGES as u64) << SVGA_GMR_PAGE_SHIFT;
/// The VRAM-backed framebuffer the stock driver relocates buffers to: an
/// offset into the device's own VRAM, never guest RAM.
pub const FRAMEBUFFER: u32 = 0xffff_fffe;
const FRAMEBUFFER_WORK: u32 = 1 << 20;

impl Gmr {
    pub fn ranges(&self) -> &[memory::Range] {
        self.ranges.as_deref().map_or(&[], Vec::as_slice)
    }

    fn clear(&mut self) {
        *self = Gmr::default();
    }

    pub fn map(&mut self, ranges: &[memory::Range], length: u64) {
        *self = Gmr {
            ranges: (!ranges.is_empty()).then(|| Arc::new(ranges.to_vec())),
            length,
            ..Gmr::default()
        };
    }
}

impl State {
    fn gmr_budget(&self, id: u32, length: u64) -> bool {
        let others = self
            .gmrs
            .iter()
            .enumerate()
            .filter(|&(i, _)| i as u32 != id);
        length <= BUDGET
            && others
                .map(|(_, gmr)| gmr.length)
                .try_fold(length, |total, bytes| {
                    Some(total + bytes).filter(|&total| total <= BUDGET)
                })
                .is_some()
    }

    pub fn gmr_clear_all(&mut self) {
        self.gmrs.iter_mut().for_each(Gmr::clear);
    }

    pub fn gmr_define(&mut self, descriptor_ppn: u32) -> bool {
        let id = self.gmr_id;
        if id >= SVGA_GMR_MAX_IDS {
            trace_vmware_gmr_error(id, descriptor_ppn, c"GMR ID is out of range");
            return false;
        }
        self.gmrs[id as usize].clear();
        if descriptor_ppn == 0 {
            trace_vmware_gmr_delete(id);
            return true;
        }
        let capacity = SVGA_GMR_MAX_DESCRIPTOR_LENGTH as usize;
        let mapped = staging::gmr_ranges(descriptor_ppn, capacity, |address, data| {
            self.dma_read(address, data)
        })
        .and_then(|(ranges, bytes)| {
            if self.gmr_budget(id, bytes) {
                Ok((ranges, bytes))
            } else {
                Err(c"GMR page budget exceeded")
            }
        });
        match mapped {
            Ok((ranges, bytes)) => {
                self.gmrs[id as usize].map(&ranges, bytes);
                trace_vmware_gmr_define(id, descriptor_ppn, ranges.len() as u32, bytes);
                true
            }
            Err(reason) => {
                trace_vmware_gmr_error(id, descriptor_ppn, reason);
                false
            }
        }
    }

    pub fn gmr2_define(&mut self, id: u32, pages: u32) -> bool {
        trace_vmware_gmr2_define(id, pages);
        let length = u64::from(pages) << SVGA_GMR_PAGE_SHIFT;
        if id >= SVGA_GMR_MAX_IDS
            || pages > SVGA_GMRS_MAX_PAGES
            || pages != 0 && !self.gmr_budget(id, length)
        {
            trace_vmware_gmr_error(id, 0, c"invalid GMR2 definition or page budget");
            return false;
        }
        let unmapped = memory::Range {
            address: u64::MAX,
            length: PAGE,
        };
        self.gmrs[id as usize].map(&vec![unmapped; pages as usize], length);
        trace_vmware_gmr_define(id, 0, pages, length);
        true
    }

    pub fn gmr2_remap(&mut self, header: [u32; 4], data: &[u32]) -> bool {
        let [id, flags, offset, pages] = header;
        trace_vmware_gmr2_remap(id, flags, offset, pages);
        if let Err(reason) = self.gmr2_pages(id, flags, offset, pages, data) {
            trace_vmware_gmr_error(id, 0, reason);
            return false;
        }
        true
    }

    fn gmr2_pages(&mut self, id: u32, flags: u32, offset: u32, pages: u32, data: &[u32]) -> R {
        let invalid = c"invalid GMR2 remap bounds or flags";
        if id >= SVGA_GMR_MAX_IDS || flags & !7 != 0 || pages > SVGA_GMRS_MAX_PAGES {
            return Err(invalid);
        }
        let held = self.gmrs[id as usize].ranges();
        let (offset, pages) = (offset as usize, pages as usize);
        if self.gmrs[id as usize].ranges.is_none()
            || offset > held.len()
            || pages > held.len() - offset
            || held.iter().any(|range| range.length != PAGE)
        {
            return Err(invalid);
        }
        if pages == 0 {
            return Ok(());
        }
        let single = flags & SVGA_REMAP_GMR2_SINGLE_PPN != 0;
        let stride = if flags & SVGA_REMAP_GMR2_PPN64 != 0 {
            2
        } else {
            1
        };
        let count = if single { 1 } else { pages };
        let words = count * stride;
        let indirect;
        let numbers = if flags & SVGA_REMAP_GMR2_VIA_GMR != 0 {
            let bytes = words as u64 * 4;
            let start = (offset as u64) << SVGA_GMR_PAGE_SHIFT;
            let end = start + ((pages as u64) << SVGA_GMR_PAGE_SHIFT);
            let unreadable = c"GMR2 PPN list overlaps remap region or is not readable RAM";
            let [source, at] = [data[0], data[1]];
            if source == id && u64::from(at) < end && u64::from(at) + bytes > start {
                return Err(unreadable);
            }
            let mut list = vec![0u8; bytes as usize];
            let mut work = 0;
            let check = Access::Check {
                bytes,
                write: false,
            };
            if !self.gmr_io(source, at.into(), check, Some(&mut work))
                || !self.gmr_io(source, at.into(), Access::Read(&mut list), Some(&mut work))
            {
                return Err(unreadable);
            }
            indirect = list
                .as_chunks::<4>()
                .0
                .iter()
                .map(|word| u32::from_le_bytes(*word))
                .collect::<Vec<_>>();
            &indirect[..]
        } else {
            data.get(..words).ok_or(invalid)?
        };
        let outside = c"GMR2 PPN is outside readable RAM";
        let mapped = staging::remap_ranges(numbers, stride, single, pages).ok_or(outside)?;
        let mut work = 0;
        for range in mapped.iter().filter(|range| range.address != u64::MAX) {
            let page = [*range];
            let check = Access::Check {
                bytes: PAGE,
                write: false,
            };
            if !self.ranges_io(
                &page,
                PAGE,
                &mut memory::Cursor::default(),
                0,
                check,
                Some(&mut work),
            ) {
                return Err(outside);
            }
        }
        let held = self.gmrs[id as usize]
            .ranges
            .as_mut()
            .expect("a defined region");
        Arc::make_mut(held)[offset..offset + pages].copy_from_slice(&mapped);
        Ok(())
    }

    pub fn gmr_io(&mut self, id: u32, offset: u64, access: Access, work: Option<&mut u32>) -> bool {
        // The stock driver relocates VRAM buffers to the framebuffer ID:
        // an offset into the device's VRAM with the same two-pass
        // validation and byte and work budgets.
        if id == FRAMEBUFFER {
            let bytes = access.bytes();
            let vram = self.host.vram_bytes;
            let charged = work.is_none_or(|work| {
                *work += 1;
                *work <= FRAMEBUFFER_WORK
            });
            if !self.memory_enabled() || !charged || offset > vram || bytes > vram - offset {
                return false;
            }
            let range = offset as usize..(offset + bytes) as usize;
            match access {
                Access::Check { .. } => {}
                Access::Read(data) => data.copy_from_slice(&self.vram()[range]),
                Access::Write(data) => {
                    self.vram()[range].copy_from_slice(data);
                    self.vram_dirty(offset, bytes);
                    self.screens_vram_changed(offset, bytes);
                }
            }
            return true;
        }
        if id >= SVGA_GMR_MAX_IDS {
            return false;
        }
        let mut gmr = self.gmrs[id as usize].clone();
        let done = self.guest_io(&mut gmr, offset, access, work);
        self.gmrs[id as usize].cursor = gmr.cursor;
        done
    }

    pub fn guest_io(
        &self,
        gmr: &mut Gmr,
        offset: u64,
        access: Access,
        work: Option<&mut u32>,
    ) -> bool {
        let Some(ranges) = gmr.ranges.as_deref() else {
            return false;
        };
        self.ranges_io(ranges, gmr.length, &mut gmr.cursor, offset, access, work)
    }

    pub fn ranges_io(
        &self,
        ranges: &[memory::Range],
        length: u64,
        cursor: &mut memory::Cursor,
        offset: u64,
        mut access: Access,
        work: Option<&mut u32>,
    ) -> bool {
        if !self.memory_enabled() {
            return false;
        }
        let bytes = access.bytes();
        memory::access(
            ranges,
            length,
            cursor,
            offset,
            bytes,
            work,
            |address, at, span, work| self.memory_access(address, access.part(at, span), work),
        )
    }
}
