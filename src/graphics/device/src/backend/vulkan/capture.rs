//! Stream output through transform feedback. A native buffer's filled
//! bytes live in a counter of its own, which a capture resumes from and
//! advances; a cursor binds up to four buffers and adds up the primitives
//! each capturing draw wrote and needed on each stream, from queries of the
//! draw's own, once the submission that ran it completes. D3D streams map
//! to Vulkan's through `dx::vertex_stream`.
use super::{
    INVALID, Vulkan,
    commands::Staging,
    error,
    pool::{Outcome, Pool, Query},
    unsupported,
};
use crate::backend::*;
use ash::vk;
use std::collections::HashMap;
use thufur_shader::spirv::dx;
use thufur_svga::queries::{StreamCount, StreamState};
use zerocopy::FromZeros;

/// The queries of capturing draws in flight at most.
const QUERIES: u32 = 1024;

/// A stream-output cursor: the targets bound to it and the primitives its
/// captures wrote and needed.
struct Cursor {
    targets: ThufurStreamTargets,
    buffers: [Handle; 4],
    counts: [StreamCount; 4],
    failed: bool,
}

#[derive(Default)]
pub struct Captures {
    cursors: HashMap<usize, Cursor>,
    last: usize,
    /// Each query counts for a cursor's D3D stream.
    pool: Option<Pool<(usize, u32)>>,
}

impl Captures {
    pub fn destroy(&mut self, device: &ash::Device) {
        if let Some(pool) = self.pool.take() {
            pool.destroy(device);
        }
    }

    /// Whether a draw's queries fit beside those in flight.
    pub fn room(&self) -> bool {
        self.pool.as_ref().is_none_or(|pool| pool.room(4))
    }

    /// The commands recorded so far were submitted, to signal `value`.
    pub fn seal(&mut self, value: u64) {
        if let Some(pool) = &mut self.pool {
            pool.seal(value);
        }
    }

    /// Adds the counts of the submissions up to `reached`, or marks their
    /// cursors failed.
    pub fn collect(&mut self, device: &ash::Device, reached: u64, ran: bool) {
        let Some(pool) = &mut self.pool else {
            return;
        };
        for ((cursor, stream), counted) in pool.collect::<[u64; 2]>(device, reached, ran) {
            let Some(cursor) = self.cursors.get_mut(&cursor) else {
                continue;
            };
            let count = &mut cursor.counts[stream as usize];
            match counted {
                Outcome::Counted([written, needed]) => {
                    count.written += written;
                    count.needed += needed;
                }
                _ => cursor.failed = true,
            }
        }
    }
}

/// What a draw captures.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Captured {
    pub components: Vec<dx::Capture>,
    /// Each buffer's bytes a vertex.
    pub strides: [u32; 4],
    pub streams: Streams,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Streams {
    /// The D3D stream mapped to Vulkan stream zero.
    pub raster: u32,
    /// One bit per D3D stream whose statistics this pass collects.
    pub mask: u32,
}

impl Captured {
    /// A stream owns whole buffers. Stream zero's statistics count once
    /// even if only the other streams have output declarations.
    pub(super) fn by_stream(&self) -> impl Iterator<Item = Self> {
        self.components
            .chunk_by(|a, b| a.stream == b.stream)
            .enumerate()
            .map(|(i, components)| Self {
                components: components.to_vec(),
                streams: Streams {
                    raster: components[0].stream,
                    mask: (1 << components[0].stream) | u32::from(i == 0),
                },
                strides: self.strides,
            })
    }
}

/// A target a capturing draw writes: its slot, its bytes in a buffer from
/// `offset`, and the counter of what it filled.
struct Target {
    slot: u32,
    stream: u32,
    buffer: vk::Buffer,
    offset: u64,
    length: u64,
    counter: (vk::Buffer, u64),
}

/// The targets a capturing draw writes, and the query of each D3D stream it
/// counts.
pub struct Targets {
    targets: Vec<Target>,
    queries: Vec<(u32, Query)>,
}

impl Targets {
    /// Each active query and its Vulkan stream.
    fn queries(&self, active: Streams) -> impl Iterator<Item = (Query, u32)> {
        self.queries
            .iter()
            .filter(move |&(s, _)| active.mask & 1 << s != 0)
            .map(move |&(s, query)| (query, dx::vertex_stream(s, active.raster)))
    }

    /// Each slot's counter and its offset, up to the last bound slot:
    /// begin and end may name no more counters than there are bound
    /// buffers.
    fn counters(&self, active: u32) -> (Vec<vk::Buffer>, Vec<u64>) {
        let (mut counters, mut offsets) = (Vec::new(), Vec::new());
        for target in &self.targets {
            let slot = target.slot as usize;
            counters.resize(slot + 1, vk::Buffer::null());
            offsets.resize(slot + 1, 0);
            if active & 1 << target.stream != 0 {
                (counters[slot], offsets[slot]) = target.counter;
            }
        }
        (counters, offsets)
    }
}

/// What draw `g` captures, if it captures anything.
pub(super) fn captured(
    g: &ThufurGeometryDraw,
    features: &super::context::Features,
) -> Result<Option<Captured>, i32> {
    if g.capture == 0 {
        return Ok(None);
    }
    if !features.transform_feedback {
        return Err(unsupported("stream output", INVALID));
    }
    // A draw that rasterizes nothing has its shader emit stream 0's
    // outputs as if rasterizing it.
    let raster = match g.raster_stream {
        u32::MAX => 0,
        raster @ 0..4 => raster,
        _ => return Err(INVALID),
    };
    let mut captured = Captured {
        components: Vec::new(),
        strides: [0; 4],
        streams: Streams { raster, mask: 1 },
    };
    for (stream, plan) in plans(g).into_iter().enumerate() {
        let components = plan.components.get(..plan.count as usize).ok_or(INVALID)?;
        if !components.is_empty() {
            captured.streams.mask |= 1 << stream;
        }
        captured
            .components
            .extend(components.iter().map(|c| dx::Capture {
                stream: stream as u32,
                source: c.source,
                buffer: c.slot,
                offset: c.offset * 4,
            }));
        for (stride, words) in captured.strides.iter_mut().zip(plan.strides) {
            *stride += words * 4;
        }
    }
    if (captured.streams.mask != 1 || raster != 0) && !features.streams {
        return Err(unsupported("multiple output streams", INVALID));
    }
    Ok(Some(captured))
}

/// Each D3D stream's plan.
fn plans(g: &ThufurGeometryDraw) -> [&thufur_svga::stream::Plan; 4] {
    let [first, second, third] = &g.additional_streams;
    [&g.stream_plan, first, second, third]
}

impl Vulkan {
    /// The targets draw `g` captures into, from the cursor it names.
    pub(super) fn capture_targets(
        &self,
        g: &ThufurGeometryDraw,
        captured: &Captured,
    ) -> Result<Targets, i32> {
        let cursor = g.stream as usize;
        let plans = plans(g);
        let mut targets = Vec::new();
        for slot in 0..4 {
            let Some(stream) = plans.iter().position(|plan| plan.targets & 1 << slot != 0) else {
                continue;
            };
            let captures = self.captures.borrow();
            let bound = captures
                .cursors
                .get(&cursor)
                .filter(|c| c.targets.mask & 1 << slot != 0)
                .map(|c| (c.buffers[slot as usize], c.targets.lengths[slot as usize]));
            drop(captures);
            let Some((handle, length)) = bound else {
                return Err(unsupported("stream output to unbound targets", INVALID));
            };
            let (buffer, offset) = self.buffer_start(handle).ok_or(INVALID)?;
            targets.push(Target {
                slot,
                stream: stream as u32,
                buffer,
                offset,
                length: u64::from(length),
                counter: self.counter(handle)?,
            });
        }
        let queries = self.capture_queries(cursor, captured.streams.mask)?;
        Ok(Targets { targets, queries })
    }

    /// The queries of a capturing draw under `cursor`, one for each of
    /// `streams`, which `reserve_queries` made room for.
    fn capture_queries(&self, cursor: usize, streams: u32) -> Result<Vec<(u32, Query)>, i32> {
        let captures = &mut *self.captures.borrow_mut();
        let pool = match &mut captures.pool {
            Some(pool) => pool,
            none => none.insert(
                Pool::new(
                    self.device(),
                    vk::QueryType::TRANSFORM_FEEDBACK_STREAM_EXT,
                    vk::QueryPipelineStatisticFlags::empty(),
                    QUERIES,
                )
                .map_err(error)?,
            ),
        };
        Ok((0..4)
            .filter(|s| streams & 1 << s != 0)
            .map(|s| (s, pool.push((cursor, s))))
            .collect())
    }

    /// Starts capturing into the targets, from their counters.
    pub(super) fn capture_begin(
        &self,
        commands: vk::CommandBuffer,
        capture: &Targets,
        active: Streams,
    ) {
        let Some(xfb) = &self.context.transform_feedback else {
            return;
        };
        let (counters, counter_offsets) = capture.counters(active.mask);
        // One bind covers every slot up to the last that captures, since
        // begin's counters may not outnumber the buffers it bound; a slot
        // between them takes the first target, which no output writes.
        let Some(first) = capture.targets.first() else {
            return;
        };
        let mut buffers = vec![first.buffer; counters.len()];
        let mut offsets = vec![first.offset; counters.len()];
        let mut lengths = vec![first.length; counters.len()];
        for target in &capture.targets {
            let slot = target.slot as usize;
            (buffers[slot], offsets[slot], lengths[slot]) =
                (target.buffer, target.offset, target.length);
        }
        // SAFETY: The buffer is recording inside rendering; each target
        // holds its length's bytes.
        unsafe {
            (xfb.fp().cmd_bind_transform_feedback_buffers_ext)(
                commands,
                0,
                buffers.len() as u32,
                buffers.as_ptr(),
                offsets.as_ptr(),
                lengths.as_ptr(),
            );
        }
        // SAFETY: As above; null counters start at zero.
        unsafe {
            (xfb.fp().cmd_begin_transform_feedback_ext)(
                commands,
                0,
                counters.len() as u32,
                counters.as_ptr(),
                counter_offsets.as_ptr(),
            );
        }
        for ((pool, index), stream) in capture.queries(active) {
            // SAFETY: As above; the query was reset.
            unsafe {
                (xfb.fp().cmd_begin_query_indexed_ext)(
                    commands,
                    pool,
                    index,
                    vk::QueryControlFlags::empty(),
                    stream,
                );
            }
        }
    }

    /// Ends capturing, saving each target's filled bytes in its counter.
    pub(super) fn capture_end(
        &self,
        commands: vk::CommandBuffer,
        capture: &Targets,
        active: Streams,
    ) {
        let Some(xfb) = &self.context.transform_feedback else {
            return;
        };
        let (counters, offsets) = capture.counters(active.mask);
        for ((pool, index), stream) in capture.queries(active) {
            // SAFETY: The query began in this rendering.
            unsafe { (xfb.fp().cmd_end_query_indexed_ext)(commands, pool, index, stream) };
        }
        // SAFETY: The capture began in this rendering.
        unsafe {
            (xfb.fp().cmd_end_transform_feedback_ext)(
                commands,
                0,
                counters.len() as u32,
                counters.as_ptr(),
                offsets.as_ptr(),
            );
        }
    }

    /// A cursor's counts and the filled bytes of the buffers bound to it,
    /// after the work recorded so far.
    pub(super) fn cursor_state(&self, cursor: Handle) -> Option<StreamState> {
        self.flush();
        let captures = self.captures.borrow();
        let c = captures
            .cursors
            .get(&(cursor as usize))
            .filter(|c| !c.failed)?;
        let (mask, buffers) = (c.targets.mask, c.buffers);
        let mut state = StreamState::default();
        state.set_counts(c.counts);
        drop(captures);
        for slot in (0..4).filter(|slot| mask & 1 << slot != 0) {
            state.cursor[slot] = Stream::fill(self, buffers[slot])?;
        }
        Some(state)
    }

    pub(super) fn cursor(&self, state: &StreamState) -> Option<Handle> {
        let mut captures = self.captures.borrow_mut();
        captures.last += 1;
        let handle = captures.last;
        captures.cursors.insert(
            handle,
            Cursor {
                targets: ThufurStreamTargets::new_zeroed(),
                buffers: [std::ptr::null_mut(); 4],
                counts: state.counts(),
                failed: false,
            },
        );
        Some(handle as Handle)
    }

    pub(super) fn release_cursor(&self, cursor: Handle) {
        self.captures
            .borrow_mut()
            .cursors
            .remove(&(cursor as usize));
    }

    /// Binds `buffers` to a cursor, each starting at its target's offset
    /// or, for an append, at its filled bytes.
    pub(super) fn bind_cursor(
        &self,
        cursor: Handle,
        targets: &ThufurStreamTargets,
        buffers: &[Handle],
    ) -> bool {
        if targets.mask > 15
            || !self
                .captures
                .borrow()
                .cursors
                .contains_key(&(cursor as usize))
        {
            return false;
        }
        for slot in (0..4).filter(|slot| targets.mask & 1 << slot != 0) {
            let (length, offset) = (targets.lengths[slot], targets.offsets[slot]);
            let size = buffers
                .get(slot)
                .and_then(|&buffer| self.native_buffer(buffer))
                .map(|(_, size)| size);
            if size.is_none_or(|size| u64::from(length) > size)
                || (offset != u32::MAX && offset > length)
            {
                return false;
            }
            if offset != u32::MAX && !self.restore_fill(buffers[slot], offset.into()) {
                return false;
            }
        }
        let mut captures = self.captures.borrow_mut();
        let c = captures.cursors.get_mut(&(cursor as usize)).unwrap();
        c.targets = *targets;
        c.buffers.copy_from_slice(&buffers[..4]);
        true
    }
}

/// A counter for a native buffer's filled bytes, starting at `filled`.
pub(super) fn counter(context: &super::Context, filled: u64) -> Result<Staging, vk::Result> {
    let usage = vk::BufferUsageFlags::TRANSFORM_FEEDBACK_COUNTER_BUFFER_EXT
        | vk::BufferUsageFlags::INDIRECT_BUFFER
        | vk::BufferUsageFlags::TRANSFER_DST;
    let mut counter = Staging::with_usage(context, 4, usage)?;
    counter
        .bytes_mut()
        .copy_from_slice(&(filled.min(u32::MAX.into()) as u32).to_le_bytes());
    Ok(counter)
}
