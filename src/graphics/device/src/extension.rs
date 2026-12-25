//! The Thufur extension: the guest driver's submission nodes, GPU contexts,
//! address-space mappings, displays and object ownership over a shared
//! graphics segment.
mod cursor;
pub mod d3d12;
mod display;
pub mod interrupts;
mod memory;
mod objects;
mod paging;
mod present;
mod scanout;
mod state;

use crate::{TimerHandle, base::*};
use std::{
    ffi::{CStr, c_void},
    ptr,
};
use thufur_driver_protocol::{
    Descriptor, Record,
    context::{MAPPED_QUERY, MAPPED_SPACE_SHIFT},
    registers as ext,
};

pub use display::Display;
pub use objects::Object;
pub use paging::Paging;
pub use present::Blit;
pub use scanout::Pass;

pub const RENDER: usize = THUFUR_RENDER_ENGINE as usize;
pub const COPY: usize = THUFUR_COPY_ENGINE as usize;
pub const ENGINES: usize = THUFUR_ENGINE_COUNT as usize;
const CONTEXTS: usize = ext::MAX_CONTEXTS as usize;
const DISPLAYS: usize = ext::MAX_DISPLAYS as usize;

/// A node's transport: its submission ring, fence and fault records, and
/// the command registers the driver programs it through.
#[derive(Clone, Copy, Default)]
pub struct Node {
    pub result: u64,
    pub args: [u64; 4],
    pub ring_base: u64,
    pub fence_base: u64,
    pub record_base: u64,
    pub accepted: u64,
    pub completed: u64,
    pub ring_entries: u32,
    pub ring_head: u32,
    pub ring_tail: u32,
    pub record_entries: u32,
    pub record_head: u32,
    pub record_tail: u32,
    pub preempt_id: u32,
    pub preempt: bool,
}

impl Node {
    /// Records queued for the driver, and the ones submissions may take.
    fn reserved(&self, queued: usize) -> u32 {
        self.record_tail.wrapping_sub(self.record_head) + queued as u32
    }

    fn ring_entry(&self, index: u32) -> u64 {
        self.ring_base + u64::from(index & (self.ring_entries - 1)) * ext::DESCRIPTOR_BYTES as u64
    }
}

#[derive(Clone, Copy, Default)]
pub struct Context {
    /// The root page table of its address space.
    pub root: u64,
    pub space: u32,
    pub node: u32,
    /// The process that owns it.
    pub process: u32,
    pub defined: bool,
    pub stopped: bool,
}

/// A 64 KiB page of a GPU address space mapped to the segment.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Mapping {
    pub va: u64,
    pub offset: u64,
    pub space: u32,
    pub flags: u32,
}

pub struct Extension {
    pub bytes: u64,
    pub segment: *mut c_void,
    pub cpu: *mut u8,
    pub negotiated: bool,
    pub powered: bool,
    pub nodes: [Node; ENGINES],
    pub vsync_mask: u32,
    pub system_source: u32,
    /// What REG_PLACED_BYTES answers for. The driver asks again if a restore
    /// falls between its two accesses, and this reads as zero.
    pub placed_query: u64,
    /// The traditional capability REG_CAPABILITY answers.
    pub capability_query: u32,
    /// The SVGA3D format REG_FORMAT_FEATURES answers for.
    pub format_query: u32,
    pub display_loaded: bool,
    pub system_display: bool,
    pub cursor_result: u64,
    pub display_timer: Option<TimerHandle>,
    pub scanout_timer: Option<TimerHandle>,
    /// Residency IDs of the surfaces the displays scan out.
    pub display_pins: Vec<u32>,
    pub displays: [Display; DISPLAYS],
    pub passes: [Pass; DISPLAYS],
    pub contexts: [Context; CONTEXTS],
    /// Mappings by space, then VA.
    pub mappings: Vec<Mapping>,
    /// Ranges of the segment the GPU is still writing: first byte, end and
    /// the render submission whose retirement says the bytes are there.
    pub stores: Vec<(u64, u64, u64)>,
    /// Memory objects, then surfaces, by ID.
    pub objects: objects::Objects,
    pub objects_loaded: bool,
    pub d3d12: d3d12::D3d12,
}

impl Extension {
    fn new(bytes: u64) -> Self {
        Self {
            bytes,
            segment: ptr::null_mut(),
            cpu: ptr::null_mut(),
            negotiated: false,
            powered: false,
            nodes: Default::default(),
            vsync_mask: 0,
            system_source: 0,
            placed_query: 0,
            capability_query: 0,
            format_query: 0,
            display_loaded: false,
            system_display: false,
            cursor_result: 0,
            display_timer: None,
            scanout_timer: None,
            display_pins: Vec::new(),
            displays: Default::default(),
            passes: std::array::from_fn(|_| Pass::new()),
            contexts: [Context::default(); CONTEXTS],
            mappings: Vec::new(),
            stores: Vec::new(),
            objects: Default::default(),
            objects_loaded: false,
            d3d12: Default::default(),
        }
    }

    /// The context the descriptor names, if it runs on `node`.
    fn context_on(&self, context: u32, node: usize) -> Option<&Context> {
        self.contexts
            .get(context as usize)
            .filter(|c| c.defined && c.node as usize == node)
    }

    /// Clears what the driver negotiated: the negotiation, its contexts
    /// and mappings.
    pub fn forget(&mut self) {
        self.negotiated = false;
        self.contexts = [Context::default(); CONTEXTS];
        self.mappings.clear();
        self.stores.clear();
    }
}

impl State {
    #[track_caller]
    pub fn ext(&self) -> &Extension {
        self.extension
            .as_deref()
            .expect("the device has the extension")
    }

    #[track_caller]
    pub fn ext_mut(&mut self) -> &mut Extension {
        self.extension
            .as_deref_mut()
            .expect("the device has the extension")
    }

    /// Whether the driver negotiated the extension.
    pub fn extension_enabled(&self) -> bool {
        self.extension.as_ref().is_some_and(|e| e.negotiated)
    }

    /// Whether the extension drives the displays: negotiated, and not
    /// handed to the system display.
    pub fn extension_display_enabled(&self) -> bool {
        self.extension
            .as_ref()
            .is_some_and(|e| e.negotiated && !e.system_display)
    }

    /// The head the framebuffer shows on: the system display's source.
    pub fn framebuffer_head(&self) -> u32 {
        self.extension
            .as_ref()
            .filter(|e| e.negotiated && e.system_display)
            .map_or(0, |e| e.system_source)
    }

    fn extension_interrupt(&mut self, node: usize, flags: u32) {
        self.interrupts().with(|c| c.status[node] |= flags);
        self.update_irq();
    }

    /// Creates the extension when the memory budget allows it.
    pub fn extension_init(&mut self) {
        let bytes = self.graphics_bytes();
        if !self.svga3 || bytes > self.segments().limit() {
            return;
        }
        self.extension = Some(Box::new(Extension::new(bytes)));
        self.extension_display_init();
        self.extension_attach(bytes);
    }

    /// The machine resets: the driver must negotiate again.
    pub fn extension_machine_reset(&mut self) {
        let Some(e) = self.extension.as_deref() else {
            return;
        };
        if e.negotiated {
            for node in 0..ENGINES {
                let accepted = self.ext().nodes[node].accepted;
                self.extension_fence(node, accepted);
            }
        }
        for n in &mut self.ext_mut().nodes {
            n.preempt = false;
            (n.ring_head, n.ring_tail, n.record_head, n.record_tail) = (0, 0, 0, 0);
        }
        self.interrupts().with(|c| c.clear());
        self.extension_display_clear();
        self.ext_mut().forget();
    }

    pub fn extension_destroy(&mut self) {
        if self.extension.is_none() {
            return;
        }
        self.scanout_finish();
        self.extension_display_clear();
        self.d3d12_clear();
        self.interrupts().with(|c| c.clear());
        let segment = self.ext().segment;
        self.extension_detach();
        if !segment.is_null() {
            self.segments().destroy(segment);
        }
        self.extension = None;
    }

    /// Writes a record to a node's record ring and raises its interrupt.
    pub fn extension_record(&mut self, node: usize, record: Record) -> bool {
        let n = self.ext().nodes[node];
        if n.record_tail.wrapping_sub(n.record_head) >= n.record_entries {
            return false;
        }
        let address = n.record_base
            + u64::from(n.record_tail & (n.record_entries - 1)) * ext::RECORD_BYTES as u64;
        if !self.extension_write_bytes(address, &record.encode()) {
            return false;
        }
        let tail = n.record_tail.wrapping_add(1);
        self.ext_mut().nodes[node].record_tail = tail;
        self.interrupts().with(|c| c.tails[node] = tail);
        let irq = match record.kind {
            ext::RECORD_FAULT => ext::IRQ_FAULT,
            ext::RECORD_PREEMPT => ext::IRQ_PREEMPT,
            _ => ext::IRQ_RESET,
        };
        self.extension_interrupt(node, irq);
        true
    }

    /// Completes a submission: its fence, or a fault record that stops its
    /// context, logged with why it failed.
    pub fn extension_completion(
        &mut self,
        node: usize,
        d: &Descriptor,
        reason: u32,
        offset: u32,
        why: &CStr,
    ) -> bool {
        if reason != 0 {
            let e = self.ext_mut();
            if let Some(c) = e
                .contexts
                .get_mut(d.context as usize)
                .filter(|c| c.defined && c.node as usize == node)
            {
                c.stopped = true;
            }
            let record = Record {
                serial: d.serial,
                context: d.context,
                offset,
                reason,
                kind: ext::RECORD_FAULT,
                request: 0,
            };
            let published = self.extension_record(node, record);
            if published {
                self.stat_errors += 1;
                trace_vmware_3d_command_error(reason, offset, why);
            }
            return published;
        }
        if !self.extension_fence(node, d.serial) {
            return self.extension_completion(
                node,
                d,
                ext::FAULT_MEMORY,
                offset,
                c"Thufur extension fence write failed",
            );
        }
        if d.flags & ext::FLAG_NO_INTERRUPT == 0 {
            self.extension_interrupt(node, ext::IRQ_COMPLETION);
        }
        true
    }

    /// The descriptor at a ring's head, which advances; `Err` when the ring
    /// cannot be read.
    fn ring_take(&mut self, node: usize) -> Result<(Descriptor, u32), ()> {
        let n = self.ext().nodes[node];
        let mut wire = [0; ext::DESCRIPTOR_BYTES];
        if !self.extension_read_bytes(n.ring_entry(n.ring_head), &mut wire) {
            return Err(());
        }
        let d = Descriptor::decode(&wire);
        let reason = Descriptor::validate(&wire, n.accepted).err().unwrap_or(0);
        let n = &mut self.ext_mut().nodes[node];
        n.ring_head += 1;
        if reason != ext::FAULT_SERIAL {
            n.accepted = d.serial;
        }
        Ok((d, reason))
    }

    /// Admits a node's ring entries. Each node reserves a fault record per
    /// accepted packet and a control record; a preempted or credit-starved
    /// node never stops its peer's pump.
    fn pump_node(&mut self, node: usize) {
        if self.ext().nodes[node].preempt {
            if !self.command_admitted(node) {
                self.command_preempt(node);
                let n = self.ext().nodes[node];
                let record = Record {
                    serial: n.completed,
                    context: u32::MAX,
                    offset: 0,
                    reason: 0,
                    kind: ext::RECORD_PREEMPT,
                    request: n.preempt_id,
                };
                if self.extension_record(node, record) {
                    self.ext_mut().nodes[node].preempt = false;
                }
            }
            return;
        }
        if !self.ext().powered {
            return;
        }
        loop {
            let n = self.ext().nodes[node];
            if n.ring_head == n.ring_tail
                || n.reserved(self.commands_queued(node)) + 1 >= n.record_entries
            {
                break;
            }
            let Ok((d, mut reason)) = self.ring_take(node) else {
                self.ext_mut().nodes[node].result = ext::RESULT_INVALID;
                self.extension_interrupt(node, ext::IRQ_FAULT);
                break;
            };
            let e = self.ext();
            if reason == 0 && e.context_on(d.context, node).is_none_or(|c| c.stopped) {
                reason = ext::FAULT_CONTEXT;
            }
            let paging = d.flags & ext::FLAG_PAGING != 0;
            if reason == 0 && (paging && d.flags & ext::FLAG_KERNEL == 0 || node == COPY && !paging)
            {
                reason = ext::FAULT_DESCRIPTOR;
            }
            let mut data = Vec::new();
            if reason == 0 {
                data.resize(d.bytes as usize, 0);
                if !self.extension_read_bytes(d.address, &mut data) {
                    reason = ext::FAULT_MEMORY;
                }
            }
            self.command_enqueue(node, d, if reason == 0 { data } else { Vec::new() }, reason);
        }
    }

    pub fn extension_pump(&mut self) {
        if self.extension_enabled() {
            for node in 0..ENGINES {
                self.pump_node(node);
            }
        }
    }

    /// Drops a node's unadmitted ring entries.
    fn discard_ring(&mut self, node: usize) -> bool {
        while self.ext().nodes[node].ring_head != self.ext().nodes[node].ring_tail {
            if self.ring_take(node).is_err() {
                return false;
            }
        }
        true
    }

    /// Whether the nodes' rings, records and fences are valid, disjoint
    /// guest memory.
    pub fn extension_channels(&mut self) -> bool {
        let mut spans = Vec::with_capacity(ENGINES * 3);
        for n in self.ext().nodes {
            let rings = thufur_driver_protocol::ring_valid(
                n.ring_base,
                n.ring_entries,
                ext::DESCRIPTOR_BYTES as u64,
            ) && thufur_driver_protocol::ring_valid(
                n.record_base,
                n.record_entries,
                ext::RECORD_BYTES as u64,
            );
            if !rings
                || n.record_entries <= n.ring_entries
                || n.fence_base == 0
                || n.fence_base & 4095 != 0
                || n.fence_base > u64::MAX - 4096
            {
                return false;
            }
            spans.extend([
                (
                    n.ring_base,
                    u64::from(n.ring_entries) * ext::DESCRIPTOR_BYTES as u64,
                    false,
                ),
                (
                    n.record_base,
                    u64::from(n.record_entries) * ext::RECORD_BYTES as u64,
                    true,
                ),
                (n.fence_base, 4096, true),
            ]);
        }
        for (i, &(base, bytes, write)) in spans.iter().enumerate() {
            if !self.extension_check(base, bytes, write) {
                return false;
            }
            let disjoint = |&(other, size, _): &(u64, u64, bool)| {
                base + bytes <= other || other + size <= base
            };
            if !spans[..i].iter().all(disjoint) {
                return false;
            }
        }
        true
    }

    fn drop_completion_nodes(&mut self) {
        for node in 0..ENGINES {
            let completion = std::mem::replace(
                &mut self.commands_mut().nodes[node].completion,
                ptr::null_mut(),
            );
            if !completion.is_null() {
                self.completion().destroy(completion);
            }
        }
    }

    /// A command the driver writes to a node's command register.
    fn extension_command(&mut self, node: usize, op: u64) {
        self.ext_mut().nodes[node].result = ext::RESULT_INVALID;
        if let Some(result) = self.extension_operation(node, op) {
            self.ext_mut().nodes[node].result = result;
        }
    }

    /// Runs a command: its result, or `None` when it is invalid.
    fn extension_operation(&mut self, node: usize, op: u64) -> Option<u64> {
        let args = self.ext().nodes[node].args;
        let id = args[0];
        let render = node == RENDER;
        if op == ext::CMD_NEGOTIATE {
            return self.negotiate(node, args).then_some(ext::RESULT_OK);
        }
        if !self.ext().negotiated {
            return None;
        }
        let busy = |s: &Self| {
            let n = &s.ext().nodes[node];
            n.reserved(s.commands_queued(node)) >= n.record_entries
        };
        match op {
            ext::CMD_RELEASE if render => {
                let preempting = self.ext().nodes.iter().any(|n| n.preempt);
                if self.ext().powered || self.command_buffer_busy() || preempting {
                    return Some(ext::RESULT_BUSY);
                }
                self.extension_display_clear();
                self.reset_graphics();
                let e = self.ext_mut();
                e.forget();
                for n in &mut e.nodes {
                    let accepted = n.accepted;
                    *n = Node {
                        accepted,
                        completed: accepted,
                        ..Node::default()
                    };
                }
                self.interrupts().with(|c| c.clear());
            }
            ext::CMD_SYSTEM_DISPLAY if render => {
                if id >= u64::from(self.display_count) {
                    return None;
                }
                self.ext_mut().system_source = id as u32;
                if !self.system_display() {
                    return None;
                }
            }
            ext::CMD_PREEMPT => {
                if id > u64::from(u32::MAX) || self.ext().nodes[node].preempt || busy(self) {
                    return Some(ext::RESULT_BUSY);
                }
                self.pump_node(node);
                if !self.discard_ring(node) {
                    return None;
                }
                let n = &mut self.ext_mut().nodes[node];
                (n.preempt_id, n.preempt, n.result) = (id as u32, true, ext::RESULT_OK);
                self.pump_node(node);
                return Some(self.ext().nodes[node].result);
            }
            ext::CMD_CONTEXT_RESET | ext::CMD_ENGINE_RESET => {
                let engine = op == ext::CMD_ENGINE_RESET;
                let context = if engine { u32::MAX } else { id as u32 };
                if !engine
                    && (id >= CONTEXTS as u64
                        || self.ext().context_on(context, node).is_none()
                        || self.ext().nodes[node].preempt)
                {
                    return None;
                }
                if busy(self) {
                    return Some(ext::RESULT_BUSY);
                }
                if engine {
                    self.ext_mut().nodes[node].preempt = false;
                }
                let aborted = self.command_abort(node, context);
                let record = Record {
                    serial: aborted,
                    context,
                    offset: 0,
                    reason: 0,
                    kind: ext::RECORD_RESET,
                    request: 0,
                };
                if !self.extension_record(node, record) {
                    return None;
                }
                let e = self.ext_mut();
                for (i, c) in e.contexts.iter_mut().enumerate() {
                    if c.node as usize == node && (engine || i as u64 == id) {
                        c.stopped = false;
                    }
                }
                e.nodes[node].args[0] = aborted;
            }
            ext::CMD_ADAPTER_RESET if render => {
                for node in 0..ENGINES {
                    if !self.discard_ring(node) {
                        return None;
                    }
                    self.ext_mut().nodes[node].preempt = false;
                    self.command_abort(node, u32::MAX);
                }
                self.command_buffer_flush();
                for node in 0..ENGINES {
                    let accepted = self.ext().nodes[node].accepted;
                    if !self.extension_fence(node, accepted) {
                        return None;
                    }
                }
                self.reset_graphics();
                self.extension_display_reset();
                let e = self.ext_mut();
                e.contexts = [Context::default(); CONTEXTS];
                e.mappings.clear();
                e.stores.clear();
                for node in 0..ENGINES {
                    self.extension_interrupt(node, ext::IRQ_RESET | ext::IRQ_COMPLETION);
                }
            }
            ext::CMD_POWER if render && (id == 0 || id == 3) => {
                if id == 3 {
                    self.command_buffer_flush();
                }
                self.ext_mut().powered = id == 0;
                self.cursor_restore();
            }
            ext::CMD_DISPLAY_VISIBILITY if render => {
                let valid = id != 0
                    && id >> self.display_count == 0
                    && args[1] <= 1
                    && args[2] == 0
                    && args[3] == 0;
                if !valid || !self.display_visibility(id as u32, args[1] != 0) {
                    return None;
                }
            }
            ext::CMD_SET_MODES if render => return self.set_modes(id, args),
            _ if id < CONTEXTS as u64 => return self.context_command(node, op, id as usize, args),
            _ => return None,
        }
        Some(ext::RESULT_OK)
    }

    /// NEGOTIATE: the driver takes the extension over from the stock
    /// interface, the nodes' fences resuming from its baselines.
    fn negotiate(&mut self, node: usize, args: [u64; 4]) -> bool {
        let e = self.ext();
        let refused = node != RENDER
            || e.negotiated
            || self.command_buffer_busy()
            || self.state_transfer_active()
            || args[0] != ext::VERSION
            || args[3] != 0;
        // A baseline behind what a node completed or accepted refuses before
        // the channels and the segment are set up.
        let baselines = [args[1], args[2]];
        let behind = |(n, &baseline): (&Node, &u64)| {
            baseline < n.completed || n.accepted != 0 && baseline != n.accepted
        };
        if refused || e.nodes.iter().zip(&baselines).any(behind) {
            return false;
        }
        if !self.extension_channels() || self.extension_segment().is_err() {
            return false;
        }
        self.drop_completion_nodes();
        for (node, &baseline) in baselines.iter().enumerate() {
            let completion = self.completion().node(node as u32, baseline);
            self.commands_mut().nodes[node].completion = completion;
            if completion.is_null() || !self.extension_fence(node, baseline) {
                self.drop_completion_nodes();
                return false;
            }
        }
        let e = self.ext_mut();
        for (n, &baseline) in e.nodes.iter_mut().zip(&baselines) {
            (n.accepted, n.completed) = (baseline, baseline);
        }
        (e.negotiated, e.system_display, e.powered) = (true, false, true);
        self.fifo_configured = true;
        self.screens_clear();
        self.extension_display_start();
        true
    }

    /// SET_MODES: the displays in mask `args[1]` take the modes and pitches
    /// of a table at guest address `table`.
    fn set_modes(&mut self, table: u64, args: [u64; 4]) -> Option<u64> {
        let mask = args[1];
        if table == 0
            || table & 7 != 0
            || args[2] != 0
            || args[3] != 0
            || mask == 0
            || mask >> self.display_count != 0
        {
            return None;
        }
        if self.command_buffer_busy() {
            return Some(ext::RESULT_BUSY);
        }
        let count = self.display_count as usize;
        let mut wire = vec![0; count * ext::DISPLAY_MODE_BYTES];
        if !self.extension_read_bytes(table, &mut wire) {
            return None;
        }
        let entry = |i: usize, at: usize| {
            u64::from_le_bytes(
                wire[i * ext::DISPLAY_MODE_BYTES + at..][..8]
                    .try_into()
                    .unwrap(),
            )
        };
        let (mut modes, mut pitches) = ([0; DISPLAYS], [0; DISPLAYS]);
        for i in 0..count {
            (modes[i], pitches[i]) = (entry(i, 0), entry(i, 8));
        }
        self.apply_modes(mask as u32, &modes, &pitches)
            .then_some(ext::RESULT_OK)
    }

    /// Creates, destroys or reroots a context.
    fn context_command(&mut self, node: usize, op: u64, id: usize, args: [u64; 4]) -> Option<u64> {
        let queued = self.commands_queued(node) != 0;
        let e = self.ext_mut();
        let bytes = e.bytes;
        let c = &mut e.contexts[id];
        if op == ext::CMD_CONTEXT_CREATE
            && !c.defined
            && args[1] < CONTEXTS as u64
            && args[2] <= u64::from(u32::MAX)
        {
            *c = Context {
                space: args[1] as u32,
                node: node as u32,
                defined: true,
                process: args[2] as u32,
                ..Context::default()
            };
        } else if c.defined
            && c.node as usize == node
            && matches!(op, ext::CMD_CONTEXT_DESTROY | ext::CMD_ROOT_PAGE_TABLE)
        {
            if queued {
                return Some(ext::RESULT_BUSY);
            }
            if op == ext::CMD_CONTEXT_DESTROY {
                let space = c.space;
                *c = Context::default();
                self.d3d12_context_destroyed(args[0] as u32, space);
            } else if args[1] < CONTEXTS as u64
                && args[2] & (ext::PAGE_BYTES - 1) == 0
                && args[2] < bytes
            {
                (c.space, c.root) = (args[1] as u32, args[2]);
            } else {
                return None;
            }
        } else {
            return None;
        }
        Some(ext::RESULT_OK)
    }

    pub(crate) fn extension_read(&mut self, address: u64) -> u64 {
        if let Some(value) = self.interrupts().read(address) {
            return value;
        }
        let value = self.extension_register(address);
        interrupts::trace_register(false, address, value);
        value
    }

    fn extension_register(&mut self, address: u64) -> u64 {
        let node = (address / ext::NODE_STRIDE) as usize;
        let address = address % ext::NODE_STRIDE;
        let render = node == RENDER;
        if render && address >= ext::REG_DISPLAY_BASE {
            return self.display_read(address);
        }
        let e = self.ext();
        let Some(n) = e.nodes.get(node) else {
            return 0;
        };
        match address {
            ext::REG_CURSOR_SHAPE => e.cursor_result,
            ext::REG_CURSOR_POSITION => {
                u64::from(self.cursor.x as u32) | u64::from(self.cursor.y as u32) << 32
            }
            ext::REG_CURSOR_CONTROL => {
                u64::from(self.cursor.screen_id) | (self.cursor.on as u64) << 32
            }
            ext::REG_MAGIC => ext::MAGIC,
            ext::REG_VERSION => ext::VERSION,
            ext::REG_DEVICE_FENCES => self.dx_sm5_device_fences().into(),
            ext::REG_FL11_FORMATS => self.dx_sm5_formats().into(),
            ext::REG_PLACED_QUERY => e.placed_query,
            ext::REG_PIPELINES_BUILDING => self.pipelines_building().into(),
            ext::REG_PLACED_BYTES if e.placed_query & MAPPED_QUERY != 0 => {
                let space = (e.placed_query & !MAPPED_QUERY) >> MAPPED_SPACE_SHIFT;
                let va = e.placed_query & ((1 << MAPPED_SPACE_SHIFT) - 1);
                e.mappings
                    .binary_search_by_key(&(space as u32, va), |m| (m.space, m.va))
                    .map_or(0, |index| e.mappings[index].offset + 1)
            }
            ext::REG_PLACED_BYTES => self.d3d12_placed_bytes(e.placed_query),
            ext::REG_WINDOW_BITS => self.d3d12_window_bits().into(),
            ext::REG_BINDING_TIER => self.spaces().binding_tier().into(),
            ext::REG_D3D12_FEATURES => self.spaces().features(),
            ext::REG_FORMAT_QUERY => e.format_query.into(),
            ext::REG_FORMAT_FEATURES => {
                let mut features = self.spaces().format_features(e.format_query);
                // Drivers report tiled resources as tier 2, which implies it.
                if self.spaces().features() & ext::D3D12_MIN_MAX_FILTERING == 0 {
                    features &= !ext::FORMAT_SPARSE;
                }
                features
                    | (u64::from(self.dx_sample_counts(e.format_query))
                        << ext::FORMAT_SAMPLES_SHIFT)
            }
            ext::REG_CAPABILITY_QUERY => e.capability_query.into(),
            ext::REG_CAPABILITY => self.traditional_capability(e.capability_query).into(),
            // The backend stamps GPU work from this clock.
            ext::REG_GPU_CLOCK => trace_clock() as u64,
            ext::REG_SEGMENT_BYTES => e.bytes,
            ext::REG_NODE_COUNT => ext::NODE_COUNT.into(),
            ext::REG_PAGE_BYTES => ext::PAGE_BYTES,
            ext::REG_MAX_CONTEXTS => ext::MAX_CONTEXTS.into(),
            ext::REG_NEGOTIATED => e.negotiated.into(),
            ext::REG_RESULT => n.result,
            ext::REG_RING_BASE => n.ring_base,
            ext::REG_RING_ENTRIES => n.ring_entries.into(),
            ext::REG_RING_HEAD => n.ring_head.into(),
            ext::REG_RING_TAIL => n.ring_tail.into(),
            ext::REG_FENCE_BASE => n.fence_base,
            ext::REG_RECORD_BASE => n.record_base,
            ext::REG_RECORD_ENTRIES => n.record_entries.into(),
            ext::REG_RECORD_HEAD => n.record_head.into(),
            ext::REG_COMPLETED => n.completed,
            ext::REG_ACCEPTED => n.accepted,
            ext::REG_VSYNC_MASK if render => e.vsync_mask.into(),
            ext::REG_DISPLAY_SOURCES if render => self.display_count.into(),
            ext::REG_DISPLAY_AUTO_RESIZE => u64::from(render && self.auto_resize),
            ext::REG_ARG0..=ext::REG_ARG3 => n.args[((address - ext::REG_ARG0) / 8) as usize],
            _ => 0,
        }
    }

    pub(crate) fn extension_write(&mut self, address: u64, value: u64) {
        if self
            .interrupts()
            .write(address, value, |raised| self.interrupt(raised))
        {
            return;
        }
        interrupts::trace_register(true, address, value);
        let node = (address / ext::NODE_STRIDE) as usize;
        let address = address % ext::NODE_STRIDE;
        if node < ENGINES {
            self.extension_node_write(node, address, value);
        }
        self.update_irq();
    }

    fn extension_node_write(&mut self, node: usize, address: u64, value: u64) {
        let render = node == RENDER;
        let negotiated = self.ext().negotiated;
        let queued = self.commands_queued(node);
        let display_count = self.display_count;
        match address {
            ext::REG_ARG0..=ext::REG_ARG3 => {
                self.ext_mut().nodes[node].args[((address - ext::REG_ARG0) / 8) as usize] = value
            }
            ext::REG_COMMAND => self.extension_command(node, value),
            ext::REG_PLACED_QUERY => self.ext_mut().placed_query = value,
            ext::REG_CAPABILITY_QUERY => self.ext_mut().capability_query = value as u32,
            ext::REG_FORMAT_QUERY => self.ext_mut().format_query = value as u32,
            ext::REG_WINDOW_SURFACE if render && negotiated => {
                self.window_surface((value >> 32) as u32, value as u32);
            }
            ext::REG_CURSOR_SHAPE..=ext::REG_CURSOR_CONTROL if render => {
                self.extension_cursor_write(address, value)
            }
            _ if render && address >= ext::REG_DISPLAY_BASE => self.display_write(address, value),
            ext::REG_VSYNC_MASK if render && negotiated && value >> display_count == 0 => {
                self.ext_mut().vsync_mask = value as u32;
            }
            ext::REG_RECORD_HEAD => {
                let n = &mut self.ext_mut().nodes[node];
                let advance = (value as u32).wrapping_sub(n.record_head);
                if value <= u64::from(u32::MAX)
                    && advance <= n.record_tail.wrapping_sub(n.record_head)
                {
                    n.record_head = value as u32;
                    self.pump_node(node);
                }
            }
            ext::REG_RING_TAIL if negotiated => {
                let powered = self.ext().powered;
                let n = &mut self.ext_mut().nodes[node];
                let advance = (value as u32).wrapping_sub(n.ring_tail);
                let reserved = n.reserved(queued) + 1;
                if n.preempt
                    || !powered
                    || reserved >= n.record_entries
                    || advance > n.record_entries - reserved
                {
                    n.result = ext::RESULT_BUSY;
                } else if value <= u64::from(u32::MAX)
                    && advance <= n.ring_entries - n.ring_tail.wrapping_sub(n.ring_head)
                {
                    (n.ring_tail, n.result) = (value as u32, ext::RESULT_OK);
                    self.pump_node(node);
                    self.command_doorbell(node);
                } else {
                    n.result = ext::RESULT_INVALID;
                    self.extension_interrupt(node, ext::IRQ_FAULT);
                }
            }
            _ if !negotiated => {
                let e = self.ext_mut();
                let n = &mut e.nodes[node];
                let entries = value.min(u64::from(u32::MAX)) as u32;
                match address {
                    ext::REG_RING_BASE => n.ring_base = value,
                    ext::REG_FENCE_BASE => n.fence_base = value,
                    ext::REG_RECORD_BASE => n.record_base = value,
                    ext::REG_RING_ENTRIES => n.ring_entries = entries,
                    ext::REG_RECORD_ENTRIES => n.record_entries = entries,
                    _ => {}
                }
            }
            _ => {}
        }
    }
}
