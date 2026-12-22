//! Queries: each draw under a selected context counts its samples and,
//! while the context counts them, its pipeline statistics into queries of
//! its own, whose results join the context's totals once the submission
//! that ran them completes. A snapshot takes a context's totals after the
//! work recorded so far; a timestamp is read once its submission completes.
use super::{
    Vulkan,
    context::Context,
    pipelines::Key,
    pool::{Outcome, Pool, Query},
    unsupported,
};
use crate::backend::{Queries, *};
use ash::vk::{self, QueryPipelineStatisticFlags as Counters};
use std::{cell::Cell, collections::HashMap, rc::Rc};
use thufur_svga::queries::StreamState;

/// The queries of each kind in flight at most.
const QUERIES: u32 = 4096;
const STATISTICS: usize = THUFUR_STAT_COUNT as usize;
/// D3D's statistics, in the order of their bits, which results follow.
const COUNTED: Counters = Counters::from_raw((1 << STATISTICS) - 1);

type Statistics = [u64; STATISTICS];

/// A count the GPU owes, or a timestamp in nanoseconds.
#[derive(Clone, Copy)]
enum Reading<T> {
    Pending,
    Read(T),
    Failed,
}

type Owed<T> = Rc<Cell<Reading<T>>>;

/// What an entry of a counting pool belongs to: a query to its context,
/// with the statistics the guest sees; a mark to a snapshot of a context's
/// total.
enum Owner<K, T> {
    Context(K),
    Snapshot(u32, Owed<T>),
}

pub struct Counting {
    occlusion: Pool<Owner<u32, u64>>,
    /// The context counting samples.
    pub selected: Option<u32>,
    samples: HashMap<u32, u64>,
    failed: HashMap<u32, bool>,
    statistics: Option<Pool<Owner<(u32, Counters), Statistics>>>,
    counting: Option<(u32, Counters)>,
    totals: HashMap<u32, Option<Statistics>>,
    timestamps: Option<Timestamps>,
}

/// Timestamps, if the device's queue writes them.
struct Timestamps {
    pool: Pool<Owed<u64>>,
    /// Nanoseconds of a tick.
    period: f64,
    /// The bits of a tick the queue keeps.
    mask: u64,
}

impl Counting {
    pub fn new(context: &Context) -> Result<Self, vk::Result> {
        let device = &context.device;
        let none = Counters::empty();
        let occlusion = Pool::new(device, vk::QueryType::OCCLUSION, none, QUERIES)?;
        let statistics = context.features.statistics.then(|| {
            Pool::new(device, vk::QueryType::PIPELINE_STATISTICS, COUNTED, QUERIES)
                .inspect_err(|_| occlusion.destroy(device))
        });
        let statistics = statistics.transpose()?;
        let timestamps = (context.timestamp_bits != 0).then(|| {
            Pool::new(device, vk::QueryType::TIMESTAMP, none, QUERIES).inspect_err(|_| {
                occlusion.destroy(device);
                if let Some(pool) = &statistics {
                    pool.destroy(device);
                }
            })
        });
        let timestamps = timestamps.transpose()?.map(|pool| {
            let bits = context.timestamp_bits;
            let mask = if bits >= 64 {
                u64::MAX
            } else {
                (1 << bits) - 1
            };
            Timestamps {
                pool,
                period: f64::from(context.limits.timestamp_period),
                mask,
            }
        });
        Ok(Self {
            occlusion,
            selected: None,
            samples: HashMap::new(),
            failed: HashMap::new(),
            statistics,
            counting: None,
            totals: HashMap::new(),
            timestamps,
        })
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        self.occlusion.destroy(device);
        if let Some(pool) = &self.statistics {
            pool.destroy(device);
        }
        if let Some(timestamps) = &self.timestamps {
            timestamps.pool.destroy(device);
        }
    }

    /// Whether a draw's queries, or a timestamp's, fit beside those in
    /// flight.
    pub fn room(&self) -> bool {
        self.occlusion.room(1)
            && self.statistics.as_ref().is_none_or(|pool| pool.room(1))
            && self.timestamps.as_ref().is_none_or(|t| t.pool.room(1))
    }

    /// The commands recorded so far were submitted, to signal `value`.
    pub fn seal(&mut self, value: u64) {
        self.occlusion.seal(value);
        if let Some(pool) = &mut self.statistics {
            pool.seal(value);
        }
        if let Some(timestamps) = &mut self.timestamps {
            timestamps.pool.seal(value);
        }
    }

    /// Adds the results of the submissions up to `reached`, or marks their
    /// contexts failed.
    pub fn collect(&mut self, device: &ash::Device, reached: u64, ran: bool) {
        for (owner, samples) in self.occlusion.collect::<u64>(device, reached, ran) {
            match (owner, samples) {
                (Owner::Snapshot(context, owed), _) => owed.set(self.take_samples(context)),
                (Owner::Context(context), Outcome::Counted(samples)) => {
                    *self.samples.entry(context).or_default() += samples;
                }
                (Owner::Context(context), _) => _ = self.failed.insert(context, true),
            }
        }
        let counted = match &mut self.statistics {
            Some(pool) => pool.collect::<Statistics>(device, reached, ran),
            None => Vec::new(),
        };
        for (owner, counted) in counted {
            let (context, counters) = match owner {
                Owner::Snapshot(context, owed) => {
                    owed.set(self.total(context));
                    continue;
                }
                Owner::Context(owner) => owner,
            };
            let total = self.totals.entry(context).or_insert(Some([0; STATISTICS]));
            match (total.as_mut(), counted) {
                (Some(total), Outcome::Counted(counted)) => {
                    for (i, (total, counted)) in total.iter_mut().zip(counted).enumerate() {
                        if counters.as_raw() & 1 << i != 0 {
                            *total = total.wrapping_add(counted);
                        }
                    }
                }
                _ => *total = None,
            }
        }
        if let Some(Timestamps { pool, period, mask }) = &mut self.timestamps {
            for (stamp, ticks) in pool.collect::<u64>(device, reached, ran) {
                stamp.set(match ticks {
                    Outcome::Counted(ticks) => {
                        Reading::Read(((ticks & *mask) as f64 * *period) as u64)
                    }
                    _ => Reading::Failed,
                });
            }
        }
    }

    /// A context's samples since they were last taken.
    fn take_samples(&mut self, context: u32) -> Reading<u64> {
        let samples = self.samples.remove(&context).unwrap_or(0);
        if self.failed.remove(&context).unwrap_or(false) {
            Reading::Failed
        } else {
            Reading::Read(samples)
        }
    }

    fn total(&self, context: u32) -> Reading<Statistics> {
        match self.totals.get(&context) {
            Some(Some(total)) => Reading::Read(*total),
            Some(None) => Reading::Failed,
            None => Reading::Read([0; STATISTICS]),
        }
    }

    /// A context's samples and statistics after the queries so far.
    fn snapshot(&mut self, context: u32) -> (Owed<u64>, Owed<Statistics>) {
        let (samples, statistics) = (
            Rc::new(Cell::new(Reading::Pending)),
            Rc::new(Cell::new(Reading::Pending)),
        );
        let mark = Owner::Snapshot(context, samples.clone());
        if self.occlusion.mark(mark).is_some() {
            samples.set(self.take_samples(context));
        }
        let mark = Owner::Snapshot(context, statistics.clone());
        let pool = self.statistics.as_mut();
        if pool.is_none_or(|pool| pool.mark(mark).is_some()) {
            statistics.set(self.total(context));
        }
        (samples, statistics)
    }
}

/// The queries one draw or dispatch counts into.
#[derive(Clone, Copy, Default)]
pub struct Counted {
    occlusion: Option<Query>,
    statistics: Option<Query>,
    precise: vk::QueryControlFlags,
}

impl Counted {
    fn each(&self) -> impl Iterator<Item = (Query, vk::QueryControlFlags)> {
        let occlusion = self.occlusion.map(|query| (query, self.precise));
        let statistics = (self.statistics).map(|query| (query, vk::QueryControlFlags::empty()));
        occlusion.into_iter().chain(statistics)
    }

    /// # Safety
    /// `commands` must be recording.
    pub unsafe fn begin(&self, device: &ash::Device, commands: vk::CommandBuffer) {
        for ((pool, index), flags) in self.each() {
            // SAFETY: As the caller says.
            unsafe { device.cmd_begin_query(commands, pool, index, flags) };
        }
    }

    /// # Safety
    /// `commands` must be recording, after `begin`, in the same render pass.
    pub unsafe fn end(&self, device: &ash::Device, commands: vk::CommandBuffer) {
        for ((pool, index), _) in self.each() {
            // SAFETY: As the caller says.
            unsafe { device.cmd_end_query(commands, pool, index) };
        }
    }
}

impl Vulkan {
    /// Queries `reserve_queries` made room for. A dispatch has no draw
    /// pipeline and counts no samples.
    pub(super) fn next_queries(&self, draw: Option<&Key>) -> Counted {
        let mut queries = self.queries.borrow_mut();
        let mut counted = Counted {
            precise: if self.context.features.precise_occlusion {
                vk::QueryControlFlags::PRECISE
            } else {
                vk::QueryControlFlags::empty()
            },
            ..Counted::default()
        };
        if let Some(context) = queries.selected.filter(|_| draw.is_some()) {
            counted.occlusion = Some(queries.occlusion.push(Owner::Context(context)));
        }
        if let Some((context, mut counters)) = queries.counting {
            // The geometry shader that expands the coverage of a forced
            // draw has no counterpart in the guest's pipeline.
            if draw.is_some_and(|key| key.forced > 1) {
                counters &=
                    !(Counters::GEOMETRY_SHADER_INVOCATIONS | Counters::GEOMETRY_SHADER_PRIMITIVES);
            }
            counted.statistics = queries
                .statistics
                .as_mut()
                .map(|pool| pool.push(Owner::Context((context, counters))));
        }
        counted
    }

    /// Gives back the queries of a draw that recorded nothing.
    pub(super) fn drop_queries(&self, counted: Counted) {
        let mut queries = self.queries.borrow_mut();
        if counted.occlusion.is_some() {
            queries.occlusion.pop();
        }
        if let (Some(_), Some(pool)) = (counted.statistics, &mut queries.statistics) {
            pool.pop();
        }
    }
}

impl Queries for Vulkan {
    fn select(&self, context: u32) -> bool {
        if context != u32::MAX && context >= THUFUR_QUERY_CONTEXTS {
            return false;
        }
        if !self.context.features.precise_occlusion {
            return super::unsupported("occlusion queries without precise counts", false);
        }
        self.queries.borrow_mut().selected = (context != u32::MAX).then_some(context);
        true
    }

    fn read(&self, context: u32, samples: &mut u64) -> bool {
        if context >= THUFUR_QUERY_CONTEXTS {
            return false;
        }
        self.flush();
        match self.queries.borrow_mut().take_samples(context) {
            Reading::Read(counted) => {
                *samples = counted;
                true
            }
            _ => false,
        }
    }
}

enum Snapshot {
    /// A context's samples and statistics, and a stream-output cursor's
    /// state unless reading it failed.
    Counts(Owed<u64>, Owed<Statistics>, Option<StreamState>),
    Timestamp(Owed<u64>),
}

impl Vulkan {
    /// What the GPU counted. The device asks once the work before a
    /// snapshot completed, and otherwise this waits for it.
    fn settle<T: Copy>(&self, owed: &Owed<T>) -> Option<T> {
        if matches!(owed.get(), Reading::Pending) {
            self.flush();
        }
        match owed.get() {
            Reading::Read(value) => Some(value),
            _ => None,
        }
    }
}

impl QuerySnapshots for Vulkan {
    fn take(&self, context: u32, stream: Handle, snapshot: &mut Handle) -> bool {
        let state = if stream.is_null() {
            Some(StreamState::default())
        } else {
            self.cursor_state(stream)
        };
        let (samples, statistics) = if context < THUFUR_QUERY_CONTEXTS {
            self.queries.borrow_mut().snapshot(context)
        } else {
            let samples = if context == u32::MAX {
                Reading::Read(0)
            } else {
                Reading::Failed
            };
            (
                Rc::new(Cell::new(samples)),
                Rc::new(Cell::new(Reading::Read([0; STATISTICS]))),
            )
        };
        let counts = Snapshot::Counts(samples, statistics, state);
        *snapshot = Box::into_raw(Box::new(counts)).cast();
        true
    }

    fn poll(&self, snapshot: Handle, samples: &mut u64, state: &mut StreamState) -> bool {
        // SAFETY: The handle is a snapshot `take` or `timestamp` made and
        // the device has not released.
        let (owed, stream) = match unsafe { snapshot.cast::<Snapshot>().as_ref() } {
            Some(Snapshot::Counts(samples, _, Some(stream))) => (samples, Some(stream)),
            Some(Snapshot::Timestamp(stamp)) => (stamp, None),
            _ => return false,
        };
        let Some(counted) = self.settle(owed) else {
            return false;
        };
        *samples = counted;
        if let Some(stream) = stream {
            *state = *stream;
        }
        true
    }

    fn release(&self, snapshot: Handle) {
        if !snapshot.is_null() {
            // SAFETY: As above; the device releases a snapshot once.
            drop(unsafe { Box::from_raw(snapshot.cast::<Snapshot>()) });
        }
    }

    fn timestamp(&self, snapshot: &mut Handle) -> bool {
        if self.queries.borrow().timestamps.is_none() {
            return unsupported("timestamps", false);
        }
        self.reserve_queries();
        let stamp = Rc::new(Cell::new(Reading::Pending));
        let (pool, index) = {
            let mut queries = self.queries.borrow_mut();
            let timestamps = queries.timestamps.as_mut().unwrap();
            timestamps.pool.push(stamp.clone())
        };
        self.record(|device, commands| {
            // SAFETY: The buffer is recording outside a render pass, and the
            // query is this timestamp's.
            unsafe {
                device.cmd_write_timestamp2(
                    commands,
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    pool,
                    index,
                );
            }
        });
        *snapshot = Box::into_raw(Box::new(Snapshot::Timestamp(stamp))).cast();
        true
    }

    fn select_statistics(&self, context: u32, pixel: u32) -> bool {
        if context != u32::MAX && context >= THUFUR_QUERY_CONTEXTS {
            return false;
        }
        let mut queries = self.queries.borrow_mut();
        if queries.statistics.is_none() {
            return unsupported("pipeline statistics", false);
        }
        let counters = if pixel == 0 {
            COUNTED & !Counters::FRAGMENT_SHADER_INVOCATIONS
        } else {
            COUNTED
        };
        queries.counting = (context != u32::MAX).then_some((context, counters));
        true
    }

    fn statistics(&self, snapshot: Handle, statistics: &mut ThufurPipelineStatistics) -> bool {
        // SAFETY: As in `poll`.
        let counted = match unsafe { snapshot.cast::<Snapshot>().as_ref() } {
            Some(Snapshot::Counts(_, counted, _)) => self.settle(counted),
            _ => None,
        };
        counted.map(|counted| statistics.values = counted).is_some()
    }
}
