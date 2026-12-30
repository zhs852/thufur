use super::{COTABLES, DxContext};
use crate::base::*;
use crate::guest::wire::*;

const CONTEXT_BYTES: usize = VMSVGA_DX_CONTEXT_BYTES as usize;
const UAV_TABLE: u32 = VMSVGA_DX_UAV_TABLE;
const QUERY_TABLE: u32 = 9;
const SHADER_TABLE: u32 = 10;
const VIEW_TABLE: u32 = 2;
const TABLE_BUDGET: u64 = VMSVGA_DX_TABLE_BUDGET as u64;

fn feeds_sampling(kind: u32) -> bool {
    matches!(kind, 2 | 7 | 10)
}

impl State {
    pub fn dx_release(&mut self, mut c: DxContext) {
        self.pipelines().release(c.id, u32::MAX);
        if let Some(sm5) = self.sm5_mut() {
            sm5.clear_context(c.id);
        }
        for sampling in c.sampling.iter().filter(|stage| !stage.bindings.is_null()) {
            self.geometry().release_bindings(sampling.bindings);
        }
        if !c.stream.is_null() {
            self.stream().release_context(c.stream);
        }
        for view in std::mem::take(&mut c.sample_views).into_values() {
            self.sample_view_release(view);
        }
    }

    fn dx_remove(&mut self, cid: u32) {
        if let Some(context) = self.objects().dx_contexts.remove(&cid) {
            self.dx_release(*context);
        }
    }

    pub fn uav_table(&self, cid: u32) -> Option<&[u8]> {
        let table = self.sm5()?.uav_table(cid);
        (!table.is_empty()).then_some(table)
    }

    fn uav_table_mut(&mut self, cid: u32) -> Option<&mut [u8]> {
        let table = self.sm5_mut()?.uav_table_mut(cid);
        (!table.is_empty()).then_some(table)
    }

    pub fn uav_table_bytes(&self, cid: u32) -> u32 {
        self.uav_table(cid).map_or(0, |table| table.len() as u32)
    }

    fn dx_entry_range(&mut self, cid: u32, kind: u32, id: u32) -> Option<std::ops::Range<usize>> {
        let binding = *self.dx(cid).state.cotables.get(kind as usize)?;
        let size = *DX_ENTRY_BYTES.get(kind as usize)? as usize;
        if kind == UAV_TABLE {
            if self.uav_table(cid).is_none() && binding != u32::MAX {
                let bytes = self.mob(binding)?.bytes;
                let words = [cid, binding, kind, bytes];
                self.dx_uav_table_command(cid, SVGA_3D_CMD_DX_SET_COTABLE, &words)
                    .ok()?;
            }
            self.uav_table(cid)?;
        } else if self.dx(cid).tables[kind as usize].is_empty() && binding != u32::MAX {
            let bytes = self
                .mob(binding)
                .map(|mob| mob.bytes)
                .filter(|&bytes| bytes != 0)?;
            let words = [cid, binding, kind, bytes];
            self.dx_table_command(SVGA_3D_CMD_DX_SET_COTABLE, &words)
                .ok()?;
        }
        let start = id as usize * size;
        let held = if kind == UAV_TABLE {
            self.uav_table_bytes(cid) as usize
        } else {
            self.dx(cid).tables[kind as usize].len()
        };
        (start + size <= held).then_some(start..start + size)
    }

    pub fn dx_entry_bytes(&mut self, cid: u32, kind: u32, id: u32) -> Option<&[u8]> {
        let range = self.dx_entry_range(cid, kind, id)?;
        if kind == UAV_TABLE {
            self.uav_table(cid).map(|table| &table[range])
        } else {
            Some(&self.dx(cid).tables[kind as usize][range])
        }
    }

    pub fn dx_entry<T: DxEntry>(&mut self, cid: u32, id: u32) -> Option<T> {
        self.dx_entry_bytes(cid, T::TABLE, id).map(T::read)
    }

    pub fn dx_has(&mut self, cid: u32, kind: u32, id: u32) -> bool {
        id == u32::MAX || self.dx_entry_bytes(cid, kind, id).is_some()
    }

    pub fn dx_entry_check(&mut self, cid: u32, kind: u32, id: u32) -> R {
        self.dx_entry_publish(cid, kind, id, None)
    }

    pub fn dx_entry_commit(&mut self, cid: u32, kind: u32, id: u32, data: &[u8]) -> R {
        self.dx_entry_publish(cid, kind, id, Some(data))
    }

    pub fn dx_entry_store<T: DxEntry>(&mut self, cid: u32, id: u32, entry: &T) -> R {
        self.dx_entry_commit(cid, T::TABLE, id, entry.bytes())
    }

    fn dx_entry_publish(&mut self, cid: u32, kind: u32, id: u32, data: Option<&[u8]>) -> R {
        let Some(range) = self.dx_entry_range(cid, kind, id) else {
            return Err(c"DX context table entry is unavailable");
        };
        let mob = self.dx(cid).state.cotables[kind as usize];
        if !self.writable_mob(mob) {
            return Err(c"DX context table backing is not writable");
        }
        // Descriptor writes must remain visible through aliased MOB mappings.
        let offset = range.start as u64;
        let published = match data {
            Some(data) => self.mob_write(mob, offset, &data[..range.len()]),
            None => self.mob_check(mob, offset, range.len() as u64, true),
        };
        if !published {
            return Err(c"DX context table backing range is unavailable");
        }
        if let Some(data) = data {
            if feeds_sampling(kind) {
                self.dx_mut(cid).invalidate_sampling();
            }
            let bytes = range.len();
            if kind == UAV_TABLE {
                if let Some(table) = self.uav_table_mut(cid) {
                    table[range].copy_from_slice(&data[..bytes]);
                }
            } else {
                self.dx_mut(cid).tables[kind as usize][range].copy_from_slice(&data[..bytes]);
            }
        }
        Ok(())
    }

    pub fn dx_table_bytes(&self) -> u64 {
        let contexts = self.gb().map(|gb| gb.dx_contexts.values());
        contexts.into_iter().flatten().fold(0, |total, c| {
            let tables: usize = c.tables.iter().map(Vec::len).sum();
            total + tables as u64 + u64::from(self.uav_table_bytes(c.id))
        })
    }

    fn import_check(&mut self, cid: u32, state: &DxState) -> R {
        let mut budget = self.dx_table_bytes();
        for (kind, &entry_bytes) in DX_ENTRY_BYTES[..COTABLES].iter().enumerate() {
            let id = state.cotables[kind];
            let backing = self.mob(id).map(|mob| mob.bytes);
            let c = self.dx(cid);
            if (id != u32::MAX && backing.is_none())
                || (!c.tables[kind].is_empty() && id != c.state.cotables[kind])
            {
                return Err(c"DX context import has unavailable or conflicting context tables");
            }
            if let Some(bytes) = backing {
                if bytes > VMSVGA_OTABLE_MAX_BYTES || !bytes.is_multiple_of(entry_bytes) {
                    return Err(c"DX context import has an invalid context table size");
                }
                if c.tables[kind].is_empty() {
                    budget += u64::from(bytes);
                }
            }
        }
        if budget > TABLE_BUDGET {
            return Err(c"DX context import exceeds the context table budget");
        }
        let uav_mob = state.cotables[UAV_TABLE as usize];
        let uav_bytes = self.uav_table_bytes(cid);
        if uav_bytes != 0 && uav_mob != self.dx(cid).state.cotables[UAV_TABLE as usize] {
            return Err(c"DX context import conflicts with its UAV table");
        }
        if uav_mob != u32::MAX {
            let valid = self.mob(uav_mob).is_some_and(|mob| {
                mob.bytes % 64 == 0
                    && mob.bytes <= VMSVGA_OTABLE_MAX_BYTES
                    && (uav_bytes != 0 || budget + u64::from(mob.bytes) <= TABLE_BUDGET)
            });
            if !self.native() || !valid {
                return Err(c"DX context import has an invalid UAV table");
            }
        }
        Ok(())
    }

    fn dx_import(&mut self, cid: u32, state: &DxState) -> R {
        self.import_check(cid, state)?;
        let interfaces = self.dx_linkage_prepare(cid, state)?;
        self.dx_stream_import(cid, state)?;
        if let Some(interfaces) = interfaces {
            self.sm5_mut()
                .expect("the interfaces were read by the SM5 objects")
                .commit_interfaces(interfaces);
        }
        let c = self.dx_mut(cid);
        c.state = *state;
        c.invalidate_sampling();
        Ok(())
    }

    fn dx_bind(&mut self, cid: u32, mut entry: DxContextEntry, w: &[u32]) -> R {
        let (mob, import) = (w[1], w[2]);
        if import > 1 || (mob == u32::MAX && import != 0) {
            return Err(c"invalid DX context binding");
        }
        if import != 0 {
            let mut state = Box::new(DxState::empty());
            if !self.mob_read(mob, 0, state.bytes_mut()) {
                return Err(c"DX context backing range is unavailable");
            }
            self.dx_import(cid, &state)?;
        } else if mob != u32::MAX && !self.mob_check(mob, 0, CONTEXT_BYTES as u64, false) {
            return Err(c"DX context backing range is unavailable");
        }
        entry.mob = mob;
        self.store(cid, &entry);
        Ok(())
    }

    fn dx_readback(&mut self, cid: u32, entry: &DxContextEntry) -> R {
        self.dx_linkage_export(cid, true)?;
        self.dx_stream_export(cid)?;
        let mob = entry.mob;
        if !self.writable_mob(mob) {
            return Err(c"DX context readback destination is not writable");
        }
        if !self.mob_check(mob, 0, CONTEXT_BYTES as u64, true) {
            return Err(c"DX context readback destination is unavailable");
        }
        self.dx_linkage_export(cid, false)?;
        let state = self.dx(cid).state;
        if self.mob_write(mob, 0, state.bytes()) {
            Ok(())
        } else {
            Err(c"DX context readback destination is unavailable")
        }
    }

    fn dx_define(&mut self, cid: u32) -> R {
        let slot = self.context_slot(cid, ContextKind::Dx, true);
        let Some(slot) = slot.filter(|&slot| !self.dx_exists(cid) && !self.context(slot).defined)
        else {
            return Err(c"DX context already exists or its slot budget is exhausted");
        };
        self.context_mut(slot).reset(cid);
        self.context_mut(slot).kind = ContextKind::Dx;
        let context = DxContext::new(cid, DxState::unbound());
        self.objects().dx_contexts.insert(cid, context);
        self.store(
            cid,
            &DxContextEntry {
                id: cid,
                mob: u32::MAX,
            },
        );
        Ok(())
    }

    fn dx_destroy(&mut self, cid: u32) -> R {
        self.dx_shaders_clear(cid)?;
        let errors = self.stat_errors;
        let words = [cid];
        let destroy = SVGA_3D_CMD_CONTEXT_DESTROY;
        self.shader_words(destroy, &words[..1], ContextKind::Dx);
        if errors != self.stat_errors {
            return Err(c"DX context destruction failed");
        }
        self.dx_remove(cid);
        self.store(cid, &DxContextEntry::empty());
        Ok(())
    }

    pub fn dx_context_command(&mut self, cmd: u32, w: &[u32]) -> R {
        if w.len()
            != if cmd == SVGA_3D_CMD_DX_BIND_CONTEXT {
                3
            } else {
                1
            }
        {
            return Err(c"invalid DX context command length");
        }
        let cid = w[0];
        let found = self
            .entry::<DxContextEntry>(cid)
            .filter(|_| cid != u32::MAX);
        let Some(entry) = found else {
            return Err(c"DX context ID is outside its object table");
        };
        if cmd == SVGA_3D_CMD_DX_DEFINE_CONTEXT {
            return self.dx_define(cid);
        }
        if !self.dx_exists(cid) {
            return Err(c"DX context is not defined");
        }
        match cmd {
            SVGA_3D_CMD_DX_DESTROY_CONTEXT => self.dx_destroy(cid),
            SVGA_3D_CMD_DX_BIND_CONTEXT => self.dx_bind(cid, entry, w),
            // Discarding is permitted, but retaining resident state is legal.
            SVGA_3D_CMD_DX_INVALIDATE_CONTEXT => Ok(()),
            _ => self.dx_readback(cid, &entry),
        }
    }

    fn dx_table_readback(&mut self, cid: u32, kind: usize, mob: u32) -> R {
        if !self.writable_mob(mob) {
            return Err(c"DX context table readback destination is not writable");
        }
        let table = std::mem::take(&mut self.dx_mut(cid).tables[kind]);
        let written = !table.is_empty()
            && self.mob_check(mob, 0, table.len() as u64, true)
            && self.mob_write(mob, 0, &table);
        self.dx_mut(cid).tables[kind] = table;
        if written {
            Ok(())
        } else {
            Err(c"DX context table readback destination is unavailable")
        }
    }

    fn dx_table_clear(&mut self, cid: u32, kind: u32) -> R {
        if kind == QUERY_TABLE {
            self.dx_query_table(cid, &[])?;
            self.dx_mut(cid).queries.clear();
        }
        if kind == VIEW_TABLE {
            self.dx_sample_views_clear(cid);
        }
        if kind == SHADER_TABLE {
            self.dx_shaders_clear(cid)?;
        }
        let c = self.dx_mut(cid);
        c.tables[kind as usize] = Vec::new();
        c.state.cotables[kind as usize] = u32::MAX;
        Ok(())
    }

    fn dx_table_contents(
        &mut self,
        cid: u32,
        kind: u32,
        w: &[u32],
        grow: bool,
        bytes: u32,
    ) -> R<Vec<u8>> {
        let (mob, valid) = (w[1], w[3] as usize);
        let held = self.dx(cid).tables[kind as usize].len();
        let mut data = vec![0; bytes as usize];
        if grow {
            data[..valid].copy_from_slice(&self.dx(cid).tables[kind as usize][..valid]);
        } else if valid != 0 && !self.mob_read(mob, 0, &mut data[..valid]) {
            return Err(c"DX context table contents are unavailable");
        }
        if !self.mob_check(mob, 0, bytes.into(), true) {
            return Err(c"DX context table backing allocation is unavailable");
        }
        if kind == QUERY_TABLE {
            self.dx_query_table(cid, &data)?;
        }
        let shrinks = !grow || valid < held;
        if kind == SHADER_TABLE && shrinks {
            self.dx_shaders_clear(cid)?;
        }
        if kind == VIEW_TABLE && shrinks {
            self.dx_sample_views_clear(cid);
        }
        if !self.mob_write(mob, 0, &data) {
            return Err(c"DX context table backing publication failed");
        }
        Ok(data)
    }

    pub fn dx_table_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let readback = cmd == SVGA_3D_CMD_DX_READBACK_COTABLE;
        let copy = cmd == SVGA_3D_CMD_DX_COPY_COTABLE_INTO_MOB;
        let grow = cmd == SVGA_3D_CMD_DX_GROW_COTABLE;
        let wanted = match (readback, copy) {
            (true, _) => 2,
            (_, true) => 3,
            _ => 4,
        };
        if w.len() != wanted {
            return Err(c"invalid DX context table command length");
        }
        let cid = w[0];
        trace_vmware_3d_context_request(cmd, cid);
        let kind = w[if readback || copy { 1 } else { 2 }];
        if !self.dx_exists(cid) || (kind as usize >= COTABLES && kind != UAV_TABLE) {
            return Err(c"DX context or context table type is unavailable");
        }
        if kind == UAV_TABLE {
            return self.dx_uav_table_command(cid, cmd, w);
        }
        let index = kind as usize;
        if !readback && !copy && feeds_sampling(kind) {
            self.dx_mut(cid).invalidate_sampling();
        }
        if readback || copy {
            let mob = if copy {
                w[2]
            } else {
                self.dx(cid).state.cotables[index]
            };
            return self.dx_table_readback(cid, index, mob);
        }
        let (id, valid) = (w[1], w[3]);
        if id != u32::MAX && !self.writable_mob(id) {
            return Err(c"DX context table memory object is not accessible");
        }
        let bytes = match id {
            u32::MAX => 0,
            id => self.mob(id).map_or(u32::MAX, |mob| mob.bytes),
        };
        let held = self.dx(cid).tables[index].len() as u32;
        if bytes > VMSVGA_OTABLE_MAX_BYTES
            || valid > bytes
            || !valid.is_multiple_of(DX_ENTRY_BYTES[index])
            || (grow && (held == 0 || bytes < held || valid > held))
            || self.dx_table_bytes() - u64::from(held) + u64::from(bytes) > TABLE_BUDGET
        {
            return Err(c"invalid DX context table size, growth or allocation budget");
        }
        if bytes == 0 {
            return self.dx_table_clear(cid, kind);
        }
        let data = self.dx_table_contents(cid, kind, w, grow, bytes)?;
        if kind == QUERY_TABLE {
            self.dx_queries_retain(cid, &data);
        }
        let c = self.dx_mut(cid);
        c.tables[index] = data;
        c.state.cotables[index] = id;
        Ok(())
    }

    fn import_dx_context(&mut self, cid: u32, mob: u32) -> R {
        self.dx_context_command(SVGA_3D_CMD_DX_DEFINE_CONTEXT, &[cid])?;
        if mob == u32::MAX {
            return Ok(());
        }
        let mut state = Box::new(DxState::empty());
        if !self.mob_read(mob, 0, state.bytes_mut()) {
            return Err(c"imported DX context state is unavailable");
        }
        for kind in 0..VMSVGA_DX_COTABLES {
            let id = state.cotables[kind as usize];
            if id == u32::MAX {
                continue;
            }
            let Some(bytes) = self.mob(id).map(|mob| mob.bytes) else {
                return Err(c"imported DX context table backing is unavailable");
            };
            if bytes == 0 {
                self.dx_mut(cid).state.cotables[kind as usize] = id;
            } else {
                self.dx_table_command(SVGA_3D_CMD_DX_SET_COTABLE, &[cid, id, kind, bytes])?;
            }
        }
        self.dx_context_command(SVGA_3D_CMD_DX_BIND_CONTEXT, &[cid, mob, 1])
    }

    pub fn dx_context_table(&mut self, data: &[u8]) -> R {
        if !data.len().is_multiple_of(size_of::<DxContextEntry>()) {
            return Err(c"imported DX context table has a partial entry");
        }
        let entries: Vec<_> = DxContextEntry::all(data)
            .filter(|(_, entry)| entry.id != 0 || entry.mob != 0)
            .collect();
        for &(at, entry) in &entries {
            if entry.id != at
                || self.dx_exists(entry.id)
                || (entry.mob != u32::MAX
                    && !self.mob_check(entry.mob, 0, CONTEXT_BYTES as u64, false))
            {
                return Err(c"imported DX context identity or backing range is invalid");
            }
        }
        for (i, &(_, entry)) in entries.iter().enumerate() {
            let result = self.import_dx_context(entry.id, entry.mob);
            if result.is_err() {
                for &(_, undo) in &entries[..=i] {
                    if self.dx_exists(undo.id) {
                        // The original failure is the one to report.
                        let _ = self.dx_context_command(SVGA_3D_CMD_DX_DESTROY_CONTEXT, &[undo.id]);
                    }
                }
                return result;
            }
        }
        Ok(())
    }

    pub fn dx_save(&mut self, f: &mut Stream) -> Io {
        let ids = self.dx_ids();
        f.put(ids.len() as u64, 4);
        for cid in ids {
            let c = self.dx(cid);
            f.put(cid.into(), 4);
            f.write(c.state.bytes());
            for table in &c.tables {
                f.put(table.len() as u64, 4);
                f.write(table);
            }
            self.dx_shaders_save(cid, f);
            // The stream reports what failed through its error.
            let _ = self.dx_sm5_state(cid, f);
            f.put(self.dx(cid).pipeline_slot.into(), 4);
            let pipelines = self.pipelines();
            if f.lend(|raw| pipelines.state(cid, raw)).is_err() {
                f.status()?;
                return Err(-libc::EINVAL);
            }
        }
        f.status()
    }

    fn load_tables(&mut self, f: &mut Stream, cid: u32, total: &mut u64) -> Io {
        for (kind, &entry_bytes) in DX_ENTRY_BYTES[..COTABLES].iter().enumerate() {
            let bytes = f.get32();
            let id = self.dx(cid).state.cotables[kind];
            let backing = self.mob(id).map(|mob| mob.bytes);
            let deferred = bytes == 0 && id != u32::MAX;
            // Cold D0 imports bind tables before their first use. Preserve
            // that lazy state, including EMPTY backing, across a VM save.
            let lazy_valid = backing.is_some_and(|backing| {
                backing <= VMSVGA_OTABLE_MAX_BYTES && backing.is_multiple_of(entry_bytes)
            });
            if bytes > VMSVGA_OTABLE_MAX_BYTES
                || (id == u32::MAX && bytes != 0)
                || (deferred && !lazy_valid)
            {
                return Err(-libc::EINVAL);
            }
            *total += u64::from(if deferred {
                backing.unwrap_or(0)
            } else {
                bytes
            });
            if *total > TABLE_BUDGET {
                return Err(-libc::EINVAL);
            }
            let mut table = vec![0; bytes as usize];
            f.read(&mut table);
            f.status().map_err(|_| -libc::EIO)?;
            self.dx_mut(cid).tables[kind] = table;
        }
        Ok(())
    }

    fn load_pipeline(&mut self, f: &mut Stream, cid: u32) -> Io {
        let slot = f.get32();
        self.dx_mut(cid).pipeline_slot = slot;
        let pipelines = self.pipelines();
        f.lend(|raw| pipelines.state(cid, raw))?;
        if slot != u32::MAX {
            let selected = pipelines.select(cid, slot);
            pipelines.select(u32::MAX, u32::MAX);
            status(selected)?;
        }
        Ok(())
    }

    pub fn dx_load(&mut self, f: &mut Stream) -> Io {
        let count = f.get32();
        if count > VMSVGA3D_CONTEXT_SLOTS {
            return Err(-libc::EINVAL);
        }
        self.dx_ids()
            .into_iter()
            .for_each(|cid| self.dx_remove(cid));
        let mut total = 0;
        for _ in 0..count {
            let cid = f.get32();
            if !self
                .resident::<DxContextEntry>(cid)
                .is_some_and(|entry| entry.id == cid)
                || cid == u32::MAX
                || self.dx_slot(cid).is_none()
                || self.dx_exists(cid)
            {
                return Err(-libc::EINVAL);
            }
            let mut state = Box::new(DxState::empty());
            f.read(state.bytes_mut());
            f.status().map_err(|_| -libc::EINVAL)?;
            let context = DxContext::new(cid, *state);
            self.objects().dx_contexts.insert(cid, context);
            self.load_tables(f, cid, &mut total)?;
            self.dx_shaders_load(cid, f)?;
            self.dx_sm5_state(cid, f)?;
            self.load_pipeline(f, cid)?;
        }
        f.status()
    }
}
