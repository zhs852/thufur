use super::memory::Mob;
use super::wire::Wire;
use crate::base::*;
use thufur_svga::Index;
use thufur_svga::memory;

pub struct SegmentMap {
    ranges: Vec<memory::Range>,
    first: u64,
    last: u64,
}

fn unindex(index: &mut Index, id: u32, mob: &mut Mob) {
    for range in mob.indexed.take().into_iter().flat_map(|map| map.ranges) {
        index.remove(range.address, id);
    }
}

impl super::GuestBacked {
    pub fn remove_mob(&mut self, id: u32) -> Option<Mob> {
        let mut mob = self.mobs.remove(&id)?;
        unindex(&mut self.segment_ranges, id, &mut mob);
        Some(mob)
    }

    fn unindex(&mut self, id: u32) {
        if let Some(mob) = self.mobs.get_mut(&id) {
            unindex(&mut self.segment_ranges, id, mob);
        }
    }

    fn bind_surface(&mut self, sid: u32, previous: u32, next: u32) {
        if let Some(members) = self.surface_bindings.get_mut(&previous) {
            members.remove(&sid);
            if members.is_empty() {
                self.surface_bindings.remove(&previous);
            }
        }
        if next != u32::MAX {
            self.surface_bindings.entry(next).or_default().insert(sid);
        }
    }
}

impl State {
    /// Realization writes change scanout before writeback completes.
    /// Share the BAR's dirty log; completion still gates actual sampling.
    pub fn mob_dirty(&mut self, id: u32) {
        if !self.extension_display_enabled() {
            return;
        }
        let ranges = self.mob(id).and_then(|mob| mob.indexed.as_ref());
        for range in ranges.map_or(&[][..], |map| &map.ranges) {
            self.segment_dirty(range.address, range.length);
        }
    }

    pub fn mob_index(&mut self, id: u32) {
        self.objects().unindex(id);
        let Some(ranges) = self
            .objects()
            .mobs
            .get(&id)
            .filter(|mob| mob.segment)
            .map(|mob| mob.memory.ranges().to_vec())
        else {
            return;
        };
        let spans: Vec<_> = ranges
            .iter()
            .map(|r| (*r, self.segment_span(r.address, r.length)))
            .collect();
        let gb = self.objects();
        let mob = gb.mobs.get_mut(&id).expect("the memory object just found");
        let mut map = SegmentMap {
            ranges: Vec::new(),
            first: u64::MAX,
            last: 0,
        };
        for (r, span) in &spans {
            // Classification and indexing share one serialized device turn.
            assert!(span.segment && span.bytes >= r.length);
            map.first = map.first.min(span.offset);
            map.last = map.last.max(span.offset + r.length - 1);
            match map.ranges.last_mut() {
                Some(previous) if previous.address + previous.length == span.offset => {
                    previous.length += r.length;
                }
                _ => map.ranges.push(memory::Range {
                    address: span.offset,
                    length: r.length,
                }),
            }
        }
        for range in &map.ranges {
            let last = range.address + range.length - 1;
            assert!(gb.segment_ranges.insert(range.address, last, id));
        }
        mob.indexed = Some(map);
        self.mob_dirty(id);
    }

    pub fn surface_binding(&mut self, sid: u32, previous: u32, next: u32) {
        self.objects().bind_surface(sid, previous, next);
        self.mob_dirty(previous);
        self.mob_dirty(next);
    }

    pub fn bindings_rebuild(&mut self) {
        self.objects().surface_bindings.clear();
        let bindings: Vec<_> = super::wire::SurfaceEntry::all(self.table(VMSVGA_OTABLE_SURFACE))
            .filter(|(_, entry)| entry.format != 0)
            .map(|(id, entry)| (id, entry.mob))
            .collect();
        for (id, mob) in bindings {
            self.surface_binding(id, u32::MAX, mob);
        }
    }

    fn append_surfaces(&mut self, id: u32, slots: &mut Vec<u32>) {
        let members = self
            .gb()
            .and_then(|gb| gb.surface_bindings.get(&id))
            .cloned();
        for sid in members.into_iter().flatten() {
            slots.extend(self.surface_lookup(sid));
        }
    }

    pub fn mob_surfaces(&mut self, id: u32) -> Vec<u32> {
        let mut slots = Vec::new();
        self.append_surfaces(id, &mut slots);
        slots.sort_unstable();
        slots
    }

    pub fn segment_surfaces(&mut self, offset: u64, bytes: u64) -> Vec<u32> {
        let mut slots = Vec::new();
        let Some(gb) = self
            .gb()
            .filter(|_| bytes != 0 && offset <= u64::MAX - (bytes - 1))
        else {
            return slots;
        };
        let mut mobs = Vec::new();
        let count = gb.segment_ranges.visit(offset, offset + bytes - 1, |id| {
            mobs.push(id);
            true
        });
        for id in mobs {
            self.append_surfaces(id, &mut slots);
        }
        slots.sort_unstable();
        trace_vmware_3d_segment_lookup(offset, bytes, count, slots.len() as u32);
        slots
    }

    pub fn mob_contained(&self, id: u32, offset: u64, bytes: u64) -> bool {
        let map = self.mob(id).and_then(|mob| mob.indexed.as_ref());
        map.is_some_and(|map| offset <= map.first && map.last - offset < bytes)
    }

    pub fn mob_span(&self, id: u32) -> Option<(u64, u64)> {
        let map = self.mob(id)?.indexed.as_ref()?;
        Some((map.first, map.last - map.first + 1))
    }

    pub fn mob_linear(&self, id: u32, offset: u64, bytes: u64) -> bool {
        self.mob(id).is_some_and(|mob| {
            mob.indexed.as_ref().is_some_and(|map| {
                matches!(&map.ranges[..], [range] if range.address == offset)
                    && bytes <= mob.bytes.into()
            })
        })
    }

    pub fn allocation_range(&self, offset: u64, bytes: u64) -> bool {
        let mut found = false;
        if let Some(gb) = self.gb() {
            gb.segment_ranges.visit(offset, offset, |id| {
                found = self.mob_linear(id, offset, bytes);
                !found
            });
        }
        found
    }
}
