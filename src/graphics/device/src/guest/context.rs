use super::{
    vertices::VertexArray,
    wire::{ContextEntry, ShaderEntry, Wire},
};
use crate::base::*;
use thufur_svga::guest::{self as snapshot, render_present, texture_present};

const SNAPSHOT: usize = snapshot::CONTEXT_BYTES;
const LEGACY: ContextKind = ContextKind::Legacy;

fn nonzero(words: &[u32]) -> bool {
    words.iter().any(|&word| word != 0)
}

fn fill_render(c: &Context, render: &mut [u32; 99]) {
    let (stencil, blend, alpha) = (&c.depth_stencil, &c.blend, &c.alpha_test);
    let (fog, lighting) = (&c.fog, &c.lighting);
    render[1] = stencil.depth_enable;
    render[2] = stencil.depth_write;
    render[3] = alpha[THUFUR_ALPHA_TEST_ENABLE as usize];
    render[4] = c.dither.into();
    render[5] = blend[THUFUR_BLEND_ENABLE as usize];
    render[6] = fog.enabled;
    render[7] = c.specular.into();
    render[8] = stencil.stencil_enable;
    render[9] = lighting.enabled.into();
    render[10] = lighting.normalize.into();
    render[11] = c.points.values[0];
    render[12] = c.points.values[1];
    render[19..25].copy_from_slice(&c.points.values[2..]);
    render[13] = stencil.reference;
    render[14] = stencil.read_mask;
    render[15] = stencil.write_mask;
    render[16] = fog.start.to_bits();
    render[17] = fog.end.to_bits();
    render[18] = fog.density.to_bits();
    render[25] = fog.color;
    render[28] = fog.mode;
    render[46] = fog.range;
    render[53] = c.texture_factor;
    render[69..85].copy_from_slice(&c.coordinate_wrap);
    render[26] = lighting.ambient;
    render[27] = c.clip_mask;
    render[68] = (c.clip_disabled == 0).into();
    render[29] = c.fill_mode[0] | if c.legacy_defaults { 0x40000 } else { 0 };
    render[30] = c.shade_mode;
    render[31] = c.lines.pattern;
    render[98] = c.lines.width;
    render[89] = c.lines.antialias;
    render[67] = c.last_pixel;
    render[32] = blend[THUFUR_BLEND_SRC as usize];
    render[33] = blend[THUFUR_BLEND_DST as usize];
    render[34] = blend[THUFUR_BLEND_EQUATION as usize];
    render[35] = c.cull_face;
    render[36] = stencil.depth_func;
    render[37] = alpha[THUFUR_ALPHA_TEST_FUNC as usize];
    render[38] = stencil.stencil_func;
    render[39] = stencil.fail;
    render[40] = stencil.depth_fail;
    render[41] = stencil.pass;
    render[42] = alpha[THUFUR_ALPHA_TEST_REF as usize];
    render[43] = c.front_winding;
    render[47] = blend[THUFUR_BLEND_WRITE_MASK as usize];
    render[48] = lighting.vertex_color.into();
    render[49] = lighting.source[0];
    render[50] = lighting.source[2];
    render[51] = lighting.source[1];
    render[52] = lighting.source[3];
    render[54] = c.local_viewer.into();
    render[55] = c.scissor_enabled.into();
    render[56] = blend[THUFUR_BLEND_COLOR as usize];
    render[57] = stencil.two_sided;
    render[58] = stencil.back_func;
    render[59] = stencil.back_fail;
    render[60] = stencil.back_depth_fail;
    render[61] = stencil.back_pass;
    render[63] = stencil.depth_bias[0];
    render[64] = stencil.depth_bias[1];
    render[65] = c.output_gamma;
    render[62] = c.vertex_blend;
    render[87] = c.indexed_blend;
    render[88] = c.tween_factor;
    render[86] = c.sample_mask;
    render[85] = c.multisample_antialias;
    render[97] = c.alpha_to_coverage;
    render[90..93].copy_from_slice(&c.color_mask[..3]);
    render[93] = blend[THUFUR_BLEND_SEPARATE as usize];
    render[94] = blend[THUFUR_BLEND_SRC_ALPHA as usize];
    render[95] = blend[THUFUR_BLEND_DST_ALPHA as usize];
    render[96] = blend[THUFUR_BLEND_EQUATION_ALPHA as usize];
}

fn fill_texture(c: &Context, unit: usize, texture: &mut [u32; 31]) {
    if unit < 8 {
        let mask = c.fixed_stage_set[unit];
        for i in 0..6 {
            if mask & 1 << i != 0 {
                texture[i + 2] = c.combiner[unit][i];
            }
        }
        for i in 0..2 {
            if mask & 1 << (6 + i) != 0 {
                texture[28 + i] = c.combiner_arg0[unit][i];
            }
        }
        texture[30] = c.combiner_constant[unit];
        texture[14] = c.coordinate_index[unit];
        texture[15] = c.texture_transform[unit];
        texture[16] = c.coordinate_generation[unit];
    }
    let state = c.sampler(unit as u32);
    let sampler = [state.u, state.v, state.mip, state.mag, state.min];
    for (i, value) in sampler.into_iter().enumerate() {
        if c.texture_set[unit] & 1 << i != 0 {
            texture[i + 8] = value;
        }
    }
    texture[22] = c.sampler_lod_bias[unit];
    texture[21] = c.sampler_mip_base[unit];
    texture[23] = state.anisotropy;
    texture[13] = state.border;
    texture[24] = state.w;
    texture[17..21].copy_from_slice(&c.bump[unit][..4]);
    texture[26..28].copy_from_slice(&c.bump[unit][4..]);
    texture[25] = c.sampler_gamma[unit];
}

fn snapshot_of(c: &Context) -> R<Box<snapshot::Context>> {
    if c.raster_error || c.vertex_errors != 0 || c.query_failed {
        return Err(c"context snapshot cannot represent rejected state");
    }
    if c.fill_mode[0] != c.fill_mode[1] {
        return Err(c"context snapshot cannot represent separate face fill modes");
    }
    if c.state_errors.iter().any(|&error| error != 0) {
        return Err(c"context snapshot cannot represent rejected state");
    }
    if c.material != c.back_material {
        return Err(c"context snapshot cannot represent separate face materials");
    }
    let mut plan = Box::new(snapshot::Context::zeroed());
    plan.viewport = c.viewport;
    plan.scissor = c.scissor;
    plan.depth_range = c.depth_range;
    plan.targets[0][1..].copy_from_slice(&[c.depth_face, c.depth_level]);
    plan.targets[1][1..].copy_from_slice(&[c.stencil_face, c.stencil_level]);
    plan.targets[2][1..].copy_from_slice(&[c.target_face, c.target_level]);
    for i in 0..3 {
        plan.targets[i + 3][1..].copy_from_slice(&[c.color_faces[i], c.color_levels[i]]);
    }
    fill_render(c, &mut plan.render);
    if c.material_set {
        plan.material[0] = 4;
        plan.material[1..].copy_from_slice(&c.material);
    }
    plan.clip = c.clip_planes;
    for i in 0..6 {
        if c.transform_set & 1 << i != 0 {
            plan.matrices[if i < 3 { i + 1 } else { i + 9 }] = c.transforms[i];
        }
    }
    for i in 0..8 {
        if c.texture_matrix_set[i] != 0 {
            plan.matrices[4 + i] = c.texture_matrix[i];
        }
    }
    for i in 0..THUFUR_LIGHTS as usize {
        plan.light_enable[i] = c.lighting.active >> i & 1;
        if c.lighting.defined & 1 << i != 0 {
            plan.lights[i].copy_from_slice(words_of(&c.lighting.lights[i]));
        }
    }
    for stage in 0..2 {
        plan.constants[stage].copy_from_slice(c.constants[stage].as_flattened());
        plan.integers[stage] = c.integer_constants[stage];
        plan.booleans[stage] = c.boolean_constants[stage].into();
    }
    plan.query[0] = c.query_active.into();
    plan.query[1] = c.query_samples.min(u32::MAX.into()) as u32;
    plan.vertices.counts = c.vertex_counts;
    plan.vertices.streams = c.vertex_streams;
    plan.vertices.declarations = c.vertex_decls;
    plan.vertices.divisors = c.vertex_divisors;
    for (unit, texture) in plan
        .textures
        .iter_mut()
        .enumerate()
        .take(THUFUR_SAMPLERS as usize)
    {
        fill_texture(c, unit, texture);
    }
    Ok(plan)
}

fn apply(s: &mut State, c: &mut Context, cmd: u32, data: &[u32], id: u32) -> R {
    let indexed = matches!(
        cmd,
        SVGA_3D_CMD_SETTRANSFORM
            | SVGA_3D_CMD_SETRENDERTARGET
            | SVGA_3D_CMD_SETLIGHTDATA
            | SVGA_3D_CMD_SETLIGHTENABLED
            | SVGA_3D_CMD_SETCLIPPLANE
    );
    let mut words = vec![c.guest_id];
    if indexed {
        words.push(id);
    }
    words.extend_from_slice(data);
    s.raster_state(c, cmd, &mut words)
}

impl State {
    pub fn gb_context_defined(&self, id: u32) -> bool {
        self.gb().is_some_and(|gb| gb.contexts.contains(&id))
    }

    pub fn gb_context_forget(&mut self, id: u32) {
        if let Some(gb) = self.gb_mut() {
            gb.contexts.remove(&id);
        }
    }

    fn bound_shader(&mut self, bound: u16, stage: u32) -> R<u32> {
        if bound == 0 {
            return Ok(u32::MAX);
        }
        let shaders: Vec<_> = self
            .objects()
            .shaders
            .iter()
            .map(|(&id, &slot)| (id, slot))
            .collect();
        shaders
            .into_iter()
            .find(|&(id, slot)| {
                slot == bound.into()
                    && self
                        .resident::<ShaderEntry>(id)
                        .is_some_and(|e| e.kind == stage + 1)
            })
            .map(|(id, _)| id)
            .ok_or(c"context snapshot requires globally owned shaders")
    }

    fn guest_of(&mut self, target: u32) -> u32 {
        self.surface_guest(target.wrapping_sub(1))
            .unwrap_or(u32::MAX)
    }

    fn context_readback(&mut self, c: &Context, data: &mut [u8]) -> R {
        let mut plan = snapshot_of(c)?;
        for target in &mut plan.targets {
            target[0] = u32::MAX;
        }
        let targets = [c.depth_target, c.stencil_target, c.target];
        for (i, target) in targets
            .into_iter()
            .chain(c.color_targets[..3].iter().copied())
            .enumerate()
        {
            plan.targets[i][0] = self.guest_of(target);
        }
        for stage in 0..2 {
            plan.shaders[stage] = self.bound_shader(c.bound[stage], stage as u32)?;
        }
        for (unit, texture) in plan.textures.iter_mut().enumerate() {
            texture[1] = match c.texture.get(unit) {
                Some(&surface) => self.guest_of(surface),
                None => u32::MAX,
            };
        }
        data.copy_from_slice(&snapshot::encode(&plan)?);
        Ok(())
    }

    fn import_render_state(&mut self, c: &mut Context, plan: &snapshot::Context) -> R {
        let mut render = vec![c.guest_id];
        for id in 1..99 {
            let value = plan.render[id as usize];
            if render_present(id, value) {
                render.extend([id, value]);
            }
        }
        if render.len() > 1 {
            self.render_state(c, &render)?;
        }
        for (unit, texture) in plan.textures.iter().enumerate() {
            let unit = unit as u32;
            if unit >= THUFUR_SAMPLERS {
                if texture[1] != u32::MAX || nonzero(&texture[2..]) {
                    return Err(c"snapshot texture unit exceeds the supported array");
                }
                continue;
            }
            for id in 1..31 {
                let value = texture[id as usize];
                if texture_present(unit, id, value) {
                    let state = [c.guest_id, unit, id, value];
                    self.texture_state(c, &state)?;
                }
            }
        }
        Ok(())
    }

    fn context_import(&mut self, c: &mut Context, data: &[u8]) -> R {
        let plan = Box::new(snapshot::decode(data)?);
        for stage in 0..2 {
            let id = plan.shaders[stage];
            let entry = self.entry::<ShaderEntry>(id);
            if id != u32::MAX && !entry.is_some_and(|entry| entry.kind == stage as u32 + 1) {
                return Err(c"snapshot shader is unavailable or has the wrong stage");
            }
            c.constants[stage]
                .as_flattened_mut()
                .copy_from_slice(&plan.constants[stage]);
            c.integer_constants[stage] = plan.integers[stage];
            c.boolean_constants[stage] = plan.booleans[stage] as u16;
        }
        apply(self, c, SVGA_3D_CMD_SETVIEWPORT, &plan.viewport, 0)?;
        apply(self, c, SVGA_3D_CMD_SETSCISSORRECT, &plan.scissor, 0)?;
        apply(self, c, SVGA_3D_CMD_SETZRANGE, &plan.depth_range, 0)?;
        for (i, target) in plan.targets.iter().enumerate() {
            if *target != [u32::MAX, 0, 0] {
                apply(self, c, SVGA_3D_CMD_SETRENDERTARGET, target, i as u32)?;
            }
        }
        self.import_render_state(c, &plan)?;
        if nonzero(&plan.material) {
            apply(self, c, SVGA_3D_CMD_SETMATERIAL, &plan.material, 0)?;
        }
        for (i, plane) in plan.clip.iter().enumerate() {
            apply(self, c, SVGA_3D_CMD_SETCLIPPLANE, plane, i as u32)?;
        }
        for (i, matrix) in plan.matrices.iter().enumerate() {
            if i >= 4 || nonzero(matrix) {
                apply(self, c, SVGA_3D_CMD_SETTRANSFORM, matrix, i as u32)?;
            }
        }
        for i in 0..THUFUR_LIGHTS as usize {
            if nonzero(&plan.lights[i]) {
                apply(self, c, SVGA_3D_CMD_SETLIGHTDATA, &plan.lights[i], i as u32)?;
            }
            apply(
                self,
                c,
                SVGA_3D_CMD_SETLIGHTENABLED,
                &plan.light_enable[i..=i],
                i as u32,
            )?;
        }
        for array in VertexArray::all() {
            let words = array.words(c.guest_id, &plan.vertices);
            self.vertex_state_check(array, &words)?;
            array.store(c, &words);
        }
        let active = plan.query[0];
        if active > 1 {
            return Err(c"invalid snapshot occlusion query");
        }
        c.query_active = active != 0;
        c.query_samples = plan.query[1].into();
        for stage in 0..2 {
            c.bound[stage] =
                self.gb_shader_slot_for(c.guest_id, stage as u32, plan.shaders[stage])?;
        }
        Ok(())
    }

    fn context_bind(&mut self, id: u32, slot: u32, mob: u32) -> R {
        let mut next = Box::new(Context::zeroed());
        next.reset(id);
        let c = self.context(slot);
        next.fixed_slots = c.fixed_slots;
        next.positiont_slots = c.positiont_slots;
        let mut data = vec![0; SNAPSHOT];
        if !self.mob_read(mob, 0, &mut data) {
            return Err(c"context snapshot read failed");
        }
        self.context_import(&mut next, &data)?;
        let c = self.context(slot);
        if (c.query_active || c.query_failed) && !self.query_sync(slot) {
            return Err(c"context query drain failed");
        }
        *self.context_mut(slot) = *next;
        Ok(())
    }

    fn context_snapshot(&mut self, slot: u32, mob: u32) -> R {
        let mut data = vec![0; SNAPSHOT];
        let c = Box::new(*self.context(slot));
        self.context_readback(&c, &mut data)?;
        if c.query_active {
            if !self.query_sync(slot) {
                return Err(c"context query readback failed");
            }
            let samples = self.context(slot).query_samples.min(u32::MAX.into()) as u32;
            snapshot::query_samples(&mut data, samples);
        }
        if self.mob_write(mob, 0, &data) {
            Ok(())
        } else {
            Err(c"context snapshot write failed")
        }
    }

    pub fn gb_context_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let bind = cmd == SVGA_3D_CMD_BIND_GB_CONTEXT;
        if w.len() != if bind { 3 } else { 1 } {
            return Err(c"invalid guest-backed context command or unavailable backend");
        }
        let id = w[0];
        let Some(mut entry) = self.entry::<ContextEntry>(id) else {
            return Err(c"guest-backed context ID is outside its object table");
        };
        if cmd == SVGA_3D_CMD_DEFINE_GB_CONTEXT || cmd == SVGA_3D_CMD_DESTROY_GB_CONTEXT {
            let define = cmd == SVGA_3D_CMD_DEFINE_GB_CONTEXT;
            let errors = self.stat_errors;
            let lifetime = if define {
                SVGA_3D_CMD_CONTEXT_DEFINE
            } else {
                SVGA_3D_CMD_CONTEXT_DESTROY
            };
            self.shader_words(lifetime, &w[..1], LEGACY);
            if errors != self.stat_errors {
                return Err(c"guest-backed context lifetime operation failed");
            }
            let entry = ContextEntry {
                id: if define { id } else { u32::MAX },
                mob: u32::MAX,
            };
            self.store(id, &entry);
            if define {
                self.objects().contexts.insert(id);
            }
            return Ok(());
        }
        let slot = self.context_slot(id, LEGACY, false);
        let Some(slot) = slot.filter(|_| self.gb_context_defined(id)) else {
            return Err(c"guest-backed context is not defined");
        };
        if cmd == SVGA_3D_CMD_INVALIDATE_GB_CONTEXT {
            // A resident context can retain its contents after invalidation.
            return Ok(());
        }
        let mob = if bind { w[1] } else { entry.mob };
        if bind && mob == u32::MAX {
            entry.mob = mob;
            self.store(id, &entry);
            return Ok(());
        }
        if bind && w[2] > 1 {
            return Err(c"invalid context binding validity");
        }
        if !self.mob_check(mob, 0, SNAPSHOT as u64, !bind) {
            return Err(c"context snapshot exceeds its memory object");
        }
        if !bind {
            return self.context_snapshot(slot, mob);
        }
        if w[2] != 0 {
            self.context_bind(id, slot, mob)?;
        }
        entry.mob = mob;
        self.store(id, &entry);
        Ok(())
    }

    pub fn gb_context_table(&mut self, data: &[u8]) -> R {
        if !data.len().is_multiple_of(size_of::<ContextEntry>()) {
            return Err(c"imported context table has a partial entry");
        }
        let entries: Vec<_> = ContextEntry::all(data).map(|(_, entry)| entry).collect();
        let used = |e: &ContextEntry| (e.id != 0 || e.mob != 0) && e.id != u32::MAX;
        for (i, entry) in entries.iter().enumerate().filter(|(_, entry)| used(entry)) {
            if entry.id != i as u32
                || self.context_slot(entry.id, LEGACY, false).is_some()
                || (entry.mob != u32::MAX && !self.mob_check(entry.mob, 0, SNAPSHOT as u64, false))
            {
                return Err(c"imported context identity or backing range is invalid");
            }
        }
        for (i, entry) in entries.iter().enumerate().filter(|(_, entry)| used(entry)) {
            let mut result = self.gb_context_command(SVGA_3D_CMD_DEFINE_GB_CONTEXT, &[entry.id]);
            if result.is_ok() && entry.mob != u32::MAX {
                let words = [entry.id, entry.mob, 1];
                result = self.gb_context_command(SVGA_3D_CMD_BIND_GB_CONTEXT, &words);
            }
            if result.is_err() {
                for undo in &entries[..=i] {
                    if self.gb_context_defined(undo.id) && (undo.id != 0 || undo.mob != 0) {
                        let words = [undo.id];
                        // The original failure is the one to report.
                        let _ = self.gb_context_command(SVGA_3D_CMD_DESTROY_GB_CONTEXT, &words);
                    }
                }
                return result;
            }
        }
        Ok(())
    }
}
