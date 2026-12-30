use super::draw::primitive_vertices;
use crate::base::*;
use crate::guest::wire::*;
use std::ptr;
use thufur_driver_protocol::{
    pipeline::{Class, Needed, class},
    registers as ext,
};

const COMPUTE: u32 = 5;
const BUILDING: i32 = 4;

pub struct Ahead {
    ticket: u64,
    cid: u32,
    /// It follows a PIPELINE_SCAN payload, whose builds the driver waits for.
    sent: bool,
    at: usize,
    prepared: u32,
    state: DxState,
    slot: u32,
    context: Box<Context>,
}

pub(super) fn command(data: &[u8], at: usize) -> Option<(u32, &[u8])> {
    let word = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let (cmd, bytes) = (word(at)?, word(at + 4)? as usize);
    let framed = (SVGA_3D_CMD_BASE..SVGA_3D_CMD_FUTURE_MAX).contains(&cmd)
        || (ext::COMMAND_BASE..ext::COMMAND_LIMIT).contains(&cmd);
    (framed && bytes & 3 == 0)
        .then(|| data.get(at + 8..at + 8 + bytes))
        .flatten()
        .map(|payload| (cmd, payload))
}

fn scanned(data: &[u8]) -> (&[u8], bool) {
    match command(data, 0) {
        Some((ext::PIPELINE_SCAN, payload)) => (payload, true),
        _ => (data, false),
    }
}

fn marks(data: &[u8]) -> bool {
    let mut at = 0;
    while let Some((cmd, payload)) = command(data, at) {
        if cmd == ext::PIPELINE_NEEDED {
            return true;
        }
        at += 8 + payload.len();
    }
    false
}

impl State {
    fn prepare(&mut self, cid: u32, lease: &ThufurPipelineLease) -> R<i32> {
        let mut result = self.pipelines().begin(lease);
        let mut reason = Ok(());
        if result == 0 && lease.kind >= THUFUR_EXT_PIPELINE_DISPATCH {
            if self.draw_pending {
                result = self.draw_result.code();
                self.draw_pending = false;
                self.command_waiting = false;
            } else {
                let id = self.dx(cid).state.stages[COMPUTE as usize].shader;
                reason = self.dx_shader_set(cid, COMPUTE, id);
                if reason.is_ok() && !self.command_waiting {
                    let shader = self.sm5().and_then(|sm5| sm5.shader_plan(cid, id));
                    if let Some(shader) = shader.filter(|shader| shader.stage == COMPUTE) {
                        let wake = Some(
                            crate::svga::command_buffers::command_buffer_wake as extern "C" fn(_),
                        );
                        let data = self.wake_data();
                        result = self.pipelines().compute(shader.handle, wake, data);
                        if result > 0 {
                            self.draw_pending = true;
                            self.command_waiting = true;
                        }
                    } else {
                        reason = Err(c"pipeline compute shader is unavailable");
                    }
                }
            }
        } else if result == 0 {
            let vertices = primitive_vertices(self.dx(cid).state.topology);
            reason = self.dx_draw_command(SVGA_3D_CMD_DX_DRAW, &[vertices, 0]);
        }
        if !self.command_waiting {
            let finished = self.pipelines().end((reason.is_ok() && result == 0).into());
            if result == 0 {
                result = finished;
            }
        }
        reason.map(|()| result)
    }

    fn prepare_needed(&mut self, cid: u32, needed: Needed) -> R<i32> {
        let lease = ThufurPipelineLease {
            context: cid,
            slot: needed.slot,
            kind: needed.kind as u32,
        };
        self.pipeline_preparing = &lease;
        let outcome = self.prepare(cid, &lease);
        self.pipeline_preparing = ptr::null();
        outcome
    }

    pub fn pipelines_ahead(&mut self, ticket: u64, cid: u32, batch: &[u8]) -> Option<u32> {
        self.command_waiting = false;
        let (data, sent) = scanned(batch);
        if self
            .ahead
            .as_ref()
            .is_none_or(|ahead| ahead.ticket != ticket)
        {
            self.pipelines_restore();
            let slot = self.dx_slot(cid).filter(|_| self.dx_exists(cid));
            let Some(slot) = slot.filter(|_| marks(data)) else {
                return Some(0);
            };
            self.ahead = Some(Box::new(Ahead {
                ticket,
                cid,
                sent,
                at: 0,
                prepared: 0,
                state: self.dx(cid).state,
                slot,
                context: Box::new(*self.context(slot)),
            }));
        }
        // A preparation draws in a backend batch, which stays open while a
        // job waits, as the batch's own decoding keeps it.
        if !self.batch_active {
            let result = self.batch().begin();
            if result != 0 {
                self.batch_error(c"begin", result);
                self.pipelines_restore();
                return Some(0);
            }
            self.batch_active = true;
        }
        self.command_active = true;
        let scanned = self.residency_scope(true) && self.scan(data);
        self.command_active = false;
        if !self.command_waiting && scanned && !sent && self.pipelines().built() > 0 {
            self.command_waiting = true;
        }
        if !self.draw_pending && self.shader_pending == 0 {
            let result = self.async_batch().submit();
            self.batch_active = false;
            if result != 0 {
                self.batch_error(c"end", result);
            }
        }
        if self.command_waiting {
            return None;
        }
        let (prepared, at) = self
            .ahead
            .as_ref()
            .map_or((0, data.len()), |ahead| (ahead.prepared, ahead.at));
        let stopped = command(data, at).map_or(0, |(cmd, _)| cmd);
        trace_vmware_pipeline_scan(trace_clock(), cid, prepared, stopped);
        self.pipelines_restore();
        // A scan payload's marks are not the batch's.
        Some(if sent { 0 } else { prepared })
    }

    fn scan(&mut self, data: &[u8]) -> bool {
        let Some(&Ahead {
            cid, sent, mut at, ..
        }) = self.ahead.as_deref()
        else {
            return false;
        };
        while let Some((cmd, payload)) = command(data, at) {
            let ahead = match class(cmd) {
                Class::Stop => false,
                Class::Work
                    if matches!(cmd, SVGA_3D_CMD_DX_BEGIN_QUERY | SVGA_3D_CMD_DX_END_QUERY) =>
                {
                    if let Some(id) = payload.first_chunk::<4>() {
                        self.dx_query_scanned(cid, cmd, u32::from_le_bytes(*id));
                    }
                    true
                }
                Class::Work if cmd != ext::PIPELINE_NEEDED => true,
                Class::Work => {
                    let Some(needed) = Needed::decode(payload) else {
                        break;
                    };
                    // The compiler service builds one pipeline at a time, so
                    // a longer queue gains nothing, and a draw that waits for
                    // a pipeline outside it would wait for all of it.
                    // A driver waiting for a scan's builds waits for all of
                    // them anyway, so they all start.
                    if !sent && self.pipelines().built() >= BUILDING {
                        self.command_waiting = true;
                        return true;
                    }
                    let outcome = self.prepare_needed(cid, needed);
                    if self.command_waiting {
                        return true;
                    }
                    let prepared = matches!(outcome, Ok(0));
                    if let Some(ahead) = self.ahead.as_deref_mut() {
                        ahead.prepared += u32::from(prepared);
                    }
                    // A scan's marks stand alone: the batch prepares what
                    // one that failed needs where it stands.
                    prepared || sent
                }
                Class::State => {
                    let words: Vec<u32> = payload
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|word| u32::from_le_bytes(*word))
                        .collect();
                    // A D3D12 list's buffers are its context's, which the
                    // scan puts back.
                    let result = if cmd >= ext::COMMAND_BASE {
                        self.d3d12_command(cmd, &words)
                    } else {
                        self.dx_state_command(cmd, &words)
                    };
                    if self.command_waiting {
                        return true;
                    }
                    // A scan's states stand alone, so a later one binds
                    // anew what this one could not.
                    result.is_ok() || sent
                }
            };
            if !ahead {
                break;
            }
            at += 8 + payload.len();
            if let Some(ahead) = self.ahead.as_deref_mut() {
                ahead.at = at;
            }
            // A preemption waits only for the step under way, or the next
            // compile would hold it again.
            if !self.render_open() {
                self.command_waiting = true;
                return true;
            }
        }
        if let Some(ahead) = self.ahead.as_deref_mut() {
            ahead.at = data.len();
        }
        true
    }

    pub fn pipelines_building(&mut self) -> u32 {
        u32::try_from(self.pipelines().built()).unwrap_or(0)
    }

    pub fn pipelines_working(&self, ticket: u64) -> bool {
        self.ahead
            .as_deref()
            .is_some_and(|ahead| ahead.ticket == ticket)
            && (self.draw_pending || self.shader_pending != 0)
    }

    pub fn pipelines_dropped(&mut self, ticket: u64) {
        if self
            .ahead
            .as_deref()
            .is_some_and(|ahead| ahead.ticket == ticket)
        {
            self.pipelines_restore();
        }
    }

    pub fn pipelines_restore(&mut self) {
        let Some(ahead) = self.ahead.take() else {
            return;
        };
        self.pipelines().end(0);
        if self.dx_exists(ahead.cid) {
            let c = self.dx_mut(ahead.cid);
            c.state = ahead.state;
            c.invalidate_sampling();
            c.render = None;
            *self.context_mut(ahead.slot) = *ahead.context;
            if let Some(sm5) = self.sm5_mut() {
                sm5.clear_graphics(ahead.cid, 0);
            }
        }
    }

    /// Returns a fault, 0, or `u32::MAX` while preparation waits.
    pub fn pipeline_needed(&mut self, data: &[u8], prepared: bool) -> u32 {
        let Some(needed) = Needed::decode(data) else {
            return THUFUR_EXT_FAULT_COMMAND;
        };
        let cid = self.command_dx_context;
        if prepared {
            return 0;
        }
        if !self.dx_exists(cid) {
            return THUFUR_EXT_FAULT_CONTEXT;
        }
        // Its draws wait for what is still building, as unmarked draws do.
        let outcome = self.prepare_needed(cid, needed);
        if self.command_waiting {
            return u32::MAX;
        }
        let reason = match outcome {
            Ok(0) => return 0,
            Ok(_) => c"backend pipeline preparation failed",
            Err(reason) => reason,
        };
        self.command_error(ext::PIPELINE_NEEDED, data.len() as u32, reason);
        0
    }

    pub fn set_pipeline(&mut self, slot: u32) -> bool {
        let cid = self.command_dx_context;
        if !self.dx_exists(cid) || self.pipelines().select(cid, slot) != 0 {
            return false;
        }
        self.pipelines().select(u32::MAX, u32::MAX);
        self.dx_mut(cid).pipeline_slot = slot;
        true
    }
}
