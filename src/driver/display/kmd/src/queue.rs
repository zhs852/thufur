//! Nonblocking node transport. The binding layer serializes callers and owns
//! DMA storage; neither ring consumption nor a doorbell completes an OS fence.
#![forbid(unsafe_code)]
use crate::{
    protocol::{Descriptor, Record, registers::*},
    scheduler::{CAPACITY, Error, Fault, Scheduler},
};

pub trait Channel {
    fn read(&self, register: u64) -> u64;
    fn write(&self, register: u64, value: u64);
    fn descriptor(&self, slot: usize, data: &[u8; DESCRIPTOR_BYTES]);
    fn record(&self, slot: usize) -> [u8; RECORD_BYTES];
    fn completed(&self) -> u64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Completed(u32),
    Retired,
    Fault(Fault),
    Preempted { request: u32, completed: u32 },
}

pub struct Queue<C> {
    pub(crate) channel: C,
    ledger: Scheduler,
    tail: u32,
    /// The ring head as last read: the device never moves it back.
    consumed: u32,
    head: u32,
    /// The record tail and completed serial as last sampled, which later
    /// steps of a turn retire from without reading them again.
    record_tail: u32,
    completed: u64,
    preempt: Option<u32>,
    fault_irq: bool,
    fault_offset: Option<u32>,
    broken: bool,
    publication_fault: bool,
}

impl<C: Channel> Queue<C> {
    pub fn new(channel: C) -> Self {
        let ledger = Scheduler::at(channel.read(REG_ACCEPTED));
        let completed = channel.completed();
        Self {
            channel,
            ledger,
            tail: 0,
            consumed: 0,
            head: 0,
            record_tail: 0,
            completed,
            preempt: None,
            fault_irq: false,
            fault_offset: None,
            broken: false,
            publication_fault: false,
        }
    }

    pub fn submit(&mut self, dma: Descriptor, process: usize) -> Result<u64, Error> {
        self.publish(dma, process, false)
    }

    pub fn submit_internal(&mut self, dma: Descriptor) -> Result<u64, Error> {
        self.publish(dma, 0, true)
    }

    /// A local publication failure has no trustworthy OS packet attribution.
    /// Emit the same recovery event as a malformed device publication record.
    pub fn recover(&mut self) {
        self.broken = true;
        self.publication_fault = true;
    }

    fn publish(&mut self, dma: Descriptor, process: usize, internal: bool) -> Result<u64, Error> {
        if self.broken {
            return Err(Error::Recovering);
        }
        if self.preempt.is_some() {
            return Err(Error::Full);
        }
        if self.tail.wrapping_sub(self.consumed) >= CAPACITY as u32 {
            self.consumed = self.channel.read(REG_RING_HEAD) as u32;
            if self.tail.wrapping_sub(self.consumed) >= CAPACITY as u32 {
                return Err(Error::Full);
            }
        }
        let dma = if internal {
            self.ledger.submit_internal(dma)?
        } else {
            self.ledger.submit(dma, process)?
        };
        self.channel
            .descriptor(self.tail as usize % CAPACITY, &dma.encode());
        let tail = self.tail.wrapping_add(1);
        self.channel.write(REG_RING_TAIL, u64::from(tail));
        match self.channel.read(REG_RESULT) {
            RESULT_OK => {
                self.tail = tail;
                Ok(dma.serial)
            }
            RESULT_BUSY => {
                self.ledger.unpublished(dma.serial);
                Err(Error::Full)
            }
            _ => {
                // Invalid channel publication is recovered by the OS. Keep
                // the identity until reset establishes the accepted watermark.
                self.recover();
                Err(Error::Invalid)
            }
        }
    }

    pub fn preempt(&mut self, request: u32) -> Result<(), Error> {
        if self.broken {
            return Err(Error::Recovering);
        }
        if self.preempt.is_some() {
            return Err(Error::Full);
        }
        self.command(CMD_PREEMPT, u64::from(request))?;
        self.preempt = Some(request);
        Ok(())
    }

    pub fn rejected(&mut self, os: u32) -> Result<(), Error> {
        if self.broken {
            return Err(Error::Recovering);
        }
        if self.preempt.is_some() {
            return Err(Error::Full);
        }
        self.ledger.rejected(os)
    }

    fn command(&self, command: u64, arg: u64) -> Result<(), Error> {
        self.channel.write(REG_ARG0, arg);
        self.channel.write(REG_COMMAND, command);
        match self.channel.read(REG_RESULT) {
            RESULT_OK => Ok(()),
            RESULT_BUSY => Err(Error::Full),
            _ => Err(Error::Invalid),
        }
    }

    /// Engine reset aborts without waiting for committed GPU work. The device
    /// gates later admission until its aborted users retire.
    pub fn reset(&mut self) -> Result<u32, Error> {
        self.command(CMD_ENGINE_RESET, 0)?;
        let aborted = self.channel.read(REG_ARG0);
        let accepted = self.channel.read(REG_ACCEPTED);
        let os = self.ledger.reset(aborted, accepted)?;
        self.reset_channels();
        Ok(os)
    }

    /// The caller has already completed CMD_ADAPTER_RESET at PASSIVE_LEVEL,
    /// outside its state lock, while excluding all other channel access.
    pub fn finish_adapter_reset(&mut self, last_os: u32) -> Result<(), Error> {
        let accepted = self.channel.read(REG_ACCEPTED);
        self.ledger.adapter_reset(accepted, last_os)?;
        self.reset_channels();
        Ok(())
    }

    /// Reconnect transport counters after a cold host imported this idle ledger.
    /// Windows fence identities and scheduler epochs remain unchanged.
    pub fn reconnect(&mut self) -> Result<(), Error> {
        if self.ledger.pending() != 0
            || self.channel.read(REG_ACCEPTED) != self.ledger.retired()
            || self.channel.completed() != self.ledger.retired()
        {
            return Err(Error::Invalid);
        }
        self.reset_channels();
        Ok(())
    }

    fn reset_channels(&mut self) {
        self.head = self.channel.read(REG_RECORD_TAIL) as u32;
        self.record_tail = self.head;
        self.channel.write(REG_RECORD_HEAD, u64::from(self.head));
        self.tail = self.channel.read(REG_RING_TAIL) as u32;
        self.consumed = self.channel.read(REG_RING_HEAD) as u32;
        self.completed = self.channel.completed();
        self.preempt = None;
        self.fault_irq = false;
        self.fault_offset = None;
        self.broken = false;
        self.publication_fault = false;
        self.channel.write(REG_IRQ_STATUS, 15);
    }

    fn fault(&mut self, record: Option<Record>) -> Event {
        let fault = self.ledger.fault(record);
        self.fault_offset = fault.packet.and_then(|_| record.map(|r| r.offset));
        self.broken |= fault.packet.is_none();
        Event::Fault(fault)
    }

    /// Only a fault attributed to a live, trusted packet has a DMA offset.
    pub fn fault_offset(&self) -> Option<u32> {
        self.fault_offset
    }

    /// Acknowledges published records' interrupts and, when there were any,
    /// reads the tail they moved: the device publishes a record before its
    /// IRQ, so the tail read after the acknowledgement holds every record
    /// whose IRQ it cleared.
    fn acknowledge(&mut self) {
        let irq =
            self.channel.read(REG_IRQ_STATUS) & u64::from(IRQ_FAULT | IRQ_PREEMPT | IRQ_RESET);
        if irq != 0 {
            self.channel.write(REG_IRQ_STATUS, irq);
            self.record_tail = self.channel.read(REG_RECORD_TAIL) as u32;
        }
        self.fault_irq |= irq & u64::from(IRQ_FAULT) != 0;
    }

    /// Timer turns need no transport reads without outstanding work. Hardware
    /// interrupts and explicit fence queries still force a full snapshot.
    pub fn needs_poll(&self) -> bool {
        self.pending() != 0 || self.preempt.is_some() || self.fault_irq || self.publication_fault
    }

    /// One bounded retirement step. Callers impose their own DPC time budget
    /// and requeue; Idle means no currently published event, never GPU idle.
    /// A step that does not `sample` retires only from the last sample, with
    /// no register access: what was published since keeps its interrupt.
    pub fn poll(&mut self, sample: bool) -> Option<Event> {
        if sample {
            // Clear before sampling, so a completion published after the
            // sample keeps its IRQ. Cleared later, it would wait for the next
            // timer turn.
            self.channel
                .write(REG_IRQ_STATUS, u64::from(IRQ_COMPLETION));
        }
        if self.publication_fault {
            self.acknowledge();
            self.publication_fault = false;
            return Some(self.fault(None));
        }
        if self.broken {
            if sample {
                self.acknowledge();
            }
            return None;
        }
        if sample {
            // Sample completion BEFORE the records. A later successful fence
            // must never retire the identity of an as-yet-unseen earlier
            // fault: the device raises a record's IRQ before any later
            // completion, so the acknowledgement after this sample sees it.
            self.completed = self.channel.completed();
            self.acknowledge();
        }
        let (completed, tail) = (self.completed, self.record_tail);
        let count = tail.wrapping_sub(self.head);
        if count > MAX_RING_ENTRIES {
            return Some(self.fault(None));
        }
        if count != 0 {
            let bytes = self
                .channel
                .record(self.head as usize % MAX_RING_ENTRIES as usize);
            self.head = self.head.wrapping_add(1);
            self.channel.write(REG_RECORD_HEAD, u64::from(self.head));
            let Some(record) = Record::decode(&bytes) else {
                return Some(self.fault(None));
            };
            return Some(match record.kind {
                RECORD_FAULT => {
                    self.fault_irq = false;
                    self.fault(Some(record))
                }
                RECORD_PREEMPT
                    if self.preempt == Some(record.request)
                        && record.context == u32::MAX
                        && record.offset == 0
                        && record.reason == 0 =>
                {
                    match self.ledger.preempt(record.serial) {
                        Ok(completed) => {
                            self.preempt = None;
                            Event::Preempted {
                                request: record.request,
                                completed,
                            }
                        }
                        Err(_) => self.fault(None),
                    }
                }
                _ => self.fault(None),
            });
        }
        if self.fault_irq {
            // A fault can arrive after the first tail snapshot but before its
            // IRQ sample. Keep its identity for the next bounded poll turn.
            self.record_tail = self.channel.read(REG_RECORD_TAIL) as u32;
            if self.record_tail != self.head {
                return None;
            }
            return Some(self.fault(None));
        }
        let before = self.ledger.retired();
        match self.ledger.complete(completed) {
            Ok(Some(os)) => Some(Event::Completed(os)),
            Ok(None) => (self.ledger.retired() != before).then_some(Event::Retired),
            Err(_) => Some(self.fault(None)),
        }
    }

    pub fn pending(&self) -> usize {
        self.ledger.pending()
    }

    pub fn last_completed(&self) -> u32 {
        self.ledger.last_completed()
    }

    pub fn is_recovering(&self) -> bool {
        self.broken
    }

    /// An empty ledger can still await the device's preemption record.
    pub fn is_preempting(&self) -> bool {
        self.preempt.is_some()
    }

    pub fn retired(&self) -> u64 {
        self.ledger.retired()
    }

    pub fn internal_completed(&self) -> u64 {
        self.ledger.internal_completed()
    }

    pub fn epoch(&self) -> u64 {
        self.ledger.epoch()
    }

    pub fn root(&mut self, context: u32, space: u32, address: u64) -> Result<(), Error> {
        if self.broken {
            return Err(Error::Recovering);
        }
        if self.preempt.is_some() || self.pending() != 0 {
            return Err(Error::Full);
        }
        if context >= MAX_CONTEXTS || space >= MAX_CONTEXTS || address & (PAGE_BYTES - 1) != 0 {
            return Err(Error::Invalid);
        }
        self.channel.write(REG_ARG1, u64::from(space));
        self.channel.write(REG_ARG2, address);
        self.command(CMD_ROOT_PAGE_TABLE, u64::from(context))
    }

    pub fn context(&self, id: u32, space: Option<(u32, u32)>) -> Result<(), Error> {
        if let Some((space, process)) = space {
            self.channel.write(REG_ARG1, u64::from(space));
            self.channel.write(REG_ARG2, u64::from(process));
        }
        let command = match space {
            Some(_) => CMD_CONTEXT_CREATE,
            None => CMD_CONTEXT_DESTROY,
        };
        self.command(command, u64::from(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};

    struct Device {
        regs: [Cell<u64>; 29],
        descriptors: RefCell<[[u8; DESCRIPTOR_BYTES]; CAPACITY]>,
        records: RefCell<[[u8; RECORD_BYTES]; MAX_RING_ENTRIES as usize]>,
        completed: Cell<u64>,
        aborted: Cell<u64>,
        // Publish a fault and a later completion at a register read, or at
        // the completion sample (`SAMPLE`).
        race_at: Cell<Option<u64>>,
    }
    const SAMPLE: u64 = u64::MAX;
    impl Device {
        fn new() -> Self {
            Self {
                regs: core::array::from_fn(|_| Cell::new(0)),
                descriptors: RefCell::new([[0; DESCRIPTOR_BYTES]; CAPACITY]),
                records: RefCell::new([[0; RECORD_BYTES]; MAX_RING_ENTRIES as usize]),
                completed: Cell::new(0),
                aborted: Cell::new(0),
                race_at: Cell::new(None),
            }
        }
        fn set(&self, r: u64, v: u64) {
            self.regs[r as usize / 8].set(v);
        }
        fn record(&self, r: Record) {
            let tail = self.regs[REG_RECORD_TAIL as usize / 8].get() as u32;
            self.records.borrow_mut()[tail as usize % MAX_RING_ENTRIES as usize] = r.encode();
            self.set(REG_RECORD_TAIL, u64::from(tail.wrapping_add(1)));
            let irq = match r.kind {
                RECORD_FAULT => IRQ_FAULT,
                RECORD_PREEMPT => IRQ_PREEMPT,
                _ => IRQ_RESET,
            };
            self.set(
                REG_IRQ_STATUS,
                self.regs[REG_IRQ_STATUS as usize / 8].get() | u64::from(irq),
            );
        }
        fn race(&self) {
            self.race_at.set(None);
            self.record(Record {
                serial: 1,
                context: 0,
                offset: 64,
                reason: FAULT_GPU,
                kind: RECORD_FAULT,
                ..Record::default()
            });
            self.completed.set(2);
        }
    }
    impl Channel for Device {
        fn read(&self, r: u64) -> u64 {
            if self.race_at.get() == Some(r) {
                self.race();
            }
            self.regs[r as usize / 8].get()
        }
        fn write(&self, r: u64, v: u64) {
            if r == REG_RING_TAIL && self.regs[REG_RESULT as usize / 8].get() == RESULT_BUSY {
                return;
            }
            self.set(
                r,
                if r == REG_IRQ_STATUS {
                    self.regs[r as usize / 8].get() & !v
                } else {
                    v
                },
            );
            if r == REG_COMMAND && v == CMD_ENGINE_RESET {
                self.set(REG_ARG0, self.aborted.get());
            }
        }
        fn descriptor(&self, slot: usize, bytes: &[u8; DESCRIPTOR_BYTES]) {
            self.descriptors.borrow_mut()[slot] = *bytes;
        }
        fn record(&self, slot: usize) -> [u8; RECORD_BYTES] {
            self.records.borrow()[slot]
        }
        fn completed(&self) -> u64 {
            if self.race_at.get() == Some(SAMPLE) {
                self.race();
            }
            self.completed.get()
        }
    }
    fn dma(os_id: u32) -> Descriptor {
        Descriptor {
            os_id,
            address: 4096,
            bytes: 4,
            ..Descriptor::default()
        }
    }

    #[test]
    fn unadmitted_empty_packets_do_not_advance_preemption_or_reset_fences() {
        let mut q = Queue::new(Device::new());
        let empty = Descriptor::default();
        assert_eq!(q.submit(dma(47), 100), Ok(1));
        assert_eq!(q.submit(empty, 100), Ok(2));
        assert_eq!(q.submit(dma(48), 100), Ok(3));
        q.channel.completed.set(1);
        q.preempt(0).unwrap();
        q.channel.record(Record {
            serial: 1,
            context: u32::MAX,
            kind: RECORD_PREEMPT,
            ..Record::default()
        });
        q.channel.set(REG_RING_HEAD, 3);
        assert_eq!(
            q.poll(true),
            Some(Event::Preempted {
                request: 0,
                completed: 47,
            })
        );
        assert_eq!((q.pending(), q.ledger.last_completed()), (0, 47));
        assert_eq!(q.poll(true), None);
        assert_eq!(q.submit(empty, 100), Ok(4));
        assert_eq!(q.submit(dma(49), 100), Ok(5));
        q.channel.set(REG_RESULT, RESULT_BUSY);
        assert_eq!(
            q.submit(Descriptor { os_id: 99, ..empty }, 100),
            Err(Error::Full)
        );
        assert_eq!((q.pending(), q.channel.read(REG_RING_TAIL)), (2, 5));
        q.channel.set(REG_RESULT, RESULT_OK);
        q.preempt(91).unwrap();
        q.channel.record(Record {
            serial: 4,
            context: u32::MAX,
            kind: RECORD_PREEMPT,
            request: 92,
            ..Record::default()
        });
        assert!(matches!(
            q.poll(true),
            Some(Event::Fault(Fault { packet: None, .. }))
        ));
        assert!(q.is_recovering() && q.is_preempting());
        assert_eq!((q.retired(), q.ledger.last_completed()), (3, 47));
        q.channel.set(REG_ACCEPTED, 5);
        q.channel.aborted.set(5);
        assert_eq!(q.reset(), Ok(49));
        assert!(!q.is_recovering() && !q.is_preempting());
        assert_eq!((q.pending(), q.ledger.last_completed()), (0, 49));
        // Windows uses the reset fence as its new preemption baseline, while
        // the device still holds the last genuinely completed serial.
        assert_eq!(q.channel.completed.get(), 1);
        assert_eq!(q.poll(true), None);
        q.preempt(93).unwrap();
        q.channel.record(Record {
            serial: 1,
            context: u32::MAX,
            kind: RECORD_PREEMPT,
            request: 93,
            ..Record::default()
        });
        assert_eq!(
            q.poll(true),
            Some(Event::Preempted {
                request: 93,
                completed: 49,
            })
        );
        assert_eq!(q.poll(true), None);
        assert_eq!(q.submit(empty, 100), Ok(6));
    }

    #[test]
    fn faults_precede_later_completions_even_when_publication_races_the_reader() {
        for register in [SAMPLE, REG_IRQ_STATUS] {
            let mut q = Queue::new(Device::new());
            q.submit(dma(u32::MAX), 100).unwrap();
            q.submit(dma(1), 101).unwrap();
            q.channel.race_at.set(Some(register));
            let Some(Event::Fault(f)) = q.poll(true).or_else(|| q.poll(true)) else {
                panic!("lost fault identity")
            };
            assert_eq!(f.packet.unwrap().os_id, u32::MAX);
            assert_eq!(q.fault_offset(), Some(64));
            assert_eq!(q.poll(true), Some(Event::Completed(1)));
            q.channel.set(REG_IRQ_STATUS, u64::from(IRQ_FAULT));
            assert_eq!(
                q.poll(true),
                Some(Event::Fault(Fault {
                    packet: None,
                    reason: FAULT_DESCRIPTOR
                }))
            );
            assert_eq!(q.submit(dma(2), 100), Err(Error::Recovering));
            assert_eq!(q.fault_offset(), None);
            assert_eq!(q.poll(true), None);
        }
        // An unattributed fault can race the status read on an empty ledger;
        // the tail read after its acknowledgement holds it.
        let mut q = Queue::new(Device::new());
        assert!(!q.needs_poll());
        q.channel.race_at.set(Some(REG_IRQ_STATUS));
        assert!(matches!(
            q.poll(true),
            Some(Event::Fault(Fault { packet: None, .. }))
        ));
    }

    #[test]
    fn adapter_reset_resynchronizes_channels_and_includes_raw_os_intake() {
        let mut q = Queue::new(Device::new());
        assert_eq!(q.submit(dma(u32::MAX), 100), Ok(1));
        assert_eq!(q.submit_internal(dma(0)), Ok(2));
        q.channel.set(REG_RESULT, RESULT_INVALID);
        assert_eq!(q.submit(dma(0), 100), Err(Error::Invalid));
        assert_eq!(q.tail, 2);
        assert_eq!(q.channel.read(REG_RING_TAIL), 3);
        q.preempt = Some(77);
        q.fault_irq = true;
        q.channel.record(Record {
            context: u32::MAX,
            kind: RECORD_PREEMPT,
            request: 77,
            ..Record::default()
        });
        // The PASSIVE device reset has discarded the unaccepted serial,
        // drained GPU users, and retained the registered channel counters.
        q.channel.set(REG_ACCEPTED, 2);
        q.channel.set(REG_RING_HEAD, 3);
        q.channel.set(REG_IRQ_STATUS, 15);
        q.channel.completed.set(2);
        q.channel.set(REG_RESULT, RESULT_OK);
        let epoch = q.epoch();
        assert_eq!(q.finish_adapter_reset(1), Ok(()));
        assert_eq!(
            (q.pending(), q.retired(), q.ledger.last_completed()),
            (0, 2, 1)
        );
        assert_eq!(q.epoch(), epoch + 1);
        assert!(!q.is_recovering() && !q.is_preempting());
        assert_eq!(q.channel.read(REG_IRQ_STATUS), 0);
        assert_eq!(
            q.channel.read(REG_RECORD_HEAD),
            q.channel.read(REG_RECORD_TAIL)
        );
        assert_eq!(q.poll(true), None);
        assert_eq!(q.submit(dma(1), 100), Ok(3));
        assert_eq!(q.channel.read(REG_RING_TAIL), 4);
        q.channel.completed.set(3);
        assert_eq!(q.poll(true), Some(Event::Completed(1)));
    }
}
