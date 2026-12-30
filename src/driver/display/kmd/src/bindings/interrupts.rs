//! IRQ access and publication are serialized with the registered ISR.
use super::{
    adapter::{InterruptCallbacks, InterruptPort},
    execution::Runtime,
    notifications::{self, Batch},
    raw::*,
};
#[cfg(feature = "diagnostics")]
use crate::diagnostics::{Event as TraceEvent, record as trace};
use crate::protocol::{
    node::Node,
    registers::{IRQ_COMPLETION, IRQ_FAULT, IRQ_HOTPLUG, IRQ_PREEMPT, IRQ_RESET, IRQ_VSYNC},
};
use core::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering},
};

const DMA: u32 = IRQ_COMPLETION | IRQ_FAULT | IRQ_PREEMPT | IRQ_RESET;

fn sources(node: Node) -> u32 {
    match node {
        Node::Render => DMA | IRQ_VSYNC | IRQ_HOTPLUG,
        Node::Copy => DMA,
    }
}

pub(super) struct State {
    port: InterruptPort,
    callbacks: InterruptCallbacks,
    attached: AtomicBool,
    paused: AtomicBool,
    dma_masked: AtomicBool,
    closing: AtomicBool,
    isr: AtomicU32,
    dpc: AtomicU32,
    notify_pending: AtomicBool,
    /// Each node's mask as this driver last wrote it, which the ISR uses
    /// instead of reading it back.
    masks: [AtomicU32; 2],
    /// The DMA causes the ISR saw on each node since retirement last asked.
    raised: [AtomicU32; 2],
}

#[derive(Clone, Copy)]
enum Action<'a> {
    Attach(&'a AtomicPtr<Runtime>, *mut Runtime),
    Detach(&'a AtomicPtr<Runtime>),
    Pause,
    Resume,
    Rearm,
    Queue,
    Report(&'a Batch),
    Vsync(&'a super::display::State, bool),
}

struct Request<'a> {
    state: &'a State,
    action: Action<'a>,
}

impl State {
    pub(super) fn control_vsync(
        &self,
        display: &super::display::State,
        enabled: bool,
    ) -> Result<(), NTSTATUS> {
        self.synchronize(Action::Vsync(display, enabled))
    }
    pub fn new(port: InterruptPort, callbacks: InterruptCallbacks) -> Self {
        Self {
            port,
            callbacks,
            attached: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            dma_masked: AtomicBool::new(true),
            closing: AtomicBool::new(false),
            isr: AtomicU32::new(0),
            dpc: AtomicU32::new(0),
            notify_pending: AtomicBool::new(false),
            masks: [const { AtomicU32::new(0) }; 2],
            raised: [const { AtomicU32::new(0) }; 2],
        }
    }

    pub fn take_raised(&self, node: Node) -> bool {
        self.raised[node.ordinal() as usize].swap(0, Ordering::AcqRel) != 0
    }

    /// # Safety
    /// The mapping is live, at DIRQL under ISR synchronization.
    unsafe fn set_mask(&self, node: Node, mask: u32, force: bool) {
        let old = self.masks[node.ordinal() as usize].swap(mask, Ordering::AcqRel);
        if force || old != mask {
            // SAFETY: As the caller promises.
            unsafe { self.port.set_mask(node, mask) };
        }
    }

    /// # Safety
    /// As for `set_mask`.
    unsafe fn mask_all(&self, enabled: bool) {
        for node in Node::ALL {
            // SAFETY: As the caller promises.
            unsafe { self.set_mask(node, if enabled { sources(node) } else { 0 }, true) };
        }
    }

    fn synchronize(&self, action: Action<'_>) -> Result<(), NTSTATUS> {
        let mut request = Request {
            state: self,
            action,
        };
        let mut accepted = 0;
        // SAFETY: The caller pins State and the stack request through this
        // synchronous callback at <= DISPATCH_LEVEL. Message zero is the only
        // interrupt vector; no state spin lock is held during synchronization.
        let status = unsafe {
            (self.callbacks.synchronize)(
                self.callbacks.device,
                Some(synchronized),
                ptr::from_mut(&mut request).cast(),
                0,
                &mut accepted,
            )
        };
        if status == THUFUR_SUCCESS && accepted != 0 {
            return Ok(());
        }
        let error = if status < 0 {
            status
        } else {
            THUFUR_UNSUCCESSFUL
        };
        Err(error)
    }

    /// # Safety
    /// The slot and complete Runtime remain pinned until successful detach
    /// followed by timer cancellation and KeFlushQueuedDpcs.
    pub unsafe fn attach(
        &self,
        slot: &AtomicPtr<Runtime>,
        runtime: *mut Runtime,
    ) -> Result<(), NTSTATUS> {
        self.synchronize(Action::Attach(slot, runtime))
    }

    pub fn detach(&self, slot: &AtomicPtr<Runtime>) -> Result<(), NTSTATUS> {
        if !self.attached.load(Ordering::Acquire) {
            return Ok(());
        }
        self.synchronize(Action::Detach(slot))
    }

    pub fn pause(&self) -> Result<(), NTSTATUS> {
        if !self.attached.load(Ordering::Acquire) {
            return Ok(());
        }
        self.synchronize(Action::Pause)
    }

    pub fn resume(&self) -> Result<(), NTSTATUS> {
        if !self.attached.load(Ordering::Acquire) {
            return Ok(());
        }
        self.synchronize(Action::Resume)
    }

    pub fn rearm(&self) {
        if self.attached.load(Ordering::Acquire)
            && !self.paused.load(Ordering::Acquire)
            && (self.dma_masked.load(Ordering::Acquire)
                || self.notify_pending.load(Ordering::Acquire))
        {
            let _ = self.synchronize(Action::Rearm);
        }
    }

    pub fn queue(&self) {
        if self.attached.load(Ordering::Acquire) {
            let _ = self.synchronize(Action::Queue);
        }
    }

    pub fn closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    pub fn report(&self, batch: &Batch) -> Result<(), NTSTATUS> {
        if batch.events().is_empty() {
            return Ok(());
        }
        self.synchronize(Action::Report(batch))
    }

    pub fn notification_pending(&self) -> bool {
        self.notify_pending.load(Ordering::Acquire)
    }

    pub(super) fn notify_children(&self, display: &super::display::State) {
        if !self.closing() && !self.paused.load(Ordering::Acquire) {
            display.notify_children();
        }
    }

    /// Serialized by the runtime's service lease, at DISPATCH_LEVEL.
    pub(super) fn notify_dpc(&self) {
        if self.notify_pending.swap(false, Ordering::AcqRel) {
            // SAFETY: The runtime's DPC service retains the validated
            // callback/device; every pending bit follows a DIRQL notice.
            unsafe { (self.callbacks.notify_dpc)(self.callbacks.device) };
        }
    }
}

unsafe extern "C" fn synchronized(context: *mut c_void) -> BOOLEAN {
    // SAFETY: synchronize retains this initialized request and State until
    // return. Dxgkrnl excludes the ISR and every other synchronized mask write.
    unsafe {
        let request = &*context.cast::<Request<'_>>();
        let state = request.state;
        match request.action {
            Action::Attach(slot, runtime) => {
                if runtime.is_null()
                    || !slot.load(Ordering::Acquire).is_null()
                    || state.attached.load(Ordering::Acquire)
                {
                    return 0;
                }
                state.closing.store(false, Ordering::Release);
                state.paused.store(false, Ordering::Release);
                state.attached.store(true, Ordering::Release);
                slot.store(runtime, Ordering::Release);
                state.mask_all(true);
                state.dma_masked.store(false, Ordering::Release);
            }
            Action::Detach(slot) => {
                state.closing.store(true, Ordering::Release);
                state.paused.store(true, Ordering::Release);
                state.mask_all(false);
                state.dma_masked.store(true, Ordering::Release);
                slot.store(ptr::null_mut(), Ordering::Release);
                state.attached.store(false, Ordering::Release);
            }
            Action::Pause => {
                state.paused.store(true, Ordering::Release);
                state.mask_all(false);
                state.dma_masked.store(true, Ordering::Release);
            }
            Action::Resume => {
                if !state.closing() {
                    state.paused.store(false, Ordering::Release);
                    state.mask_all(true);
                    state.dma_masked.store(false, Ordering::Release);
                }
            }
            Action::Rearm | Action::Queue => {
                if !state.closing() && !state.paused.load(Ordering::Acquire) {
                    if matches!(request.action, Action::Rearm) {
                        if state.dma_masked.swap(false, Ordering::AcqRel) {
                            // Only the nodes the ISR masked change.
                            for node in Node::ALL {
                                state.set_mask(node, sources(node), false);
                            }
                        }
                        if state.notify_pending.load(Ordering::Acquire) {
                            (state.callbacks.queue_dpc)(state.callbacks.device);
                        }
                    } else {
                        // FALSE means a callback is already queued. The timer
                        // retains any retry; no software work is discarded.
                        (state.callbacks.queue_dpc)(state.callbacks.device);
                    }
                }
            }
            Action::Report(batch) => {
                if state.closing() || state.paused.load(Ordering::Acquire) {
                    return 0;
                }
                for &notice in batch.events() {
                    let Some(mut data) = notifications::event(notice) else {
                        continue;
                    };
                    #[cfg(feature = "diagnostics")]
                    let (first, second) = match notice.event {
                        crate::queue::Event::Completed(os) => (u64::from(os), 0),
                        crate::queue::Event::Preempted { request, completed } => {
                            (u64::from(request), u64::from(completed) | 1 << 32)
                        }
                        crate::queue::Event::Fault(fault) => (
                            fault.packet.map_or(0, |p| u64::from(p.os_id)),
                            u64::from(fault.reason) | 2 << 32,
                        ),
                        crate::queue::Event::Retired => unreachable!(),
                    };
                    #[cfg(feature = "diagnostics")]
                    trace(TraceEvent::Report, first, second);
                    (state.callbacks.notify_interrupt)(state.callbacks.device, &mut data);
                    #[cfg(feature = "diagnostics")]
                    trace(TraceEvent::Reported, first, second);
                    #[cfg(feature = "diagnostics")]
                    if matches!(notice.event, crate::queue::Event::Fault(_)) {
                        crate::diagnostics::freeze();
                    }
                }
                state.notify_pending.store(true, Ordering::Release);
                (state.callbacks.queue_dpc)(state.callbacks.device);
            }
            Action::Vsync(display, enabled) => display.control(enabled),
        }
        1
    }
}

pub(super) unsafe extern "C" fn interrupt(context: IN_CONST_PVOID, message: IN_ULONG) -> BOOLEAN {
    if context.is_null() || message != 0 {
        return 0;
    }
    // SAFETY: The AddDevice context survives interrupt disconnection. Only
    // its atomic field is borrowed, never the PASSIVE execution Option. The
    // synchronized publication retains Runtime through all ISR/DPC users.
    unsafe {
        let Some(runtime) = super::attached(context) else {
            return 0;
        };
        let state = runtime.interrupt_state();
        if state.paused.load(Ordering::Acquire) {
            return 0;
        }
        let pending = Node::ALL.map(|node| {
            state.port.status(node) & state.masks[node.ordinal() as usize].load(Ordering::Acquire)
        });
        if pending == [0; 2] {
            return 0;
        }
        for node in Node::ALL {
            let dma = pending[node.ordinal() as usize] & DMA;
            if dma != 0 {
                // The node stays masked until retirement rearms it; display
                // timing continues while a retirement turn waits for its
                // service token. Pause and detach still mask every source.
                state.raised[node.ordinal() as usize].fetch_or(dma, Ordering::AcqRel);
                state.dma_masked.store(true, Ordering::Release);
                state.set_mask(node, sources(node) & !DMA, false);
            }
        }
        let display = pending[Node::Render.ordinal() as usize];
        if display & IRQ_HOTPLUG != 0 {
            state.port.acknowledge_hotplug();
            runtime.display_state().request_hotplug();
        }
        if display & IRQ_VSYNC != 0 {
            state.port.acknowledge_vsync();
            if runtime.display_state().interrupt(state.callbacks) {
                state.notify_pending.store(true, Ordering::Release);
            }
        }
        state.isr.fetch_add(1, Ordering::Release);
        (state.callbacks.queue_dpc)(state.callbacks.device);
        1
    }
}

pub(super) unsafe extern "C" fn dpc(context: IN_CONST_PVOID) {
    if context.is_null() {
        return;
    }
    // SAFETY: Detach unpublishes first and flushes queued DPCs before freeing
    // Runtime, including a callback that loaded this pointer before detach.
    unsafe {
        if let Some(runtime) = super::attached(context) {
            #[cfg(feature = "diagnostics")]
            trace(TraceEvent::Dpc, 0, 0);
            runtime
                .interrupt_state()
                .dpc
                .fetch_add(1, Ordering::Release);
            runtime.service(true);
            #[cfg(feature = "diagnostics")]
            trace(TraceEvent::DpcDone, 0, 0);
        }
    }
}
