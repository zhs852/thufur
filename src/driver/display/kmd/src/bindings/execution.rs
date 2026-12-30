use super::{
    TAG,
    adapter::{Adapter, ChannelPort, Memory, SegmentMapping, command_status},
    raw::*,
    record,
};
use crate::{
    objects::Objects,
    page_table::Root,
    paging::execute::{Batch, Metadata},
    protocol::{Descriptor, node::Node, paging::Paging, registers::*},
    queue::{Event, Queue},
    scheduler::Fault,
    submission::{IntakeError, Preparation, Receipt, SLOTS, Storage},
};
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    mem::{size_of, zeroed},
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

#[derive(Clone, Copy, Default)]
struct Observed {
    completed: u32,
    faults: u32,
    internal_faults: u32,
    fault: Option<Fault>,
    fault_offset: Option<u32>,
    preempt: Option<(u32, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdapterPhase {
    Running,
    PoweredOff,
    PowerSaving,
    Resetting,
    Cleanup,
    Restarting,
    Failed,
}

#[derive(Clone, Copy)]
enum ControlOperation {
    Root {
        context: u32,
        space: u32,
        root: Root,
    },
    RemoveContext(u32),
    Display,
}

#[derive(Clone, Copy)]
struct ControlCommand {
    ticket: u64,
    through: u64,
    operation: ControlOperation,
    executing: bool,
    result: Option<Result<(), NTSTATUS>>,
}

#[derive(Clone, Copy)]
struct EngineReset {
    ticket: u64,
    aborted: u32,
    context: u32,
    space: u32,
    result: Option<Result<(), NTSTATUS>>,
}

#[derive(Clone, Copy)]
pub(super) struct Ticket {
    node: Node,
    order: u64,
    faults: u32,
    internal: bool,
}

struct Packet {
    memory: UnsafeCell<Memory>,
    metadata: UnsafeCell<Metadata>,
    paging_bytes: UnsafeCell<usize>,
    aperture_bytes: UnsafeCell<usize>,
}

struct PacketOwner(NonNull<Packet>);
impl Drop for PacketOwner {
    fn drop(&mut self) {
        // SAFETY: Runtime drains the adapter before dropping packet owners.
        unsafe {
            super::free(self.0.as_ptr());
        }
    }
}

struct Lease<'a> {
    owner: &'a Owner,
    preparation: Option<Preparation>,
}

/// Private callers may reject preparation before handing work to Windows.
/// Public rejection must instead retain its ordered OS fence identity.
struct Reservation<'a> {
    owner: &'a Owner,
    receipt: Receipt,
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.owner.with(self.receipt.node(), |s| {
            s.engine.storage.withdraw(self.receipt)
        });
        self.owner.signal();
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let preparation = self.preparation.take().unwrap();
        self.owner
            .with(preparation.node(), |s| s.engine.storage.finish(preparation));
        self.owner.signal();
    }
}

pub(super) struct SharedState {
    next_node: Node,
    pub objects: Objects,
    phase: AdapterPhase,
    resources: Option<resources::Resources>,
    pub allocations: *mut super::allocations::Allocation,
}

pub(super) struct NodeState {
    pub queue: Queue<ChannelPort>,
    pub storage: Storage,
    control: Option<ControlCommand>,
    recovery: Option<EngineReset>,
    preempt: Option<preemption::Pending>,
    control_ticket: u64,
    status_progress: Option<(u64, u64)>,
    observed: Observed,
    housekeeping: Option<housekeeping::Pending>,
}

pub(super) struct State<'a> {
    pub shared: &'a mut SharedState,
    pub engine: &'a mut NodeState,
}

struct ExecutionNode {
    state: UnsafeCell<NodeState>,
    payload: UnsafeCell<Memory>,
    packets: [Option<PacketOwner>; SLOTS],
    scratch: UnsafeCell<Memory>,
    event: UnsafeCell<KEVENT>,
    transaction: UnsafeCell<KMUTEX>,
}

impl State<'_> {
    pub(in crate::bindings) fn running(&self) -> bool {
        self.shared.phase == AdapterPhase::Running
    }

    pub(in crate::bindings) fn host_state_lost(&self) -> bool {
        self.shared.phase == AdapterPhase::Cleanup
    }

    pub(in crate::bindings) fn command_available(&self) -> bool {
        self.engine.control.is_none()
    }

    fn passive_command(&self) -> bool {
        self.engine.control.is_some_and(|c| c.executing)
    }

    pub(in crate::bindings) fn debug_state(&self) -> (u32, Option<Fault>, Option<u32>) {
        let phase = match self.shared.phase {
            AdapterPhase::Running => u32::from(self.engine.recovery.is_some()),
            AdapterPhase::Resetting => 2,
            AdapterPhase::Cleanup => 3,
            AdapterPhase::Restarting => 4,
            AdapterPhase::Failed => 5,
            AdapterPhase::PoweredOff => 6,
            AdapterPhase::PowerSaving => 7,
        };
        (
            phase,
            self.engine.observed.fault,
            self.engine.observed.fault_offset,
        )
    }
}

pub(super) struct Runtime {
    // Owner drains/releases before field destruction. Ports and payloads
    // drop before the adapter that owns their mappings and channels.
    state: UnsafeCell<SharedState>,
    nodes: [ExecutionNode; NODE_COUNT as usize],
    segment: SegmentMapping,
    aperture: super::paging::aperture::Table,
    lock: UnsafeCell<KSPIN_LOCK>,
    timer: UnsafeCell<KTIMER>,
    dpc: UnsafeCell<KDPC>,
    ticks: AtomicU32,
    interrupts: super::interrupts::State,
    display: super::display::State,
    system_display: super::display::SystemDisplay,
    irq_preempt: AtomicU32,
    servicing: AtomicBool,
    wake_pending: AtomicBool,
    notices: UnsafeCell<super::notifications::Batch>,
    budget: i64,
    adapter: Adapter,
}

mod adapter_recovery;
mod control;
mod housekeeping;
mod object_table;
mod transaction;

impl Runtime {
    pub(in crate::bindings) fn display_port(&self) -> super::adapter::DisplayPort {
        self.display.port()
    }
    pub(in crate::bindings) fn display_state(&self) -> &super::display::State {
        &self.display
    }
    pub(in crate::bindings) fn system_display(&self) -> &super::display::SystemDisplay {
        &self.system_display
    }
    pub(in crate::bindings) fn control_vsync(&self, enabled: bool) -> Result<(), NTSTATUS> {
        self.interrupts.control_vsync(&self.display, enabled)
    }
}
mod context_state;
mod intake;
mod power;
mod preemption;
mod preparation;
mod recovery;
mod rejection;
mod resources;
mod retirement;
mod runtime;

pub(super) struct Owner(NonNull<Runtime>);

impl Owner {
    pub(in crate::bindings) fn display_sources(&self) -> u32 {
        self.runtime().display_port().sources()
    }
    pub(in crate::bindings) fn adapter(&self) -> &Adapter {
        &self.runtime().adapter
    }

    pub(in crate::bindings) fn aperture(&self) -> crate::aperture::Table<'_> {
        self.runtime().aperture.get()
    }

    fn runtime(&self) -> &Runtime {
        // SAFETY: This owner's pinned nonpaged allocation outlives all calls.
        unsafe { self.0.as_ref() }
    }

    /// # Safety
    /// The AddDevice slot is pinned until detach and callback flushing finish.
    pub(super) unsafe fn attach(
        &self,
        slot: &core::sync::atomic::AtomicPtr<Runtime>,
    ) -> Result<(), NTSTATUS> {
        // SAFETY: This owner retains its complete Runtime through detach/drop.
        unsafe { self.runtime().interrupts.attach(slot, self.0.as_ptr()) }
    }

    pub(super) fn detach(
        &self,
        slot: &core::sync::atomic::AtomicPtr<Runtime>,
    ) -> Result<(), NTSTATUS> {
        let mut service = self.service_exclusive()?;
        service.deliver()?;
        // DPC notification owns this lease too. Release it before waiting;
        // detach/drop keep the runtime pinned through callback flushing.
        drop(service);
        self.runtime().interrupts.queue();
        self.wait_state(Node::Render, |_| {
            (!self.runtime().interrupts.notification_pending()).then_some(())
        })?;
        self.runtime().interrupts.detach(slot)
    }

    pub(super) fn memory(&self, bytes: usize) -> Result<Memory, NTSTATUS> {
        let highest = self.adapter().memory_limit();
        Memory::new(bytes, highest)
    }

    fn prepare_internal(&self, node: Node, restarting: bool) -> Result<Lease<'_>, NTSTATUS> {
        self.prepare_housekeeping(node, restarting, None, None)
    }

    fn prepare_housekeeping(
        &self,
        node: Node,
        restarting: bool,
        retry: Option<u64>,
        deadline: Option<i64>,
    ) -> Result<Lease<'_>, NTSTATUS> {
        let preparation = self.wait_state(node, |s| {
            // SAFETY: A counter read retains no pointers outside this turn.
            if deadline.is_some_and(|end| unsafe {
                KeQueryPerformanceCounter(ptr::null_mut()).QuadPart >= end
            }) {
                return Some(Err(THUFUR_TIMEOUT));
            }
            let phase = if restarting {
                matches!(
                    s.shared.phase,
                    AdapterPhase::Restarting | AdapterPhase::PowerSaving
                )
            } else {
                s.shared.phase == AdapterPhase::Running
            };
            if s.engine.control.is_some()
                || s.engine.recovery.is_some()
                || s.engine.preempt.is_some()
                || !phase
                || s.engine.housekeeping.map(|p| p.order) != retry
            {
                None
            } else {
                s.engine.storage.begin_internal().map(Ok)
            }
        })??;
        Ok(Lease {
            owner: self,
            preparation: Some(preparation),
        })
    }

    fn signal(&self) {
        // CPU preparation and control changes can make an idle queue ready.
        // Request service now; the periodic timer is only a retry mechanism.
        self.runtime().request_service();
        // SAFETY: Both pinned events stay initialized through every lease.
        unsafe {
            for node in &self.runtime().nodes {
                KeSetEvent(node.event.get(), 0, 0);
            }
        }
    }

    fn prepare_reserved(&self, receipt: Receipt) -> Result<Lease<'_>, NTSTATUS> {
        let node = receipt.node();
        let preparation = self.wait_state(node, |s| {
            match s.engine.storage.check(receipt) {
                Err(IntakeError::Suspended) => return None,
                Err(e) => return Some(Err(intake_status(e))),
                Ok(()) => {}
            }
            if s.engine.recovery.is_some() || s.engine.preempt.is_some() || !s.running() {
                return None;
            }
            if s.engine
                .control
                .is_some_and(|c| c.result.is_none() && receipt.ticket > c.through)
            {
                return None;
            }
            match s.engine.storage.prepare_reserved(receipt) {
                Ok(Some(preparation)) => Some(Ok(preparation)),
                Ok(None) => None,
                Err(e) => Some(Err(intake_status(e))),
            }
        })??;
        Ok(Lease {
            owner: self,
            preparation: Some(preparation),
        })
    }

    fn enqueue(
        &self,
        preparation: &Preparation,
        descriptor: Descriptor,
        process: usize,
        internal: bool,
    ) -> Result<Ticket, NTSTATUS> {
        let node = preparation.node();
        self.with(node, |s| {
            let ready = s.engine.storage.ready(preparation);
            if !ready && !internal {
                return Err(THUFUR_BUSY);
            }
            let order = if ready {
                s.engine.storage.enqueue(preparation, descriptor, process)
            } else {
                // No publication occurred. Keep encoded global commands even
                // if preemption canceled their CPU preparation epoch.
                preparation.order()
            };
            if internal {
                assert!(s.engine.housekeeping.is_none());
                s.engine.storage.hold(preparation.slot());
                s.engine.housekeeping = Some(housekeeping::Pending::new(
                    order,
                    preparation.slot(),
                    descriptor,
                    s.engine.queue.epoch(),
                    ready,
                ));
            }
            Ok(Ticket {
                node,
                order,
                faults: if internal {
                    s.engine.observed.internal_faults
                } else {
                    s.engine.observed.faults
                },
                internal,
            })
        })
    }

    pub(super) fn with<T>(&self, node: Node, action: impl FnOnce(&mut State<'_>) -> T) -> T {
        self.with_nodes(|shared, engines| {
            let engine = engines.into_iter().nth(node.ordinal() as usize).unwrap();
            action(&mut State { shared, engine })
        })
    }

    fn with_nodes<T>(
        &self,
        action: impl FnOnce(&mut SharedState, [&mut NodeState; NODE_COUNT as usize]) -> T,
    ) -> T {
        let r = self.runtime();
        // SAFETY: One lock protects shared state and each distinct node cell.
        // The closure cannot retain the borrows; no action waits for the GPU.
        unsafe {
            let irql = KeAcquireSpinLockRaiseToDpc(r.lock.get());
            let engines = core::array::from_fn(|i| &mut *r.nodes[i].state.get());
            let result = action(&mut *r.state.get(), engines);
            KeReleaseSpinLock(r.lock.get(), irql);
            result
        }
    }

    fn wait_state<T>(
        &self,
        node: Node,
        ready: impl FnMut(&mut State<'_>) -> Option<T>,
    ) -> Result<T, NTSTATUS> {
        self.wait_state_seconds(node, 5, ready)
    }

    fn wait_state_seconds<T>(
        &self,
        node: Node,
        seconds: i64,
        mut ready: impl FnMut(&mut State<'_>) -> Option<T>,
    ) -> Result<T, NTSTATUS> {
        self.wait_nodes_seconds(node, seconds, |shared, engines| {
            let engine = engines.into_iter().nth(node.ordinal() as usize).unwrap();
            ready(&mut State { shared, engine })
        })
    }

    fn wait_nodes<T>(
        &self,
        node: Node,
        ready: impl FnMut(&mut SharedState, [&mut NodeState; NODE_COUNT as usize]) -> Option<T>,
    ) -> Result<T, NTSTATUS> {
        self.wait_nodes_seconds(node, 5, ready)
    }

    fn wait_nodes_seconds<T>(
        &self,
        node: Node,
        seconds: i64,
        mut ready: impl FnMut(&mut SharedState, [&mut NodeState; NODE_COUNT as usize]) -> Option<T>,
    ) -> Result<T, NTSTATUS> {
        // A bounded PASSIVE wait uses the kernel event, never MMIO polling.
        // The deadline is not renewed by unrelated progress notifications.
        let mut frequency = LARGE_INTEGER { QuadPart: 0 };
        // SAFETY: Both performance-counter outputs are live stack values.
        let start = unsafe { KeQueryPerformanceCounter(&mut frequency).QuadPart };
        // SAFETY: The counter call initialized the integer union view.
        let frequency = unsafe { frequency.QuadPart }.max(1);
        loop {
            let observed = self.with_nodes(|shared, engines| {
                // SAFETY: Clear while holding the state lock, before checking
                // the predicate; a following retirement sets it after unlock.
                unsafe {
                    KeClearEvent(self.runtime().nodes[node.ordinal() as usize].event.get());
                }
                ready(shared, engines)
            });
            if let Some(observed) = observed {
                return Ok(observed);
            }
            // SAFETY: Reading the counter has no retained pointers.
            let elapsed = unsafe { KeQueryPerformanceCounter(ptr::null_mut()).QuadPart } - start;
            let remaining = frequency * seconds - elapsed;
            if remaining <= 0 {
                return Err(THUFUR_TIMEOUT);
            }
            let mut timeout = LARGE_INTEGER {
                QuadPart: -(remaining * 10000000 / frequency).max(1),
            };
            // SAFETY: PASSIVE_LEVEL, nonalertable kernel wait on this owner's
            // initialized nonpaged event; the timer signals any retirement.
            let status = unsafe {
                KeWaitForSingleObject(
                    self.runtime().nodes[node.ordinal() as usize]
                        .event
                        .get()
                        .cast(),
                    THUFUR_EXECUTIVE,
                    THUFUR_KERNEL_MODE,
                    0,
                    &mut timeout,
                )
            };
            if status != THUFUR_SUCCESS {
                return Err(wait_error(status));
            }
        }
    }
}

fn intake_status(error: IntakeError) -> NTSTATUS {
    match error {
        IntakeError::Full | IntakeError::Suspended | IntakeError::Canceled => THUFUR_BUSY,
        IntakeError::Exhausted => THUFUR_UNSUCCESSFUL,
    }
}

const fn wait_error(status: NTSTATUS) -> NTSTATUS {
    // STATUS_TIMEOUT is NT_SUCCESS. A DDI must not report failed teardown or
    // control work as successful merely because its kernel wait expired.
    if status == THUFUR_WAIT_TIMEOUT {
        THUFUR_TIMEOUT
    } else if status < 0 {
        status
    } else {
        THUFUR_UNSUCCESSFUL
    }
}

const _: () = {
    assert!(THUFUR_TIMEOUT < 0);
    assert!(wait_error(THUFUR_WAIT_TIMEOUT) == THUFUR_TIMEOUT);
    assert!(wait_error(THUFUR_INVALID) == THUFUR_INVALID);
    assert!(wait_error(1) < 0);
};

unsafe extern "C" fn timer(
    _dpc: *mut KDPC,
    context: *mut c_void,
    _a: *mut c_void,
    _b: *mut c_void,
) {
    // SAFETY: Owner pins this initialized context until timer cancellation and
    // KeFlushQueuedDpcs; service takes the same bounded lock as the OS DPC.
    unsafe {
        let r = &*context.cast::<Runtime>();
        r.ticks.fetch_add(1, Ordering::Relaxed);
        r.service(false);
    }
}

impl Runtime {
    pub(super) fn interrupt_state(&self) -> &super::interrupts::State {
        &self.interrupts
    }
}

impl Owner {
    pub(in crate::bindings) fn post_display(&self, target: u32) -> Result<(u32, u32), NTSTATUS> {
        // SAFETY: PnP serializes this PASSIVE call with every display DDI.
        unsafe { self.runtime().system_display().post(target) }
    }

    /// Stops the device and leaves the legacy framebuffer scanning out `mode`
    /// for Basic Display.
    pub(in crate::bindings) fn hand_off(self, (width, height): (u32, u32)) {
        let framebuffer = self.adapter().framebuffer_port();
        self.release();
        // SAFETY: RELEASE completed, so nothing else drives the device, and
        // the adapter's mappings stay pinned until this owner drops.
        unsafe { framebuffer.post(width, height) };
    }

    /// Idempotent: called from both `hand_off` and `Drop`.
    fn release(&self) {
        // SAFETY: The caller has synchronously detached the IRQ entry before
        // releasing an attached owner. All DMA references retire before
        // packet/object RAM is freed; the adapter itself remains alive until
        // queue ports are dropped.
        unsafe {
            KeCancelTimer(self.runtime().timer.get());
            KeFlushQueuedDpcs();
            (*self.0.as_ptr()).adapter.release();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.release();
        // SAFETY: Release cancelled ticks, flushed callbacks and released the
        // adapter, so nothing references the runtime or its payload RAM.
        unsafe {
            ptr::drop_in_place(self.0.as_ptr());
            ExFreePoolWithTag(self.0.as_ptr().cast(), TAG);
        }
    }
}
