use super::wire::{ShaderEntry, Wire};
use crate::base::*;

impl State {
    /// A shader's host slot + 1, or zero while it is unbound.
    fn gb_shader_slot(&self, id: u32) -> u32 {
        self.gb()
            .and_then(|gb| gb.shaders.get(&id))
            .copied()
            .unwrap_or(0)
    }

    pub fn gb_shader_table(&mut self, data: &[u8]) -> R {
        if !data.len().is_multiple_of(size_of::<ShaderEntry>()) {
            return Err(c"imported shader table has a partial entry");
        }
        for (_, entry) in ShaderEntry::all(data).filter(|(_, entry)| entry.kind != 0) {
            let (bytes, offset) = (entry.bytes, entry.offset);
            if !matches!(entry.kind, 1 | 2)
                || !(8..=VMSVGA3D_SHADER_BYTES).contains(&bytes)
                || bytes % 4 != 0
                || offset % 4 != 0
                || (entry.mob != u32::MAX
                    && !self.mob_check(entry.mob, offset.into(), bytes.into(), false))
            {
                return Err(c"imported shader metadata or backing range is invalid");
            }
        }
        Ok(())
    }

    /// Returns `slot + 1`, or `0` for none.
    pub fn gb_shader_slot_for(&mut self, cid: u32, stage: u32, id: u32) -> R<u16> {
        if id == u32::MAX {
            return Ok(0);
        }
        let entry = self
            .entry::<ShaderEntry>(id)
            .filter(|entry| entry.kind == stage + 1);
        let mut slot = self.gb_shader_slot(id);
        if let Some(entry) = entry.filter(|entry| slot == 0 && entry.mob != u32::MAX) {
            let binding = [id, entry.mob, entry.offset];
            self.gb_shader_command(SVGA_3D_CMD_BIND_GB_SHADER, &binding)?;
            slot = self.gb_shader_slot(id);
        }
        if entry.is_none() || slot == 0 {
            return Err(c"global shader is not bound or has the wrong stage");
        }
        let set = SVGA_3D_CMD_SET_SHADER;
        trace_vmware_3d_shader(set, cid, id, stage + 1, slot - 1, 0);
        Ok(slot as u16)
    }

    fn gb_shader_destroy(&mut self, id: u32, stage: u32) -> R {
        let bound = self.gb_shader_slot(id);
        if bound != 0 {
            if self.shader_destroy(bound - 1, stage) != 0 {
                return Err(c"global shader destruction failed");
            }
            for context in self.contexts.iter_mut() {
                if u32::from(context.bound[stage as usize]) == bound {
                    context.bound[stage as usize] = 0;
                }
            }
            self.mark_shader_slot(stage, bound - 1, false);
            self.objects().shaders.remove(&id);
        }
        self.store(id, &ShaderEntry::empty());
        Ok(())
    }

    fn gb_shader_bind(&mut self, id: u32, mut entry: ShaderEntry, mob: u32, offset: u32) -> R {
        let (stage, bytes) = (entry.kind - 1, entry.bytes);
        let mut tokens = vec![0; bytes as usize];
        if !offset.is_multiple_of(4) || !self.mob_read(mob, offset.into(), &mut tokens) {
            return Err(c"global shader backing range is inaccessible");
        }
        if bytes >= 4 && ld32(&tokens, 0) & 0xffff == 0x50 {
            return Err(c"SM5 shaders require a DX context");
        }
        let bound = self.gb_shader_slot(id);
        let slot = if bound != 0 {
            Some(bound - 1)
        } else {
            self.free_shader_slot(stage)
        };
        let Some(slot) = slot else {
            return Err(c"global shader backend slot budget exhausted");
        };
        match self.shader_define(slot, stage, &tokens) {
            Status::Done => {}
            Status::Pending => return Ok(()),
            Status::Failed(_) => {
                return Err(c"global shader bytecode rejected; prior binding retained");
            }
        }
        self.mark_shader_slot(stage, slot, true);
        self.objects().shaders.insert(id, slot + 1);
        entry.offset = offset;
        entry.mob = mob;
        self.store(id, &entry);
        Ok(())
    }

    pub fn gb_shader_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let destroy = cmd == SVGA_3D_CMD_DESTROY_GB_SHADER;
        if w.len() != if destroy { 1 } else { 3 } {
            return Err(c"invalid global shader command");
        }
        let id = w[0];
        let Some(mut entry) = self.entry::<ShaderEntry>(id) else {
            return Err(c"global shader ID is outside its object table");
        };
        if cmd == SVGA_3D_CMD_DEFINE_GB_SHADER {
            let (kind, bytes) = (w[1], w[2]);
            if entry.kind != 0
                || !matches!(kind, 1 | 2)
                || !(8..=VMSVGA3D_SHADER_BYTES).contains(&bytes)
                || bytes % 4 != 0
            {
                return Err(c"invalid global shader lifetime, type or bytecode size");
            }
            let entry = ShaderEntry {
                kind,
                bytes,
                offset: 0,
                mob: u32::MAX,
            };
            self.store(id, &entry);
            return Ok(());
        }
        if !matches!(entry.kind, 1 | 2) {
            return Err(c"global shader is not defined");
        }
        if destroy {
            return self.gb_shader_destroy(id, entry.kind - 1);
        }
        let (mob, offset) = (w[1], w[2]);
        if mob == u32::MAX {
            // Paging out backing memory need not evict the compiled shader.
            entry.offset = offset;
            entry.mob = mob;
            self.store(id, &entry);
            return Ok(());
        }
        self.gb_shader_bind(id, entry, mob, offset)
    }
}
