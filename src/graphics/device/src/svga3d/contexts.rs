use crate::{base::*, report};
use std::ffi::c_void;
use thufur_shader::traditional;
use thufur_svga::fog;
use thufur_svga::slots;

const SHADER_SLOTS: u32 = VMSVGA3D_SHADER_SLOTS;
const ONE: u32 = 0x3f80_0000;

impl Context {
    pub fn reset(&mut self, cid: u32) {
        *self = Context::zeroed();
        (self.defined, self.guest_id) = (true, cid);
        (self.shade_mode, self.last_pixel, self.fill_mode) = (2, 1, [3, 3]);
        self.points = Default::default();
        self.lines = Default::default();
        for world in &mut self.transforms[3..6] {
            world
                .iter_mut()
                .step_by(5)
                .for_each(|diagonal| *diagonal = ONE);
        }
        self.transform_set = 56;
        (self.cull_face, self.front_winding) = (1, 1);
        self.texture_factor = u32::MAX;
        self.texture_init();
        self.depth_range[1] = ONE;
        self.fog = fog::State {
            mode: 0x0101_0004,
            end: 1.0,
            density: 1.0,
            ..fog::State::zeroed()
        };
        // XP omits unchanged D3D defaults, notably ALPHAREF = 0.
        self.alpha_test[THUFUR_ALPHA_TEST_FUNC as usize] = 8;
        self.alpha_test_set = (1 << THUFUR_ALPHA_TEST_COUNT) - 1;
        self.lighting.vertex_color = true;
        self.local_viewer = true;
        (self.lighting.source[0], self.lighting.source[2]) = (1, 2);
        self.depth_stencil = ThufurDepthStencilState {
            depth_write: 1,
            depth_func: 4,
            stencil_func: 8,
            read_mask: 255,
            write_mask: 255,
            fail: 1,
            depth_fail: 1,
            pass: 1,
            back_func: 8,
            back_fail: 1,
            back_depth_fail: 1,
            back_pass: 1,
            ..ThufurDepthStencilState::zeroed()
        };
        self.raster_set = VMSVGA3D_RASTER_REQUIRED;
        for (state, value) in [
            (THUFUR_BLEND_SRC, 2),
            (THUFUR_BLEND_SRC_ALPHA, 2),
            (THUFUR_BLEND_DST, 1),
            (THUFUR_BLEND_DST_ALPHA, 1),
            (THUFUR_BLEND_EQUATION, 1),
            (THUFUR_BLEND_EQUATION_ALPHA, 1),
            (THUFUR_BLEND_WRITE_MASK, 15),
        ] {
            self.blend[state as usize] = value;
        }
        self.color_mask = [15; THUFUR_COLOR_TARGETS as usize - 1];
        self.output_gamma = ONE;
        self.sample_mask = u32::MAX;
        self.multisample_antialias = 1;
        // Separate alpha defaults off; RGB factors stay explicit.
        self.blend_set |= 1 << THUFUR_BLEND_SEPARATE;
    }
}

impl State {
    pub fn shader_tokens(&self, stage: u32, slot: u32) -> Option<&[u8]> {
        self.shader.tokens[stage as usize][slot as usize].as_deref()
    }

    fn set_shader_tokens(&mut self, stage: u32, slot: u32, tokens: Option<&[u8]>) {
        self.shader.tokens[stage as usize][slot as usize] = tokens.map(Box::from);
    }

    pub fn free_shader_slot(&self, stage: u32) -> Option<u32> {
        Some(slots::first(
            &self.shader.slots[stage as usize],
            SHADER_SLOTS,
        ))
        .filter(|&slot| slot < SHADER_SLOTS)
    }

    pub fn mark_shader_slot(&mut self, stage: u32, slot: u32, used: bool) {
        slots::update(
            &mut self.shader.slots[stage as usize],
            SHADER_SLOTS,
            slot,
            used,
        );
    }

    pub fn shader_define(&mut self, slot: u32, stage: u32, tokens: &[u8]) -> Status {
        self.shader_define_parsed(slot, stage, tokens, None)
    }

    /// Uses the pre-parsed `pixel_profile` since traditional texture and
    /// vertex-input rules do not apply to DX shaders.
    pub fn shader_define_dx(
        &mut self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        pixel_profile: u32,
    ) -> Status {
        self.shader_define_parsed(slot, stage, tokens, Some(pixel_profile))
    }

    fn shader_define_parsed(
        &mut self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        dx: Option<u32>,
    ) -> Status {
        if slot >= SHADER_SLOTS || stage >= 3 {
            return Status::Failed(-1);
        }
        let pending = 1 + stage * SHADER_SLOTS + slot;
        // Rebinds and BIND_ALL replays repeat bytecode. A pending slot must
        // consume its prepared definition; restore still rebuilds native
        // slots.
        if self.command_active
            && self.shader_pending != pending
            && self.shader_tokens(stage, slot) == Some(tokens)
        {
            return Status::Done;
        }
        let textures = match dx {
            Some(_) => Ok(0),
            None => traditional::texture_mask(tokens, stage),
        };
        let inputs = if stage == 0 && dx.is_none() {
            traditional::vertex_inputs(tokens)
        } else {
            Some([0; 8])
        };
        let mut status = if textures.is_ok() && inputs.is_some() {
            Status::Done
        } else {
            Status::Failed(-1)
        };
        if status == Status::Done {
            if self.command_active {
                let async_ops = self.async_ops();
                let wake: extern "C" fn(*mut c_void) =
                    crate::svga::command_buffers::command_buffer_wake;
                let data = self.wake_data();
                status = async_ops.shader_define(slot, stage, tokens, wake, data);
                if status == Status::Pending {
                    self.shader_pending = pending;
                    self.command_waiting = true;
                    return status;
                }
                self.shader_pending = 0;
                self.command_waiting = false;
            } else {
                status = self.shaders().define(slot, stage, tokens);
            }
        }
        if status != Status::Done {
            let reason = match &textures {
                Err(error) => error.to_string(),
                Ok(_) if inputs.is_none() => "its vertex inputs are not supported".into(),
                Ok(_) => "the render backend could not build it".into(),
            };
            self.report_rejected_shader(slot, stage, tokens, &reason);
            return status;
        }
        self.set_shader_tokens(stage, slot, Some(tokens));
        self.shader.textures[stage as usize][slot as usize] = textures.unwrap_or_default();
        match stage {
            0 => self.shader.vertex_inputs[slot as usize] = inputs.unwrap_or_default(),
            1 => {
                self.shader.pixel_profiles[slot as usize] =
                    dx.unwrap_or_else(|| traditional::pixel_profile(tokens)) as u8
            }
            _ => {}
        }
        Status::Done
    }

    fn report_rejected_shader(&mut self, slot: u32, stage: u32, tokens: &[u8], reason: &str) {
        let hash = crc32c(0, tokens);
        let stage_index = stage as usize;
        if self.diagnostic_shader_reported[stage_index]
            && self.diagnostic_shader_crc[stage_index] == hash
        {
            return;
        }
        self.diagnostic_shader_reported[stage_index] = true;
        self.diagnostic_shader_crc[stage_index] = hash;
        let mut detail = String::new();
        super::commands::diagnostic_shader(u32::MAX, stage + 1, slot, tokens, &mut detail);
        report::error(
            format!("Stage {} shader {hash:08x} rejected: {reason}", stage + 1),
            Some(detail),
        );
    }

    pub fn shader_destroy(&mut self, slot: u32, stage: u32) -> i32 {
        let status = self.shaders().destroy(slot, stage);
        if status == 0 {
            self.set_shader_tokens(stage, slot, None);
            self.shader.textures[stage as usize][slot as usize] = 0;
            match stage {
                0 => self.shader.vertex_inputs[slot as usize] = [0; 8],
                1 => self.shader.pixel_profiles[slot as usize] = 0,
                _ => {}
            }
        }
        status
    }

    pub fn shader_claim(&mut self, stage: u32, slot: u32) -> bool {
        stage < 3
            && slot < SHADER_SLOTS
            && self.shader_tokens(stage, slot).is_some()
            && slots::update(
                &mut self.shader.claims[stage as usize],
                SHADER_SLOTS,
                slot,
                true,
            )
    }

    pub fn context_slot(&self, guest_id: u32, kind: ContextKind, create: bool) -> Option<u32> {
        if guest_id == u32::MAX {
            return None;
        }
        let owns = |c: &Context| c.defined && c.guest_id == guest_id && c.kind == kind;
        let contexts = &self.contexts;
        if contexts.get(guest_id as usize).is_some_and(owns) {
            return Some(guest_id);
        }
        if let Some(slot) = contexts.iter().position(owns) {
            return Some(slot as u32);
        }
        if !create {
            return None;
        }
        if contexts.get(guest_id as usize).is_some_and(|c| !c.defined) {
            return Some(guest_id);
        }
        contexts
            .iter()
            .position(|c| !c.defined)
            .map(|slot| slot as u32)
    }

    fn shader_release(&mut self, cslot: u32, id: u32, stage: u32) -> i32 {
        let (s, i) = (stage as usize, id as usize);
        let slot = u32::from(self.shader.ids[cslot as usize][s][i]) - 1;
        let status = self.shader_destroy(slot, stage);
        let cid = self.contexts[cslot as usize].guest_id;
        trace_vmware_3d_shader(SVGA_3D_CMD_SHADER_DESTROY, cid, id, stage + 1, slot, status);
        if status == 0 {
            self.mark_shader_slot(stage, slot, false);
            let held = std::mem::take(&mut self.shader.ids[cslot as usize][s][i]);
            let c = &mut self.contexts[cslot as usize];
            if c.bound[s] == held {
                c.bound[s] = 0;
            }
        }
        status
    }

    pub fn shader_command(&mut self, cmd: u32, bytes: u32) {
        let limit = if cmd == SVGA_3D_CMD_SHADER_DEFINE {
            12 + VMSVGA3D_SHADER_BYTES
        } else {
            (4 + 4 * VMSVGA3D_SHADER_CONSTANTS) * 4
        };
        let count = bytes as usize / 4;
        let mut w = Vec::new();
        let reason = if bytes > limit || bytes == 0 {
            c"shader/context payload exceeds local bounds"
        } else if w.try_reserve_exact(count).is_err() {
            c"shader payload allocation failed"
        } else {
            w.extend((0..count).map(|_| self.fifo_read()));
            return self.shader_words(cmd, &w, ContextKind::Legacy);
        };
        (0..count).for_each(|_| {
            self.fifo_read();
        });
        self.reject(cmd, bytes, reason);
    }

    pub fn shader_words(&mut self, cmd: u32, w: &[u32], kind: ContextKind) {
        if let Err(reason) = self.shader_or_context(cmd, w, kind) {
            self.reject(cmd, w.len() as u32 * 4, reason);
        }
    }

    fn shader_or_context(&mut self, cmd: u32, w: &[u32], kind: ContextKind) -> R {
        let count = w.len();
        let length_valid = match cmd {
            SVGA_3D_CMD_CONTEXT_DEFINE | SVGA_3D_CMD_CONTEXT_DESTROY => count == 1,
            SVGA_3D_CMD_SHADER_DESTROY | SVGA_3D_CMD_SET_SHADER => count == 3,
            SVGA_3D_CMD_SHADER_DEFINE => {
                count >= 5 && count * 4 - 12 <= VMSVGA3D_SHADER_BYTES as usize
            }
            SVGA_3D_CMD_SET_SHADER_CONST => count >= 8 && (count - 4).is_multiple_of(4),
            _ => true,
        };
        if !length_valid {
            return Err(c"invalid shader/context command length");
        }
        let cid = w[0];
        trace_vmware_3d_context_request(cmd, cid);
        if cid == u32::MAX {
            return Err(c"context id exceeds local limit");
        }
        if !self.command_owns_context(cid) {
            return Err(c"context belongs to another submission");
        }
        let define = cmd == SVGA_3D_CMD_CONTEXT_DEFINE;
        let cslot = self.context_slot(cid, kind, define).ok_or(if define {
            c"context slot budget exhausted"
        } else {
            c"context is not defined"
        })?;
        let ci = cslot as usize;
        if define {
            if self.contexts[ci].defined {
                let errors = self.stat_errors;
                self.shader_words(SVGA_3D_CMD_CONTEXT_DESTROY, &w[..1], kind);
                if errors != self.stat_errors {
                    return Ok(());
                }
            }
            self.contexts[ci].reset(cid);
            self.contexts[ci].kind = kind;
            trace_vmware_3d_context_slot(cid, cslot);
            trace_vmware_3d_context_state(c"define", cid, 0);
            return Ok(());
        }
        if !self.contexts[ci].defined {
            return Err(c"context is not defined");
        }
        if cmd == SVGA_3D_CMD_CONTEXT_DESTROY {
            return self.context_destroy(cslot, cid, kind);
        }
        let stage = if cmd == SVGA_3D_CMD_SET_SHADER {
            w[1]
        } else {
            w[2]
        };
        if !matches!(stage, 1 | 2) {
            return Err(c"unsupported shader stage");
        }
        let stage = stage - 1;
        let s = stage as usize;
        let gb = kind == ContextKind::Legacy && self.gb_context_defined(cid);
        if gb && matches!(cmd, SVGA_3D_CMD_SHADER_DEFINE | SVGA_3D_CMD_SHADER_DESTROY) {
            return Err(c"guest-backed contexts use global shader lifetime commands");
        }
        if cmd == SVGA_3D_CMD_SET_SHADER_CONST {
            let (first, registers) = (w[1] as usize, (count - 4) / 4);
            let limit = if w[3] != 0 {
                16
            } else {
                VMSVGA3D_SHADER_CONSTANTS as usize
            };
            if w[3] > 2 || first >= limit || registers > limit - first {
                return Err(c"unsupported constant type or range");
            }
            let values = &w[4..4 + registers * 4];
            let c = &mut self.contexts[ci];
            match w[3] {
                2 => {
                    for (i, value) in values.iter().step_by(4).enumerate() {
                        let bit = 1 << (first + i);
                        let set = if *value != 0 { bit } else { 0 };
                        c.boolean_constants[s] = c.boolean_constants[s] & !bit | set;
                    }
                }
                1 => c.integer_constants[s][first * 4..][..values.len()].copy_from_slice(values),
                _ => c.constants[s].as_flattened_mut()[first * 4..][..values.len()]
                    .copy_from_slice(values),
            }
            trace_vmware_3d_shader_constants(cid, stage + 1, first as u32, registers as u32);
            return Ok(());
        }
        let id = if cmd == SVGA_3D_CMD_SET_SHADER {
            w[2]
        } else {
            w[1]
        };
        if gb && cmd == SVGA_3D_CMD_SET_SHADER {
            self.contexts[ci].bound[s] = self.gb_shader_slot_for(cid, stage, id)?;
            return Ok(());
        }
        if cmd == SVGA_3D_CMD_SET_SHADER && id == u32::MAX {
            self.contexts[ci].bound[s] = 0;
            trace_vmware_3d_shader(cmd, cid, id, stage + 1, u32::MAX, 0);
            return Ok(());
        }
        if id >= VMSVGA3D_SHADER_IDS {
            return Err(c"shader id exceeds local limit");
        }
        let i = id as usize;
        let bound = self.shader.ids[ci][s][i];
        if cmd == SVGA_3D_CMD_SHADER_DEFINE {
            if count > 3 && w[3] & 0xffff == 0x50 {
                return Err(c"SM5 shaders require a DX context");
            }
            let slot = match bound {
                0 => self
                    .free_shader_slot(stage)
                    .ok_or(c"backend shader slot budget exhausted")?,
                bound => u32::from(bound) - 1,
            };
            let tokens: Vec<u8> = w[3..].iter().flat_map(|word| word.to_le_bytes()).collect();
            let status = self.shader_define(slot, stage, &tokens);
            trace_vmware_3d_shader(cmd, cid, id, stage + 1, slot, status.code());
            match status {
                Status::Done => {}
                Status::Pending => return Ok(()),
                Status::Failed(_) => {
                    return Err(c"backend rejected shader; prior slot retained");
                }
            }
            self.shader.ids[ci][s][i] = (slot + 1) as u16;
            self.mark_shader_slot(stage, slot, true);
            return Ok(());
        }
        if bound == 0 {
            return Err(c"shader is not defined in context");
        }
        if cmd == SVGA_3D_CMD_SHADER_DESTROY {
            if self.shader_release(cslot, id, stage) != 0 {
                return Err(c"backend shader destruction failed");
            }
        } else {
            self.contexts[ci].bound[s] = bound;
            trace_vmware_3d_shader(cmd, cid, id, stage + 1, u32::from(bound) - 1, 0);
        }
        Ok(())
    }

    fn context_destroy(&mut self, cslot: u32, cid: u32, kind: ContextKind) -> R {
        let ci = cslot as usize;
        let mut released = 0;
        for stage in 0..2 {
            for id in 0..VMSVGA3D_SHADER_IDS {
                if self.shader.ids[ci][stage as usize][id as usize] != 0 {
                    if self.shader_release(cslot, id, stage) != 0 {
                        return Err(c"backend shader destruction failed");
                    }
                    released += 1;
                }
            }
        }
        for stage in 0..2u32 {
            let s = stage as usize;
            let positiont = self.contexts[ci].positiont_slots[s];
            if positiont != 0 {
                let slot = u32::from(positiont) - 1;
                if self.shader_destroy(slot, stage) != 0 {
                    return Err(c"POSITIONT shader destruction failed");
                }
                self.mark_shader_slot(stage, slot, false);
                self.contexts[ci].positiont_slots[s] = 0;
                released += 1;
            }
            for variant in 0..self.contexts[ci].fixed_slots.len() {
                let fixed = self.contexts[ci].fixed_slots[variant][s];
                if fixed == 0 {
                    continue;
                }
                let slot = u32::from(fixed) - 1;
                if self.shader_destroy(slot, stage) != 0 {
                    return Err(c"fixed shader destruction failed");
                }
                self.mark_shader_slot(stage, slot, false);
                self.contexts[ci].fixed_slots[variant][s] = 0;
                released += 1;
            }
        }
        let c = &self.contexts[ci];
        let queried = c.query_active || c.query_statistics;
        if queried && !self.query_sync(cslot) {
            return Err(c"query destruction failed");
        }
        if kind == ContextKind::Legacy {
            self.gb_context_forget(cid);
        }
        self.contexts[ci] = Context::zeroed();
        trace_vmware_3d_context_state(c"destroy", cid, released);
        Ok(())
    }

    pub fn contexts_clear(&mut self) {
        self.contexts
            .iter_mut()
            .for_each(|c| *c = Context::zeroed());
        self.shader
            .ids
            .iter_mut()
            .for_each(|ids| *ids = [[0; VMSVGA3D_SHADER_IDS as usize]; 2]);
        self.shader.slots.iter_mut().for_each(|slots| slots.fill(0));
        self.shader.vertex_inputs.fill([0; 8]);
        self.shader
            .textures
            .iter_mut()
            .for_each(|textures| textures.fill(0));
        self.shader.pixel_profiles.fill(0);
        self.shader
            .claims
            .iter_mut()
            .for_each(|claims| claims.fill(0));
        for stage in 0..3 {
            for slot in 0..SHADER_SLOTS {
                self.set_shader_tokens(stage, slot, None);
            }
        }
        trace_vmware_3d_context_state(c"reset-all", u32::MAX, 0);
    }
}
