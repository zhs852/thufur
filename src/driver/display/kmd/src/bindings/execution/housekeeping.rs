//! Preserve native completion proof and payloads across normal preemption.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    Retry,
    Complete,
}

#[derive(Clone, Copy)]
pub(super) struct Pending {
    pub order: u64,
    pub active_order: u64,
    pub serial: Option<u64>,
    slot: usize,
    descriptor: Descriptor,
    epoch: u64,
    status: Status,
}

impl Pending {
    pub fn new(order: u64, slot: usize, descriptor: Descriptor, epoch: u64, queued: bool) -> Self {
        Self {
            order,
            active_order: order,
            serial: None,
            slot,
            descriptor,
            epoch,
            status: if queued {
                Status::Pending
            } else {
                Status::Retry
            },
        }
    }
}

pub(super) fn observe(s: &mut State<'_>, event: Option<Event>) {
    let Some(p) = &mut s.engine.housekeeping else {
        return;
    };
    if p.serial
        .is_some_and(|n| n <= s.engine.queue.internal_completed())
    {
        p.status = Status::Complete;
    }
    if matches!(event, Some(Event::Preempted { .. })) && p.status != Status::Complete {
        // The preemption record follows admitted completions and faults.
        // Anything left was unadmitted, so replay cannot repeat a native side effect.
        p.serial = None;
        p.status = Status::Retry;
    }
}

impl Owner {
    pub(super) fn wait_housekeeping(&self, ticket: Ticket) -> Result<(), NTSTATUS> {
        let seconds = 5;
        let node = ticket.node;
        assert!(ticket.internal);
        let mut frequency = LARGE_INTEGER { QuadPart: 0 };
        // SAFETY: Live stack storage receives this monotonic clock's frequency.
        let start = unsafe { KeQueryPerformanceCounter(&mut frequency).QuadPart };
        // SAFETY: The counter call initialized the integer union view.
        let frequency = unsafe { frequency.QuadPart }.max(1);
        let result = (|| {
            loop {
                let retry = self.wait_state_seconds(node, seconds, |s| {
                    let p = s
                        .engine
                        .housekeeping
                        .as_ref()
                        .expect("retained internal ticket");
                    assert_eq!(p.order, ticket.order);
                    // SAFETY: Counter reads have no retained pointers. A retry
                    // does not renew the original wait deadline.
                    let elapsed =
                        unsafe { KeQueryPerformanceCounter(ptr::null_mut()).QuadPart } - start;
                    if !matches!(
                        s.shared.phase,
                        AdapterPhase::Running
                            | AdapterPhase::Restarting
                            | AdapterPhase::PowerSaving
                            | AdapterPhase::PoweredOff
                    ) {
                        record("InternalPhase", s.debug_state().0);
                        Some(Err(THUFUR_BUSY))
                    } else if s.engine.observed.internal_faults != ticket.faults {
                        Some(Err(THUFUR_UNSUCCESSFUL))
                    } else if p.status == Status::Complete {
                        // D3 drained older work and preserves its object state;
                        // the waiter may wake after the power transition.
                        Some(Ok(false))
                    } else if s.shared.phase == AdapterPhase::PoweredOff {
                        record("InternalPhase", s.debug_state().0);
                        Some(Err(THUFUR_BUSY))
                    } else if elapsed >= frequency * seconds {
                        Some(Err(THUFUR_TIMEOUT))
                    } else if p.status == Status::Retry {
                        (s.engine.preempt.is_none() && s.engine.recovery.is_none())
                            .then_some(Ok(true))
                    } else if s.engine.queue.epoch() != p.epoch && s.engine.preempt.is_none() {
                        // Reset has no unadmitted-only guarantee. An uncertain
                        // native operation must not be replayed after it.
                        record("InternalReset", 1);
                        Some(Err(THUFUR_BUSY))
                    } else {
                        None
                    }
                })??;
                if !retry {
                    return Ok(());
                }
                self.retry_housekeeping(node, ticket.order, start + frequency * seconds)?;
            }
        })();
        if let Err(status) = result {
            self.with(node, |s| {
                record("InternalNode", node.ordinal());
                record("InternalStatus", status as u32);
                #[cfg(feature = "diagnostics")]
                {
                    let pending = s.engine.housekeeping.as_ref().unwrap();
                    // SAFETY: The internal ticket pins its immutable payload
                    // until this waiter releases the slot below, across reset.
                    let bytes = unsafe {
                        let packet = self.runtime().nodes[node.ordinal() as usize].packets
                            [pending.slot]
                            .as_ref()
                            .unwrap()
                            .0
                            .as_ref();
                        (*packet.memory.get()).bytes()
                    };
                    record(
                        "InternalOpcode",
                        u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                    );
                    record("InternalBytes", pending.descriptor.bytes);
                }
                record(
                    "InternalFaultReason",
                    s.engine.observed.fault.map_or(0, |f| f.reason),
                );
                record(
                    "InternalFaultContext",
                    s.engine
                        .observed
                        .fault
                        .and_then(|f| f.packet)
                        .map_or(u32::MAX, |p| p.context),
                );
            });
            // Exclude new preparers before releasing a payload whose GPU
            // readers may still be alive. Adapter recovery drains those readers.
            self.fail_global_objects();
        }
        self.with(node, |s| {
            let p = s.engine.housekeeping.take().expect("owned internal ticket");
            assert_eq!(p.order, ticket.order);
            s.engine.storage.release(p.slot);
        });
        self.signal();
        result
    }

    fn retry_housekeeping(&self, node: Node, order: u64, deadline: i64) -> Result<(), NTSTATUS> {
        let lease = self.prepare_housekeeping(node, false, Some(order), Some(deadline))?;
        let preparation = lease.preparation.as_ref().unwrap();
        // SAFETY: The new slot needs an empty journal. Its descriptor keeps
        // pointing to the original, separately pinned immutable native bytes.
        unsafe {
            let packet = self.runtime().nodes[node.ordinal() as usize].packets[preparation.slot()]
                .as_ref()
                .unwrap()
                .0
                .as_ref();
            *packet.metadata.get() = Metadata::default();
            *packet.paging_bytes.get() = 0;
            *packet.aperture_bytes.get() = 0;
        }
        self.with(node, |s| {
            if !s.engine.storage.ready(preparation) {
                return;
            }
            let p = s.engine.housekeeping.as_mut().unwrap();
            assert_eq!(p.order, order);
            assert!(p.status == Status::Retry);
            p.active_order = s.engine.storage.enqueue(preparation, p.descriptor, 0);
            p.serial = None;
            p.epoch = s.engine.queue.epoch();
            p.status = Status::Pending;
        });
        Ok(())
    }
}
