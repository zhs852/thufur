use super::*;

/// A queue owns this non-cloneable view; the pinned Runtime owns its adapter.
pub(in crate::bindings) struct ChannelPort {
    registers: RegisterView,
    memory: NonNull<u8>,
    node: Node,
}

pub(in crate::bindings) fn command_status(error: crate::scheduler::Error) -> NTSTATUS {
    match error {
        crate::scheduler::Error::Full => THUFUR_BUSY,
        _ => THUFUR_INVALID,
    }
}

impl Channel for ChannelPort {
    fn read(&self, register: u64) -> u64 {
        self.registers.read(self.node.register(register))
    }
    fn write(&self, register: u64, value: u64) {
        self.registers.write(self.node.register(register), value);
    }
    fn descriptor(&self, slot: usize, data: &[u8; DESCRIPTOR_BYTES]) {
        assert!(slot < scheduler::CAPACITY);
        // SAFETY: The queue owns this unconsumed slot; the release doorbell
        // publishes the complete wire value after this write.
        unsafe {
            self.memory
                .as_ptr()
                .add(slot * DESCRIPTOR_BYTES)
                .cast::<[u8; DESCRIPTOR_BYTES]>()
                .write_volatile(*data)
        };
    }
    fn record(&self, slot: usize) -> [u8; RECORD_BYTES] {
        assert!(slot < MAX_RING_ENTRIES as usize);
        // SAFETY: The device published this bounded record before the acquire
        // tail read and cannot reuse it until the queue acknowledges its head.
        unsafe {
            self.memory
                .as_ptr()
                .add(RECORD_OFFSET + slot * RECORD_BYTES)
                .cast::<[u8; RECORD_BYTES]>()
                .read_volatile()
        }
    }
    fn completed(&self) -> u64 {
        // SAFETY: The constructor pins the adapter's aligned channel page
        // until this port is dropped; retirement uses the shared acquire.
        let word = unsafe { &*self.memory.as_ptr().add(FENCE_OFFSET).cast::<AtomicU64>() };
        completed_fence(word)
    }
}

impl Adapter {
    /// # Safety
    /// The adapter must outlive this non-cloneable queue port. The caller
    /// drains and releases the adapter before dropping DMA payload storage.
    pub(in crate::bindings) unsafe fn channel(&self, node: Node) -> ChannelPort {
        ChannelPort {
            registers: RegisterView(self.registers.base),
            memory: self.channels[node.ordinal() as usize].base,
            node,
        }
    }
}
