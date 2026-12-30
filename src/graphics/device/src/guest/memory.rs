use super::{GuestBacked, TABLES, segment::SegmentMap, wire::*};
use crate::base::*;
use crate::host::Access;
use std::{mem, sync::Arc};
use thufur_svga::memory;
use thufur_svga::{memory as otable, staging};

/// A detached table keeps its device copy and size with an EMPTY mapping.
const MOB_EMPTY: u32 = 7;
const MOB_RANGE: u32 = 3;
const PAGE: u32 = SVGA_GMR_PAGE_SIZE;

#[derive(Clone, Default)]
pub struct Mapping(Gmr);

struct ImportedMobs {
    mobs: Vec<(u32, Mob)>,
    bytes: [u64; 2],
}

impl Mapping {
    fn new(length: u32, ranges: Vec<memory::Range>) -> Self {
        Self(Gmr {
            ranges: Some(Arc::new(ranges)),
            length: length.into(),
            ..Gmr::default()
        })
    }

    pub fn ranges(&self) -> &[memory::Range] {
        self.0.ranges()
    }

    fn is_mapped(&self) -> bool {
        self.0.ranges.is_some()
    }

    pub fn check(&mut self, s: &mut State, offset: u64, bytes: u64, write: bool) -> bool {
        s.guest_io(&mut self.0, offset, Access::Check { bytes, write }, None)
    }

    pub fn read(&mut self, s: &mut State, offset: u64, data: &mut [u8]) -> bool {
        s.guest_io(&mut self.0, offset, Access::Read(data), None)
    }

    pub fn write(&mut self, s: &mut State, offset: u64, data: &[u8]) -> bool {
        s.guest_io(&mut self.0, offset, Access::Write(data), None)
    }
}

/// `segment` and `indexed` are derived from the mapping snapshot and are not saved.
#[derive(Default)]
pub struct Mob {
    pub format: u32,
    pub bytes: u32,
    pub base: u64,
    pub memory: Mapping,
    pub segment: bool,
    pub indexed: Option<SegmentMap>,
}

impl Mob {
    fn new(format: u32, base: u64, bytes: u32) -> Self {
        Self {
            format,
            bytes,
            base,
            ..Self::default()
        }
    }

    pub fn entry(&self) -> MobEntry {
        MobEntry {
            format: self.format,
            bytes: self.bytes,
            base: self.base,
        }
    }
}

#[derive(Default)]
pub struct ObjectTable {
    mob: Mob,
    pub data: Vec<u8>,
}

impl ObjectTable {
    fn detached(&self) -> bool {
        !self.data.is_empty() && self.mob.format == MOB_EMPTY
    }
}

impl State {
    pub fn mob(&self, id: u32) -> Option<&Mob> {
        self.gb()?.mobs.get(&id)
    }

    fn mob_mut(&mut self, id: u32) -> Option<&mut Mob> {
        self.gb_mut()?.mobs.get_mut(&id)
    }

    /// Memory objects and surfaces are only visible to processes with access to them.
    pub fn table_offset(&mut self, kind: u32, id: u32, detached: bool) -> Option<usize> {
        let table = self.gb()?.tables.get(kind as usize)?;
        let bytes = table.mob.bytes;
        if table.data.is_empty() || (!detached && table.detached()) {
            return None;
        }
        let object = match kind {
            VMSVGA_OTABLE_MOB => Some(THUFUR_EXT_OBJECT_MOB),
            VMSVGA_OTABLE_SURFACE => Some(THUFUR_EXT_OBJECT_SURFACE),
            _ => None,
        };
        if object.is_some_and(|object| !self.extension_access(object, id)) {
            return None;
        }
        otable::entry_offset(kind, id, bytes).map(|offset| offset as usize)
    }

    fn with_table<T>(
        &mut self,
        kind: u32,
        action: impl FnOnce(&mut Self, &mut ObjectTable) -> T,
    ) -> T {
        let mut table = mem::take(&mut self.objects().tables[kind as usize]);
        let result = action(self, &mut table);
        self.objects().tables[kind as usize] = table;
        result
    }

    pub fn table_commit(&mut self, kind: u32, id: u32, validate: bool) -> R {
        let Some(at) = self.table_offset(kind, id, false) else {
            return Err(c"object table entry is unavailable");
        };
        let bytes = otable::ENTRY_BYTES[kind as usize];
        let offset = u64::from(id) * u64::from(bytes);
        let published = self.with_table(kind, |s, table| {
            if validate {
                table.mob.memory.check(s, offset, bytes.into(), true)
            } else {
                let entry = &table.data[at..at + bytes as usize];
                table.mob.memory.write(s, offset, entry)
            }
        });
        if published {
            Ok(())
        } else {
            Err(c"object table backing range is unavailable")
        }
    }

    fn with_mob<T>(
        &mut self,
        id: u32,
        action: impl FnOnce(&mut Self, &mut Mapping) -> T,
    ) -> Option<T> {
        if !self.extension_access(THUFUR_EXT_OBJECT_MOB, id) {
            return None;
        }
        // A GPU copy into these bytes comes before any access here.
        if let Some((first, bytes)) = self.mob_span(id) {
            self.segment_settle(first, bytes);
        }
        let mut memory = mem::take(&mut self.mob_mut(id)?.memory);
        let result = action(self, &mut memory);
        if let Some(mob) = self.mob_mut(id) {
            mob.memory = memory;
        }
        Some(result)
    }

    pub fn mob_io(&mut self, id: u32, offset: u64, access: Access, work: Option<&mut u32>) -> bool {
        self.with_mob(id, |s, memory| {
            s.guest_io(&mut memory.0, offset, access, work)
        }) == Some(true)
    }

    pub fn resident_surface_mob(&mut self, id: u32) -> Option<u32> {
        let at = self.table_offset(VMSVGA_OTABLE_SURFACE, id, true)?;
        let entry = &self.objects().tables[VMSVGA_OTABLE_SURFACE as usize].data[at..];
        Some(u32::from_le_bytes(entry[32..36].try_into().unwrap()))
    }

    pub fn mob_check(&mut self, id: u32, offset: u64, bytes: u64, write: bool) -> bool {
        self.with_mob(id, |s, memory| memory.check(s, offset, bytes, write)) == Some(true)
    }

    pub fn mob_read(&mut self, id: u32, offset: u64, data: &mut [u8]) -> bool {
        self.with_mob(id, |s, memory| memory.read(s, offset, data)) == Some(true)
    }

    pub fn mob_write(&mut self, id: u32, offset: u64, data: &[u8]) -> bool {
        self.with_mob(id, |s, memory| memory.write(s, offset, data)) == Some(true)
    }

    pub fn mob_empty(&mut self, id: u32) -> bool {
        self.mob(id).is_some_and(|mob| mob.format == MOB_EMPTY)
            && self.extension_access(THUFUR_EXT_OBJECT_MOB, id)
    }

    /// The pages of a memory object as they are now, for work that outlives a
    /// remapping.
    pub fn mob_snapshot(&mut self, id: u32, offset: u64, bytes: u32) -> Option<Mapping> {
        if !self.mob_check(id, offset, bytes.into(), true) {
            return None;
        }
        self.mob(id).map(|mob| mob.memory.clone())
    }

    /// Fence destinations are aligned within a page. Snapshot the physical
    /// address before a later admitted descriptor can remap or destroy this
    /// MOB.
    pub fn mob_defer_fence(&mut self, id: u32, offset: u64, value: u64, bytes: u32) -> bool {
        if !self.commands().nodes[crate::extension::RENDER].asynchronous() {
            return false;
        }
        if !self.extension_access(THUFUR_EXT_OBJECT_MOB, id) {
            return false;
        }
        let Some(mob) = self.mob(id) else {
            return false;
        };
        let mut left = offset;
        let target = mob.memory.ranges().iter().find_map(|range| {
            if left < range.length {
                Some((range.address + left, range.length - left))
            } else {
                left -= range.length;
                None
            }
        });
        target.is_some_and(|(address, room)| {
            u64::from(bytes) <= room && self.command_fence(address, value, bytes)
        })
    }

    fn has_segment(&self) -> bool {
        self.extension
            .as_ref()
            .is_some_and(|extension| !extension.segment.is_null())
    }

    /// A zero-sized query tests membership; otherwise test overlap as well.
    /// MOB mappings are snapshots, and only this device's segment qualifies.
    fn in_segment(&self, mob: &Mob, offset: u64, bytes: u64) -> bool {
        if !self.has_segment() || mob.bytes == 0 || !mob.memory.is_mapped() {
            return false;
        }
        let mut overlaps = bytes == 0;
        for r in mob.memory.ranges() {
            let span = self.segment_span(r.address, r.length);
            if !span.segment || span.bytes < r.length {
                return false;
            }
            overlaps |=
                bytes != 0 && span.offset < offset + bytes && offset < span.offset + r.length;
        }
        overlaps
    }

    /// Segment paging keeps realizations coherent only for MOBs wholly inside
    /// the segment, so a MOB may not mix segment pages with other memory.
    fn mixed(&self, mob: &Mob) -> bool {
        if !self.has_segment() || self.in_segment(mob, 0, 0) {
            return false;
        }
        mob.memory.ranges().iter().any(|r| {
            let mut done = 0;
            while done < r.length {
                let span = self.segment_span(r.address + done, r.length - done);
                if span.segment {
                    return true;
                }
                if span.bytes == 0 {
                    break;
                }
                done += span.bytes;
            }
            false
        })
    }

    pub fn mob_segment_offset(&self, id: u32) -> Option<u64> {
        let mob = self.mob(id).filter(|mob| self.in_segment(mob, 0, 0))?;
        let [run] = mob.memory.ranges() else {
            return None;
        };
        Some(self.segment_span(run.address, run.length).offset)
    }

    pub fn mob_segment(&self, id: u32, offset: u64, bytes: u64) -> bool {
        self.mob(id)
            .is_some_and(|mob| self.in_segment(mob, offset, bytes))
    }

    pub fn map(&mut self, mob: &mut Mob) -> bool {
        if mob.format == MOB_EMPTY && mob.bytes == 0 {
            mob.memory = Mapping::default();
            mob.segment = false;
            return true;
        }
        if mob.bytes == 0 || mob.bytes > self.resource_limit() {
            return false;
        }
        let count = if mob.format == MOB_RANGE {
            1
        } else {
            mob.bytes.div_ceil(PAGE)
        };
        let read = |address, data: &mut [u8]| self.page_read(address, data);
        let Some(ranges) =
            staging::mob_ranges(mob.base, mob.bytes, mob.format, count as usize, read)
        else {
            return false;
        };
        let mut next = Mapping::new(mob.bytes, ranges);
        if !next.check(self, 0, mob.bytes.into(), true) {
            return false;
        }
        let candidate = Mob {
            bytes: mob.bytes,
            memory: next,
            ..Mob::default()
        };
        if self.mixed(&candidate) {
            return false;
        }
        mob.memory = candidate.memory;
        mob.segment = self.in_segment(mob, 0, 0);
        true
    }

    pub fn budget(
        &self,
        bytes: [u64; 2],
        old: Option<&Mob>,
        next: Option<&Mob>,
    ) -> Option<[u64; 2]> {
        let limits = [
            self.host.ram_bytes,
            self.extension
                .as_ref()
                .map_or(0, |extension| extension.bytes),
        ];
        let mut totals = [0; 2];
        for i in 0..2 {
            let in_class = |mob: &&Mob| usize::from(mob.segment) == i;
            let added = next.filter(in_class).map_or(0, |mob| mob.bytes);
            let replaced = old.filter(in_class).map_or(0, |mob| mob.bytes);
            let format = next
                .filter(|_| added != 0)
                .map_or(MOB_EMPTY, |mob| mob.format);
            let plan = otable::Mob {
                base: 0,
                format,
                bytes: added,
            };
            totals[i] = plan.budget(bytes[i], replaced, limits[i])?;
        }
        Some(totals)
    }

    fn mob_bytes(&self) -> [u64; 2] {
        self.gb().map_or([0; 2], |gb| gb.mob_bytes)
    }

    fn install_mob(&mut self, id: u32, mob: Mob, totals: [u64; 2]) {
        let entry = mob.entry();
        let gb = self.objects();
        gb.remove_mob(id);
        gb.mobs.insert(id, mob);
        gb.mob_bytes = totals;
        self.store(id, &entry);
        self.mob_index(id);
    }

    pub fn segment_mob(&mut self, id: u32, format: u32, base: u64, bytes: u32) -> R {
        if self.entry::<MobEntry>(id).is_none() || bytes > self.resource_limit() {
            return Err(c"segment memory object exceeds its table or budget");
        }
        let mut next = Mob::new(format, base, bytes);
        if !self.map(&mut next) {
            return Err(c"segment memory object mapping is invalid");
        }
        if bytes != 0 && !self.in_segment(&next, 0, 0) {
            return Err(c"memory object page is outside the shared segment");
        }
        let Some(totals) = self.budget(self.mob_bytes(), self.mob(id), Some(&next)) else {
            return Err(c"segment memory object budget is exhausted");
        };
        if bytes != 0 && !self.gb_mob_fits(id, bytes.into()) {
            return Err(c"segment memory object is smaller than its bound surfaces");
        }
        if !self.gb_mob_invalidate(id) {
            return Err(c"memory object realization release failed");
        }
        self.install_mob(id, next, totals);
        Ok(())
    }

    fn table_live(&self, kind: u32) -> bool {
        let gb = self.gb().unwrap();
        match kind {
            VMSVGA_OTABLE_MOB => !gb.mobs.is_empty(),
            VMSVGA_OTABLE_CONTEXT => !gb.contexts.is_empty(),
            VMSVGA_OTABLE_DXCONTEXT => !gb.dx_contexts.is_empty(),
            VMSVGA_OTABLE_SCREEN => {
                ScreenEntry::all(&gb.tables[kind as usize].data).any(|(_, entry)| entry.width != 0)
            }
            _ => {
                let table = &gb.tables[kind as usize];
                let bytes = otable::ENTRY_BYTES[kind as usize] as usize;
                let records = table.data[..table.mob.bytes as usize].chunks_exact(bytes);
                records.into_iter().any(|entry| ld32(entry, 0) != 0)
            }
        }
    }

    fn table_readback(&mut self, table: &mut ObjectTable) -> bool {
        if table.detached() {
            return true;
        }
        let bytes = table.mob.bytes.into();
        table.mob.memory.check(self, 0, bytes, true) && table.mob.memory.write(self, 0, &table.data)
    }

    fn import_mobs(&mut self, data: &[u8]) -> Option<ImportedMobs> {
        let mut bytes = [0; 2];
        let mut mobs = Vec::new();
        for (id, entry) in MobEntry::all(data) {
            if entry.bytes == 0 && entry.format != MOB_EMPTY {
                continue;
            }
            let mut mob = Mob::new(entry.format, entry.base, entry.bytes);
            if !self.map(&mut mob) {
                return None;
            }
            bytes = self.budget(bytes, None, Some(&mob))?;
            mobs.push((id, mob));
        }
        Some(ImportedMobs { mobs, bytes })
    }

    fn replace_mobs(&mut self, data: &[u8]) -> R {
        let Some(ImportedMobs { mobs, bytes }) = self.import_mobs(data) else {
            return Err(c"imported memory object mapping or budget is invalid");
        };
        let gb = self.objects();
        let previous: Vec<_> = gb.mobs.keys().copied().collect();
        previous.into_iter().for_each(|id| drop(gb.remove_mob(id)));
        let ids: Vec<_> = mobs.iter().map(|(id, _)| *id).collect();
        gb.mobs.extend(mobs);
        gb.mob_bytes = bytes;
        ids.into_iter().for_each(|id| self.mob_index(id));
        Ok(())
    }

    fn import_table(&mut self, kind: u32, data: &[u8]) -> R {
        match kind {
            VMSVGA_OTABLE_SURFACE => self.gb_surface_table(data),
            VMSVGA_OTABLE_SCREEN => self.gb_screen_table(data),
            VMSVGA_OTABLE_DXCONTEXT => self.dx_context_table(data),
            VMSVGA_OTABLE_CONTEXT => self.gb_context_table(data),
            _ => Ok(()),
        }
    }

    fn table_contents(
        &mut self,
        table: &mut ObjectTable,
        next: &mut Mob,
        plan: &otable::ObjectCommand,
    ) -> R<Vec<u8>> {
        let mut data = vec![0; next.bytes as usize];
        if plan.grow != 0 {
            data[..table.data.len()].copy_from_slice(&table.data);
        } else if plan.valid != 0 {
            // Rebinding may alias the cached table. Publish device-owned
            // entries before importing the guest-backed copy.
            if !table.data.is_empty() && !self.table_readback(table) {
                return Err(c"object table readback failed");
            }
            let valid = &mut data[..plan.valid as usize];
            if !next.memory.read(self, 0, valid) {
                return Err(c"object table contents are not accessible RAM");
            }
        }
        Ok(data)
    }

    fn check_contents(
        &mut self,
        table: &ObjectTable,
        plan: &otable::ObjectCommand,
        live: bool,
        data: &[u8],
    ) -> R {
        let valid = &data[..plan.valid as usize];
        let previous = (!table.data.is_empty()).then(|| &table.data[..table.mob.bytes as usize]);
        match otable::table_contents(plan.id, valid, previous, live) {
            Some(false) => Ok(()),
            Some(true) => self.gb_shader_table(valid),
            None => Err(c"object table import requires unchanged resident objects"),
        }
    }

    fn set_table(&mut self, plan: &otable::ObjectCommand) -> R {
        self.gb_init();
        let kind = plan.id;
        let table = &self.objects().tables[kind as usize];
        let attached = !table.data.is_empty();
        otable::table_admit(plan, table.mob.bytes, attached)?;
        let mut next = Mob::new(plan.mob.format, plan.mob.base, plan.mob.bytes);
        if next.bytes == 0 {
            return self.detach_table(kind);
        }
        if !self.map(&mut next) {
            return Err(c"object table mapping is not accessible RAM");
        }
        let grow = plan.grow != 0;
        let live = self.table_live(kind);
        let import = !grow && !live;
        let mut previous = mem::take(&mut self.objects().tables[kind as usize]);
        let contents = self
            .table_contents(&mut previous, &mut next, plan)
            .and_then(|data| {
                if grow {
                    Ok(data)
                } else if kind == VMSVGA_OTABLE_MOB {
                    self.replace_mobs(&data[..plan.valid as usize])
                        .map(|()| data)
                } else {
                    self.check_contents(&previous, plan, live, &data)
                        .map(|()| data)
                }
            });
        let data = match contents {
            Ok(data) => data,
            Err(reason) => {
                self.objects().tables[kind as usize] = previous;
                return Err(reason);
            }
        };
        let valid = data[..plan.valid as usize].to_vec();
        let mut table = ObjectTable { mob: next, data };
        let published = self.table_readback(&mut table);
        self.objects().tables[kind as usize] = table;
        let result = if !published {
            Err(c"object table publication failed")
        } else if import {
            self.import_table(kind, &valid)
        } else {
            Ok(())
        };
        if result.is_err() {
            self.objects().tables[kind as usize] = previous;
            return result;
        }
        if kind == VMSVGA_OTABLE_SURFACE {
            self.bindings_rebuild();
        }
        Ok(())
    }

    /// Drivers detach tables over resident objects before suspend. Publish
    /// the entries and keep them, so only the same contents reattach; commands
    /// need an attached table meanwhile.
    fn detach_table(&mut self, kind: u32) -> R {
        let live = self.table_live(kind);
        self.with_table(kind, |s, table| {
            if table.data.is_empty() || !live {
                *table = ObjectTable::default();
                return Ok(());
            }
            if !s.table_readback(table) {
                return Err(c"object table readback failed");
            }
            table.mob = Mob {
                bytes: table.mob.bytes,
                format: MOB_EMPTY,
                ..Mob::default()
            };
            Ok(())
        })
    }

    fn remap(&mut self, id: u32) -> R {
        let old = self.mob(id).unwrap();
        let mut next = Mob::new(old.format, old.base, old.bytes);
        if !self.map(&mut next) {
            return Err(c"memory object remapping failed");
        }
        let old = self.mob(id).unwrap();
        let Some(totals) = self.budget(self.mob_bytes(), Some(old), Some(&next)) else {
            return Err(c"memory object remapping exceeds its RAM or segment budget");
        };
        if (self.in_segment(old, 0, 0) || self.in_segment(&next, 0, 0))
            && !self.gb_mob_invalidate(id)
        {
            return Err(c"memory object realization release failed");
        }
        let mob = self.mob_mut(id).unwrap();
        mob.memory = next.memory;
        mob.segment = next.segment;
        self.objects().mob_bytes = totals;
        self.mob_index(id);
        Ok(())
    }

    /// Surfaces still bound lose their backing without readback, matching
    /// VMware: the Linux driver destroys a buffer before unbinding its surfaces.
    fn destroy_mob(&mut self, id: u32) -> R {
        let segment = self.mob_segment(id, 0, 0);
        let names: Vec<u32> = self.surface_ids.keys().copied().collect();
        for sid in names {
            let Some(mut entry) = self.resident::<SurfaceEntry>(sid) else {
                continue;
            };
            if entry.format == 0 || entry.mob != id {
                continue;
            }
            let slot = self.surface_slot(sid);
            if segment && slot.is_some_and(|slot| !self.surface_unrealize(slot)) {
                return Err(c"surface realization release failed");
            }
            self.surface_binding(sid, id, u32::MAX);
            entry.mob = u32::MAX;
            self.store(sid, &entry);
        }
        let gb = self.objects();
        if let Some(mob) = gb.remove_mob(id) {
            gb.mob_bytes[usize::from(mob.segment)] -= u64::from(mob.bytes);
        }
        self.store(id, &MobEntry::empty());
        Ok(())
    }

    fn define_mob(&mut self, id: u32, plan: &otable::ObjectCommand) -> R {
        if (plan.redefine != 0) != self.mob(id).is_some() {
            return Err(c"memory object definition does not match its lifetime");
        }
        if plan.mob.bytes > self.resource_limit() {
            return Err(c"memory object exceeds the device resource size");
        }
        let mut next = Mob::new(plan.mob.format, plan.mob.base, plan.mob.bytes);
        if !self.map(&mut next) {
            return Err(c"memory object page table or RAM mapping is invalid");
        }
        let Some(totals) = self.budget(self.mob_bytes(), self.mob(id), Some(&next)) else {
            return Err(c"memory object mappings exceed their RAM or segment budget");
        };
        if next.bytes != 0 && !self.gb_mob_fits(id, next.bytes.into()) {
            return Err(c"memory object is smaller than its bound surfaces");
        }
        let segment = self
            .mob(id)
            .is_some_and(|old| self.in_segment(old, 0, 0) || self.in_segment(&next, 0, 0));
        if segment && !self.gb_mob_invalidate(id) {
            return Err(c"memory object realization release failed");
        }
        self.install_mob(id, next, totals);
        Ok(())
    }

    pub fn memory_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let plan = otable::object_command(cmd, w)?;
        match plan.kind {
            1 => return self.set_table(&plan),
            2 => {
                if self.table_offset(plan.id, 0, false).is_none() {
                    return Err(c"object table is not defined");
                }
                if plan.id == VMSVGA_OTABLE_SURFACE {
                    self.gb_surface_readback()?;
                }
                return if self.with_table(plan.id, |s, table| s.table_readback(table)) {
                    Ok(())
                } else {
                    Err(c"object table readback failed")
                };
            }
            _ => {}
        }
        let id = w[0];
        if self.entry::<MobEntry>(id).is_none() {
            return Err(c"memory object ID is outside its object table");
        }
        if plan.kind == 3 {
            return self.define_mob(id, &plan);
        }
        if self.mob(id).is_none() {
            return Err(c"memory object is not defined");
        }
        if cmd == SVGA_3D_CMD_UPDATE_GB_MOB_MAPPING {
            self.remap(id)
        } else {
            self.destroy_mob(id)
        }
    }
}

impl GuestBacked {
    fn save_mob(f: &mut Stream, mob: &Mob) {
        f.put(mob.format.into(), 4);
        f.put(mob.bytes.into(), 4);
        f.put(mob.base, 8);
        let ranges = mob.memory.ranges();
        f.put(ranges.len() as u64, 4);
        for r in ranges {
            f.put(r.address, 8);
            f.put(r.length, 8);
        }
    }

    pub fn save(&self, f: &mut Stream) -> Io {
        for table in &self.tables {
            Self::save_mob(f, &table.mob);
            f.write(&table.data[..table.mob.bytes as usize]);
        }
        f.put(self.mobs.len() as u64, 4);
        for (&id, mob) in &self.mobs {
            f.put(id.into(), 4);
            Self::save_mob(f, mob);
        }
        let gart = self.gart.as_deref().unwrap_or(&[]);
        f.put(gart.len() as u64, 4);
        gart.iter().for_each(|&entry| f.put(entry, 8));
        f.status()
    }

    fn save_shader_owners(&self, f: &mut Stream) -> Io {
        f.put(self.contexts.len() as u64, 4);
        self.contexts.iter().for_each(|&id| f.put(id.into(), 4));
        f.put(self.shaders.len() as u64, 4);
        for (&id, &slot) in &self.shaders {
            f.put(id.into(), 4);
            f.put(slot.into(), 4);
        }
        f.status()
    }
}

fn load_mob(f: &mut Stream, limit: u32, table: bool) -> Io<Mob> {
    let (format, bytes, base) = (f.get32(), f.get32(), f.get(8));
    let mut mob = Mob::new(format, base, bytes);
    let count = f.get32();
    let empty = format == MOB_EMPTY;
    let ranges = if format == MOB_RANGE && bytes != 0 {
        1
    } else {
        bytes.div_ceil(PAGE)
    };
    if format > MOB_EMPTY
        || (empty && bytes != 0 && !table)
        || bytes > limit
        || count != if empty { 0 } else { ranges }
    {
        return Err(-libc::EINVAL);
    }
    let mut ranges = Vec::with_capacity(count as usize);
    for i in 0..count {
        let r = memory::Range {
            address: f.get(8),
            length: f.get(8),
        };
        let length = if format == MOB_RANGE {
            bytes
        } else {
            PAGE.min(bytes - i * PAGE)
        };
        if !r.address.is_multiple_of(u64::from(PAGE))
            || (format == MOB_RANGE && base != r.address / u64::from(PAGE))
            || r.length != length.into()
            || r.address > u64::MAX - r.length
        {
            return Err(-libc::EINVAL);
        }
        ranges.push(r);
    }
    mob.memory = Mapping::new(bytes, ranges);
    Ok(mob)
}

impl State {
    fn page_read(&self, address: u64, data: &mut [u8]) -> bool {
        let length = data.len() as u64;
        if address.checked_add(length).is_none() {
            return false;
        }
        let page = [memory::Range { address, length }];
        self.ranges_io(
            &page,
            length,
            &mut Default::default(),
            0,
            Access::Read(data),
            None,
        )
    }

    fn load_gb(&mut self, f: &mut Stream) -> Io {
        self.gb_clear();
        self.gb_init();
        for kind in 0..TABLES {
            let mob = load_mob(f, VMSVGA_OTABLE_MAX_BYTES, true)?;
            let mut data = vec![0; mob.bytes as usize];
            f.read(&mut data);
            f.status().map_err(|_| -libc::EIO)?;
            self.objects().tables[kind] = ObjectTable { mob, data };
        }
        let mob_table = self.objects().tables[VMSVGA_OTABLE_MOB as usize].mob.bytes;
        let count = f.get32();
        if count > mob_table / size_of::<MobEntry>() as u32 {
            return Err(-libc::EINVAL);
        }
        for _ in 0..count {
            let id = f.get32();
            let mut mob = load_mob(f, self.resource_limit(), false)?;
            if (mob.bytes == 0 && mob.format != MOB_EMPTY)
                || self.resident::<MobEntry>(id).is_none()
                || self.mob(id).is_some()
            {
                return Err(-libc::EINVAL);
            }
            mob.segment = self.in_segment(&mob, 0, 0);
            let totals = self
                .budget(self.mob_bytes(), None, Some(&mob))
                .ok_or(-libc::EINVAL)?;
            let gb = self.objects();
            gb.mob_bytes = totals;
            gb.mobs.insert(id, mob);
            self.mob_index(id);
        }
        let pages = f.get32();
        let capacity = self.host.vram_bytes / u64::from(PAGE);
        if pages != 0 && (!self.svga3 || u64::from(pages) != capacity) {
            return Err(-libc::EINVAL);
        }
        if pages != 0 {
            let mut gart = Vec::with_capacity(pages as usize);
            for _ in 0..pages {
                let entry = f.get(8);
                if entry != u64::MAX && !entry.is_multiple_of(u64::from(PAGE)) {
                    return Err(-libc::EINVAL);
                }
                gart.push(entry);
            }
            self.objects().gart = Some(gart);
            self.gart_rebuild().map_err(|_| -libc::EINVAL)?;
        }
        self.bindings_rebuild();
        f.status()
    }

    fn load_shader_owners(&mut self, f: &mut Stream) -> Io {
        let count = f.get32();
        if count > VMSVGA3D_CONTEXT_SLOTS {
            return Err(-libc::EINVAL);
        }
        self.objects().contexts.clear();
        for _ in 0..count {
            let id = f.get32();
            if !self
                .resident::<ContextEntry>(id)
                .is_some_and(|entry| entry.id == id)
                || self.context_slot(id, ContextKind::Legacy, false).is_none()
                || !self.objects().contexts.insert(id)
            {
                return Err(-libc::EINVAL);
            }
        }
        let count = f.get32();
        if count > 2 * VMSVGA3D_SHADER_SLOTS {
            return Err(-libc::EINVAL);
        }
        for _ in 0..count {
            let (id, slot) = (f.get32(), f.get32());
            let entry = self
                .resident::<ShaderEntry>(id)
                .filter(|e| (1..=2).contains(&e.kind));
            let Some(entry) = entry.filter(|_| slot != 0) else {
                return Err(-libc::EINVAL);
            };
            if self.objects().shaders.contains_key(&id) {
                return Err(-libc::EINVAL);
            }
            let stage = entry.kind - 1;
            if !self.shader_claim(stage, slot - 1)
                || self.shader_tokens(stage, slot - 1).map(<[u8]>::len)
                    != Some(entry.bytes as usize)
            {
                return Err(-libc::EINVAL);
            }
            self.objects().shaders.insert(id, slot);
        }
        f.status()
    }

    pub fn gb_state(&mut self, f: &mut Stream) -> Io {
        let present = if f.loading() {
            f.get(1)
        } else {
            let present = u64::from(self.gb().is_some());
            f.put(present, 1);
            present
        };
        if present > 1 {
            return Err(-libc::EINVAL);
        }
        f.status()?;
        if present == 0 {
            return Ok(());
        }
        if f.loading() {
            self.load_gb(f)?;
            self.load_shader_owners(f)?;
            self.dx_load(f)?;
            self.dx_geometry_load(f)?;
            self.dx_stream_load(f)?;
            self.dx_queries_load(f)
        } else {
            let gb = self.gb().unwrap();
            gb.save(f)?;
            gb.save_shader_owners(f)?;
            self.dx_save(f)?;
            self.dx_geometry_save(f)?;
            self.dx_stream_save(f)?;
            self.dx_queries_save(f)
        }
    }
}
