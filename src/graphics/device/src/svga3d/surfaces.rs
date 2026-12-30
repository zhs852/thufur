use crate::{
    base::*,
    guest::{cache_id, wire::SurfaceEntry},
};
use std::{
    alloc::{Layout, alloc_zeroed},
    ffi::CStr,
    mem, ptr,
};
use thufur_svga::{format, mips, pixels};

impl Surface {
    pub fn is_buffer(&self) -> bool {
        self.format == SVGA3D_BUFFER
    }

    pub fn cache_id(&self, slot: u32) -> u32 {
        cache_id(slot, self.format)
    }

    pub fn backend_bytes(&self, shared: bool) -> u64 {
        if self.realization_missing || self.cache {
            return 0;
        }
        if self.is_buffer() {
            return u64::from(self.width) + if shared { 8 } else { 0 };
        }
        let texels = u64::from(self.width) * u64::from(self.height);
        let layout = &self.mip_layout;
        if self.samples > 1 {
            // Native planes and the state transfer's buffers.
            let unit = pixels::render_unit(self.format);
            let per_sample = if unit != 0 {
                unit * 3
            } else if self.format == SVGA3D_Z_D32 {
                16
            } else if format::depth16(self.format) {
                10
            } else if format::stencil(self.format) {
                13
            } else {
                12
            };
            return texels
                * u64::from(self.samples)
                * u64::from(layout.faces.max(1))
                * u64::from(per_sample);
        }
        if layout.bytes != 0 {
            let depth_unit = pixels::depth::planes::unit(self.format);
            if self.render_mips && depth_unit != 0 {
                let native = match pixels::depth::planes::storage_format(self.format) {
                    61 => 13,
                    7 => 8,
                    8 => 2,
                    76 => 4,
                    _ => 5,
                };
                return u64::from(layout.bytes) / u64::from(depth_unit) * (native + 1);
            }
            if format::video(self.format) {
                return layout.bytes.into();
            }
            let unit = match pixels::texel_unit(self.format) {
                0 => 4,
                unit => unit,
            };
            let kind = mips::texture_kind(self.flags, self.depth, layout.faces);
            let extent = if kind == mips::TextureKind::Array {
                layout.faces
            } else {
                self.depth
            };
            let native =
                mips::texture_size(self.width, self.height, extent, kind, layout.levels, unit)
                    .unwrap_or(0);
            let storage = pixels::texel_storage_unit(self.format);
            let sampled = if storage != 0 && storage != unit {
                native + native / u64::from(unit) * u64::from(storage)
            } else {
                native
            };
            // Backends charge color sampling masks and sRGB copies on
            // allocation.
            return sampled
                + if self.render_mips {
                    0
                } else {
                    u64::from(layout.bytes)
                };
        }
        texels
            * if format::depth16(self.format) {
                2 + 17
            } else if format::packed_depth(self.format) {
                9 + 17
            } else {
                4
            }
    }

    pub fn cpu_bytes(&self, storage: &Storage) -> u64 {
        if self.cache || self.realization_missing {
            0
        } else if matches!(storage.buffer, Buffer::Cpu(_)) {
            self.width.into()
        } else if storage.mips.is_some() {
            self.mip_layout.bytes.into()
        } else {
            0
        }
    }
}

/// Uses `alloc_zeroed` so the OS demand-zeroes pages on first touch.
pub fn zeroed_storage(bytes: u64) -> Option<Box<[u8]>> {
    let bytes = usize::try_from(bytes).ok()?;
    if bytes == 0 {
        return Some(Box::default());
    }
    let layout = Layout::array::<u8>(bytes).ok()?;
    // SAFETY: The layout has a size.
    let data = ptr::NonNull::new(unsafe { alloc_zeroed(layout) })?;
    let data = ptr::slice_from_raw_parts_mut(data.as_ptr(), bytes);
    // SAFETY: The global allocator made `bytes` initialized bytes for
    // this layout, which the box now owns.
    Some(unsafe { Box::from_raw(data) })
}

impl State {
    pub fn graphics_bytes(&self) -> u64 {
        u64::from(self.graphics_memory_mb) << 20
    }

    pub fn resource_limit(&self) -> u32 {
        thufur_svga::resource_limit(self.graphics_bytes())
    }

    pub fn resource_fits(&mut self, replaced: u64, added: u64) -> bool {
        let budget = self.graphics_bytes();
        let framebuffer = self.framebuffer_bytes();
        framebuffer <= budget
            && thufur_svga::resource_fits(
                budget - framebuffer,
                self.resource_bytes,
                replaced,
                added,
            )
    }

    pub fn trace_pixels(&self, operation: &CStr, sid: u32, pixels: &[u8]) {
        if !tracing_vmware_3d_pixel_stats() {
            return;
        }
        let (rgb, alpha) = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .fold((0, 0), |(rgb, alpha), pixel| {
                (
                    rgb + u32::from(pixel[..3] != [0; 3]),
                    alpha + u32::from(pixel[3] != 0),
                )
            });
        let crc = crc32c(0, pixels);
        trace_vmware_3d_pixel_stats(operation, sid, pixels.len() as u32, crc, rgb, alpha);
    }

    fn surface_backend_bytes(&self, slot: u32) -> u64 {
        let shared = self.buffer(slot).handle().is_some();
        self.surface(slot).backend_bytes(shared)
    }

    pub(super) fn surface_cpu_bytes(&self, slot: u32) -> u64 {
        self.surface(slot).cpu_bytes(self.storage(slot))
    }

    pub(super) fn replaced_bytes(&self, slot: u32) -> u64 {
        if self.surface(slot).defined {
            self.surface_backend_bytes(slot)
        } else {
            0
        }
    }

    pub(super) fn backend_image(&self, slot: u32) -> bool {
        !self.buffer(slot).is_some()
            && (self.mips(slot).is_none() || self.surface(slot).luminance_texture)
    }

    pub fn trace_depth(&self, slot: u32, operation: &CStr) {
        if tracing_vmware_3d_depth() {
            let surface = self.surface(slot);
            let pixels = self.mips(slot).unwrap_or_default();
            let hash = if pixels.is_empty() {
                0
            } else {
                crc32c(0, pixels)
            };
            trace_vmware_3d_depth(
                operation,
                surface.guest_id,
                pixels.len() as u32,
                self.resource_bytes,
                hash,
            );
        }
    }

    /// Returns `Some(true)` when the caller must call `cpu_finish`,
    /// `Some(false)` when no reservation was needed.
    pub fn cpu_reserve(&mut self, old: u64, new: u64) -> Option<bool> {
        if old == 0 && new == 0 {
            return Some(false);
        }
        let residency = self.residency();
        if self.cpu_replacing || !residency.cpu(old, new) {
            return None;
        }
        self.cpu_replacing = true;
        Some(true)
    }

    pub fn cpu_finish(&mut self, commit: bool) {
        self.residency().cpu_finish(commit);
        self.cpu_replacing = false;
    }

    pub fn cpu_replace<T, E: From<&'static CStr>>(
        &mut self,
        old: u64,
        new: u64,
        refused: &'static CStr,
        work: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let held = self.cpu_reserve(old, new).ok_or(refused)?;
        let result = work(self);
        if held {
            self.cpu_finish(result.is_ok());
        }
        result
    }

    fn release(&mut self, slot: u32) {
        let surface = *self.surface(slot);
        self.surface_mut(slot).paging_invalidated = false;
        if surface.defined {
            self.dx_sampling_invalidate(slot);
            if surface.is_buffer() || pixels::compressed::unit(surface.format).is_some() {
                self.dx_sample_views_invalidate(surface.guest_id);
            }
        }
        let held = !self.cpu_replacing && {
            let reserved = self.cpu_reserve(self.surface_cpu_bytes(slot), 0);
            assert!(reserved.is_some(), "releasing CPU bytes is always admitted");
            reserved == Some(true)
        };
        if surface.defined {
            self.resource_bytes -= self.surface_backend_bytes(slot);
        }
        let storage = mem::take(self.storage_mut(slot));
        if storage.buffer.is_some() {
            self.buffer_bytes -= u64::from(surface.width);
            if let Some(stream) = storage.buffer.handle() {
                self.stream().release_buffer(stream);
            }
        }
        if surface.cache && !surface.realization_missing {
            if !surface.is_buffer() {
                self.backend().surface_destroy(slot);
            }
            self.residency().remove(surface.cache_id(slot));
        }
        if held {
            self.cpu_finish(true);
        }
    }

    pub fn surfaces_clear(&mut self) {
        self.d3d12_clear();
        for slot in 0..self.surface_capacity() {
            self.release(slot);
        }
        self.surfaces = Vec::new();
        self.paging_invalidations.clear();
        self.stream_pending = false;
        self.stream_written = false;
        self.surface_ids.clear();
        trace_vmware_3d_buffer(c"clear-all", u32::MAX, 0, self.buffer_bytes);
        trace_vmware_3d_depth(c"clear-all", u32::MAX, 0, self.resource_bytes, 0);
        trace_vmware_3d_luminance_mips(c"clear-all", u32::MAX, 0, 0, self.resource_bytes);
        trace_vmware_3d_alpha_mips(c"clear-all", u32::MAX, 0, 0, self.resource_bytes);
        trace_vmware_3d_color_mips(c"clear-all", u32::MAX, 0, 0, self.resource_bytes);
    }

    pub fn surfaces_allocate(&mut self, capacity: u32) -> Option<()> {
        let mut surfaces = Vec::new();
        surfaces.try_reserve_exact(capacity as usize).ok()?;
        surfaces.resize_with(capacity as usize, Slot::default);
        (self.surfaces, self.surface_ids) = (surfaces, Default::default());
        Some(())
    }

    pub fn surface_name(&mut self, guest_id: u32, slot: u32) {
        self.surface_ids.insert(guest_id, slot);
    }

    pub fn surface_forget(&mut self, guest_id: u32) {
        self.surface_ids.remove(&guest_id);
    }

    pub fn surface_named(&self, guest_id: u32) -> bool {
        self.surface_ids.contains_key(&guest_id)
    }

    /// Slots above the renderer's range hold CPU metadata, never backend IDs.
    pub fn surface_lookup(&mut self, guest_id: u32) -> Option<u32> {
        if guest_id == u32::MAX || !self.extension_access(THUFUR_EXT_OBJECT_SURFACE, guest_id) {
            return None;
        }
        self.surface_ids.get(&guest_id).copied()
    }

    pub fn surface_resident(&mut self, slot: u32) -> bool {
        let resident = self.defined(slot).is_some()
            && self.extension_access(THUFUR_EXT_OBJECT_SURFACE, self.surface(slot).guest_id)
            && (!self.surface(slot).realization_missing || self.gb_surface_realize(slot));
        if !resident {
            return false;
        }
        self.command_surface_use(slot);
        let surface = *self.surface(slot);
        if surface.cache
            && !surface.placed
            && self.readback_source == Readback::None
            && !(self.residency_active && surface.touch_epoch == self.residency_epoch)
        {
            self.surface_mut(slot).touch_epoch = self.residency_epoch;
            self.residency().touch(surface.cache_id(slot));
        }
        true
    }

    pub fn surface_slot(&mut self, guest_id: u32) -> Option<u32> {
        self.surface_lookup(guest_id)
            .filter(|&slot| self.surface_resident(slot))
    }

    pub fn surface_guest(&self, slot: u32) -> Option<u32> {
        self.defined(slot).map(|surface| surface.guest_id)
    }

    /// Keeps the definition and bindings: only storage is cached, and the
    /// backend retires encoded storage.
    pub fn surface_unrealize(&mut self, slot: u32) -> bool {
        let surface = *self.surface(slot);
        if surface.realization_missing {
            return true;
        }
        // A placed buffer has no stream-output count to keep.
        let counted = self.buffer(slot).handle().filter(|_| !surface.placed);
        if self.command_copy() {
            if !surface.cache {
                return false;
            }
            if let Some(stream) = counted {
                let Some(filled) = self.copies().fill(stream) else {
                    return false;
                };
                self.surface_mut(slot).stream_filled = filled;
            }
            let surface = self.surface_mut(slot);
            surface.stream_initialized |= counted.is_some();
            if !surface.paging_invalidated {
                surface.paging_invalidated = true;
                self.paging_invalidations.push(slot);
            }
            self.surface_mut(slot).dirty = false;
            return true;
        }
        if let Some(stream) = counted.filter(|_| !surface.paging_invalidated) {
            let Some(filled) = self.stream().fill(stream) else {
                return false;
            };
            let surface = self.surface_mut(slot);
            surface.stream_filled = filled;
            surface.stream_initialized = true;
        }
        if !surface.is_buffer() && (self.mips(slot).is_none() || surface.luminance_texture) {
            self.backend().surface_destroy(slot);
        }
        self.release(slot);
        let surface = self.surface_mut(slot);
        surface.realization_missing = true;
        surface.dirty = false;
        surface.luminance_texture = false;
        surface.luminance_dirty = true;
        trace_vmware_3d_backend_state(c"unrealize", self.backend().allocated_bytes());
        true
    }

    /// Copy invalidation never enters an unrelated draw worker's monitor, so
    /// storage stays charged and owned until the next render frontend turn.
    pub fn paging_release(&mut self) -> bool {
        if self.paging_invalidations.is_empty() {
            return true;
        }
        assert!(!self.command_copy());
        for slot in self.paging_invalidations.clone() {
            if self
                .defined(slot)
                .is_some_and(|surface| surface.paging_invalidated)
                && !self.surface_unrealize(slot)
            {
                return false;
            }
        }
        self.paging_invalidations.clear();
        true
    }

    pub(crate) fn surface_reserve(&mut self, slot: u32) -> bool {
        let old = self.surface_capacity();
        if slot < old {
            return true;
        }
        let mut capacity = old.max(64);
        while capacity <= slot {
            capacity *= 2;
        }
        let capacity = capacity.min(self.buffer_capacity);
        if self
            .surfaces
            .try_reserve_exact((capacity - old) as usize)
            .is_err()
        {
            return false;
        }
        self.surfaces.resize_with(capacity as usize, Slot::default);
        true
    }

    /// Replacements keep their slot; buffers allocate above `image_capacity`
    /// to spare scarce backend image IDs.
    pub(super) fn definition_slot(
        &mut self,
        guest_id: u32,
        buffer: bool,
    ) -> Option<(u32, Option<u32>)> {
        let limit = if buffer {
            self.buffer_capacity
        } else {
            self.image_capacity
        };
        let old = self.surface_lookup(guest_id);
        if let Some(old) = old {
            let surface = *self.surface(old);
            if surface.cache
                && !surface.realization_missing
                && self.cache_evict(surface.cache_id(old)) != 0
            {
                return None;
            }
            if old < limit {
                return Some((old, Some(old)));
            }
        }
        let free = |slot: &u32| self.defined(*slot).is_none();
        let slot = buffer
            .then(|| (self.image_capacity..limit).find(free))
            .flatten()
            .or_else(|| Some(guest_id).filter(|id| *id < self.image_capacity && free(id)))
            .or_else(|| (0..limit).find(free))?;
        self.surface_reserve(slot).then_some((slot, old))
    }

    pub(super) fn surface_commit(
        &mut self,
        slot: u32,
        old: Option<u32>,
        next: Surface,
        storage: Storage,
    ) {
        if let Some(old) = old {
            self.d3d12_forget_views(old);
            let surface = *self.surface(old);
            if next.realization_missing
                && !surface.is_buffer()
                && (self.mips(old).is_none() || surface.luminance_texture)
            {
                self.backend().surface_destroy(old);
            }
            if old != slot {
                // Only an unbindable CPU buffer can occupy an extended slot.
                assert!(old >= self.image_capacity && surface.is_buffer());
                trace_vmware_3d_surface_relocate(next.guest_id, old, slot);
            }
            self.release(old);
            *self.surface_mut(old) = Surface::zeroed();
        }
        self.surfaces[slot as usize] = Slot {
            surface: next,
            storage,
        };
        self.command_surface_write(slot);
        self.surface_mut(slot).dirty = !next.realization_missing;
        self.surface_ids.insert(next.guest_id, slot);
        if next.initial {
            trace_vmware_3d_backend_state(c"define-metadata", self.backend().allocated_bytes());
        }
    }

    pub fn surface_destroy(&mut self, payload_bytes: u32) {
        let mut sid = u32::MAX;
        for i in 0..payload_bytes / 4 {
            let value = self.fifo_read();
            if i == 0 {
                sid = value;
            }
        }
        if payload_bytes != 4 {
            self.stat_errors += 1;
            let reason = c"invalid destroy length";
            self.command_error(SVGA_3D_CMD_SURFACE_DESTROY, payload_bytes, reason);
            return;
        }
        self.surface_destroy_id(sid);
    }

    pub fn surface_destroy_id(&mut self, sid: u32) {
        if sid == u32::MAX {
            self.stat_errors += 1;
            trace_vmware_3d_surface_error(sid, c"surface id exceeds local limit");
            return;
        }
        let Some(slot) = self.surface_lookup(sid) else {
            self.stat_errors += 1;
            trace_vmware_3d_surface_error(sid, c"surface is not defined");
            return;
        };
        self.scanout_order(slot);
        self.d3d12_forget_views(slot);
        if let Some(entry) = self
            .resident::<SurfaceEntry>(sid)
            .filter(|entry| entry.format != 0)
        {
            self.surface_binding(sid, entry.mob, u32::MAX);
        }
        let surface = *self.surface(slot);
        if surface.mip_layout.levels != 0 {
            if surface.render_mips || surface.luminance_texture {
                self.backend().surface_destroy(slot);
                trace_vmware_3d_backend_state(c"destroy", self.backend().allocated_bytes());
            }
            self.release(slot);
            let total = self.resource_bytes;
            if surface.format == SVGA3D_Z_D16 {
                self.trace_depth(slot, c"destroy");
            } else if matches!(surface.format, SVGA3D_A8R8G8B8 | SVGA3D_X8R8G8B8 | 3..=6) {
                trace_vmware_3d_color_mips(c"destroy", sid, 0, 0, total);
            } else if surface.format == SVGA3D_LUMINANCE8 {
                trace_vmware_3d_luminance_mips(c"destroy", sid, 0, 0, total);
            } else {
                trace_vmware_3d_alpha_mips(c"destroy", sid, 0, 0, total);
            }
        } else if self.buffer(slot).is_some() {
            self.release(slot);
            trace_vmware_3d_buffer(c"destroy", sid, 0, self.buffer_bytes);
        } else {
            self.backend().surface_destroy(slot);
            self.release(slot);
            trace_vmware_3d_backend_state(c"destroy", self.backend().allocated_bytes());
        }
        *self.surface_mut(slot) = Surface::zeroed();
        self.surface_ids.remove(&sid);
        let bound = slot + 1;
        for c in self.contexts.iter_mut() {
            if c.depth_target == bound {
                (c.depth_target, c.depth_face, c.depth_level) = (0, 0, 0);
            }
            if c.stencil_target == bound {
                (c.stencil_target, c.stencil_face, c.stencil_level) = (0, 0, 0);
            }
            if c.target == bound {
                (c.target, c.target_face, c.target_level) = (0, 0, 0);
            }
            for i in 0..c.color_targets.len() {
                if c.color_targets[i] == bound {
                    (c.color_targets[i], c.color_faces[i], c.color_levels[i]) = (0, 0, 0);
                }
            }
            c.texture
                .iter_mut()
                .filter(|texture| **texture == bound)
                .for_each(|texture| *texture = 0);
        }
        trace_vmware_3d_surface_destroy(sid);
    }

    pub fn stream_buffer(&mut self, slot: u32) -> R {
        if !self.surface_resident(slot) {
            return Err(c"buffer allocation is not resident");
        }
        let generation = self.stream_generation + 1;
        let surface = self.surface_mut(slot);
        surface.stream_user = generation;
        let surface = *surface;
        if self.buffer(slot).handle().is_some() {
            return Ok(());
        }
        if !self.buffer(slot).is_some() || (!surface.cache && !self.resource_fits(0, 8)) {
            return Err(c"shared buffer backing or allocation budget is unavailable");
        }
        let refused = c"shared buffer CPU replacement budget is unavailable";
        let held = self.surface_cpu_bytes(slot);
        self.cpu_replace(held, 0, refused, |s| {
            let (residency, stream) = (s.residency(), s.stream());
            let bytes = s.buffer_bytes(slot).unwrap_or_default();
            let shared = if surface.cache {
                residency.buffer(surface.cache_id(slot), surface.width, Some(bytes))
            } else {
                stream.buffer(surface.width, bytes)
            }
            .ok_or(c"native shared buffer allocation failed")?;
            let handle = shared.native();
            if surface.stream_initialized && !stream.restore_fill(handle, surface.stream_filled) {
                stream.release_buffer(handle);
                return Err(c"native shared buffer counter restore failed");
            }
            if surface.cache {
                residency.update(surface.cache_id(slot), 0);
            }
            s.storage_mut(slot).buffer = shared;
            Ok(())
        })?;
        self.surface_mut(slot).stream_initialized = true;
        if !surface.cache {
            self.resource_bytes += 8;
        }
        Ok(())
    }
}
