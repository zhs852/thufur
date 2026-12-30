use super::wire::SurfaceEntry;
use crate::base::*;

const FAULT: u32 = THUFUR_EXT_FAULT_MEMORY;
const YIELD: u32 = u32::MAX;
const EVICT_FAILED: i32 = -4;

pub struct Cohere {
    pub offset: u64,
    pub bytes: u64,
    pub invalidate: bool,
    /// The range's bytes are about to be replaced, so a memory object wholly
    /// inside it needs no writeback.
    pub discard: bool,
    pub deadline: i64,
}

/// CPU buffer slots can overlap typed sampling-view IDs. Their cache namespace
/// is disjoint from both native image ranges. These are host IDs only.
pub fn cache_id(slot: u32, format: u32) -> u32 {
    if format == SVGA3D_BUFFER {
        slot | 1 << 31
    } else {
        slot
    }
}

impl State {
    /// A native packet completes all derived source writes before its fence.
    /// Lazy mip generation afterward would place paging behind unrelated
    /// rendering.
    pub fn paging_prepare(&mut self, slots: &[u32]) -> bool {
        slots.iter().all(|&slot| {
            if slot >= self.surface_capacity() {
                return true;
            }
            let surface = self.surface(slot);
            !(surface.defined && surface.cache && surface.autogen_dirty) || self.mips_sync(slot)
        })
    }

    pub fn cache_prepare(&mut self, slot: u32, surface: &Surface) -> i32 {
        if !surface.cache || surface.placed {
            return 0;
        }
        let cpu = if surface.format == SVGA3D_BUFFER {
            if self.cache_stream_define {
                0
            } else {
                surface.width
            }
        } else if surface.render_mips || surface.samples > 1 {
            0
        } else {
            surface.mip_layout.bytes
        };
        let status = self
            .residency()
            .update(cache_id(slot, surface.format), cpu.into());
        if status == 0 && self.extension_display_enabled() {
            self.display_pins();
        }
        status
    }

    pub fn residency_scope(&mut self, begin: bool) -> bool {
        if begin == self.residency_active {
            return true;
        }
        if begin {
            self.display_pins();
            self.residency_epoch += 1;
        }
        if !self.residency().command(begin) {
            return false;
        }
        self.residency_active = begin;
        true
    }

    pub fn cache_evict(&mut self, id: u32) -> i32 {
        if id >= VMSVGA3D_SURFACE_SLOTS && id & 1 << 31 == 0 {
            return if self.dx_sample_view_evict(id) {
                0
            } else {
                EVICT_FAILED
            };
        }
        let slot = id & !(1 << 31);
        if slot >= self.surface_capacity() {
            return EVICT_FAILED;
        }
        let surface = self.surface(slot);
        if !surface.defined || !surface.cache || surface.realization_missing {
            return EVICT_FAILED;
        }
        let (dirty, guest) = (surface.dirty, surface.guest_id);
        self.scanout_order(slot);
        if dirty && self.gb_surface_transfer(guest, true, false).is_err() {
            return EVICT_FAILED;
        }
        if self.surface_unrealize(slot) {
            0
        } else {
            EVICT_FAILED
        }
    }

    pub fn gb_mob_invalidate(&mut self, id: u32) -> bool {
        let segment = self.mob_segment(id, 0, 0);
        self.mob_surfaces(id).into_iter().all(|slot| {
            let surface = *self.surface(slot);
            let bound = surface.defined
                && self
                    .resident::<SurfaceEntry>(surface.guest_id)
                    .is_some_and(|e| e.mob == id);
            if !bound {
                return true;
            }
            let write_back = !surface.realization_missing && surface.dirty && segment;
            (!write_back
                || self
                    .gb_surface_transfer(surface.guest_id, true, false)
                    .is_ok())
                && self.surface_unrealize(slot)
        })
    }

    /// Node-order paging has retired every older GPU writer. Write back the
    /// whole allocation before a partial overwrite, preserving bytes outside
    /// the range. A discard or overwrite may omit this only for an entirely
    /// contained MOB.
    fn cohere(&mut self, slots: &[u32], pass: &Cohere, cursor: &mut u32, image: &mut u64) -> u32 {
        // Preserve slot order and the resume cursor across bounded writeback.
        for &slot in slots {
            if slot < *cursor {
                continue;
            }
            *cursor = slot;
            let surface = *self.surface(slot);
            if !surface.defined || surface.realization_missing {
                continue;
            }
            let Some(entry) = self.resident::<SurfaceEntry>(surface.guest_id) else {
                continue;
            };
            if surface.paging_invalidated {
                continue;
            }
            if self.command_copy()
                && !(if pass.invalidate {
                    self.command_surface_idle(slot)
                } else {
                    self.command_surface_ready(slot)
                })
            {
                return YIELD;
            }
            let preserve = !pass.discard || !self.mob_contained(entry.mob, pass.offset, pass.bytes);
            while preserve && self.surface(slot).dirty && *image != u64::MAX {
                match self.gb_surface_step(surface.guest_id, true, false, image) {
                    Err(_) => return FAULT,
                    Ok(waiting) if waiting || self.now() >= pass.deadline => return YIELD,
                    Ok(_) => {}
                }
            }
            if pass.invalidate && !self.surface_unrealize(slot) {
                return FAULT;
            }
            *image = 0;
            *cursor = slot + 1;
        }
        0
    }

    pub fn segment_cohere(&mut self, pass: &Cohere, cursor: &mut u32, image: &mut u64) -> u32 {
        let slots = self.segment_surfaces(pass.offset, pass.bytes);
        self.cohere(&slots, pass, cursor, image)
    }

    pub fn mob_cohere(
        &mut self,
        mob: u32,
        cursor: &mut u32,
        image: &mut u64,
        deadline: i64,
    ) -> u32 {
        let slots = self.mob_surfaces(mob);
        let pass = Cohere {
            offset: 0,
            bytes: 0,
            invalidate: true,
            discard: false,
            deadline,
        };
        self.cohere(&slots, &pass, cursor, image)
    }
}
