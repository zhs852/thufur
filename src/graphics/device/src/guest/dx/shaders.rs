use super::DxShader;
use crate::base::*;
use crate::guest::wire::*;
use std::rc::Rc;
use thufur_shader::bindings;
use thufur_svga::slots;

/// Stage indexes from zero: vertex, pixel, geometry, hull, domain, compute.
const PIXEL: u32 = 1;
const GEOMETRY: u32 = 2;
const HULL: u32 = 3;
const SM5_TOKEN: u32 = 0x50;

impl State {
    /// Speculatively reads shader bytecode before the batch runs for parallel
    /// translation; binding re-reads and re-translates if it changed.
    pub fn dx_shaders_ahead(&mut self, cid: u32, data: &[u8]) -> Vec<(u32, Vec<u8>)> {
        let mut defined = std::collections::HashMap::new();
        let mut found = Vec::new();
        let mut at = 0;
        while let Some((cmd, payload)) = super::pipelines::command(data, at) {
            at += 8 + payload.len();
            let w: Vec<u32> = payload
                .as_chunks::<4>()
                .0
                .iter()
                .map(|word| u32::from_le_bytes(*word))
                .collect();
            match (cmd, &w[..]) {
                (SVGA_3D_CMD_DX_DEFINE_SHADER, &[id, stage, bytes]) => {
                    defined.insert(id, (stage, bytes));
                }
                (SVGA_3D_CMD_DX_BIND_SHADER, &[bound, id, mob, offset])
                    if bound == cid && mob != INVALID =>
                {
                    let shape = defined.get(&id).copied().or_else(|| {
                        let entry = self.dx_entry::<DxShaderEntry>(cid, id)?;
                        Some((entry.stage, entry.bytes))
                    });
                    let Some((stage, bytes)) = shape else {
                        continue;
                    };
                    if !(1..=HULL).contains(&stage) || bytes < 12 || (bytes | offset) & 3 != 0 {
                        continue;
                    }
                    let mut tokens = vec![0; bytes as usize];
                    if self.mob_read(mob, offset.into(), &mut tokens)
                        && (ld32(&tokens, 0) & 0xffff != SM5_TOKEN || self.native())
                    {
                        found.push((stage - 1, tokens));
                    }
                }
                _ => {}
            }
        }
        found
    }

    fn shader_stage(&mut self, stage: u32) -> bool {
        (1..=3).contains(&stage) || ((4..=6).contains(&stage) && self.native())
    }

    fn dx_shader_bind(&mut self, cid: u32, id: u32, mob: u32, offset: u32) -> R {
        let entry = self.dx_entry::<DxShaderEntry>(cid, id);
        let Some(mut entry) = entry.filter(|entry| self.shader_stage(entry.stage)) else {
            return Err(c"DX shader is not defined or has an unsupported stage");
        };
        self.dx_entry_check(cid, DxShaderEntry::TABLE, id)?;
        (entry.offset, entry.mob) = (offset, mob);
        let (stage, bytes) = (entry.stage - 1, entry.bytes);
        if mob == INVALID {
            return self.dx_entry_store(cid, id, &entry);
        }
        if bytes < 12 || (bytes | offset) & 3 != 0 {
            return Err(c"invalid DX shader size or alignment");
        }
        let fits = self
            .mob(mob)
            .is_some_and(|m| u64::from(offset) + u64::from(bytes) <= m.bytes.into());
        if !fits {
            return Err(c"DX shader backing range is unavailable");
        }
        let mut tokens = vec![0; bytes as usize];
        if !self.mob_read(mob, offset.into(), &mut tokens) {
            return Err(c"DX shader backing range or allocation is unavailable");
        }
        if ld32(&tokens, 0) & 0xffff == SM5_TOKEN && !self.native() {
            return Err(c"SM5 shaders require the native extension");
        }
        if stage >= HULL {
            return match self.dx_sm5_shader(cid, id, &tokens) {
                Status::Done => self.dx_entry_store(cid, id, &entry),
                Status::Pending => Ok(()),
                Status::Failed(_) => Err(c"DX native shader compilation failed"),
            };
        }
        let bindings = match bindings::dx(&tokens, stage) {
            Ok(bindings) => bindings,
            Err(error) => {
                let mut detail = String::new();
                crate::svga3d::commands::diagnostic_shader(
                    cid,
                    stage + 1,
                    id,
                    &tokens,
                    &mut detail,
                );
                crate::report::error(format!("DX shader {id} rejected: {error}"), Some(detail));
                return Err(c"DX shader bytecode is outside the supported domain");
            }
        };
        let old = self.shader_of(cid, id);
        let slot = match &old {
            Some(old) if old.stage != stage => None,
            Some(old) => Some(old.slot),
            None => self.free_shader_slot(stage),
        };
        let Some(slot) = slot else {
            return Err(c"DX shader backend slot budget or stage is invalid");
        };
        match self.shader_define_dx(slot, stage, &tokens, bindings.pixel_profile) {
            Status::Done => {}
            Status::Pending => return Ok(()),
            Status::Failed(_) => {
                return Err(c"DX shader backend rejected bytecode; prior shader retained");
            }
        }
        self.dx_entry_store(cid, id, &entry)?;
        self.mark_shader_slot(stage, slot, true);
        let c = self.dx_mut(cid);
        c.sampling[stage as usize].dirty = true;
        c.shaders.insert(
            id,
            Rc::new(DxShader {
                stage,
                slot,
                bindings,
            }),
        );
        Ok(())
    }

    /// Synthesizes a no-output pixel shader; derived slots share context
    /// cleanup and saved state.
    fn empty_pixel_shader(&mut self, slot: u32) -> R {
        const TOKENS: [u8; 12] = [0x40, 0, 0, 0, 3, 0, 0, 0, 0x3e, 0, 0, 1];
        if self.context(slot).fixed_slots[0][1] != 0 {
            return Ok(());
        }
        let Some(shader) = self.free_shader_slot(PIXEL) else {
            return Err(c"DX absent pixel stage exceeds the shader slot budget");
        };
        match self.shader_define(shader, PIXEL, &TOKENS) {
            Status::Done => {}
            Status::Pending => return Ok(()),
            Status::Failed(_) => return Err(c"DX absent pixel stage compilation failed"),
        }
        self.context_mut(slot).fixed_slots[0][1] = shader as u16 + 1;
        self.mark_shader_slot(PIXEL, shader, true);
        Ok(())
    }

    pub fn dx_shader_set(&mut self, cid: u32, stage: u32, id: u32) -> R {
        let slot = self
            .dx_slot(cid)
            .filter(|_| self.dx_exists(cid) && self.shader_stage(stage + 1));
        let Some(slot) = slot else {
            return Err(c"DX shader context or stage is unavailable");
        };
        if id == INVALID {
            if stage == PIXEL {
                self.empty_pixel_shader(slot)?;
            }
            if stage < GEOMETRY {
                self.context_mut(slot).bound[stage as usize] = 0;
            }
            return Ok(());
        }
        let entry = self
            .dx_entry::<DxShaderEntry>(cid, id)
            .filter(|e| e.stage == stage + 1);
        let Some(entry) = entry else {
            return Err(c"DX shader is undefined or has the wrong stage");
        };
        if stage >= HULL {
            if self.sm5().is_some_and(|sm5| sm5.resident(cid, id)) {
                return Ok(());
            }
            return self.dx_shader_bind(cid, id, entry.mob, entry.offset);
        }
        if self.shader_of(cid, id).is_none() {
            self.dx_shader_bind(cid, id, entry.mob, entry.offset)?;
            if self.command_waiting {
                return Ok(());
            }
        }
        let Some(shader) = self
            .shader_of(cid, id)
            .filter(|shader| shader.stage == stage)
        else {
            return Err(c"DX shader bytecode is not resident");
        };
        if stage < GEOMETRY {
            self.context_mut(slot).bound[stage as usize] = shader.slot as u16 + 1;
        }
        Ok(())
    }

    fn dx_shader_destroy(&mut self, cid: u32, shader: &DxShader) -> R {
        let (slot, stage) = (shader.slot, shader.stage);
        let result = self.shader_destroy(slot, stage);
        trace_vmware_3d_shader(
            SVGA_3D_CMD_SHADER_DESTROY,
            cid,
            slot,
            stage + 1,
            slot,
            result,
        );
        if result != 0 {
            return Err(c"DX shader destruction failed");
        }
        self.mark_shader_slot(stage, slot, false);
        if let Some(context) = self.dx_slot(cid).filter(|_| stage < GEOMETRY) {
            let bound = &mut self.context_mut(context).bound[stage as usize];
            if u32::from(*bound) == slot + 1 {
                *bound = 0;
            }
        }
        Ok(())
    }

    pub fn dx_shaders_clear(&mut self, cid: u32) -> R {
        let ids: Vec<_> = self.dx(cid).shaders.keys().copied().collect();
        for id in ids {
            let shader = self.shader_of(cid, id).unwrap();
            self.dx_shader_destroy(cid, &shader)?;
            self.dx_mut(cid).shaders.remove(&id);
        }
        if let Some(sm5) = self.sm5_mut() {
            sm5.clear_shaders(cid);
        }
        Ok(())
    }

    fn bind_all(&mut self, cid: u32, conditional: bool, w: &[u32]) -> R {
        let table = &self.dx(cid).tables[DxShaderEntry::TABLE as usize];
        if table.is_empty() {
            return Err(c"DX shader context table is unavailable");
        }
        let entries: Vec<_> = DxShaderEntry::all(table)
            .filter(|(_, entry)| entry.stage != 0 && (!conditional || entry.mob == w[1]))
            .collect();
        let mob = w[if conditional { 2 } else { 1 }];
        for (id, entry) in entries {
            self.dx_shader_bind(cid, id, mob, entry.offset)?;
            if self.command_waiting {
                break;
            }
        }
        Ok(())
    }

    fn dx_shader_define(&mut self, cid: u32, id: u32, entry: &DxShaderEntry, w: &[u32]) -> R {
        let (stage, bytes) = (w[1], w[2]);
        if entry.stage != 0
            || !self.shader_stage(stage)
            || bytes < 12
            || bytes % 4 != 0
            || self.shader_of(cid, id).is_some()
        {
            return Err(c"invalid DX shader lifetime, stage or bytecode size");
        }
        let mut entry = DxShaderEntry::empty();
        (entry.stage, entry.bytes, entry.mob) = (stage, bytes, INVALID);
        self.dx_entry_store(cid, id, &entry)
    }

    fn dx_shader_remove(&mut self, cid: u32, id: u32, entry: &DxShaderEntry) -> R {
        if !self.shader_stage(entry.stage) {
            return Err(c"DX shader is not defined");
        }
        if entry.stage > HULL
            && let Some(sm5) = self.sm5_mut()
        {
            sm5.remove(cid, id);
        }
        if let Some(shader) = self.shader_of(cid, id) {
            self.dx_shader_destroy(cid, &shader)?;
            self.dx_mut(cid).shaders.remove(&id);
        }
        let binding = &mut self.dx_mut(cid).state.stages[entry.stage as usize - 1].shader;
        if *binding == id {
            *binding = INVALID;
        }
        self.dx_entry_store(cid, id, &DxShaderEntry::empty())
    }

    pub fn dx_shader_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let bind = cmd == SVGA_3D_CMD_DX_BIND_SHADER;
        let conditional = cmd == SVGA_3D_CMD_DX_COND_BIND_ALL_SHADER;
        let all = cmd == SVGA_3D_CMD_DX_BIND_ALL_SHADER || conditional;
        let define = cmd == SVGA_3D_CMD_DX_DEFINE_SHADER;
        let wanted = match (bind, all, define) {
            (true, ..) => 4,
            (_, true, _) => 2 + usize::from(conditional),
            (_, _, true) => 3,
            _ => 1,
        };
        if w.len() != wanted {
            return Err(c"invalid DX shader command length");
        }
        let cid = if bind || all {
            w[0]
        } else {
            self.selected_dx()
        };
        if !self.dx_exists(cid) || self.dx_slot(cid).is_none() {
            return Err(c"DX shader command requires a defined DX context");
        }
        if all {
            return self.bind_all(cid, conditional, w);
        }
        let id = w[usize::from(bind)];
        let Some(entry) = self.dx_entry::<DxShaderEntry>(cid, id) else {
            return Err(c"DX shader ID is outside its context table");
        };
        if bind {
            return self.dx_shader_bind(cid, id, w[2], w[3]);
        }
        self.dx_entry_check(cid, DxShaderEntry::TABLE, id)?;
        if define {
            self.dx_shader_define(cid, id, &entry, w)
        } else {
            self.dx_shader_remove(cid, id, &entry)
        }
    }

    pub fn dx_shaders_save(&self, cid: u32, f: &mut Stream) {
        let shaders = &self.dx(cid).shaders;
        let traditional = |shader: &&Rc<DxShader>| shader.stage < GEOMETRY;
        f.put(shaders.values().filter(traditional).count() as u64, 4);
        for (&id, shader) in shaders.iter().filter(|(_, shader)| traditional(shader)) {
            f.put(id.into(), 4);
            f.put(shader.stage.into(), 4);
            f.put(shader.slot.into(), 4);
        }
    }

    pub fn dx_shaders_load(&mut self, cid: u32, f: &mut Stream) -> Io {
        let count = f.get32();
        if self.dx_slot(cid).is_none() || count > 2 * VMSVGA3D_SHADER_SLOTS {
            return Err(-libc::EINVAL);
        }
        for _ in 0..count {
            let (id, stage, slot) = (f.get32(), f.get32(), f.get32());
            let entry = self.dx_entry::<DxShaderEntry>(cid, id);
            let entry = entry.filter(|entry| stage < GEOMETRY && entry.stage == stage + 1);
            let Some(entry) = entry else {
                return Err(-libc::EINVAL);
            };
            if self.shader_of(cid, id).is_some() || !self.shader_claim(stage, slot) {
                return Err(-libc::EINVAL);
            }
            let tokens = self
                .shader_tokens(stage, slot)
                .filter(|tokens| tokens.len() == entry.bytes as usize);
            let bindings = tokens.and_then(|tokens| bindings::dx(tokens, stage).ok());
            let Some(bindings) = bindings else {
                return Err(-libc::EINVAL);
            };
            self.dx_mut(cid).shaders.insert(
                id,
                Rc::new(DxShader {
                    stage,
                    slot,
                    bindings,
                }),
            );
        }
        f.status()
    }

    pub fn dx_geometry_save(&mut self, f: &mut Stream) -> Io {
        let ids = self.dx_ids();
        f.put(ids.len() as u64, 4);
        for cid in ids {
            let shaders: Vec<_> = self
                .dx(cid)
                .shaders
                .iter()
                .filter(|(_, shader)| shader.stage == GEOMETRY)
                .map(|(&id, shader)| (id, shader.slot))
                .collect();
            f.put(cid.into(), 4);
            f.put(shaders.len() as u64, 4);
            for (id, slot) in shaders {
                let tokens = self.shader_tokens(GEOMETRY, slot).unwrap_or_default();
                f.put(id.into(), 4);
                f.put(slot.into(), 4);
                f.put(tokens.len() as u64, 4);
                f.write(tokens);
            }
        }
        f.status()
    }

    fn load_geometry_shader(&mut self, f: &mut Stream, cid: u32) -> Io {
        let (id, slot, bytes) = (f.get32(), f.get32(), f.get32());
        let entry = self.dx_entry::<DxShaderEntry>(cid, id);
        if !entry.is_some_and(|e| e.stage == GEOMETRY + 1 && e.bytes == bytes)
            || bytes < 12
            || bytes % 4 != 0
            || slot >= VMSVGA3D_SHADER_SLOTS
            || slots::test(
                &self.shader.slots[GEOMETRY as usize],
                VMSVGA3D_SHADER_SLOTS,
                slot,
            )
            || self.shader_of(cid, id).is_some()
        {
            return Err(-libc::EINVAL);
        }
        let mut tokens = vec![0; bytes as usize];
        f.read(&mut tokens);
        f.status().map_err(|_| -libc::EIO)?;
        let bindings = bindings::dx(&tokens, GEOMETRY).ok();
        let Some(bindings) =
            bindings.filter(|_| self.shader_define(slot, GEOMETRY, &tokens) == Status::Done)
        else {
            return Err(-libc::EINVAL);
        };
        self.mark_shader_slot(GEOMETRY, slot, true);
        let shader = DxShader {
            stage: GEOMETRY,
            slot,
            bindings,
        };
        self.dx_mut(cid).shaders.insert(id, Rc::new(shader));
        Ok(())
    }

    pub fn dx_geometry_load(&mut self, f: &mut Stream) -> Io {
        let contexts = f.get32();
        if contexts as usize != self.dx_ids().len() {
            return Err(-libc::EINVAL);
        }
        let mut seen = [0; THUFUR_QUERY_CONTEXTS.div_ceil(64) as usize];
        for _ in 0..contexts {
            let (cid, count) = (f.get32(), f.get32());
            let slot = self
                .dx_slot(cid)
                .filter(|&slot| slot < THUFUR_QUERY_CONTEXTS);
            let fresh = slot
                .is_some_and(|slot| slots::update(&mut seen, THUFUR_QUERY_CONTEXTS, slot, true));
            if !self.dx_exists(cid) || !fresh || count > VMSVGA3D_SHADER_SLOTS {
                return Err(-libc::EINVAL);
            }
            for _ in 0..count {
                self.load_geometry_shader(f, cid)?;
            }
        }
        f.status()
    }
}
