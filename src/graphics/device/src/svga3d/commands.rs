use crate::{base::*, host::Access};
use std::{ffi::CStr, fmt::Write};
use thufur_driver_protocol::allocation::resource::copy_compatible;
use thufur_svga::{
    format, mips, pixels, staging,
    transfer::{self, Layout, Stretch},
};

/// Bytes of a query result: its size, its state and the samples counted.
const QUERY_RESULT: usize = 12;

const MIP_CHAIN: &CStr = c"GENERATE_MIPMAPS requires a color chain and point or linear filtering";

pub fn diagnostic_shader(cid: u32, stage: u32, id: u32, data: &[u8], detail: &mut String) {
    let (bytes, crc) = (data.len(), crc32c(0, data));
    let _ = writeln!(
        detail,
        "shader cid={cid} stage={stage} id={id} bytes={bytes} crc32c={crc:08x}"
    );
    for (index, chunk) in data.chunks(64).enumerate() {
        let hex: String = chunk.iter().map(|byte| format!("{byte:02x}")).collect();
        let offset = index * 64;
        let _ = writeln!(
            detail,
            "shader_bytes stage={stage} id={id} offset={offset} data={hex}"
        );
    }
}

fn box_region(target: &Layout, size: &[u32]) -> Layout {
    Layout {
        image_width: size[0],
        image_height: size[1],
        image_depth: size[2],
        ..*target
    }
}

impl State {
    pub fn command_error(&mut self, cmd: u32, bytes: u32, reason: &CStr) {
        self.diagnostic_reason.clear();
        self.diagnostic_reason.push_str(&reason.to_string_lossy());
        trace_vmware_3d_command_error(cmd, bytes, reason);
    }

    pub fn reject(&mut self, cmd: u32, bytes: u32, reason: &CStr) {
        self.stat_errors += 1;
        self.command_error(cmd, bytes, reason);
    }

    fn fifo_peek(&self, at: u32) -> u32 {
        let span = self.fifo_max - self.fifo_min;
        let offset = self.fifo_min + (self.fifo_stop - self.fifo_min + at) % span;
        // SAFETY: The offset lies within the FIFO's checked command range.
        unsafe { *self.fifo_ptr.cast::<u32>().add(offset as usize >> 2) }
    }

    pub fn fixed_request(&mut self, cmd: u32, words: u32) {
        if tracing_vmware_3d_command_word() {
            for i in 0..words.min(3 + VMSVGA3D_SHADER_BYTES / 4) {
                trace_vmware_3d_command_word(cmd, i, self.fifo_peek(i * 4));
            }
        }
        let traced = matches!(
            cmd,
            SVGA_3D_CMD_SURFACE_STRETCHBLT
                | SVGA_3D_CMD_SETRENDERTARGET
                | SVGA_3D_CMD_CLEAR
                | SVGA_3D_CMD_SETTEXTURESTATE
                | SVGA_3D_CMD_DRAW_PRIMITIVES
                | SVGA_3D_CMD_SETLIGHTDATA
                | SVGA_3D_CMD_SETLIGHTENABLED
                | SVGA_3D_CMD_SETTRANSFORM
                | SVGA_3D_CMD_SETMATERIAL
        );
        if !traced || words == 0 || words > 1 + THUFUR_SAMPLERS * 6 * 3 {
            return;
        }
        let w: Vec<u32> = (0..words).map(|i| self.fifo_peek(i * 4)).collect();
        let n = w.len();
        match cmd {
            SVGA_3D_CMD_SURFACE_STRETCHBLT if n == 19 => {
                w.iter()
                    .enumerate()
                    .for_each(|(i, &word)| trace_vmware_3d_stretch_word(i as u32, word));
            }
            SVGA_3D_CMD_SETLIGHTDATA | SVGA_3D_CMD_SETLIGHTENABLED
                if n == 31 && cmd == SVGA_3D_CMD_SETLIGHTDATA
                    || n == 3 && cmd == SVGA_3D_CMD_SETLIGHTENABLED =>
            {
                for (i, &word) in w[2..].iter().enumerate() {
                    trace_vmware_3d_light_request(cmd, w[0], w[1], i as u32, word);
                }
            }
            SVGA_3D_CMD_SETRENDERTARGET if n == 5 => {
                trace_vmware_3d_target_request(w[0], w[1], w[2], w[3], w[4])
            }
            SVGA_3D_CMD_CLEAR if (5..=5 + 64 * 4).contains(&n) && (n - 5).is_multiple_of(4) => {
                trace_vmware_3d_clear_request(w[0], w[1], w[2], w[3], w[4]);
                for (i, r) in w[5..].as_chunks::<4>().0.iter().enumerate() {
                    trace_vmware_3d_clear_rect(w[0], i as u32, r[0], r[1], r[2], r[3]);
                }
            }
            SVGA_3D_CMD_SETTRANSFORM if n == 18 => {
                for (i, r) in w[2..].as_chunks::<4>().0.iter().enumerate() {
                    trace_vmware_3d_transform_request(w[0], w[1], i as u32, r[0], r[1], r[2], r[3]);
                }
            }
            SVGA_3D_CMD_SETMATERIAL if n == 19 => {
                for (i, r) in w[2..18].as_chunks::<4>().0.iter().enumerate() {
                    trace_vmware_3d_material_request(w[0], w[1], i as u32, r[0], r[1], r[2], r[3]);
                }
                trace_vmware_3d_material_power(w[0], w[1], w[18]);
            }
            SVGA_3D_CMD_SETTEXTURESTATE if n >= 4 && (n - 1).is_multiple_of(3) => {
                for r in w[1..].as_chunks::<3>().0 {
                    trace_vmware_3d_texture_request(w[0], r[0], r[1], r[2]);
                }
            }
            SVGA_3D_CMD_DRAW_PRIMITIVES if n >= 3 => {
                let (decls, ranges) = (w[1] as usize, w[2] as usize);
                if decls == 0
                    || decls > THUFUR_ATTRIBUTES as usize
                    || ranges == 0
                    || ranges > VMSVGA3D_DRAW_RANGES as usize
                    || n < 3 + decls * 9 + ranges * 7
                {
                    return;
                }
                trace_vmware_3d_fixed_draw(w[0], w[1], w[2]);
                for d in w[3..3 + decls * 9].as_chunks::<9>().0 {
                    trace_vmware_3d_fixed_decl(w[0], d[0], d[1], d[2], d[3], d[4], d[5], d[6]);
                }
                let end = 3 + decls * 9 + ranges * 7;
                for r in w[3 + decls * 9..end].as_chunks::<7>().0 {
                    trace_vmware_3d_fixed_range(w[0], r[0], r[1], r[2], r[3], r[4], r[5], r[6]);
                }
                for (i, &word) in w.iter().enumerate().skip(end) {
                    trace_vmware_3d_draw_suffix(w[0], i as u32, word);
                }
            }
            _ => {}
        }
    }

    fn copy_layouts(&mut self, w: &[u32]) -> Option<(u32, u32, Layout, Layout)> {
        let source = self.surface_slot(w[0])?;
        let target = self.surface_slot(w[3])?;
        Some((
            source,
            target,
            self.image_layout(source, w[1], w[2])?,
            self.image_layout(target, w[4], w[5])?,
        ))
    }

    pub fn copy_execute(&mut self, w: &[u32], execute: bool, dx: bool) {
        if let Err(reason) = self.copy_boxes(w, execute, dx) {
            self.reject(SVGA_3D_CMD_SURFACE_COPY, w.len() as u32 * 4, reason);
        }
    }

    fn copy_boxes(&mut self, w: &[u32], execute: bool, dx: bool) -> R {
        let words = w.len();
        if !(15..=6 + 9 * VMSVGA3D_TRANSFER_RECTS as usize).contains(&words)
            || !(words - 6).is_multiple_of(9)
        {
            return Err(c"invalid COPY length or box count");
        }
        let boxes = (words - 6) / 9;
        let (src, dst, source, target) = self
            .copy_layouts(w)
            .ok_or(c"COPY surface or mip is not defined")?;
        // DX copies keep one format family's bits; a traditional COPY keeps
        // its numeric conversion between native formats.
        let same_alias = format::depth_alias(source.format) == format::depth_alias(target.format);
        if dx && !copy_compatible(source.format, target.format) && !same_alias {
            return Err(c"DX COPY requires one compatible format family");
        }
        let (from, to) = (*self.surface(src), *self.surface(dst));
        if from.samples > 1 || to.samples > 1 {
            let depth_kind = |format: u32| pixels::depth::planes::unit(format) != 0;
            let depth_mismatch = depth_kind(source.format) != depth_kind(target.format)
                && ![source.format, target.format]
                    .iter()
                    .any(|&f| matches!(f, SVGA3D_Z_D16 | 76));
            let whole = boxes == 1
                && w[6..9] == [0; 3]
                && w[12..15] == [0; 3]
                && w[9..12] == [source.image_width, source.image_height, 1];
            if !dx
                || from.samples <= 1
                || from.samples != to.samples
                || src == dst && w[1] == w[4]
                || depth_mismatch
                || (source.image_width, source.image_height)
                    != (target.image_width, target.image_height)
                || source.unit != target.unit
                || source.image_depth != 1
                || target.image_depth != 1
                || !whole
            {
                return Err(c"DX multisample COPY requires matching whole 2D subresources");
            }
            if execute {
                if self.multisample().copy(src, w[1], dst, w[4]) != 0 {
                    return Err(c"DX multisample COPY failed");
                }
                self.command_surface_write(dst);
            }
            return Ok(());
        }
        let rgb = |format: u32| matches!(format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8);
        let convert = !dx && !same_alias && !(rgb(source.format) && rgb(target.format));
        let plans = if convert {
            None
        } else {
            Some(transfer::copy_planes(w, &source, &target)?)
        };
        if convert && !execute {
            let mut total = 0;
            for b in w[6..].as_chunks::<9>().0 {
                let mut stretch = [0; 19];
                stretch[..6].copy_from_slice(&w[..6]);
                stretch[6..9].copy_from_slice(&b[6..9]);
                stretch[9..12].copy_from_slice(&b[3..6]);
                stretch[12..18].copy_from_slice(&b[..6]);
                transfer::stretch_plan(&stretch, &source, &target)?;
                total += format::image_bytes(&box_region(&target, &b[3..6]));
                if total > self.resource_bytes {
                    return Err(c"COPY work byte budget exceeded");
                }
            }
        }
        if !execute {
            return Ok(());
        }
        // Native equal-format boxes keep their bits on the GPU; several
        // boxes keep the whole snapshot overlapping COPY commands need.
        let native_copy = src != dst
            && source.format == target.format
            && pixels::mip_native_unit(source.format) != 0
            && pixels::render_unit(source.format) != 0
            && pixels::texel_type(source.format) == 0;
        let volume = |s: &Surface| {
            mips::texture_kind(s.flags, s.depth, s.mip_layout.faces) == mips::TextureKind::Volume
        };
        let blit_color = |format: u32| matches!(format, 1 | 2 | 68);
        if !convert
            && boxes == 1
            && source.image_depth == 1
            && target.image_depth == 1
            && !volume(&from)
            && !volume(&to)
            && (native_copy || blit_color(source.format) && blit_color(target.format))
            && self.mips(src).is_none()
            && self.mips(dst).is_none()
        {
            if w[2] != 0 && !self.mips_sync(src) || w[5] != 0 && !self.mips_sync(dst) {
                return Err(c"COPY mip generation failed");
            }
            let blit = ThufurBlit {
                source: src,
                target: dst,
                src: ThufurBlitRect {
                    x: w[12],
                    y: w[13],
                    width: w[9],
                    height: w[10],
                },
                dst: ThufurBlitRect {
                    x: w[6],
                    y: w[7],
                    width: w[9],
                    height: w[10],
                },
                source_face: w[1],
                source_level: w[2],
                target_face: w[4],
                target_level: w[5],
                ..ThufurBlit::zeroed()
            };
            if self.blits().blit(&blit) != 0 {
                return Err(c"backend COPY blit failed");
            }
            if w[5] == 0 && to.autogen_filter != 0 {
                self.surface_mut(dst).autogen_dirty = true;
            }
            self.command_surface_write(dst);
            trace_vmware_3d_copy(
                w[0],
                w[3],
                boxes as u32,
                plans.map_or(0, |plans| plans[0].total),
            );
            return Ok(());
        }
        let zeroed = super::transfers::zeroed_bytes;
        let (Some(mut source_pixels), Some(mut target_pixels)) = (
            zeroed(format::image_bytes(&source)),
            zeroed(format::image_bytes(&target)),
        ) else {
            return Err(c"COPY staging allocation failed");
        };
        if !self.image_io(src, w[1], w[2], &mut source_pixels, false)
            || !self.image_io(dst, w[4], w[5], &mut target_pixels, false)
        {
            return Err(c"backend COPY readback failed");
        }
        let total = match plans {
            None => {
                staging::copy_convert(w, &source_pixels, &mut target_pixels, &source, &target)?;
                w[6..]
                    .as_chunks::<9>()
                    .0
                    .iter()
                    .map(|b| format::image_bytes(&box_region(&target, &b[3..6])))
                    .sum()
            }
            Some(plans) => {
                let opaque = target.format == SVGA3D_X8R8G8B8;
                let planes = &plans[..format::planes(source.format) as usize];
                for plan in planes {
                    let storage = transfer::CopyStorage::Peer;
                    staging::copy_rows(
                        &source_pixels,
                        &mut target_pixels,
                        plan,
                        boxes,
                        storage,
                        opaque,
                    )?;
                }
                planes.iter().map(|plan| plan.total).sum()
            }
        };
        if !self.image_io(dst, w[4], w[5], &mut target_pixels, true) {
            return Err(c"backend COPY upload failed");
        }
        trace_vmware_3d_copy(w[0], w[3], boxes as u32, total);
        Ok(())
    }

    pub(super) fn fifo_words<const N: usize>(&mut self, words: u32) -> [u32; N] {
        let mut w = [0; N];
        for i in 0..words as usize {
            let value = self.fifo_read();
            if let Some(word) = w.get_mut(i) {
                *word = value;
            }
        }
        w
    }

    pub fn copy_request(&mut self, words: u32) {
        const WORDS: usize = 6 + 9 * VMSVGA3D_TRANSFER_RECTS as usize;
        let w = self.fifo_words::<WORDS>(words);
        if words >= 6 {
            let boxes = (words - 6) / 9;
            trace_vmware_3d_copy_request(
                w[0],
                w[1],
                w[2],
                w[3],
                w[4],
                w[5],
                boxes,
                (words - 6) % 9,
            );
            for (i, b) in w[6..]
                .as_chunks::<9>()
                .0
                .iter()
                .take(boxes as usize)
                .enumerate()
            {
                trace_vmware_3d_copy_box(
                    i as u32, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8],
                );
            }
        }
        if words as usize > WORDS {
            return self.reject(
                SVGA_3D_CMD_SURFACE_COPY,
                words * 4,
                c"invalid COPY length or box count",
            );
        }
        self.copy_execute(&w[..words as usize], true, false);
    }

    pub fn stretch_request(&mut self, words: u32) {
        let w = self.fifo_words::<19>(words);
        if words != 19 {
            return self.reject(
                SVGA_3D_CMD_SURFACE_STRETCHBLT,
                words * 4,
                c"invalid STRETCHBLT length",
            );
        }
        self.stretch_words(&w);
    }

    pub fn stretch_words(&mut self, w: &[u32]) {
        if let Err(reason) = self.stretch(w) {
            self.reject(SVGA_3D_CMD_SURFACE_STRETCHBLT, w.len() as u32 * 4, reason);
        }
    }

    fn stretch(&mut self, w: &[u32]) -> R {
        if w.len() != 19 {
            return Err(c"invalid STRETCHBLT length");
        }
        let (src, dst, source, target) = self
            .copy_layouts(w)
            .ok_or(c"STRETCHBLT surface or mip is not defined")?;
        let (from, to) = (*self.surface(src), *self.surface(dst));
        if from.samples > 1 || to.samples > 1 {
            // Raw transfer units hold every sample, while the stretch planner
            // describes single texels; a resolve has its own whole-image
            // contract and never converts on the CPU.
            let whole = w[18] == 0
                && w[6..9] == [0; 3]
                && w[12..15] == [0; 3]
                && (source.image_width, source.image_height)
                    == (target.image_width, target.image_height)
                && source.image_depth == 1
                && target.image_depth == 1
                && w[9..12] == [source.image_width, source.image_height, 1]
                && w[15..18] == [target.image_width, target.image_height, 1];
            if from.samples <= 1
                || to.samples > 1
                || source.format != target.format
                || pixels::render_unit(source.format) == 0
                || pixels::texel_type(source.format) != 0
                || !whole
            {
                return Err(c"multisample STRETCHBLT requires matching whole color images");
            }
            let resolved = self
                .multisample()
                .resolve(src, w[1], dst, w[4], w[5], source.format);
            trace_vmware_3d_blit(
                w[0],
                w[3],
                0,
                u64::from(w[15]) * u64::from(w[16]),
                i32::from(!resolved),
            );
            if !resolved {
                return Err(c"backend multisample STRETCHBLT resolve failed");
            }
            self.command_surface_write(dst);
            if w[5] == 0 && to.autogen_filter != 0 {
                self.surface_mut(dst).autogen_dirty = true;
            }
            return Ok(());
        }
        let mut blit: Stretch = transfer::stretch_plan(w, &source, &target)?;
        if blit.source_level != 0 && !self.mips_sync(src) {
            return Err(c"STRETCHBLT source mip generation failed");
        }
        (blit.source, blit.target) = (src, dst);
        let volume = |s: &Surface| {
            mips::texture_kind(s.flags, s.depth, s.mip_layout.faces) == mips::TextureKind::Volume
        };
        let raw = volume(&from)
            || volume(&to)
            || pixels::texel_type(source.format) != 0
            || pixels::texel_type(target.format) != 0
            || pixels::render_unit(source.format) == 0
            || pixels::render_unit(target.format) == 0;
        let result = if raw {
            self.stretch_raw(&blit, &source, &target)
        } else {
            let native = ThufurBlit {
                source: blit.source,
                target: blit.target,
                src: ThufurBlitRect {
                    x: blit.src.x,
                    y: blit.src.y,
                    width: blit.src.width,
                    height: blit.src.height,
                },
                dst: ThufurBlitRect {
                    x: blit.dst.x,
                    y: blit.dst.y,
                    width: blit.dst.width,
                    height: blit.dst.height,
                },
                filter: blit.filter,
                source_level: blit.source_level,
                target_level: blit.target_level,
                source_face: blit.source_face,
                target_face: blit.target_face,
            };
            match self.blits().blit(&native) {
                0 => Ok(()),
                _ => Err(c"backend STRETCHBLT failed"),
            }
        };
        let texels =
            u64::from(blit.dst.width) * u64::from(blit.dst.height) * u64::from(blit.dst.depth);
        trace_vmware_3d_blit(
            w[0],
            w[3],
            blit.filter,
            texels,
            if result.is_ok() { 0 } else { -1 },
        );
        result?;
        self.command_surface_write(dst);
        if blit.target_level == 0 && to.autogen_filter != 0 {
            self.surface_mut(dst).autogen_dirty = true;
        }
        Ok(())
    }

    pub fn query_sync(&mut self, slot: u32) -> bool {
        let mut samples = 0;
        let read = self.queries().read(slot, &mut samples);
        let c = &mut self.contexts[slot as usize];
        if !read {
            c.query_failed = true;
            return false;
        }
        c.query_samples += samples;
        if c.kind == ContextKind::Legacy {
            c.query_samples = u64::from(c.query_samples as u32);
        }
        true
    }

    pub fn query_command(&mut self, cmd: u32, bytes: u32) {
        let w = self.fifo_words::<4>(bytes / 4);
        self.query_words(cmd, &w[..(bytes as usize / 4).min(4)], bytes / 4, false);
    }

    /// Runs a query command's words; `words` is its length, which may exceed
    /// the words kept.
    pub fn query_words(&mut self, cmd: u32, w: &[u32], words: u32, mob: bool) {
        if let Err(reason) = self.query_result(cmd, w, words, mob) {
            self.reject(cmd, words * 4, reason);
        }
    }

    fn query_result_io(
        &mut self,
        mob: bool,
        id: u32,
        offset: u64,
        data: Option<&mut [u8]>,
        write: bool,
    ) -> bool {
        let access = Access::new(data, QUERY_RESULT as u64, write);
        if mob {
            self.mob_io(id, offset, access, None)
        } else {
            self.gmr_io(id, offset, access, None)
        }
    }

    fn query_result(&mut self, cmd: u32, w: &[u32], words: u32, mob: bool) -> R {
        let begin = cmd == SVGA_3D_CMD_BEGIN_QUERY;
        if words != if begin { 2 } else { 4 } || w[1] != 0 {
            return Err(c"invalid query length or type");
        }
        if mob && !begin && !self.extension_write_access(THUFUR_EXT_OBJECT_MOB, w[2]) {
            return Err(c"query result memory object is not writable");
        }
        let slot = self
            .context_slot(w[0], ContextKind::Legacy, false)
            .filter(|_| self.command_owns_context(w[0]));
        let slot = slot.ok_or(c"query context is unavailable")?;
        let ci = slot as usize;
        if begin {
            if self.contexts[ci].query_active && !self.query_sync(slot) {
                return Err(c"backend query reset failed");
            }
            let c = &mut self.contexts[ci];
            (c.query_samples, c.query_active, c.query_failed) = (0, true, false);
            return Ok(());
        }
        let (id, offset) = (w[2], u64::from(w[3]));
        let mut stored = [0u8; QUERY_RESULT];
        if !self.query_result_io(mob, id, offset, Some(&mut stored), false) {
            return Err(c"query result cannot be read from its memory region");
        }
        let mut result: [u32; 3] =
            std::array::from_fn(|i| u32::from_le_bytes(stored[i * 4..][..4].try_into().unwrap()));
        // Legacy WDDM uses fixed 12-byte slots without initializing their
        // size; the whole slot must still pass RAM bounds before a write.
        if !mob && result[0] == 0 {
            result[0] = QUERY_RESULT as u32;
        }
        if (result[0] as usize) < QUERY_RESULT {
            return Err(c"query result buffer is too small");
        }
        if !self.query_result_io(mob, id, offset, None, true) {
            return Err(c"query result is not accessible RAM");
        }
        if cmd == SVGA_3D_CMD_WAIT_FOR_QUERY {
            // END completes synchronously. A result that is not pending, or a
            // barrier pointing elsewhere, never overwrites guest storage.
            return Ok(());
        }
        if cmd == SVGA_3D_CMD_END_QUERY {
            if !self.contexts[ci].query_active {
                return Err(c"END_QUERY requires an active query");
            }
            self.query_sync(slot);
            self.contexts[ci].query_active = false;
        }
        let c = &self.contexts[ci];
        let failed = c.query_failed;
        result[1] = if failed { 2 } else { 1 };
        result[2] = if failed {
            0
        } else {
            c.query_samples.min(u64::from(u32::MAX)) as u32
        };
        let mut stored: Vec<u8> = result.iter().flat_map(|word| word.to_le_bytes()).collect();
        if !self.query_result_io(mob, id, offset, Some(&mut stored), true) {
            return Err(c"query result write failed");
        }
        if failed {
            return Err(c"query failed during rendering or completion");
        }
        Ok(())
    }

    /// An activation hint from the FIFO; resources stay resident, and an
    /// advisory activation never discards content.
    pub fn surface_activity(&mut self, cmd: u32, bytes: u32) {
        let [sid] = self.fifo_words::<1>(bytes / 4);
        if bytes != 4 || self.surface_slot(sid).is_none() {
            self.reject(cmd, bytes, c"activity hint requires a defined surface");
        }
    }

    pub fn generate_mips(&mut self, slot: u32, filter: u32) -> R {
        let surface = self
            .defined(slot)
            .filter(|_| slot < self.image_capacity)
            .copied()
            .ok_or(MIP_CHAIN)?;
        let format = surface.format;
        let compressed = pixels::compressed::unit(format).is_some();
        if !(1..=2).contains(&filter)
            || surface.mip_layout.levels == 0
            || pixels::color_unit(format) == 0 && !compressed
        {
            return Err(MIP_CHAIN);
        }
        let m = surface.mip_layout;
        if m.levels >= 2 {
            if pixels::mip_native_unit(format) != 0 {
                if self.mipmaps().generate(slot, filter) != 0 {
                    return Err(c"backend mip generation failed");
                }
            } else if compressed {
                let mut pixels = self.mips(slot).map(<[u8]>::to_vec).unwrap_or_default();
                let face_bytes = (m.bytes / m.faces) as usize;
                for face in pixels.chunks_mut(face_bytes).take(m.faces as usize) {
                    for level in 1..m.levels as usize {
                        let (base, mip) = face.split_at_mut(m.offset[level] as usize);
                        let size = [m.width[level - 1], m.height[level - 1], m.depth[level - 1]];
                        let source = &base[m.offset[level - 1] as usize..];
                        if !staging::texel_mip(source, mip, size, format, filter) {
                            return Err(c"mip generation resize failed");
                        }
                    }
                }
                if let Some(held) = self.mips_mut(slot) {
                    held.copy_from_slice(&pixels);
                }
                self.content_written(slot);
                self.surface_mut(slot).luminance_dirty = true;
            } else {
                let unit = u64::from(pixels::color_unit(format));
                let face_bytes = u64::from(m.bytes / m.faces);
                let mut pixels = super::transfers::zeroed_bytes(face_bytes)
                    .ok_or(c"mip generation allocation failed")?;
                let base = u64::from(surface.width)
                    * u64::from(surface.height)
                    * u64::from(surface.depth)
                    * unit;
                for face in 0..m.faces {
                    if !self.image_io(slot, face, 0, &mut pixels[..base as usize], false) {
                        return Err(c"mip generation readback failed");
                    }
                    for level in 1..m.levels as usize {
                        let (before, mip) = pixels.split_at_mut(m.offset[level] as usize);
                        let size = [m.width[level - 1], m.height[level - 1], m.depth[level - 1]];
                        if !staging::texel_mip(
                            &before[m.offset[level - 1] as usize..],
                            mip,
                            size,
                            format,
                            filter,
                        ) {
                            return Err(c"mip generation resize failed");
                        }
                        let bytes = u64::from(m.width[level])
                            * u64::from(m.height[level])
                            * u64::from(m.depth[level]);
                        let mip = &mut mip[..(bytes * unit) as usize];
                        if !self.image_io(slot, face, level as u32, mip, true) {
                            return Err(c"mip generation upload failed");
                        }
                    }
                }
            }
        }
        self.command_surface_write(slot);
        let surface = self.surface_mut(slot);
        surface.autogen_dirty = false;
        if surface.autogen_filter != 0 {
            surface.autogen_filter = filter;
        }
        Ok(())
    }

    pub fn mips_sync(&mut self, slot: u32) -> bool {
        if !self.surface_resident(slot) {
            return false;
        }
        let surface = *self.surface(slot);
        !surface.autogen_dirty || self.generate_mips(slot, surface.autogen_filter).is_ok()
    }

    pub fn mipmaps_command(&mut self, bytes: u32) {
        let [sid, filter] = self.fifo_words::<2>(bytes / 4);
        let result = if bytes == 8 {
            let slot = self.surface_slot(sid).unwrap_or(u32::MAX);
            self.generate_mips(slot, filter)
        } else {
            Err(c"invalid GENERATE_MIPMAPS length")
        };
        if let Err(reason) = result {
            self.reject(SVGA_3D_CMD_GENERATE_MIPMAPS, bytes, reason);
        }
    }
}
