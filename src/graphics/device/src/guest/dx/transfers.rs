use crate::base::*;
use crate::guest::wire::*;
use thufur_svga::draw;
use thufur_svga::guest::{device_storage_format, typeless_format, view_compatible};
use thufur_svga::{pixels, staging, transfer, transfer::CopyStorage};

const CUBE: u32 = 1 << 15;
const ONE_DIMENSIONAL: u32 = 1 << 18;

fn subresource(surface: &Surface, index: u32) -> Option<(u32, u32)> {
    let levels = surface.mip_layout.levels.max(1);
    let (face, level) = (index / levels, index % levels);
    (face < surface.mip_layout.faces.max(1)).then_some((face, level))
}

fn chains(surface: &Surface) -> (u32, u32) {
    (
        surface.mip_layout.levels.max(1),
        surface.mip_layout.faces.max(1),
    )
}

fn extent(size: u32, level: u32) -> u32 {
    (size >> level).max(1)
}

impl State {
    pub fn image(&mut self, sid: u32, index: u32) -> Option<(u32, u32)> {
        let slot = self.slot_of(sid)?;
        subresource(self.surface(slot), index)
    }

    fn convert_image(&mut self, w: &[u32; 16], execute: bool, work: &mut u64) -> R {
        let (Some(from), Some(to)) = (self.image(w[8], w[9]), self.image(w[0], w[1])) else {
            return Err(c"DX convert subresource is unavailable");
        };
        let (src, dst) = (self.surface_lookup(w[8]), self.surface_lookup(w[0]));
        let source = src.and_then(|slot| self.image_layout(slot, from.0, from.1));
        let target = dst.and_then(|slot| self.image_layout(slot, to.0, to.1));
        let (Some(src), Some(dst), Some(mut source), Some(mut target)) = (src, dst, source, target)
        else {
            return Err(c"DX convert image layout is unavailable");
        };
        if let Some(entry) = self.entry::<SurfaceEntry>(w[8]) {
            source.format = entry.format;
        }
        if let Some(entry) = self.entry::<SurfaceEntry>(w[0]) {
            target.format = entry.format;
        }
        let plan = transfer::convert_plan(w, &source, &target)?;
        if !execute {
            let budget = self.graphics_bytes();
            if plan.total > budget - (*work).min(budget) {
                return Err(c"DX convert work byte budget exceeded");
            }
            *work += plan.total;
            return Ok(());
        }
        let mut from_data = vec![0; (plan.surface_slice * u64::from(source.image_depth)) as usize];
        let mut to_data = vec![0; (plan.peer_slice * u64::from(target.image_depth)) as usize];
        let read = |s: &mut Self, slot, (face, level), data: &mut Vec<u8>| {
            s.image_io(slot, face, level, data, false)
        };
        if !read(self, src, from, &mut from_data) || !read(self, dst, to, &mut to_data) {
            return Err(c"DX convert image readback failed");
        }
        staging::copy_rows(&from_data, &mut to_data, &plan, 1, CopyStorage::Peer, false)?;
        if !self.image_io(dst, to.0, to.1, &mut to_data, true) {
            return Err(c"DX convert image upload failed");
        }
        Ok(())
    }

    pub fn resolve(&mut self, w: &[u32], execute: bool) -> R {
        let images = (w.len() == 5 && self.writable_surface(w[0]))
            .then(|| Some((self.image(w[2], w[3])?, self.image(w[0], w[1])?)))
            .flatten();
        let Some(((source_face, source_level), (target_face, target_level))) = images else {
            return Err(c"DX resolve requires defined source and writable target subresources");
        };
        let source_slot = self.surface_lookup(w[2]).unwrap_or(u32::MAX);
        let target_slot = self.surface_lookup(w[0]).unwrap_or(u32::MAX);
        let (source, target) = (*self.surface(source_slot), *self.surface(target_slot));
        let format = device_storage_format(w[4]);
        if source_level != 0
            || source.samples <= 1
            || target.samples > 1
            || target.depth != 1
            || target.flags & CUBE != 0
            || source.width != extent(target.width, target_level)
            || source.height != extent(target.height, target_level)
            || typeless_format(w[4])
            || pixels::render_unit(format) == 0
            || pixels::texel_type(format) != 0
            || !view_compatible(source.format, format)
            || !view_compatible(target.format, format)
        {
            return Err(c"DX resolve requires matching typed color images and multisample source");
        }
        if execute {
            let resolved = self.multisample().resolve(
                source_slot,
                source_face,
                target_slot,
                target_face,
                target_level,
                w[4],
            );
            if !resolved {
                return Err(c"DX multisample resolve failed");
            }
            self.autogen_stale(target_slot, target_level);
            self.command_surface_write(target_slot);
        }
        Ok(())
    }

    fn dx_generate_mips(&mut self, cid: u32, w: &[u32], execute: bool) -> R {
        let view = match w {
            &[id] => self.dx_entry::<DxResourceView>(cid, id).map(|view| view.0),
            _ => None,
        };
        if view.is_some_and(|view| !self.writable_surface(view.resource)) {
            return Err(c"DX mip generation destination is not writable");
        }
        let slot = view.and_then(|view| self.slot_of(view.resource));
        let (Some(view), Some(slot)) = (view, slot) else {
            return Err(c"DX mip generation requires an available image view");
        };
        let surface = *self.surface(slot);
        let format = view.format;
        let interpreted = device_storage_format(format);
        let [first_level, first_layer, levels, layers, _] = view.range;
        let (total_levels, total_layers) = chains(&surface);
        // Legacy guest resources use the complete autogen route.
        if surface.autogen_filter != 0
            && (first_level, first_layer, layers) == (0, 0, 1)
            && levels == surface.mip_layout.levels
            && !typeless_format(format)
            && interpreted == surface.format
            && pixels::texel_type(interpreted) == 0
        {
            return if execute {
                self.generate_mips(slot, surface.autogen_filter)
            } else {
                Ok(())
            };
        }
        let dimension = match surface.flags {
            flags if flags & CUBE != 0 => 4,
            flags if flags & ONE_DIMENSIONAL != 0 => 2,
            _ => 3,
        };
        if view.dimension != dimension
            || (dimension == 2 && surface.height != 1)
            || layers == 0
            || first_layer >= total_layers
            || layers > total_layers - first_layer
            || levels == 0
            || first_level >= total_levels
            || levels > total_levels - first_level
            || surface.samples > 1
            || surface.autogen_filter != 0
            || typeless_format(format)
            || !view_compatible(surface.format, interpreted)
            || pixels::render_unit(interpreted) == 0
            || pixels::texel_type(interpreted) != 0
        {
            return Err(c"DX mip generation requires a bounded typed color view");
        }
        if !execute || levels == 1 {
            return Ok(());
        }
        let range = draw::TextureView {
            first_level,
            levels,
            first_layer,
            layers,
        };
        if !self.surface_resident(slot) || !self.mipmaps().generate_view(slot, format, range) {
            return Err(c"DX mip view generation failed");
        }
        self.command_surface_write(slot);
        Ok(())
    }

    pub fn present(&mut self, w: &[u32]) -> R {
        if w.len() == 17 && !self.writable_surface(w[2]) {
            return Err(c"DX present blit destination is not writable");
        }
        let images = (w.len() == 17 && w[16] & !1 == 0)
            .then(|| Some((self.image(w[0], w[1])?, self.image(w[2], w[3])?)))
            .flatten();
        let Some(((source_face, source_level), (target_face, target_level))) = images else {
            return Err(c"invalid DX present blit image, length or conversion mode");
        };
        let mut blit = vec![
            w[0],
            source_face,
            source_level,
            w[2],
            target_face,
            target_level,
        ];
        blit.extend_from_slice(&w[4..16]);
        blit.push(w[16] & 1);
        let errors = self.stat_errors;
        self.stretch_words(&blit);
        if errors == self.stat_errors {
            Ok(())
        } else {
            Err(c"DX present blit failed")
        }
    }

    fn convert(&mut self, cmd: u32, w: &[u32], execute: bool) -> R {
        let whole = cmd == SVGA_3D_CMD_DX_PRED_CONVERT;
        if w.len() != if whole { 2 } else { 16 } {
            return Err(c"invalid DX convert command length");
        }
        let (src, dst) = (w[if whole { 1 } else { 8 }], w[0]);
        let slots = self.slot_of(src).zip(self.slot_of(dst));
        let Some((source, target)) = slots.filter(|_| src != dst && self.writable_surface(dst))
        else {
            return Err(c"DX convert requires distinct source and writable target images");
        };
        let buffers = self.buffer(source).is_some() || self.buffer(target).is_some();
        let (source, target) = (*self.surface(source), *self.surface(target));
        let (levels, faces) = chains(&source);
        if buffers
            || source.samples > 1
            || target.samples > 1
            || (source.flags ^ target.flags) & CUBE != 0
            || (whole && chains(&target) != (levels, faces))
        {
            return Err(c"DX convert requires matching single-sample image resources");
        }
        let mut region = [0; 16];
        if whole {
            (region[0], region[8]) = (dst, src);
        } else {
            region.copy_from_slice(w);
        }
        let mut work = 0;
        for pass in 0..if execute { 2 } else { 1 } {
            for face in 0..if whole { faces } else { 1 } {
                for level in 0..if whole { levels } else { 1 } {
                    if whole {
                        region[1] = face * levels + level;
                        region[9] = region[1];
                        region[5..8].copy_from_slice(
                            &[target.width, target.height, target.depth]
                                .map(|size| extent(size, level)),
                        );
                        region[13..16].copy_from_slice(
                            &[source.width, source.height, source.depth]
                                .map(|size| extent(size, level)),
                        );
                    }
                    self.convert_image(&region, pass == 1, &mut work)?;
                }
            }
        }
        Ok(())
    }

    fn copy_buffer(&mut self, slots: (u32, u32), w: &[u32], whole: bool, execute: bool) -> R {
        let (source, target) = (*self.surface(slots.0), *self.surface(slots.1));
        if !self.buffer(slots.0).is_some() || !self.buffer(slots.1).is_some() {
            return Err(c"DX image copy requires matching buffers or image resources");
        }
        let (from, to, bytes) = if whole {
            (0, 0, source.width)
        } else {
            (w[10], w[4], w[7])
        };
        let region_one_dimensional = whole
            || (w[1] == 0
                && w[3] == 0
                && w[5..7] == [0, 0]
                && w[8..10] == [1, 1]
                && w[11..13] == [0, 0]);
        if (whole && source.width != target.width)
            || !region_one_dimensional
            || bytes == 0
            || u64::from(from) + u64::from(bytes) > source.width.into()
            || u64::from(to) + u64::from(bytes) > target.width.into()
        {
            return Err(c"DX buffer copy range is invalid");
        }
        if !execute {
            return Ok(());
        }
        let gpu_users = source.stream_user > self.stream_generation
            || target.stream_user > self.stream_generation;
        if self.native() && self.stream_pending && gpu_users {
            match self.command_publish() {
                Status::Done => {}
                Status::Pending => return Ok(()),
                Status::Failed(_) => return Err(c"DX buffer copy synchronization failed"),
            }
        }
        if !self.stream_surface_sync(slots.0) || !self.stream_surface_sync(slots.1) {
            return Err(c"DX buffer copy synchronization failed");
        }
        self.copy_buffer_bytes(slots, from, to, bytes);
        Ok(())
    }

    pub fn copy(&mut self, cmd: u32, w: &[u32], execute: bool) -> R {
        let whole = cmd == SVGA_3D_CMD_DX_PRED_COPY;
        if w.len() != if whole { 2 } else { 13 } {
            return Err(c"invalid DX image copy length");
        }
        let (src, dst) = (w[if whole { 1 } else { 2 }], w[0]);
        if !self.writable_surface(dst) {
            return Err(c"DX copy destination is not writable");
        }
        let Some((source_slot, target_slot)) = self.slot_of(src).zip(self.slot_of(dst)) else {
            return Err(c"DX copy resources are unavailable");
        };
        let (source, target) = (*self.surface(source_slot), *self.surface(target_slot));
        if self.buffer(source_slot).is_some() || self.buffer(target_slot).is_some() {
            return self.copy_buffer((source_slot, target_slot), w, whole, execute);
        }
        let (levels, faces) = chains(&source);
        let same_size = (source.width, source.height, source.depth)
            == (target.width, target.height, target.depth);
        if whole && (!same_size || chains(&target) != (levels, faces)) {
            return Err(c"DX whole image copy requires matching subresources");
        }
        let mut copy = [0; 15];
        (copy[0], copy[3]) = (src, dst);
        if !whole {
            let Some((from, to)) = self.image(src, w[3]).zip(self.image(dst, w[1])) else {
                return Err(c"DX copy subresource is unavailable");
            };
            (copy[1], copy[2], copy[4], copy[5]) = (from.0, from.1, to.0, to.1);
            copy[6..].copy_from_slice(&w[4..13]);
        }
        // Validate the complete subresource list before the first copy. A
        // skipped predicate still has to reject malformed commands and missing
        // resources.
        for pass in 0..if execute { 2 } else { 1 } {
            for face in 0..if whole { faces } else { 1 } {
                for level in 0..if whole { levels } else { 1 } {
                    if whole {
                        (copy[1], copy[2], copy[4], copy[5]) = (face, level, face, level);
                        copy[9..12].copy_from_slice(
                            &[source.width, source.height, source.depth]
                                .map(|size| extent(size, level)),
                        );
                    }
                    let errors = self.stat_errors;
                    self.copy_execute(&copy, pass == 1, true);
                    if errors != self.stat_errors {
                        return Err(c"DX image copy failed");
                    }
                }
            }
        }
        Ok(())
    }

    /// The host orders every copy, so the unsynchronized flag is a no-op.
    fn staging(&mut self, cmd: u32, w: &[u32], execute: bool) -> R {
        const READBACK: u32 = 1;
        const UNSYNCHRONIZED: u32 = 1 << 8;
        let Some((&flags, w)) = w.split_last() else {
            return Err(c"invalid DX staging command length");
        };
        if flags & !(READBACK | UNSYNCHRONIZED) != 0 {
            return Err(c"DX staging flags are unsupported");
        }
        let region = match cmd {
            SVGA_3D_CMD_DX_PRED_STAGING_CONVERT_REGION => {
                self.convert(SVGA_3D_CMD_DX_PRED_CONVERT_REGION, w, execute)?;
                w[2..8].first_chunk::<6>().map(|region| (w[1], region))
            }
            SVGA_3D_CMD_DX_PRED_STAGING_CONVERT => {
                self.convert(SVGA_3D_CMD_DX_PRED_CONVERT, w, execute)?;
                None
            }
            SVGA_3D_CMD_DX_PRED_STAGING_COPY_REGION => {
                self.copy(SVGA_3D_CMD_DX_PRED_COPY_REGION, w, execute)?;
                w[4..10].first_chunk::<6>().map(|region| (w[1], region))
            }
            _ => {
                self.copy(SVGA_3D_CMD_DX_PRED_COPY, w, execute)?;
                None
            }
        };
        if execute && flags & READBACK != 0 {
            self.staging_readback(w[0], region)?;
        }
        Ok(())
    }

    pub fn dx_transfer_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let cid = self.selected_dx();
        let mut execute = true;
        if cmd != SVGA_3D_CMD_DX_PRESENTBLT {
            if !self.dx_exists(cid) {
                return Err(c"DX transfer requires a selected context");
            }
            execute = matches!(
                cmd,
                SVGA_3D_CMD_DX_RESOLVE_COPY | SVGA_3D_CMD_DX_STAGING_COPY
            ) || !self.dx_predicated(cid);
            if self.command_waiting || self.batch_failed {
                return Ok(());
            }
        }
        match cmd {
            SVGA_3D_CMD_DX_RESOLVE_COPY | SVGA_3D_CMD_DX_PRED_RESOLVE_COPY => {
                self.resolve(w, execute)
            }
            SVGA_3D_CMD_DX_PRED_TRANSFER_FROM_BUFFER => self.gb_buffer_transfer(cmd, w, execute),
            SVGA_3D_CMD_DX_GENMIPS => self.dx_generate_mips(cid, w, execute),
            SVGA_3D_CMD_DX_PRESENTBLT => self.present(w),
            SVGA_3D_CMD_DX_PRED_CONVERT | SVGA_3D_CMD_DX_PRED_CONVERT_REGION => {
                self.convert(cmd, w, execute)
            }
            SVGA_3D_CMD_DX_PRED_STAGING_COPY
            | SVGA_3D_CMD_DX_STAGING_COPY
            | SVGA_3D_CMD_DX_PRED_STAGING_COPY_REGION
            | SVGA_3D_CMD_DX_PRED_STAGING_CONVERT_REGION
            | SVGA_3D_CMD_DX_PRED_STAGING_CONVERT => self.staging(cmd, w, execute),
            _ => self.copy(cmd, w, execute),
        }
    }
}
