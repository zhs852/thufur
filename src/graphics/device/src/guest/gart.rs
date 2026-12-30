use crate::base::*;

const PAGE: u32 = SVGA_GMR_PAGE_SIZE;
const HOLE: u64 = u64::MAX;

impl State {
    pub fn gart_rebuild(&mut self) -> R {
        let Some(gart) = self.gb().and_then(|gb| gb.gart.as_deref()) else {
            return Ok(());
        };
        let gart = gart.to_vec();
        self.aperture_map(&gart)
    }

    fn mob_pages(&self, id: u32) -> R<Vec<u64>> {
        let Some(mob) = self.mob(id) else {
            return Err(c"GART mapping requires a defined memory object");
        };
        let pages = mob.bytes.div_ceil(PAGE) as usize;
        let addresses = mob.memory.ranges().iter().flat_map(|range| {
            (0..range.length)
                .step_by(PAGE as usize)
                .map(|within| range.address + within)
        });
        Ok(addresses.take(pages).collect())
    }

    pub fn gart_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let map = match cmd {
            SVGA_3D_CMD_MAP_MOB_INTO_GART => true,
            SVGA_3D_CMD_UNMAP_GART_RANGE => false,
            _ => return Err(c"invalid SVGA3 GART command"),
        };
        if !self.svga3 || self.gb().is_none() || w.len() != 2 {
            return Err(c"invalid SVGA3 GART command");
        }
        let addresses = if map {
            self.mob_pages(w[0])?
        } else {
            Vec::new()
        };
        let offset = if map { w[1] } else { w[0] };
        if offset % PAGE != 0 {
            return Err(c"GART offset must be page aligned");
        }
        let start = offset / PAGE;
        let pages = if map { addresses.len() as u32 } else { w[1] };
        let capacity = (self.host.vram_bytes / u64::from(PAGE)) as u32;
        if start > capacity || pages > capacity - start {
            return Err(c"GART mapping exceeds the aperture");
        }
        let gb = self.objects();
        let created = gb.gart.is_none();
        let gart = gb.gart.get_or_insert_with(|| vec![HOLE; capacity as usize]);
        let range = start as usize..(start + pages) as usize;
        let previous = gart[range.clone()].to_vec();
        if map {
            gart[range.clone()].copy_from_slice(&addresses);
        } else {
            gart[range.clone()].fill(HOLE);
        }
        let result = self.gart_rebuild();
        if result.is_err() {
            let gb = self.objects();
            if created {
                gb.gart = None;
            } else if let Some(gart) = &mut gb.gart {
                gart[range].copy_from_slice(&previous);
            }
        }
        result
    }
}
