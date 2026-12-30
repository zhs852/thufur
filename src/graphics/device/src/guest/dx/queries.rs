use crate::guest::wire::*;
use crate::{
    backend::{Backend, Handle, QuerySnapshots},
    base::*,
};
use std::{cell::RefCell, ptr, rc::Rc};
use thufur_svga::queries::{self, Counters, StreamCount};

const STATS: usize = THUFUR_STAT_COUNT as usize;

const OCCLUSION: u8 = 0;
const TIMESTAMP: u8 = 1;
const DISJOINT: u8 = 2;
const STATISTICS: u8 = 3;
const PREDICATE: u8 = 4;
const SO_STATS: u8 = 5;
const SO_PREDICATE: u8 = 6;
const OCCLUSION64: u8 = 7;

const IDLE: u8 = 0;
const ACTIVE: u8 = 1;
const FINISHED: u8 = 3;
const UNDEFINED: u8 = 0xff;

const RESULT_PENDING: u32 = 0;
const RESULT_SUCCEEDED: u32 = 1;
const RESULT_FAILED: u32 = 2;
const RESULT_BYTES: usize = 4 + size_of::<ThufurPipelineStatistics>();
const _: () = assert!(size_of::<ThufurPipelineStatistics>() == 88);

/// One generation of a query's counts, shared with deferred publications.
#[derive(Default)]
pub struct Query {
    samples: u64,
    needed: u64,
    statistics: [u64; STATS],
    /// Deferred spans still owing this generation counts.
    pending: u32,
    failed: bool,
}

type Shared = Rc<RefCell<Query>>;

pub fn counts_state(counts: &mut [StreamCount; 4], f: &mut Stream) -> Io {
    for count in counts.iter_mut() {
        f.field(&mut count.written);
        f.field(&mut count.needed);
    }
    if f.loading() && !counts.iter().all(|count| count.valid()) {
        f.invalid();
    }
    f.status()
}

fn stream_bytes(kind: u8) -> u32 {
    queries::stream_bytes(kind.into())
}

fn supported(kind: u32) -> bool {
    let known = u8::try_from(kind).is_ok_and(|kind| {
        matches!(
            kind,
            OCCLUSION
                | TIMESTAMP
                | DISJOINT
                | PREDICATE
                | OCCLUSION64
                | SO_STATS
                | SO_PREDICATE
                | STATISTICS
        )
    });
    known || queries::stream_bytes(kind) != 0
}

fn defined(query: &DxQuery) -> bool {
    supported(query.kind.into()) && !query.is_empty()
}

fn slot_bytes(kind: u8) -> u32 {
    4 + match kind {
        STATISTICS => size_of::<ThufurPipelineStatistics>() as u32,
        _ if stream_bytes(kind) != 0 => stream_bytes(kind),
        DISJOINT => 12,
        OCCLUSION64 | TIMESTAMP => 8,
        _ => 4,
    }
}

fn point_in_time(kind: u8) -> bool {
    kind == DISJOINT || kind == TIMESTAMP
}

impl Query {
    fn from_result(query: &DxQuery, data: &[u8; RESULT_BYTES]) -> Self {
        let kind = query.kind;
        let wide = stream_bytes(kind) == 16;
        let mut q = Self {
            failed: ld32(data, 0) == RESULT_FAILED,
            ..Self::default()
        };
        q.samples = if wide || matches!(kind, OCCLUSION64 | TIMESTAMP | DISJOINT) {
            ld64(data, 4)
        } else {
            ld32(data, 4).into()
        };
        q.needed = match kind {
            _ if wide => ld64(data, 12),
            DISJOINT => ld32(data, 12).into(),
            _ => 0,
        };
        if stream_bytes(kind) == 4 && q.samples != 0 {
            q.samples = 0;
            q.needed = 1;
        }
        if kind == STATISTICS {
            for (i, value) in q.statistics.iter_mut().enumerate() {
                *value = ld64(data, 4 + i * 8);
            }
        }
        q
    }

    pub fn result(&self, query: &DxQuery) -> [u8; RESULT_BYTES] {
        let mut data = [0; RESULT_BYTES];
        let status = match (query.state, self.failed) {
            (FINISHED, false) => RESULT_SUCCEEDED,
            (FINISHED, true) => RESULT_FAILED,
            _ => RESULT_PENDING,
        };
        st32(&mut data, 0, status);
        match query.kind {
            STATISTICS => {
                for (i, &value) in self.statistics.iter().enumerate() {
                    st64(&mut data, 4 + i * 8, value);
                }
            }
            kind if stream_bytes(kind) == 16 => {
                st64(&mut data, 4, self.samples);
                st64(&mut data, 12, self.needed);
            }
            DISJOINT => {
                st64(&mut data, 4, THUFUR_TIMESTAMP_HZ.into());
                st32(&mut data, 12, (self.needed != 0).into());
            }
            OCCLUSION64 | TIMESTAMP => st64(&mut data, 4, self.samples),
            kind => {
                let value = if stream_bytes(kind) == 4 {
                    (self.samples != self.needed).into()
                } else if kind == PREDICATE {
                    (self.samples != 0).into()
                } else {
                    self.samples.min(u32::MAX.into()) as u32
                };
                st32(&mut data, 4, value);
            }
        }
        data
    }

    pub fn add(&mut self, kind: u8, delta: &queries::QueryDelta, samples: u64) {
        if kind == STATISTICS {
            for (value, added) in self.statistics.iter_mut().zip(delta.statistics) {
                *value += added;
            }
        } else if stream_bytes(kind) != 0 {
            let count = queries::stream_delta(kind.into(), delta);
            self.samples += count.written;
            self.needed += count.needed;
        } else {
            self.samples += samples;
        }
    }

    pub fn predicate(&self, kind: u8, value: bool) -> bool {
        let visible = if stream_bytes(kind) == 4 {
            self.samples != self.needed
        } else {
            self.samples != 0
        };
        !self.failed && visible == value
    }
}

struct Snapshot {
    backend: Rc<dyn Backend>,
    handle: Handle,
}

impl Snapshot {
    fn api(&self) -> &dyn QuerySnapshots {
        &*self.backend
    }

    fn poll(&self) -> Option<(u64, queries::StreamState)> {
        let (mut samples, mut state) = (0, queries::StreamState::zeroed());
        self.api()
            .poll(self.handle, &mut samples, &mut state)
            .then_some((samples, state))
    }

    fn statistics(&self) -> Option<ThufurPipelineStatistics> {
        let mut statistics = ThufurPipelineStatistics::zeroed();
        self.api()
            .statistics(self.handle, &mut statistics)
            .then_some(statistics)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.api().release(self.handle);
    }
}

/// Generations a deferred action owes counts; they fail unless it runs.
struct Owed {
    queries: Vec<(Shared, u8)>,
    applied: bool,
}

impl Owed {
    fn new(queries: Vec<(Shared, u8)>) -> Self {
        queries
            .iter()
            .for_each(|(q, _)| q.borrow_mut().pending += 1);
        Self {
            queries,
            applied: false,
        }
    }
}

impl Owed {
    fn settle(mut self) {
        self.applied = true;
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        for (query, _) in &self.queries {
            let mut q = query.borrow_mut();
            q.failed |= !self.applied;
            q.pending -= 1;
        }
    }
}

impl State {
    fn snapshot(&self, context: u32, stream: Handle) -> Option<Snapshot> {
        let mut handle = ptr::null_mut();
        self.query_snapshot()
            .take(context, stream, &mut handle)
            .then_some(Snapshot {
                backend: self.shared_backend(),
                handle,
            })
    }

    fn query_descriptor(&mut self, cid: u32, id: u32) -> Option<DxQuery> {
        self.dx_entry::<DxQuery>(cid, id)
    }

    pub fn active(&self, cid: u32) -> [u32; DX_QUERIES] {
        self.dx(cid).state.active_queries
    }

    fn set_active(&mut self, cid: u32, slot: usize, id: u32) {
        self.dx_mut(cid).state.active_queries[slot] = id;
    }

    /// Replacing descriptors must not discard an active query's identity.
    pub fn dx_query_table(&mut self, cid: u32, next: &[u8]) -> R {
        let held = &self.dx(cid).tables[DxQuery::TABLE as usize];
        for id in self.active(cid).into_iter().filter(|&id| id != INVALID) {
            let at = id as usize * size_of::<DxQuery>();
            let entry = next.get(at..at + size_of::<DxQuery>());
            let Some(entry) =
                entry.filter(|e| defined(&DxQuery::read(e)) && DxQuery::read(e).state == ACTIVE)
            else {
                return Err(c"DX query table import has an invalid active query");
            };
            if !held.is_empty() && held.get(at..at + size_of::<DxQuery>()) != Some(entry) {
                return Err(c"DX query table replacement would discard an active query");
            }
        }
        Ok(())
    }

    pub fn dx_queries_retain(&mut self, cid: u32, next: &[u8]) {
        let ids: Vec<_> = self.dx(cid).queries.keys().copied().collect();
        for id in ids {
            let at = id as usize * size_of::<DxQuery>();
            let old = self
                .dx_entry_bytes(cid, DxQuery::TABLE, id)
                .map(<[u8]>::to_vec);
            if old.is_none() || next.get(at..at + size_of::<DxQuery>()) != old.as_deref() {
                self.dx_mut(cid).queries.remove(&id);
            }
        }
    }

    fn result_io(
        &mut self,
        query: &DxQuery,
        data: Option<&mut [u8; RESULT_BYTES]>,
        write: bool,
    ) -> bool {
        let (mob, offset) = (query.mob, query.offset.into());
        let bytes = slot_bytes(query.kind) as usize;
        match data {
            None => self.mob_check(mob, offset, bytes as u64, true),
            Some(data) if write => self.mob_write(mob, offset, &data[..bytes]),
            Some(data) => self.mob_read(mob, offset, &mut data[..bytes]),
        }
    }

    /// Rebound guest cotables restore their previously published result slots.
    pub fn query(&mut self, cid: u32, id: u32, query: &DxQuery) -> Option<Shared> {
        if let Some(q) = self.dx(cid).queries.get(&id) {
            return Some(q.clone());
        }
        let mut data = [0; RESULT_BYTES];
        let q = if query.state == IDLE {
            Query::default()
        } else if self.result_io(query, Some(&mut data), false) {
            Query::from_result(query, &data)
        } else {
            return None;
        };
        let q = Rc::new(RefCell::new(q));
        self.dx_mut(cid).queries.insert(id, q.clone());
        Some(q)
    }

    fn query_writable(&mut self, query: &DxQuery) -> bool {
        query.mob == INVALID || (self.writable_mob(query.mob) && self.result_io(query, None, true))
    }

    fn asynchronous(&self) -> bool {
        self.commands().nodes[crate::extension::RENDER].asynchronous()
    }

    fn publish(&mut self, query: &DxQuery, q: &Shared) -> bool {
        if query.mob == INVALID {
            return true;
        }
        if !self.asynchronous() {
            let mut data = q.borrow().result(query);
            return self.result_io(query, Some(&mut data), true);
        }
        let bytes = slot_bytes(query.kind);
        let Some(mut memory) = self.mob_snapshot(query.mob, query.offset.into(), bytes) else {
            return false;
        };
        let (query, q) = (*query, q.clone());
        self.command_defer(move |s, failed| {
            let mut q = q.borrow_mut();
            q.failed |= failed;
            let data = q.result(&query);
            memory.write(s, query.offset.into(), &data[..bytes as usize])
        })
    }

    fn timestamp_take(&mut self, q: &Shared) -> bool {
        let mut handle = ptr::null_mut();
        if !self.query_snapshot().timestamp(&mut handle) {
            return false;
        }
        let snapshot = Snapshot {
            backend: self.shared_backend(),
            handle,
        };
        let owed = Owed::new(vec![(q.clone(), TIMESTAMP)]);
        self.command_defer(move |_, failed| {
            let value = snapshot.poll().map(|(value, _)| value);
            let mut q = owed.queries[0].0.borrow_mut();
            q.failed |= failed || value.is_none();
            if let Some(value) = value.filter(|_| !failed) {
                q.samples = value;
            }
            drop(q);
            owed.settle();
            value.is_some()
        })
    }

    pub fn active_queries(&mut self, cid: u32) -> Option<Vec<(Shared, u8)>> {
        let mut queries = Vec::new();
        for id in self.active(cid).into_iter().filter(|&id| id != INVALID) {
            let query = self
                .query_descriptor(cid, id)
                .filter(|q| defined(q) && q.state == ACTIVE)?;
            let q = self.query(cid, id, &query)?;
            queries.push((q, query.kind));
        }
        Some(queries)
    }

    pub fn counters(&mut self, cid: u32) -> Counters {
        self.dx_mut(cid)
            .query_counters
            .get_or_insert_with(Counters::default)
            .clone()
    }

    fn distribute_deferred(&mut self, cid: u32, context: u32, queries: Vec<(Shared, u8)>) -> bool {
        let stream = self.dx(cid).stream;
        let Some(snapshot) = self.snapshot(context, stream) else {
            self.context_mut(context).query_failed = true;
            return false;
        };
        let counters = self.counters(cid);
        let c = self.context(context);
        let (samples, failed) = (c.query_samples, c.query_failed);
        let counted = queries
            .into_iter()
            .filter(|(_, kind)| !point_in_time(*kind))
            .collect();
        let owed = Owed::new(counted);
        let queued = self.command_defer(move |_, gpu_failed| {
            let read = snapshot
                .poll()
                .and_then(|polled| Some((polled, snapshot.statistics()?)));
            let delta =
                read.as_ref()
                    .filter(|_| !gpu_failed)
                    .map(|((sampled, state), statistics)| {
                        (
                            sampled + samples,
                            counters.snapshot(Some(state), Some(&statistics.values)),
                        )
                    });
            for (query, kind) in &owed.queries {
                let mut q = query.borrow_mut();
                if let Some((samples, delta)) = &delta {
                    q.add(*kind, delta, *samples);
                }
                q.failed |= gpu_failed || failed || read.is_none();
            }
            owed.settle();
            read.is_some()
        });
        if queued {
            self.context_mut(context).query_samples = 0;
        }
        queued
    }

    fn statistics_now(&mut self, context: u32) -> Option<ThufurPipelineStatistics> {
        let snapshot = self.snapshot(context, ptr::null_mut())?;
        let mut unused = 0;
        if !self.queries().read(context, &mut unused) {
            return None;
        }
        snapshot.statistics()
    }

    /// Result memory is only a publication target, never the counting
    /// accumulator.
    fn distribute(&mut self, cid: u32, context: u32, synchronous: bool) -> bool {
        let Some(queries) = self.active_queries(cid) else {
            return false;
        };
        if !synchronous && self.asynchronous() {
            return self.distribute_deferred(cid, context, queries);
        }
        if self.context(context).query_active && !self.query_sync(context) {
            return false;
        }
        let mut state = queries::StreamState::zeroed();
        let stream = self.dx(cid).stream;
        if !stream.is_null() && !self.stream().state(stream, &mut state) {
            self.context_mut(context).query_failed = true;
            return false;
        }
        let held: Vec<_> = self.dx(cid).queries.keys().copied().collect();
        let statistics_defined = held.into_iter().any(|id| {
            self.query_descriptor(cid, id)
                .is_some_and(|q| q.kind == STATISTICS)
        });
        let statistics = if statistics_defined {
            let Some(statistics) = self.statistics_now(context) else {
                self.context_mut(context).query_failed = true;
                return false;
            };
            Some(statistics)
        } else {
            None
        };
        let delta = self
            .counters(cid)
            .snapshot(Some(&state), statistics.as_ref().map(|s| &s.values));
        let c = self.context_mut(context);
        for (query, kind) in queries.iter().filter(|(_, kind)| !point_in_time(*kind)) {
            let mut q = query.borrow_mut();
            q.add(*kind, &delta, c.query_samples);
            q.failed |= c.query_failed;
        }
        c.query_samples = 0;
        true
    }

    /// Updates active query counts during pre-scan because pipeline statistics
    /// draw through compute, affecting pipeline selection.
    pub fn dx_query_scanned(&mut self, cid: u32, cmd: u32, id: u32) {
        let Some(query) = self.query_descriptor(cid, id) else {
            return;
        };
        let Some(context) = self.dx_slot(cid) else {
            return;
        };
        if point_in_time(query.kind) {
            return;
        }
        let active = self.active(cid);
        let held = active.iter().position(|&other| other == id);
        let free = active.iter().position(|&other| other == INVALID);
        match (cmd, held, free) {
            (SVGA_3D_CMD_DX_BEGIN_QUERY, None, Some(slot)) => self.set_active(cid, slot, id),
            (SVGA_3D_CMD_DX_END_QUERY, Some(slot), _) => self.set_active(cid, slot, INVALID),
            _ => return,
        }
        self.refresh(cid, context);
    }

    fn refresh(&mut self, cid: u32, context: u32) {
        let kinds: Vec<_> = self
            .active(cid)
            .into_iter()
            .filter(|&id| id != INVALID)
            .filter_map(|id| self.query_descriptor(cid, id).map(|q| q.kind))
            .collect();
        let c = self.context_mut(context);
        c.query_active = kinds
            .iter()
            .any(|kind| matches!(*kind, OCCLUSION | OCCLUSION64 | PREDICATE));
        c.query_statistics = kinds.contains(&STATISTICS);
        if !c.query_active && !c.query_statistics {
            c.query_failed = false;
            c.query_samples = 0;
        }
    }

    /// VidMm copies a local allocation before detaching its MOB. Publish
    /// active query progress into the existing result slots before that copy
    /// snapshots RAM. Pending render publications make paging yield; they are
    /// never counted twice.
    pub fn dx_queries_cohere(&mut self, offset: u64, bytes: u64) -> u32 {
        for cid in self.dx_ids() {
            let table = self.dx(cid).tables[DxQuery::TABLE as usize].clone();
            let affected: Vec<_> = DxQuery::all(&table)
                .filter(|(_, query)| {
                    defined(query)
                        && query.state != IDLE
                        && self.mob_segment(query.mob, offset, bytes)
                })
                .collect();
            if affected.is_empty() {
                continue;
            }
            if self
                .dx(cid)
                .queries
                .values()
                .any(|q| q.borrow().pending != 0)
            {
                return u32::MAX;
            }
            let Some(context) = self.dx_slot(cid) else {
                return THUFUR_EXT_FAULT_GPU;
            };
            let c = self.context(context);
            let counting =
                self.dx(cid).query_counters.is_some() || c.query_active || c.query_samples != 0;
            if counting && !self.distribute(cid, context, true) {
                return THUFUR_EXT_FAULT_GPU;
            }
            for (id, query) in affected {
                let Some(q) = self
                    .query(cid, id, &query)
                    .filter(|_| self.query_writable(&query))
                else {
                    return THUFUR_EXT_FAULT_MEMORY;
                };
                let mut data = q.borrow().result(&query);
                if !self.result_io(&query, Some(&mut data), true) {
                    return THUFUR_EXT_FAULT_MEMORY;
                }
            }
        }
        0
    }

    fn all_queries(&mut self, cmd: u32, w: &[u32]) -> R {
        let bind = cmd == SVGA_3D_CMD_DX_BIND_ALL_QUERY;
        let cid = w.first().copied().unwrap_or(INVALID);
        let valid = w.len() == if bind { 2 } else { 1 }
            && self.dx_exists(cid)
            && (!bind || w[1] == INVALID || self.mob(w[1]).is_some());
        if !valid {
            return Err(c"DX query binding requires an explicit context and defined memory object");
        }
        let table = self.dx(cid).tables[DxQuery::TABLE as usize].clone();
        if bind && !table.is_empty() {
            // Validate the whole backing before changing any descriptor.
            let mob = self.dx(cid).state.cotables[DxQuery::TABLE as usize];
            if !self.writable_mob(mob) || !self.mob_check(mob, 0, table.len() as u64, true) {
                return Err(c"DX query table backing is unavailable");
            }
        }
        let queries: Vec<_> = DxQuery::all(&table)
            .filter(|(_, query)| defined(query))
            .collect();
        for &(id, mut query) in &queries {
            if self.query(cid, id, &query).is_none() {
                return Err(c"DX query result is unavailable");
            }
            if bind {
                query.mob = w[1];
            }
            if !self.query_writable(&query) {
                return Err(c"DX query result slot is unavailable");
            }
        }
        if !bind {
            let context = self.dx_slot(cid);
            if !context.is_some_and(|context| self.distribute(cid, context, false)) {
                return Err(c"DX query readback failed");
            }
        }
        for (id, mut query) in queries {
            if bind {
                query.mob = w[1];
                self.dx_entry_store(cid, id, &query)?;
            } else if query.state != IDLE {
                let published = self
                    .query(cid, id, &query)
                    .is_some_and(|q| self.publish(&query, &q));
                if !published {
                    return Err(c"DX query result write failed");
                }
            }
        }
        Ok(())
    }

    fn query_define(&mut self, cid: u32, id: u32, held: &DxQuery, w: &[u32]) -> R {
        let (kind, flags) = (w[1], w[2]);
        let point = u8::try_from(kind).is_ok_and(point_in_time);
        if !supported(kind)
            || (point && (!self.asynchronous() || flags != 0))
            || (kind == STATISTICS.into() && flags != 0)
            || (kind >= 8 && !self.native())
            || flags & !1 != 0
        {
            return Err(c"DX query type or flags are not implemented");
        }
        if defined(held) {
            return Err(c"DX query is already defined");
        }
        let mut query = DxQuery::empty();
        (query.kind, query.flags, query.mob) = (kind as u8, flags, INVALID);
        self.dx_entry_store(cid, id, &query)?;
        self.dx_mut(cid).queries.insert(id, Shared::default());
        Ok(())
    }

    fn query_destroy(&mut self, cid: u32, context: u32, id: u32, query: &DxQuery) -> R {
        if query.state == ACTIVE && !self.distribute(cid, context, false) {
            return Err(c"DX query completion failed");
        }
        let mut destroyed = DxQuery::empty();
        (destroyed.kind, destroyed.state, destroyed.mob) = (UNDEFINED, UNDEFINED, INVALID);
        self.dx_entry_store(cid, id, &destroyed)?;
        if let Some(slot) = self.active(cid).iter().position(|&active| active == id) {
            self.set_active(cid, slot, INVALID);
        }
        self.dx_mut(cid).queries.remove(&id);
        self.refresh(cid, context);
        Ok(())
    }

    fn query_rebind(&mut self, cid: u32, context: u32, cmd: u32, w: &[u32], q: &Shared) -> R {
        let (id, mut query) = (w[0], self.query_descriptor(cid, w[0]).unwrap());
        let moved = cmd == SVGA_3D_CMD_DX_MOVE_QUERY;
        let offset = cmd == SVGA_3D_CMD_DX_SET_QUERY_OFFSET;
        if !offset && w[1] != INVALID && self.mob(w[1]).is_none() {
            return Err(c"DX query memory object is not defined");
        }
        if offset || moved {
            let at = w[if offset { 1 } else { 2 }];
            if at & 3 != 0 {
                return Err(c"DX query offset is not aligned");
            }
            query.offset = at;
        }
        if !offset {
            query.mob = w[1];
        }
        if !self.query_writable(&query) {
            return Err(c"DX query result slot is unavailable");
        }
        if moved
            && query.state != IDLE
            && (!self.distribute(cid, context, false) || !self.publish(&query, q))
        {
            return Err(c"DX query result cannot move to its new location");
        }
        self.dx_entry_store(cid, id, &query)
    }

    fn query_begin(&mut self, cid: u32, context: u32, id: u32, mut query: DxQuery) -> R {
        let slot = self
            .active(cid)
            .iter()
            .position(|&active| active == INVALID);
        let Some(slot) = slot.filter(|_| query.state != ACTIVE) else {
            return Err(c"DX query is active or the active query budget is exhausted");
        };
        if !self.query_writable(&query) || !self.distribute(cid, context, false) {
            return Err(c"DX query result slot is unavailable");
        }
        // Earlier End/Move actions may still own the preceding generation.
        let next = Shared::default();
        query.state = ACTIVE;
        if !self.publish(&query, &next) {
            return Err(c"DX query result write failed");
        }
        self.dx_entry_store(cid, id, &query)?;
        self.dx_mut(cid).queries.insert(id, next);
        self.set_active(cid, slot, id);
        self.refresh(cid, context);
        Ok(())
    }

    fn query_end(&mut self, cid: u32, context: u32, id: u32, mut query: DxQuery, q: &Shared) -> R {
        if query.kind == TIMESTAMP {
            if !self.query_writable(&query) {
                return Err(c"DX timestamp result slot is unavailable");
            }
            let next = Shared::default();
            query.state = FINISHED;
            if !self.timestamp_take(&next) || !self.publish(&query, &next) {
                return Err(c"DX timestamp completion failed");
            }
            self.dx_entry_store(cid, id, &query)?;
            self.dx_mut(cid).queries.insert(id, next);
            // SVGA permits Begin before the point-in-time End capture.
            if let Some(slot) = self.active(cid).iter().position(|&active| active == id) {
                self.set_active(cid, slot, INVALID);
            }
            self.refresh(cid, context);
            return Ok(());
        }
        let slot = self.active(cid).iter().position(|&active| active == id);
        let Some(slot) = slot.filter(|_| query.state == ACTIVE) else {
            return Err(c"DX query is not active");
        };
        if !self.query_writable(&query) || !self.distribute(cid, context, false) {
            return Err(c"DX query completion failed");
        }
        query.state = FINISHED;
        if !self.publish(&query, q) {
            return Err(c"DX query result write failed");
        }
        self.dx_entry_store(cid, id, &query)?;
        self.set_active(cid, slot, INVALID);
        self.refresh(cid, context);
        Ok(())
    }

    pub fn dx_query_command(&mut self, cmd: u32, w: &[u32]) -> R {
        if cmd == SVGA_3D_CMD_DX_BIND_ALL_QUERY || cmd == SVGA_3D_CMD_DX_READBACK_ALL_QUERY {
            return self.all_queries(cmd, w);
        }
        const LENGTHS: [usize; 7] = [3, 1, 2, 2, 1, 1, 1];
        let expected = match cmd {
            SVGA_3D_CMD_DX_MOVE_QUERY => 3,
            _ => LENGTHS[(cmd - SVGA_3D_CMD_DX_DEFINE_QUERY) as usize],
        };
        if w.len() != expected {
            return Err(c"invalid DX query command length");
        }
        let (cid, id) = (self.selected_dx(), w[0]);
        let context = self.dx_slot(cid).filter(|_| self.dx_exists(cid));
        let found = context.and_then(|context| Some((context, self.query_descriptor(cid, id)?)));
        let Some((context, query)) = found else {
            return Err(c"DX query requires a selected context and table entry");
        };
        if cmd != SVGA_3D_CMD_DX_READBACK_QUERY {
            self.dx_entry_check(cid, DxQuery::TABLE, id)?;
        }
        if cmd == SVGA_3D_CMD_DX_DEFINE_QUERY {
            return self.query_define(cid, id, &query, w);
        }
        if !defined(&query) {
            return Err(c"DX query is not defined");
        }
        let Some(q) = self.query(cid, id, &query) else {
            return Err(c"DX query result is unavailable");
        };
        match cmd {
            SVGA_3D_CMD_DX_DESTROY_QUERY => self.query_destroy(cid, context, id, &query),
            SVGA_3D_CMD_DX_BIND_QUERY
            | SVGA_3D_CMD_DX_SET_QUERY_OFFSET
            | SVGA_3D_CMD_DX_MOVE_QUERY => self.query_rebind(cid, context, cmd, w, &q),
            SVGA_3D_CMD_DX_BEGIN_QUERY => self.query_begin(cid, context, id, query),
            SVGA_3D_CMD_DX_END_QUERY => self.query_end(cid, context, id, query, &q),
            SVGA_3D_CMD_DX_READBACK_QUERY => {
                if query.state == IDLE {
                    return Err(c"DX query has no result");
                }
                if self.query_writable(&query)
                    && self.distribute(cid, context, false)
                    && self.publish(&query, &q)
                {
                    Ok(())
                } else {
                    Err(c"DX query readback failed")
                }
            }
            _ => Err(c"DX query command is not implemented"),
        }
    }

    pub fn dx_query_record(&mut self, cid: u32, id: u32) -> Option<Vec<u8>> {
        let query = self.query_descriptor(cid, id).filter(defined)?;
        if query.state == IDLE {
            return None;
        }
        let q = self.query(cid, id, &query)?;
        if q.borrow().pending != 0 {
            let status = self.command_publish();
            if status != Status::Done {
                self.batch_failed |= status.failed();
                return None;
            }
        }
        let record = q.borrow().result(&query);
        Some(record[..slot_bytes(query.kind) as usize].to_vec())
    }

    pub fn dx_predicated(&mut self, cid: u32) -> bool {
        if self.d3d12_predicated(cid) {
            return true;
        }
        let state = &self.dx(cid).state;
        let (predicate, value) = (state.predicate, state.predicate_value);
        let query = self.query_descriptor(cid, predicate).filter(|query| {
            defined(query)
                && (query.kind == PREDICATE || stream_bytes(query.kind) == 4)
                && query.state == FINISHED
        });
        let Some(query) = query else {
            return false;
        };
        let Some(q) = self
            .query(cid, predicate, &query)
            .filter(|q| !q.borrow().failed)
        else {
            return false;
        };
        if q.borrow().pending != 0 {
            let status = self.command_publish();
            if status != Status::Done {
                self.batch_failed |= status.failed();
                return true;
            }
        }

        q.borrow().predicate(query.kind, value != 0)
    }

    pub fn dx_query_select(&mut self, context: u32, selecting: bool) -> R {
        let c = self.context(context);
        let (occlusion, statistics, pixel) = (c.query_active, c.query_statistics, c.bound[1] != 0);
        if (!occlusion && !statistics)
            || (!selecting && (self.draw_pending || self.shader_pending != 0))
        {
            return Ok(());
        }
        let target = if selecting { context } else { u32::MAX };
        let selected = (!occlusion || self.queries().select(target))
            && (!statistics
                || self
                    .query_snapshot()
                    .select_statistics(target, (selecting && pixel).into()));
        if !selected {
            self.context_mut(context).query_failed = true;
            return Err(c"backend query selection failed");
        }
        Ok(())
    }

    fn save_active_statistics(&mut self, cid: u32, context: u32) -> Io {
        let Some(counters) = self.dx(cid).query_counters.clone() else {
            return Err(-libc::EIO);
        };
        let statistics = self.statistics_now(context).ok_or(-libc::EIO)?;
        let delta = counters.snapshot(None, Some(&statistics.values));
        for id in self.active(cid).into_iter().filter(|&id| id != INVALID) {
            if self
                .query_descriptor(cid, id)
                .is_some_and(|query| query.kind == STATISTICS)
            {
                let q = self.dx(cid).queries.get(&id).cloned();
                let Some(q) = q.filter(|q| q.borrow().pending == 0) else {
                    return Err(-libc::EBUSY);
                };
                q.borrow_mut().add(STATISTICS, &delta, 0);
            }
        }
        Ok(())
    }

    pub fn dx_queries_save(&mut self, f: &mut Stream) -> Io {
        let ids = self.dx_ids();
        f.put(ids.len() as u64, 4);
        for cid in ids {
            // Guest cotables can contain rebound queries not yet used by a draw.
            let table = self.dx(cid).tables[DxQuery::TABLE as usize].clone();
            for (id, query) in DxQuery::all(&table).filter(|(_, query)| defined(query)) {
                self.query(cid, id, &query).ok_or(-libc::EIO)?;
            }
            let context = self.dx_slot(cid).ok_or(-libc::EINVAL)?;
            if self.context(context).query_statistics {
                self.save_active_statistics(cid, context)?;
            }
            let counters = self.counters(cid);
            f.put(cid.into(), 4);
            let _ = counts_state(&mut counters.streams(), f);
            let queries = &self.dx(cid).queries;
            f.put(queries.len() as u64, 4);
            for (&id, q) in queries {
                let q = q.borrow();
                if q.pending != 0 {
                    return Err(-libc::EBUSY);
                }
                f.put(id.into(), 4);
                f.put(q.samples, 8);
                f.put(q.needed, 8);
                q.statistics.iter().for_each(|&value| f.put(value, 8));
                f.put(q.failed.into(), 1);
            }
        }
        f.status()
    }

    pub fn dx_queries_load(&mut self, f: &mut Stream) -> Io {
        let contexts = f.get32();
        if contexts as usize != self.dx_ids().len() {
            return Err(-libc::EINVAL);
        }
        for _ in 0..contexts {
            let cid = f.get32();
            if !self.dx_exists(cid) || !self.dx(cid).queries.is_empty() {
                return Err(-libc::EINVAL);
            }
            let mut streams = Default::default();
            if counts_state(&mut streams, f).is_err() {
                return f.status();
            }
            self.dx_mut(cid).query_counters = Some(Counters::restored(streams));
            let count = f.get32();
            let capacity =
                self.dx(cid).tables[DxQuery::TABLE as usize].len() / size_of::<DxQuery>();
            if count as usize > capacity {
                return Err(-libc::EINVAL);
            }
            for _ in 0..count {
                let id = f.get32();
                let mut q = Query {
                    samples: f.get(8),
                    needed: f.get(8),
                    ..Query::default()
                };
                q.statistics.iter_mut().for_each(|value| *value = f.get(8));
                let failed = f.get(1);
                let query = self.query_descriptor(cid, id).filter(defined);
                let Some(query) =
                    query.filter(|_| failed <= 1 && !self.dx(cid).queries.contains_key(&id))
                else {
                    return Err(-libc::EINVAL);
                };
                q.failed = failed != 0;
                if query.kind == DISJOINT && query.state == ACTIVE {
                    q.needed = 1;
                }
                self.dx_mut(cid)
                    .queries
                    .insert(id, Rc::new(RefCell::new(q)));
            }
            let context = self.dx_slot(cid).ok_or(-libc::EINVAL)?;
            self.refresh(cid, context);
        }
        f.status()
    }
}
