use crate::base::*;
use thufur_driver_protocol::allocation::resource::nv12_plane;
use thufur_svga::{format, guest::state_keys, mips, state};

const TARGETS: usize = THUFUR_COLOR_TARGETS as usize;

impl Context {
    fn state_invalid(&self) -> bool {
        self.raster_error
            || self.vertex_errors != 0
            || self.state_errors.iter().any(|&word| word != 0)
    }

    fn first_target(&self) -> Option<u32> {
        self.target.checked_sub(1).or_else(|| {
            self.color_targets
                .iter()
                .find(|&&target| target != 0)
                .map(|target| target - 1)
        })
    }

    fn apply_raster(&mut self, plan: &state::Raster) {
        let data = &plan.data;
        let index = plan.index as usize;
        match plan.command {
            SVGA_3D_CMD_SETLIGHTDATA => {
                words_of_mut(&mut self.lighting.lights[index]).copy_from_slice(&data[..29]);
                self.lighting.defined |= plan.mask;
            }
            SVGA_3D_CMD_SETLIGHTENABLED => {
                let enabled = if data[0] != 0 { plan.mask } else { 0 };
                self.lighting.active = self.lighting.active & !plan.mask | enabled;
            }
            SVGA_3D_CMD_SETMATERIAL => {
                if plan.mask & 1 != 0 {
                    self.material.copy_from_slice(&data[..17]);
                }
                if plan.mask & 2 != 0 {
                    self.back_material.copy_from_slice(&data[..17]);
                }
                self.material_set = true;
            }
            SVGA_3D_CMD_SETTRANSFORM if plan.mask != 0 => {
                self.transforms[index].copy_from_slice(&data[..16]);
                self.transform_set |= plan.mask;
            }
            SVGA_3D_CMD_SETTRANSFORM => {
                self.texture_matrix[index - 3].copy_from_slice(&data[..16]);
                self.texture_matrix_set[index - 3] = 1;
            }
            SVGA_3D_CMD_SETZRANGE => self.depth_range.copy_from_slice(&data[..2]),
            SVGA_3D_CMD_SETCLIPPLANE => self.clip_planes[index].copy_from_slice(&data[..4]),
            SVGA_3D_CMD_SETVIEWPORT => {
                self.viewport.copy_from_slice(&data[..4]);
                self.viewport_set = true;
            }
            SVGA_3D_CMD_SETSCISSORRECT => {
                self.scissor.copy_from_slice(&data[..4]);
                self.scissor_set = true;
            }
            _ => {}
        }
    }
}

impl State {
    pub fn color_views(&mut self, c: &Context) -> R<([ThufurColorTarget; TARGETS], Option<u32>)> {
        let mut colors = [ThufurColorTarget::zeroed(); TARGETS];
        let mut first: Option<(u32, u32)> = None;
        for i in 0..TARGETS {
            let extra = i.checked_sub(1);
            let view = &mut colors[i];
            (view.surface, view.face, view.level, view.write_mask) = match extra {
                None => (
                    c.target,
                    c.target_face,
                    c.target_level,
                    c.blend[THUFUR_BLEND_WRITE_MASK as usize],
                ),
                Some(j) => (
                    c.color_targets[j],
                    c.color_faces[j],
                    c.color_levels[j],
                    c.color_mask[j],
                ),
            };
            view.surface = view.surface.wrapping_sub(1);
            view.srgb = if c.dx_output {
                c.color_srgb >> i & 1
            } else {
                u32::from(c.output_gamma == 0x400c_cccd)
            };
            view.blend = if c.dx_output {
                c.color_blend[i]
            } else {
                c.blend
            };
            view.view_format = if c.dx_output { c.color_formats[i] } else { 0 };
            view.layers = if c.dx_output { c.color_layers[i] } else { 0 };
            let v = *view;
            if v.surface == u32::MAX {
                if v.face != 0 || v.level != 0 {
                    return Err(c"unbound color view has a face or mip");
                }
                continue;
            }
            if i != 0 && self.targets().maximum() <= i as u32 {
                return Err(c"multiple color targets unavailable");
            }
            let defined = self.defined(v.surface).copied();
            let plane = nv12_plane(v.view_format);
            let nv12 = defined.is_some_and(|surface| {
                surface.format == SVGA3D_NV12
                    && surface.render_mips
                    && c.dx_output
                    && plane.is_some()
            }) && self.surface_resident(v.surface);
            let buffer = c.dx_output && defined.is_some_and(|surface| surface.is_buffer());
            if buffer {
                self.stream_buffer(v.surface)?;
                colors[i].buffer = self.buffer(v.surface).native();
            }
            if !buffer && !self.color_surface(v.surface) && !nv12 {
                return Err(c"color target missing");
            }
            let surface = *self.surface(v.surface);
            let faces =
                if mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces)
                    == mips::TextureKind::Volume
                {
                    (surface.depth >> v.level).max(1)
                } else {
                    surface.mip_layout.faces.max(1)
                };
            if !buffer && (v.level >= surface.mip_layout.levels.max(1) || v.face >= faces) {
                return Err(c"color target face or mip unavailable");
            }
            let aliased = colors[..i].iter().any(|other| {
                v.surface == other.surface
                    && (buffer || v.face == other.face && v.level == other.level)
            });
            if aliased {
                return Err(c"color targets alias the same image");
            }
            // Targets of different sizes draw within the smallest, as
            // D3D12's mismatched output dimensions do.
            let samples = surface.samples.max(1);
            match first {
                None => first = Some((i as u32, samples)),
                Some((_, s)) if s != samples => {
                    return Err(c"color target sample counts differ");
                }
                Some(_) => {}
            }
        }
        Ok((colors, first.map(|(index, _)| index)))
    }

    /// FIFO framing bounds the length, and repeated fields are legal.
    pub fn raster_command(&mut self, cmd: u32, bytes: u32) {
        let mut w: Vec<u32> = (0..bytes / 4).map(|_| self.fifo_read()).collect();
        self.raster_words(cmd, &mut w, 0);
    }

    pub fn raster_state(&mut self, c: &mut Context, cmd: u32, w: &mut [u32]) -> R {
        match cmd {
            SVGA_3D_CMD_SETRENDERTARGET => self.render_target(c, w),
            SVGA_3D_CMD_SETRENDERSTATE => self.render_state(c, w),
            SVGA_3D_CMD_SETTEXTURESTATE => self.texture_state(c, w),
            _ => {
                if w.len() > 31 {
                    return Err(c"invalid raster command length");
                }
                let plan = state::raster(cmd, w)?;
                c.apply_raster(&plan);
                Ok(())
            }
        }
    }

    fn render_target(&mut self, c: &mut Context, w: &mut [u32]) -> R {
        let cid = c.guest_id;
        let &mut [_, kind, ref mut sid, face, level] = w else {
            return Err(c"invalid raster command length");
        };
        if *sid != u32::MAX {
            if !self.extension_write_access(THUFUR_EXT_OBJECT_SURFACE, *sid) {
                return Err(c"render target surface is not writable");
            }
            *sid = self
                .surface_slot(*sid)
                .ok_or(c"render target surface is not defined")?;
        }
        let slot = *sid;
        let surface = (slot != u32::MAX).then(|| *self.surface(slot));
        let depth_view = match surface {
            None => face == 0 && level == 0,
            Some(surface) => face == 0 && level < surface.mip_layout.levels.max(1),
        };
        let attachable = surface.is_none_or(|surface| {
            format::stencil(surface.format)
                || kind == 0
                    && (format::packed_depth(surface.format) || format::depth16(surface.format))
        });
        if kind <= 1 && depth_view && attachable {
            if kind == 0 {
                (c.depth_target, c.depth_face, c.depth_level) = (slot.wrapping_add(1), face, level);
            } else {
                (c.stencil_target, c.stencil_face, c.stencil_level) =
                    (slot.wrapping_add(1), face, level);
            }
            let guest = self.surface_guest(slot).unwrap_or(u32::MAX);
            trace_vmware_3d_packed_bind(cid, kind, guest, face, level);
            return Ok(());
        }
        if kind == 0
            && face == 0
            && level == 0
            && surface.is_none_or(|surface| surface.format == SVGA3D_Z_D16)
        {
            (c.depth_target, c.depth_face, c.depth_level) = (slot.wrapping_add(1), 0, 0);
            trace_vmware_3d_depth_bind(cid, self.surface_guest(slot).unwrap_or(u32::MAX));
            if surface.is_some() {
                self.trace_depth(slot, c"bind");
            }
            return Ok(());
        }
        let extra =
            (3..=5).contains(&kind) && self.targets().maximum() >= THUFUR_LEGACY_COLOR_TARGETS;
        if !extra && (3..=9).contains(&kind) && slot == u32::MAX && face == 0 && level == 0 {
            c.legacy_defaults = true;
            return Ok(());
        }
        let view_valid = match surface {
            None => face == 0 && level == 0,
            Some(surface) => {
                face < surface.mip_layout.faces.max(1)
                    && level < surface.mip_layout.levels.max(1)
                    && self.color_surface(slot)
            }
        };
        if kind != 2 && !extra || !view_valid {
            return Err(c"invalid color render target face or mip");
        }
        if extra {
            let j = kind as usize - 3;
            (c.color_targets[j], c.color_faces[j], c.color_levels[j]) =
                (slot.wrapping_add(1), face, level);
        } else {
            (c.target, c.target_face, c.target_level) = (slot.wrapping_add(1), face, level);
        }
        Ok(())
    }

    pub fn raster_words(&mut self, cmd: u32, w: &mut [u32], first: u32) {
        let bytes = w.len() as u32 * 4;
        if let Err(reason) = self.raster(cmd, w, first) {
            self.reject(cmd, bytes, reason);
        }
    }

    fn raster(&mut self, cmd: u32, w: &mut [u32], first: u32) -> R {
        let Some(&cid) = w.first() else {
            return Err(c"invalid raster command length");
        };
        if cmd == SVGA_3D_CMD_SETZRANGE && w.len() == 3 {
            trace_vmware_3d_zrange_request(cid, w[1], w[2]);
        }
        if cmd == SVGA_3D_CMD_SETCLIPPLANE && w.len() == 6 {
            trace_vmware_3d_clip_plane_request(cid, w[1], w[2], w[3], w[4], w[5]);
        }
        let slot = self
            .context_slot(cid, ContextKind::Legacy, false)
            .filter(|_| self.command_owns_context(cid))
            .ok_or(c"raster context is not defined")?;
        let ci = slot as usize;
        if !matches!(cmd, SVGA_3D_CMD_CLEAR | SVGA_3D_CMD_DRAW_PRIMITIVES) {
            let keys = state_keys(cmd, w).filter(|_| w.len() <= 0x20000 / 4);
            let applied = self.with_context(slot, |s, c| s.raster_state(c, cmd, w));
            let owned = &mut self.contexts[ci];
            if let Err(reason) = applied {
                match keys {
                    Some(keys) => owned
                        .state_errors
                        .iter_mut()
                        .zip(keys)
                        .for_each(|(errors, key)| *errors |= key),
                    None => owned.raster_error = true,
                }
                return Err(reason);
            }
            let keys = keys.unwrap_or_default();
            owned
                .state_errors
                .iter_mut()
                .zip(keys)
                .for_each(|(errors, key)| *errors &= !key);
        } else if let Err(reason) = self.clear_or_draw(slot, cmd, w, first) {
            let c = &mut self.contexts[ci];
            if c.query_active && cmd == SVGA_3D_CMD_DRAW_PRIMITIVES {
                c.query_failed = true;
            }
            return Err(reason);
        }
        let c = &self.contexts[ci];
        if matches!(cmd, SVGA_3D_CMD_SETSCISSORRECT | SVGA_3D_CMD_SETRENDERSTATE) {
            let [x, y, width, height] = c.scissor;
            trace_vmware_3d_scissor_state(
                cid,
                c.scissor_enabled.into(),
                c.scissor_set.into(),
                x,
                y,
                width,
                height,
            );
        }
        let (target, texture) = (c.target.wrapping_sub(1), c.texture[0].wrapping_sub(1));
        let (target, texture) = (
            self.surface_guest(target).unwrap_or(u32::MAX),
            self.surface_guest(texture).unwrap_or(u32::MAX),
        );
        trace_vmware_3d_raster_state(cmd, cid, target, texture);
        Ok(())
    }

    fn clear_or_draw(&mut self, slot: u32, cmd: u32, w: &mut [u32], first: u32) -> R {
        let ci = slot as usize;
        if cmd == SVGA_3D_CMD_CLEAR {
            if self.contexts[ci].state_invalid() {
                return Err(c"raster context invalid");
            }
            return self.with_context(slot, |s, c| s.clear_execute(c, w));
        }
        if w.len() >= 3 && w[1] <= THUFUR_ATTRIBUTES && w.len() >= 3 + w[1] as usize * 9 {
            let formats = w[3..].iter().step_by(9).take(w[1] as usize);
            if formats.copied().any(|format| format > 16) {
                return Err(c"legacy draw has an unsupported vertex format");
            }
        }
        let context = &self.contexts[ci];
        let sid = context.first_target();
        let empty = cmd == SVGA_3D_CMD_DRAW_PRIMITIVES
            && context.viewport_set
            && (context.viewport[2] == 0 || context.viewport[3] == 0);
        let depth = context.depth_target != 0;
        let invalid = context.state_invalid();
        let targets = match sid {
            Some(sid) => self.color_surface(sid),
            None => empty || depth,
        };
        if invalid || !targets {
            return Err(c"raster context invalid or render targets missing");
        }
        let query = self.contexts[ci].query_active;
        if query && !self.queries().select(slot) {
            self.contexts[ci].query_failed = true;
            return Err(c"backend query selection failed");
        }
        let sid = sid.unwrap_or(u32::MAX);
        let drawn = self.with_context(slot, |s, c| s.draw_execute(c, w, sid, first, None));
        // The worker keeps the query selected until its draw completes.
        if query
            && !self.draw_pending
            && self.shader_pending == 0
            && !self.queries().select(u32::MAX)
        {
            return Err(c"backend query deselection failed");
        }
        drawn
    }
}
