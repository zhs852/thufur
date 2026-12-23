//! Serialize retirement through DIRQL delivery without holding the state lock.
use super::super::notifications::{Batch, POLL_BUDGET};
use super::*;
use crate::queue::Channel;

pub(super) struct Service<'a>(&'a Runtime);

impl Runtime {
    pub(super) fn request_service(&self) {
        if self.interrupts.closing() {
            return;
        }
        self.wake_pending.store(true, Ordering::Release);
        // SAFETY: Owner pins this initialized DPC through callback flushing.
        // Software preparation needs no synchronized interrupt callback. Keep
        // its request when an exclusive service turn already owns retirement.
        unsafe {
            KeInsertQueueDpc(self.dpc.get(), ptr::null_mut(), ptr::null_mut());
        }
    }

    fn try_service(&self) -> Option<Service<'_>> {
        // A failed compare_exchange would not publish wake_pending to drop.
        (!self.servicing.swap(true, Ordering::AcqRel)).then(|| Service(self))
    }

    pub(in crate::bindings) fn service(&self, from_irq: bool) {
        if self.interrupts.closing() {
            return;
        }
        self.wake_pending.store(true, Ordering::Release);
        let Some(mut service) = self.try_service() else {
            return;
        };
        self.wake_pending.swap(false, Ordering::Acquire);
        // A failed synchronization retains the batch. Never retire a later
        // event before this batch has reached the notification boundary.
        if service.deliver().is_ok() {
            let progress = service.collect(from_irq, false);
            if progress.is_some() {
                let _ = service.deliver();
            }
            if progress != Some(false) {
                // A bounded turn can leave published completions behind an
                // acknowledged IRQ. Retry progress or a contended state lock
                // after releasing the service token, without pacing on ticks.
                self.wake_pending.store(true, Ordering::Release);
            }
        }
        // Complete this delivery in the owning DPC turn. Handing software
        // retirement to a second DPC adds another scheduler delay; the service
        // token also excludes overlapping registered/custom notifications.
        self.interrupts.notify_dpc();
        self.interrupts.notify_children(&self.display);
        self.interrupts.rearm();
    }
}

impl Owner {
    pub(super) fn service_exclusive(&self) -> Result<Service<'_>, NTSTATUS> {
        self.wait_state(Node::Render, |_| self.runtime().try_service())
    }

    pub(in crate::bindings) fn current_fence(&self, node: Node) -> Result<u32, NTSTATUS> {
        let mut service = self.service_exclusive()?;
        loop {
            service.deliver()?;
            if service.collect(false, true) != Some(true) {
                break;
            }
        }
        service.deliver()?;
        self.with(node, |s| {
            if !s.running() || s.engine.recovery.is_some() {
                Err(THUFUR_UNSUCCESSFUL)
            } else {
                Ok(s.engine.queue.last_completed())
            }
        })
    }
}

impl Service<'_> {
    pub(super) fn cancel(&mut self) {
        // SAFETY: This token uniquely owns delivery, including during reset.
        unsafe { *self.0.notices.get() = Batch::EMPTY };
    }

    pub(super) fn cancel_node(&mut self, node: Node) {
        // SAFETY: This token uniquely owns the retained notification batch.
        unsafe {
            (*self.0.notices.get()).cancel(node);
        }
    }

    pub(super) fn deliver(&mut self) -> Result<(), NTSTATUS> {
        // SAFETY: A Service token uniquely owns this initialized batch. The
        // synchronous DIRQL callback retains it only until report returns.
        unsafe {
            self.0.interrupts.report(&*self.0.notices.get())?;
            *self.0.notices.get() = Batch::EMPTY;
        }
        Ok(())
    }

    fn collect(&mut self, from_irq: bool, passive: bool) -> Option<bool> {
        let r = self.0;
        // SAFETY: DPC callers try the state lock; a PASSIVE query raises IRQL
        // for the same bounded turn. The exclusive service token serializes
        // batches across the unlocked notification callback and reset.
        unsafe {
            let irql = if passive {
                Some(KeAcquireSpinLockRaiseToDpc(r.lock.get()))
            } else if KeTryToAcquireSpinLockAtDpcLevel(r.lock.get()) != 0 {
                None
            } else {
                return None;
            };
            let shared = &mut *r.state.get();
            let batch = &mut *r.notices.get();
            assert!(batch.events().is_empty());
            let mut changed = false;
            if matches!(
                shared.phase,
                AdapterPhase::Running | AdapterPhase::Restarting | AdapterPhase::PowerSaving
            ) {
                let start = KeQueryPerformanceCounter(ptr::null_mut()).QuadPart;
                let mut idle = 0;
                // Each node's registers are read once a turn: what is
                // published after its sample keeps its IRQ for the next turn.
                let mut sampled = [false; NODE_COUNT as usize];
                for _ in 0..POLL_BUDGET {
                    let node = shared.next_node;
                    shared.next_node = match node {
                        Node::Render => Node::Copy,
                        Node::Copy => Node::Render,
                    };
                    let mut state = State {
                        shared,
                        engine: &mut *r.nodes[node.ordinal() as usize].state.get(),
                    };
                    let s = &mut state;
                    let raised = r.interrupts.take_raised(node);
                    let sample = !sampled[node.ordinal() as usize];
                    let event = if raised || passive || s.engine.queue.needs_poll() || !sample {
                        sampled[node.ordinal() as usize] = true;
                        s.engine.queue.poll(sample)
                    } else {
                        None
                    };
                    housekeeping::observe(s, event);
                    match event {
                        Some(Event::Completed(os)) => s.engine.observed.completed = os,
                        Some(Event::Retired) | None => {}
                        Some(Event::Fault(fault)) => {
                            if fault.packet.is_none() {
                                s.engine.storage.suspend();
                            }
                            s.engine.observed.completed = s.engine.queue.last_completed();
                            s.engine.observed.faults += 1;
                            if fault.packet.is_none_or(|p| {
                                s.shared
                                    .resources
                                    .as_ref()
                                    .is_some_and(|r| r.context(node) == p.context)
                            }) {
                                s.engine.observed.internal_faults += 1;
                            }
                            s.engine.observed.fault = Some(fault);
                            s.engine.observed.fault_offset = s.engine.queue.fault_offset();
                        }
                        Some(Event::Preempted { request, completed }) => {
                            if preemption::received(s, request, completed) && from_irq {
                                r.irq_preempt.fetch_add(1, Ordering::Release);
                            }
                        }
                    }
                    // Preemption is reported only after its CPU readers end.
                    if s.running()
                        && let Some(event) = event
                        && !matches!(event, Event::Preempted { .. })
                    {
                        batch.push(node, event);
                    }
                    // A preemption retires canceled descriptors too. Only the
                    // successful prefix may commit aperture metadata; a fault
                    // similarly commits predecessors, never its own journal.
                    let successful = match event {
                        Some(Event::Fault(fault)) => fault.packet.map_or(0, |p| p.serial - 1),
                        Some(Event::Preempted { .. }) => s.engine.queue.channel.completed(),
                        _ => s.engine.queue.retired(),
                    };
                    s.engine
                        .storage
                        .retire(s.engine.queue.retired(), |slot, serial| {
                            if serial <= successful {
                                let packet = r.nodes[node.ordinal() as usize].packets[slot]
                                    .as_ref()
                                    .unwrap()
                                    .0
                                    .as_ref();
                                let bytes = *packet.aperture_bytes.get();
                                let journal = &(*packet.memory.get()).bytes()
                                    [MAX_DMA_BYTES as usize..MAX_DMA_BYTES as usize + bytes];
                                // Validated during preparation and immutable until
                                // this retirement releases the slot's ownership.
                                if r.aperture.get().apply(journal).is_err() {
                                    super::super::fail_fast(2);
                                }
                            }
                        });
                    let progress = intake::publish(s) || event.is_some();
                    idle = if progress { 0 } else { idle + 1 };
                    changed |= progress;
                    if idle == NODE_COUNT {
                        break;
                    }
                    if KeQueryPerformanceCounter(ptr::null_mut()).QuadPart - start >= r.budget {
                        break;
                    }
                }
                for node in Node::ALL {
                    let mut state = State {
                        shared,
                        engine: &mut *r.nodes[node.ordinal() as usize].state.get(),
                    };
                    let s = &mut state;
                    if preemption::poll(s) {
                        changed = true;
                        if let Some((request, completed)) = s.engine.observed.preempt {
                            batch.push(node, Event::Preempted { request, completed });
                        }
                    }
                    changed |= recovery::poll(s);
                    changed |= control::poll(s);
                }
            }
            if let Some(irql) = irql {
                KeReleaseSpinLock(r.lock.get(), irql);
            } else {
                KeReleaseSpinLockFromDpcLevel(r.lock.get());
            }
            Some(changed)
        }
    }
}

impl Drop for Service<'_> {
    fn drop(&mut self) {
        self.0.servicing.swap(false, Ordering::AcqRel);
        if self.0.wake_pending.load(Ordering::Acquire) {
            self.0.request_service();
        }
        // SAFETY: Both initialized events stay pinned through this service.
        unsafe {
            for node in &self.0.nodes {
                KeSetEvent(node.event.get(), 0, 0);
            }
        }
    }
}
