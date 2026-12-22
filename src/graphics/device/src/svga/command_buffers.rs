//! Command buffers: SVGA3 submissions through the command registers and
//! the extension's descriptors, queued per engine, decoded through the
//! FIFO decoder or the paging engine, and retired in order once the GPU
//! completes them.
use crate::{
    Waker,
    backend::Handle,
    base::*,
    extension::{Blit, COPY, ENGINES, Paging, RENDER},
};
use std::{
    collections::VecDeque,
    ffi::{CStr, c_void},
    mem, ptr,
    sync::atomic::Ordering,
};
use thufur_driver_protocol::{Descriptor, registers as ext};

/// Completion statuses the guest reads.
const COMPLETED: u32 = 1;
const QUEUE_FULL: u32 = 2;
const COMMAND_ERROR: u32 = 3;
const HEADER_ERROR: u32 = 4;
const PREEMPTED: u32 = 5;
/// Header flags.
const NO_IRQ: u32 = 1;
const DX_CONTEXT: u32 = 2;
/// The context of device commands.
const DEVICE_CONTEXT: u32 = 0x3f;
const MAX_BYTES: u32 = 512 << 10;
const MAX_QUEUED: usize = 32;
/// Where a buffer's commands go in the FIFO staging the decoder reads.
pub(super) const START: u32 = 0x48c;

/// Work a buffer runs once its GPU work retires, told whether it failed.
type Action = dyn FnOnce(&mut State, bool) -> bool;

/// What a buffer publishes once its GPU work retires.
enum Fence {
    /// A FIFO fence (no bytes) or a guest memory write of `bytes` bytes.
    Value {
        address: u64,
        value: u64,
        bytes: u32,
    },
    /// An action, with whether the work failed; false fails the buffer.
    Action(Box<Action>),
}

pub struct CommandBuffer {
    ticket: u64,
    address: u64,
    id: u64,
    flags: u32,
    context: u32,
    dx_context: u32,
    offset: u32,
    status: u32,
    error: u32,
    reason: &'static CStr,
    /// The backend's sealed submission.
    token: Handle,
    fences: Vec<Fence>,
    /// Surfaces whose mipmaps the extension's paging reads.
    mips: Vec<u32>,
    started: bool,
    decoded: bool,
    extension: bool,
    aborted: bool,
    /// A preemption passed over the buffer: its driver replays it.
    replayed: bool,
    began: bool,
    /// How many of its pipeline marks its scan prepared, once it has.
    prepared: Option<u32>,
    /// The marks it has run.
    marks: u32,
    /// The draws or dispatches of its current indirect command that ran
    /// before one had to wait.
    pub indirect: u32,
    /// The shader translations it waits for before it starts, once scanned.
    translations: Option<Vec<(u32, Vec<u8>)>>,
    writes_published: bool,
    fault: u32,
    engine: usize,
    paging: Paging,
    blit: Blit,
    descriptor: Descriptor,
    data: Vec<u8>,
}

impl CommandBuffer {
    fn new(ticket: u64) -> Self {
        Self {
            ticket,
            address: 0,
            id: 0,
            flags: 0,
            context: 0,
            dx_context: 0,
            offset: 0,
            status: 0,
            error: 0,
            reason: c"",
            token: ptr::null_mut(),
            fences: Vec::new(),
            mips: Vec::new(),
            started: false,
            decoded: false,
            extension: false,
            aborted: false,
            replayed: false,
            began: false,
            prepared: None,
            marks: 0,
            indirect: 0,
            translations: None,
            writes_published: false,
            fault: 0,
            engine: RENDER,
            paging: Paging::default(),
            blit: Blit::default(),
            descriptor: Descriptor::default(),
            data: Vec::new(),
        }
    }
}

/// An engine's buffers in submission order, the one decoding, and the
/// backend's completion timeline.
pub struct Node {
    queue: VecDeque<CommandBuffer>,
    decoding: Option<u64>,
    pub completion: Handle,
    pub readback_active: bool,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            decoding: None,
            completion: ptr::null_mut(),
            readback_active: false,
        }
    }
}

impl Node {
    fn find(&self, ticket: u64) -> Option<&CommandBuffer> {
        self.queue.iter().find(|cb| cb.ticket == ticket)
    }

    fn find_mut(&mut self, ticket: u64) -> Option<&mut CommandBuffer> {
        self.queue.iter_mut().find(|cb| cb.ticket == ticket)
    }

    fn leads(&self, ticket: u64) -> bool {
        self.queue.front().is_some_and(|cb| cb.ticket == ticket)
    }

    pub fn decoding(&self) -> Option<&CommandBuffer> {
        self.decoding.and_then(|ticket| self.find(ticket))
    }

    /// Whether a buffer is decoding with a completion timeline, so work can
    /// wait for the GPU asynchronously.
    pub fn asynchronous(&self) -> bool {
        self.decoding.is_some() && !self.completion.is_null()
    }
}

#[derive(Default)]
pub struct Commands {
    pub nodes: [Node; ENGINES],
    /// The buffer running on the device thread, by engine and ticket.
    current: Option<(usize, u64)>,
    tickets: u64,
}

struct Done {
    status: u32,
    error: u32,
    reason: &'static CStr,
}

impl Default for Done {
    fn default() -> Self {
        Self {
            status: COMPLETED,
            error: 0,
            reason: c"command rejected by the graphics decoder/backend",
        }
    }
}

impl Done {
    fn failed(reason: &'static CStr) -> Self {
        Self {
            status: COMMAND_ERROR,
            reason,
            ..Self::default()
        }
    }
}

/// Wakes the decoder, from a backend's thread, without the device lock:
/// `data` is the waker `State::wake_data` lends.
pub extern "C" fn command_buffer_wake(data: *mut c_void) {
    // SAFETY: Null or the device's waker, which outlives the backend's work.
    if let Some(waker) = unsafe { data.cast::<Waker>().as_ref() } {
        waker.wake();
    }
}

mod engines;

impl State {
    /// The data backends pass `command_buffer_wake` when their work is done.
    pub fn wake_data(&self) -> *mut c_void {
        self.command_waker
            .as_deref()
            .map_or(ptr::null_mut(), |waker| {
                ptr::from_ref(waker).cast_mut().cast()
            })
    }

    /// Runs the decoder at `deadline`, only moving it earlier when `earlier`.
    fn command_wake_at(&self, deadline: i64, earlier: bool) {
        if let Some(timer) = &self.command_timer {
            timer.arm(deadline, earlier);
        }
    }

    pub fn commands(&self) -> &Commands {
        self.commands
            .as_deref()
            .expect("the device's command queues")
    }

    pub fn commands_mut(&mut self) -> &mut Commands {
        self.commands
            .as_deref_mut()
            .expect("the device's command queues")
    }

    fn cb(&self, node: usize, ticket: u64) -> &CommandBuffer {
        self.commands().nodes[node]
            .find(ticket)
            .expect("a queued buffer")
    }

    fn cb_mut(&mut self, node: usize, ticket: u64) -> &mut CommandBuffer {
        self.commands_mut().nodes[node]
            .find_mut(ticket)
            .expect("a queued buffer")
    }

    pub fn command_context(&self) -> Option<u32> {
        Some(self.current()?.descriptor.context)
    }

    /// The buffer running on the device thread.
    fn current(&self) -> Option<&CommandBuffer> {
        let (node, ticket) = self.commands().current?;
        self.commands().nodes[node].find(ticket)
    }

    fn current_mut(&mut self) -> Option<&mut CommandBuffer> {
        let (node, ticket) = self.commands().current?;
        self.commands_mut().nodes[node].find_mut(ticket)
    }

    pub fn decoding_serial(&self) -> Option<u64> {
        let cb = self.commands().nodes[RENDER].decoding()?;
        Some(cb.descriptor.serial)
    }

    pub fn decoding_mut(&mut self) -> Option<&mut CommandBuffer> {
        let node = &mut self.commands_mut().nodes[RENDER];
        let ticket = node.decoding?;
        node.find_mut(ticket)
    }

    pub fn commands_queued(&self, node: usize) -> usize {
        self.commands().nodes[node].queue.len()
    }

    /// Whether the extension's copy engine runs the current buffer.
    pub fn command_copy(&self) -> bool {
        self.current()
            .is_some_and(|cb| cb.extension && cb.engine == COPY)
    }

    /// The current submission touched memory it may not.
    pub fn command_memory_fault(&mut self) {
        if let Some(cb) = self.current_mut().filter(|cb| cb.extension) {
            cb.fault = ext::FAULT_MEMORY;
        }
    }

    /// A surface's content changed. Resident inputs can be read by later
    /// transfers while an earlier completed primary flips: only content
    /// changes order the display after the writer.
    pub fn command_surface_write(&mut self, slot: u32) {
        assert!(slot < self.surface_capacity());
        self.command_surface_use(slot);
        self.surface_mut(slot).dirty = true;
        self.dx_sampling_invalidate(slot);
        let active = self.command_active;
        let surface = *self.surface(slot);
        let writer = self
            .decoding_mut()
            .filter(|cb| active && cb.extension)
            .map(|cb| {
                let serial = cb.descriptor.serial;
                if surface.cache && surface.autogen_filter != 0 && surface.display_writer != serial
                {
                    cb.mips.push(slot);
                }
                serial
            });
        if let Some(serial) = writer {
            self.surface_mut(slot).display_writer = serial;
        }
        if let Some(mob) = self.resident_surface_mob(surface.guest_id) {
            self.mob_dirty(mob);
        }
    }

    /// The current render submission reads or writes a surface.
    pub fn command_surface_use(&mut self, slot: u32) {
        let user = self
            .current()
            .filter(|cb| cb.extension && cb.engine == RENDER)
            .map(|cb| cb.descriptor.serial);
        if let Some(serial) = user.filter(|_| self.readback_source == Readback::None) {
            self.surface_mut(slot).render_user = serial;
        }
    }

    /// Whether no started render submission has this serial.
    pub fn serial_ready(&self, serial: u64) -> bool {
        serial == 0
            || !self.commands().nodes[RENDER]
                .queue
                .iter()
                .any(|cb| cb.extension && cb.started && cb.descriptor.serial == serial)
    }

    /// Whether the submission that last wrote a surface for display retired.
    pub fn command_surface_ready(&self, slot: u32) -> bool {
        self.serial_ready(self.surface(slot).display_writer)
    }

    /// Whether the last render submission that used a surface retired.
    pub fn command_surface_idle(&self, slot: u32) -> bool {
        self.serial_ready(self.surface(slot).render_user)
    }

    fn append_fence(&mut self, fence: Fence) -> bool {
        let node = &mut self.commands_mut().nodes[RENDER];
        if node.completion.is_null() {
            return false;
        }
        let Some(ticket) = node.decoding else {
            return false;
        };
        node.find_mut(ticket)
            .expect("the decoding buffer")
            .fences
            .push(fence);
        true
    }

    /// Runs `action` once the work the running command queued finished on
    /// the GPU, with whether it failed; false when nothing could be queued.
    pub fn command_defer(
        &mut self,
        action: impl FnOnce(&mut State, bool) -> bool + 'static,
    ) -> bool {
        self.append_fence(Fence::Action(Box::new(action)))
    }

    /// Writes `bytes` bytes of `value` to guest memory, or publishes a FIFO
    /// fence without bytes, once the running command's work completes.
    pub fn command_fence(&mut self, address: u64, value: u64, bytes: u32) -> bool {
        self.append_fence(Fence::Value {
            address,
            value,
            bytes,
        })
    }

    fn command_release(&mut self, mut cb: CommandBuffer) {
        self.blit_clear(&mut cb.blit);
        if !cb.token.is_null() {
            self.completion().release(cb.token);
        }
    }

    /// Publishes a buffer's fences: the actions run, and values publish
    /// unless the work failed.
    fn publish_fences(&mut self, fences: Vec<Fence>, mut failed: bool) -> bool {
        for fence in fences {
            match fence {
                Fence::Action(action) => failed |= !action(self, failed),
                Fence::Value { .. } if failed => {}
                Fence::Value {
                    value, bytes: 0, ..
                } => self.fifo_publish_fence(value as u32),
                Fence::Value {
                    address,
                    value,
                    bytes,
                } => {
                    failed |= !self.dma_write(address, &value.to_le_bytes()[..bytes as usize]);
                }
            }
        }
        !failed
    }

    /// Publishes the decoding buffer's fences once the GPU caught up: zero
    /// published, positive pending, negative failed.
    pub fn command_publish(&mut self) -> Status {
        let node = &self.commands().nodes[RENDER];
        let Some(ticket) = node.decoding.filter(|_| !node.completion.is_null()) else {
            return Status::Done;
        };
        let mut status = self.fifo_fence();
        if status == Status::Done && !self.commands().nodes[RENDER].leads(ticket) {
            status = Status::Pending;
        }
        self.command_waiting = status == Status::Pending;
        if status != Status::Done {
            return status;
        }
        let fences = mem::take(&mut self.cb_mut(RENDER, ticket).fences);
        if self.publish_fences(fences, false) {
            Status::Done
        } else {
            Status::Failed(-1)
        }
    }

    /// Whether a command must first publish the work before it: done runs
    /// it, pending waits. Observation commands still
    /// synchronize their own work, and CPU transfers wait while GPU input
    /// reads or stream-output writes are pending, even in a buffer's first
    /// packet, so their later stream sync never waits for the GPU under the
    /// device lock. Draws and state changes keep decoding behind the GPU.
    pub fn command_observe(&mut self, command: u32) -> Status {
        let node = &self.commands().nodes[RENDER];
        let Some(cb) = node.decoding().filter(|_| !node.completion.is_null()) else {
            return Status::Done;
        };
        if node.leads(cb.ticket) && cb.fences.is_empty() && !self.stream_pending {
            return Status::Done;
        }
        // Validated guest-backed uploads decide whether their buffer is in
        // use.
        if cb.extension
            && matches!(
                command,
                SVGA_3D_CMD_UPDATE_GB_SURFACE | SVGA_3D_CMD_UPDATE_GB_IMAGE
            )
        {
            return Status::Done;
        }
        // PRESENT_BLT waits by itself, and only when it copies rows. A screen
        // target's update orders its own read of the image behind the GPU
        // work before it.
        let observes = match command {
            SVGA_CMD_UPDATE
            | SVGA_CMD_UPDATE_VERBOSE
            | SVGA_CMD_BLIT_GMRFB_TO_SCREEN
            | SVGA_CMD_BLIT_SCREEN_TO_GMRFB
            | SVGA_3D_CMD_SURFACE_DMA
            | SVGA_3D_CMD_PRESENT
            | SVGA_3D_CMD_PRESENT_READBACK
            | SVGA_3D_CMD_BLIT_SURFACE_TO_SCREEN
            | SVGA_3D_CMD_SCREEN_DMA
            | SVGA_3D_CMD_END_QUERY
            | SVGA_3D_CMD_WAIT_FOR_QUERY
            | SVGA_3D_CMD_READBACK_OTABLE
            | SVGA_3D_CMD_READBACK_GB_IMAGE
            | SVGA_3D_CMD_READBACK_GB_SURFACE
            | SVGA_3D_CMD_READBACK_GB_CONTEXT
            | SVGA_3D_CMD_END_GB_QUERY
            | SVGA_3D_CMD_WAIT_FOR_GB_QUERY
            | SVGA_3D_CMD_UPDATE_GB_SCREENTARGET_MOVE
            | SVGA_3D_CMD_READBACK_GB_IMAGE_PARTIAL
            | SVGA_3D_CMD_GB_SCREEN_DMA
            | SVGA_3D_CMD_DX_READBACK_CONTEXT
            | SVGA_3D_CMD_DX_READBACK_SUBRESOURCE
            | SVGA_3D_CMD_DX_READBACK_COTABLE
            | SVGA_3D_CMD_DX_SURFACE_COPY_AND_READBACK
            | SVGA_3D_CMD_SCREEN_COPY
            | SVGA_3D_CMD_DX_TRANSFER_TO_BUFFER
            | SVGA_3D_CMD_DX_PRED_STAGING_COPY
            | SVGA_3D_CMD_DX_STAGING_COPY
            | SVGA_3D_CMD_DX_PRED_STAGING_COPY_REGION
            | SVGA_3D_CMD_DX_PRED_STAGING_CONVERT_REGION
            | SVGA_3D_CMD_DX_PRED_STAGING_CONVERT
            | SVGA_3D_CMD_DX_STAGING_BUFFER_COPY => true,
            SVGA_3D_CMD_UPDATE_GB_IMAGE
            | SVGA_3D_CMD_UPDATE_GB_SURFACE
            | SVGA_3D_CMD_DX_UPDATE_SUBRESOURCE
            | SVGA_3D_CMD_DX_BUFFER_COPY
            | SVGA_3D_CMD_INTRA_SURFACE_COPY
            | SVGA_3D_CMD_WHOLE_SURFACE_COPY => self.stream_pending,
            _ => false,
        };
        if observes {
            self.command_publish()
        } else {
            Status::Done
        }
    }

    /// A private command of an extension submission: a fault, zero, or
    /// `u32::MAX` to wait.
    pub fn command_private(&mut self, command: u32, data: &[u8]) -> u32 {
        let Some(cb) = self.decoding_mut().filter(|cb| cb.extension) else {
            return ext::FAULT_COMMAND;
        };
        let flags = cb.descriptor.flags;
        if command < ext::USER_COMMAND_BASE && flags & ext::FLAG_KERNEL == 0 {
            return ext::FAULT_COMMAND;
        }
        let words = |data: &[u8]| -> Vec<u32> {
            data.as_chunks::<4>()
                .0
                .iter()
                .map(|word| u32::from_le_bytes(*word))
                .collect()
        };
        let clear_bytes = (ext::CLEAR_HEADER_WORDS + ext::CLEAR_RECTS * 4) * 4;
        let fault = match command {
            ext::PIPELINE_NEEDED => {
                let prepared = cb.marks < cb.prepared.unwrap_or(0);
                let fault = self.pipeline_needed(data, prepared);
                if fault == 0
                    && let Some(cb) = self.decoding_mut()
                {
                    cb.marks += 1;
                }
                fault
            }
            ext::SURFACE_PLACE if data.len() == 4 => {
                if self.gb_surface_mark_placed(words(data)[0]) {
                    0
                } else {
                    ext::FAULT_COMMAND
                }
            }
            ext::SET_PIPELINE if data.len() == 4 => {
                if self.set_pipeline(words(data)[0]) {
                    0
                } else {
                    ext::FAULT_COMMAND
                }
            }
            ext::CLEAR_VIEW if data.len() <= clear_bytes => {
                let result = self.dx_clear_view(&words(data));
                if self.command_waiting {
                    return u32::MAX;
                }
                match result {
                    Ok(()) => 0,
                    Err(reason) => {
                        let fault = self.decoding_mut().map_or(0, |cb| cb.fault);
                        self.command_error(command, data.len() as u32, reason);
                        if fault != 0 {
                            fault
                        } else {
                            ext::FAULT_COMMAND
                        }
                    }
                }
            }
            // Its marks were prepared before the batch started.
            ext::PIPELINE_SCAN => 0,
            ext::PRESENT_BLT if flags & ext::FLAG_PRESENT != 0 => {
                let mut blit =
                    mem::take(&mut self.decoding_mut().expect("the decoding buffer").blit);
                let fault = self.extension_blt(data, &mut blit);
                self.decoding_mut().expect("the decoding buffer").blit = blit;
                fault
            }
            ext::D12_VIEW..=ext::D12_STREAM | ext::D12_DYNAMIC => {
                match self.d3d12_command(command, &words(data)) {
                    Ok(()) => 0,
                    Err(reason) => {
                        self.command_error(command, data.len() as u32, reason);
                        ext::FAULT_COMMAND
                    }
                }
            }
            ext::OBJECT_OWNER | ext::OBJECT_GRANT => self.extension_object_command(command, data),
            _ => ext::FAULT_COMMAND,
        };
        if fault != u32::MAX
            && let Some(cb) = self.decoding_mut()
        {
            cb.fault = fault;
        }
        fault
    }

    /// Whether the running submission may use the device's global state:
    /// without the extension, or as the kernel.
    pub fn command_privileged(&self) -> bool {
        !self.extension_enabled()
            || self
                .current()
                .is_some_and(|cb| cb.extension && cb.descriptor.flags & ext::FLAG_KERNEL != 0)
    }

    /// Whether the running submission may use traditional context `cid`:
    /// the kernel may use any, a user submission only its own context.
    pub fn command_owns_context(&self, cid: u32) -> bool {
        self.command_privileged() || !self.command_active || self.command_context() == Some(cid)
    }

    pub fn command_process(&self) -> Option<u32> {
        if !self.command_active || self.command_privileged() {
            return None;
        }
        let context = self.current()?.descriptor.context;
        Some(self.ext().contexts[context as usize].process)
    }

    /// Writes a legacy buffer's completion and raises its interrupt.
    fn complete(&mut self, address: u64, flags: u32, status: u32, error: u32, reason: &CStr) {
        let mut failed = matches!(status, COMMAND_ERROR | HEADER_ERROR);
        if failed {
            self.stat_errors += 1;
            trace_vmware_3d_command_error(0, error, reason);
        }
        let mut completion = [0; 8];
        completion[..4].copy_from_slice(&status.to_le_bytes());
        completion[4..].copy_from_slice(&error.to_le_bytes());
        if !self.dma_write(address, &completion) {
            self.stat_errors += 1;
            failed = true;
        }
        let quiet = flags & NO_IRQ != 0 || matches!(status, QUEUE_FULL | PREEMPTED);
        let irq = if quiet {
            0
        } else {
            SVGA_IRQFLAG_COMMAND_BUFFER
        };
        self.raise_irq(irq | if failed { SVGA_IRQFLAG_ERROR } else { 0 });
    }

    fn command_trace(&self, operation: &CStr, cb: &CommandBuffer) {
        if cb.extension && tracing_vmware_ext_submission() {
            let first = cb
                .data
                .first_chunk::<4>()
                .map_or(0, |word| u32::from_le_bytes(*word));
            let offset = if cb.decoded { cb.error } else { cb.offset };
            let d = &cb.descriptor;
            trace_vmware_ext_submission(
                operation,
                trace_clock(),
                cb.engine as u32,
                d.serial,
                d.context,
                d.flags,
                first,
                offset,
                cb.status,
                cb.fault,
            );
        }
    }

    fn trace_ticket(&self, operation: &CStr, node: usize, ticket: u64) {
        self.command_trace(operation, self.cb(node, ticket));
    }

    /// Marks what a retired copy-engine paging buffer wrote, once.
    fn publish_writes(&mut self, cb: &mut CommandBuffer) {
        if cb.extension && cb.engine == COPY && !cb.writes_published {
            if !self.extension_paging_dirty(&cb.data) {
                (cb.status, cb.fault, cb.reason) = (
                    COMMAND_ERROR,
                    ext::FAULT_COMMAND,
                    c"invalid retired paging write ranges",
                );
            }
            cb.writes_published = true;
        }
    }

    /// Retires an engine's decoded buffers whose GPU work completed, in
    /// order.
    pub fn command_retire(&mut self, node: usize) {
        while let Some(cb) = self.commands().nodes[node]
            .queue
            .front()
            .filter(|cb| cb.decoded)
        {
            let result = if cb.token.is_null() {
                0
            } else {
                self.completion().poll(cb.token)
            };
            if result > 0 {
                break;
            }
            let mut cb = self.commands_mut().nodes[node]
                .queue
                .pop_front()
                .expect("the head");
            self.publish_writes(&mut cb);
            let fences = mem::take(&mut cb.fences);
            // Neither an aborted buffer nor one its driver replays reports.
            let silent = cb.aborted || cb.replayed;
            let published =
                silent || self.publish_fences(fences, result < 0 || cb.status != COMPLETED);
            if !silent && (result < 0 || cb.status == COMPLETED && !published) {
                (cb.status, cb.reason, cb.fault) = (
                    COMMAND_ERROR,
                    c"GPU completion or fence publication failed",
                    ext::FAULT_GPU,
                );
            }
            if cb.extension {
                let reason = match (cb.status, cb.fault) {
                    (COMPLETED, _) => 0,
                    (_, 0) => ext::FAULT_COMMAND,
                    (_, fault) => fault,
                };
                if !silent
                    && !self.extension_completion(node, &cb.descriptor, reason, cb.error, cb.reason)
                {
                    // The record ring is full: the buffer waits at the head.
                    self.commands_mut().nodes[node].queue.push_front(cb);
                    break;
                }
            } else {
                self.complete(cb.address, cb.flags, cb.status, cb.error, cb.reason);
            }
            let failed = !silent && cb.status != COMPLETED;
            self.command_trace(c"retire", &cb);
            self.command_release(cb);
            if failed && node == RENDER {
                self.recover();
            }
        }
    }

    pub fn command_buffer_run(&mut self) {
        self.extension_pump();
        self.copy_run();
        self.fifo_stage(true);
        self.render_run();
        self.fifo_stage(false);
        if self.cursor.unresolved {
            self.cursor_mob(self.cursor.mob);
        }
        self.extension_pump();
    }

    pub fn command_buffer_init(&mut self) {
        self.commands = Some(Box::default());
        if !self.svga3 && self.objects {
            self.staged_fifo = Some(super::fifo::StagedFifo::new());
        }
        let timer = self.timer_new(State::command_buffer_run);
        self.command_waker = Some(Box::new(timer.waker()));
        self.command_timer = Some(timer);
    }

    /// Decodes and retires every queued buffer.
    pub fn command_buffer_flush(&mut self) {
        while self.command_buffer_busy() {
            self.command_buffer_run();
        }
        if !self.paging_release() {
            self.stat_errors += 1;
            crate::report::error("Releasing a deferred paging realization failed", None);
        }
        if let Some(timer) = &self.command_timer {
            timer.cancel();
        }
    }

    pub fn command_buffer_busy(&self) -> bool {
        self.commands()
            .nodes
            .iter()
            .any(|node| !node.queue.is_empty())
    }

    /// Drops every queued buffer without completing it.
    pub fn command_buffer_clear(&mut self) {
        // A backend that failed to load never made the queues.
        if self.commands.is_none() {
            return;
        }
        self.commands_mut().current = None;
        if self.draw_pending || self.shader_pending != 0 {
            self.async_ops().discard();
        }
        self.ahead = None;
        self.residency_scope(false);
        for node in 0..ENGINES {
            let decoding = self.commands().nodes[node]
                .decoding()
                .filter(|cb| cb.began && !cb.decoded)
                .map(|cb| (cb.ticket, cb.offset));
            if let Some((ticket, offset)) = decoding {
                let completion = self.commands().nodes[node].completion;
                let mut token = ptr::null_mut();
                if !self
                    .completion()
                    .seal(completion, &mut token, None, ptr::null_mut())
                {
                    self.stat_errors += 1;
                    trace_vmware_3d_command_error(
                        0,
                        offset,
                        c"cannot seal host submission during reset",
                    );
                }
                self.cb_mut(node, ticket).token = token;
            }
        }
        for node in 0..ENGINES {
            let completion = mem::replace(
                &mut self.commands_mut().nodes[node].completion,
                ptr::null_mut(),
            );
            if !completion.is_null() {
                self.completion().destroy(completion);
            }
            while let Some(mut cb) = self.commands_mut().nodes[node].queue.pop_front() {
                self.publish_writes(&mut cb);
                self.command_trace(c"clear", &cb);
                self.command_release(cb);
            }
            let node = &mut self.commands_mut().nodes[node];
            (node.decoding, node.readback_active) = (None, false);
        }
        if let Some(timer) = &self.command_timer {
            timer.cancel();
        }
        (
            self.command_active,
            self.command_waiting,
            self.readback_active,
            self.draw_pending,
        ) = (false, false, false, false);
        self.shader_pending = 0;
    }

    fn ticket(&mut self) -> u64 {
        let commands = self.commands_mut();
        commands.tickets += 1;
        commands.tickets
    }

    /// Queues an extension descriptor's buffer, or its fault.
    pub fn command_enqueue(&mut self, node: usize, d: Descriptor, data: Vec<u8>, fault: u32) {
        let mut cb = CommandBuffer::new(self.ticket());
        (cb.extension, cb.engine, cb.descriptor, cb.fault) = (true, node, d, fault);
        (cb.dx_context, cb.flags) = (d.context, DX_CONTEXT);
        cb.data = if fault == 0 { data } else { Vec::new() };
        self.command_trace(c"enqueue", &cb);
        self.commands_mut().nodes[node].queue.push_back(cb);
        self.syncing = true;
        self.command_wake_at(self.now() + 1, true);
    }

    /// Whether a preemption must wait for an engine's head: it started and
    /// its driver does not replay it, or the backend works for the scan of
    /// its pipelines. A batch whose pipelines are only building has not
    /// started, so a preemption returns it to its driver.
    pub fn command_admitted(&self, node: usize) -> bool {
        self.commands().nodes[node]
            .queue
            .front()
            .is_some_and(|cb| cb.started && !cb.replayed || self.pipelines_working(cb.ticket))
    }

    /// Drops an engine's buffers that never started; a started head a
    /// preemption need not wait for stays, to finish unreported.
    pub fn command_preempt(&mut self, node: usize) {
        let queue = mem::take(&mut self.commands_mut().nodes[node].queue);
        let (mut started, preempted): (VecDeque<_>, VecDeque<_>) =
            queue.into_iter().partition(|cb| cb.started);
        if let Some(head) = started.front_mut().filter(|cb| !cb.decoded) {
            head.replayed = true;
        }
        self.commands_mut().nodes[node].queue = started;
        for cb in preempted {
            self.pipelines_dropped(cb.ticket);
            self.command_trace(c"preempt", &cb);
            self.command_release(cb);
        }
    }

    /// Aborts an engine's extension buffers, of one context or all: queued
    /// ones go, and started ones retire without publishing. The serial the
    /// abort reaches.
    pub fn command_abort(&mut self, node: usize, context: u32) -> u64 {
        let mut serial = self.ext().nodes[node].completed;
        let queue = mem::take(&mut self.commands_mut().nodes[node].queue);
        let mut kept = VecDeque::with_capacity(queue.len());
        for mut cb in queue {
            if !cb.extension || context != u32::MAX && cb.descriptor.context != context {
                kept.push_back(cb);
            } else if !cb.started {
                self.pipelines_dropped(cb.ticket);
                self.command_trace(c"abort", &cb);
                self.command_release(cb);
            } else {
                // A worker may still own the buffer: the next decoder turn
                // joins it once its result is ready, then seals it without
                // publishing a readback. Reset never waits for gated GPU
                // work.
                (serial, cb.aborted) = (cb.descriptor.serial, true);
                self.command_trace(c"abort", &cb);
                kept.push_back(cb);
            }
        }
        self.commands_mut().nodes[node].queue = kept;
        self.command_wake_at(self.now() + 1, true);
        serial
    }

    /// A device-context command: START_STOP of a context, or PREEMPT of its
    /// queued buffers.
    fn device_command(&mut self, data: &[u8]) -> bool {
        let words: Vec<u32> = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        match words[..] {
            [0] => true,
            [1, enable @ (0 | 1), context @ (0 | 1)] => {
                if enable == 0 {
                    self.command_buffer_flush();
                }
                self.command_contexts =
                    (self.command_contexts & !(1 << context)) | (enable << context);
                true
            }
            // PREEMPT takes (context, ignoreIDZero), unlike START_STOP.
            [2, context @ (0 | 1), skip_zero @ (0 | 1)] => {
                let queue = mem::take(&mut self.commands_mut().nodes[RENDER].queue);
                let mut kept = VecDeque::with_capacity(queue.len());
                for cb in queue {
                    if !cb.started && cb.context == context && !(skip_zero != 0 && cb.id == 0) {
                        self.complete(cb.address, cb.flags, PREEMPTED, 0, c"");
                        self.command_release(cb);
                    } else {
                        kept.push_back(cb);
                    }
                }
                self.commands_mut().nodes[RENDER].queue = kept;
                true
            }
            _ => false,
        }
    }

    /// A buffer the guest submits through COMMAND_LOW or CMD_PREPEND_LOW.
    pub fn command_buffer(&mut self, low: u32, high: u32, prepend: bool) {
        let mut cb = CommandBuffer::new(self.ticket());
        (cb.address, cb.context) = (u64::from(high) << 32 | u64::from(low & !0x3f), low & 0x3f);
        let payload = match self.command_header(&mut cb) {
            Ok(payload) => payload,
            Err(reason) => return self.complete(cb.address, cb.flags, HEADER_ERROR, 0, reason),
        };
        let queued = self.commands().nodes[RENDER]
            .queue
            .iter()
            .filter(|queued| queued.context == cb.context)
            .count();
        if queued == MAX_QUEUED {
            return self.complete(cb.address, cb.flags, QUEUE_FULL, 0, c"");
        }
        if !self.dma_read(payload, &mut cb.data) {
            return self.complete(
                cb.address,
                cb.flags,
                HEADER_ERROR,
                0,
                c"inaccessible command buffer payload",
            );
        }
        if cb.context == DEVICE_CONTEXT {
            let valid = self.device_command(&cb.data);
            let (status, error) = if valid {
                (COMPLETED, 0)
            } else {
                (COMMAND_ERROR, cb.offset)
            };
            return self.complete(
                cb.address,
                cb.flags,
                status,
                error,
                c"unsupported device context command",
            );
        }
        let queue = &mut self.commands_mut().nodes[RENDER].queue;
        if prepend {
            let at = queue
                .iter()
                .position(|queued| !queued.started)
                .unwrap_or(queue.len());
            queue.insert(at, cb);
        } else {
            queue.push_back(cb);
        }
        self.syncing = true;
        // Each buffer wakes the decoder: it may start while those before it
        // wait for the GPU.
        self.command_wake_at(self.now() + 1, true);
    }

    /// Reads and checks a buffer's header: the address of its payload, for
    /// which the buffer makes room.
    fn command_header(&mut self, cb: &mut CommandBuffer) -> Result<u64, &'static CStr> {
        if self.extension_enabled() {
            return Err(c"legacy submission while the Thufur extension owns node 0");
        }
        let invalid = c"invalid command buffer header";
        let mut header = [0; 64];
        if !self.dma_read(cb.address, &mut header) {
            return Err(invalid);
        }
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
        let wide = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
        (cb.id, cb.flags, cb.offset, cb.dx_context) = (wide(8), word(16), word(32), word(36));
        let (bytes, address) = (word(20), wide(24));
        let dx = cb.flags & DX_CONTEXT != 0;
        if cb.flags & !(NO_IRQ | DX_CONTEXT) != 0
            || !dx && cb.dx_context != 0
            || cb.context == DEVICE_CONTEXT && dx
            || bytes > MAX_BYTES
            || (bytes | cb.offset) & 3 != 0
            || cb.offset > bytes
            || address > u64::MAX - u64::from(bytes)
            || header[40..].iter().any(|&byte| byte != 0)
        {
            return Err(invalid);
        }
        if cb.context != DEVICE_CONTEXT
            && (cb.context >= 2 || self.command_contexts & (1 << cb.context) == 0 || !self.config)
        {
            return Err(invalid);
        }
        cb.data = vec![0; (bytes - cb.offset) as usize];
        Ok(address + u64::from(cb.offset))
    }
}
