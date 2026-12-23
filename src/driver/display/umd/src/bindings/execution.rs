//! Immutable command allocations, retired through a monitored fence.
use super::{device, raw::*};
use crate::batch::{Batch, Error};
use core::{
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};
pub(super) mod kernel;
mod objects;
mod pipelines;
mod presentation;
mod uploads;
pub(super) use kernel::{Kernel, MappingAccess};
pub(super) use uploads::{Owned, STAGE_BYTES};

/// A context starts with a few command buffers and grows only while all of
/// them are in flight. A draw-heavy game submits hundreds a frame, and the
/// limit must span one, or the CPU and GPU take turns instead of overlapping.
const FIRST_SLOTS: usize = 3;
const SLOTS: usize = 256;
#[derive(Default)]
struct Slot {
    allocation: u32,
    cpu: *mut u8,
    address: u64,
    resident: bool,
    serial: u64,
    references: Vec<u32>,
}
struct Temporary {
    owned: Owned,
    slot: Option<usize>,
}
#[derive(Default)]
pub(super) struct Execution {
    pending: Batch,
    slots: Vec<Slot>,
    /// How many of the slots have their allocation, address and mapping.
    ready: usize,
    presents: [presentation::Present; 3],
    object: u32,
    value: *mut AtomicU64,
    serial: u64,
    next_present: usize,
    failed: Option<HRESULT>,
    temporary: Vec<Temporary>,
    uploads: Vec<super::resource::Resource>,
    stage: Option<uploads::Stage>,
    objects: objects::Objects,
    pipelines: pipelines::Pipelines,
    pub(super) pipeline_statistics: u32,
    /// Rename versions this device holds beyond each resource's first.
    pub(super) versions: usize,
    pub(super) ring: Option<super::resource::Ring>,
    pub(super) house: super::resource::House,
    pub(super) targets: [*const super::view::View; 8],
    pub(super) compute_uavs: super::view::UavSlots,
    pub(super) pixel_uavs: super::view::UavSlots,
    pub(super) depth: *const super::view::View,
    pub(super) shaders: [u32; super::stage::COUNT],
    pub(super) shader_classes: [u32; super::stage::COUNT],
    pub(super) resources: [Vec<*const super::view::View>; super::stage::COUNT],
    pub(super) constants: [Vec<super::stage::Constant>; super::stage::COUNT],
    pub(super) vertex_buffers: [super::vertex::Buffer; 32],
    pub(super) index: super::vertex::Index,
    pub(super) stream_output: Option<u32>,
    pub(super) stream_targets: [*const super::resource::Storage; 4],
    pub(super) predication: Option<super::query::Predicate>,
}

fn batch_error(error: Error) -> HRESULT {
    match error {
        Error::Memory => THUFUR_OUTOFMEMORY,
        _ => THUFUR_INVALIDARG,
    }
}

impl Execution {
    /// # Safety
    /// The device retains its paging and monitored-fence callbacks.
    pub(super) unsafe fn ensure_fence(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        // SAFETY: Record ownership immediately, before any subsequent callback.
        unsafe {
            if self.object == 0 {
                (self.object, self.value) = kernel.create_fence()?;
            }
            Ok(())
        }
    }
    /// # Safety
    /// This execution owns the initialized context and monitored fence.
    pub(super) unsafe fn event(&mut self, kernel: Kernel) -> Result<u64, HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let event = self.serial.checked_add(1).ok_or(THUFUR_DEVICE_REMOVED)?;
        if self.pending.bytes.is_empty() {
            // SAFETY: An empty batch still needs a scheduler marker after
            // runtime GPU waits/presents that followed our last DMA fence.
            unsafe {
                self.ensure_fence(kernel)?;
                if let Err(error) = kernel.signal(self.object, event) {
                    self.failed = Some(error);
                    return Err(error);
                }
            }
            self.serial = event;
        }
        Ok(event)
    }
    /// # Safety
    /// This execution retains its device's callbacks and monitored fence.
    pub(super) unsafe fn event_ready(
        &mut self,
        kernel: Kernel,
        event: u64,
        flush: bool,
    ) -> Result<bool, HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // SAFETY: Submit only when this event still covers unsubmitted work;
        // completion is an acquired atomic read, never a blocking CPU wait.
        unsafe {
            if flush && event > self.serial {
                self.flush(kernel)?;
            }
            Ok(event <= self.completed())
        }
    }
    /// # Safety
    /// This device retains its monitored fence and allocation handles.
    pub(super) unsafe fn busy(&self, allocation: u32) -> Result<bool, HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // SAFETY: One acquired fence snapshot covers every completed slot.
        let completed = unsafe { self.completed() };
        Ok(self.names(allocation)
            || self.slots.iter().any(|slot| {
                slot.serial > completed && slot.references.binary_search(&allocation).is_ok()
            })
            || self.presents.iter().any(|present| {
                (present.preparing || present.serial > completed)
                    && present.references.binary_search(&allocation).is_ok()
            }))
    }
    /// Whether the batch being built names the allocation.
    pub(super) fn names(&self, allocation: u32) -> bool {
        self.pending.allocations.binary_search(&allocation).is_ok()
    }
    // Deallocate2 closes the user handle immediately; VidMm retains the storage
    // for submitted users. Retiring their slots must not Evict that closed handle.
    pub(super) fn forget_allocation(&mut self, allocation: u32) {
        for slot in &mut self.slots {
            if let Ok(index) = slot.references.binary_search(&allocation) {
                slot.references.remove(index);
            }
        }
        for present in &mut self.presents {
            if let Ok(index) = present.references.binary_search(&allocation) {
                present.references.remove(index);
            }
        }
    }
    /// # Safety
    /// The runtime retains this device through a blocking, nonpolling wait.
    pub(super) unsafe fn wait_allocation(
        &mut self,
        kernel: Kernel,
        allocation: u32,
    ) -> Result<(), HRESULT> {
        // SAFETY: Submit pending users before waiting for their exact leases.
        // A batch that does not name the allocation goes on being built: a
        // result read back a frame after its copy must not end the batch.
        unsafe {
            if self.names(allocation) {
                self.flush(kernel)?;
            }
            for i in 0..self.slots.len() {
                if self.slots[i].references.binary_search(&allocation).is_ok() {
                    self.retire(kernel, i, true)?;
                }
            }
            Ok(())
        }
    }
    /// # Safety
    /// The caller owns this unlocked internal allocation. Ownership transfers
    /// only on success; the packet references it until this batch retires.
    pub(super) unsafe fn append_owned(
        &mut self,
        kernel: Kernel,
        opcode: u32,
        words: &[u32],
        allocations: &[u32],
        owned: Owned,
        primaries: &[u32],
    ) -> Result<(), HRESULT> {
        // SAFETY: The single packet has the same ownership contract.
        unsafe { self.append_many_owned(kernel, &[(opcode, words)], allocations, owned, primaries) }
    }
    /// # Safety
    /// The caller transfers one unlocked internal allocation on success only.
    pub(super) unsafe fn append_many_owned(
        &mut self,
        kernel: Kernel,
        packets: &[(u32, &[u32])],
        allocations: &[u32],
        owned: Owned,
        primaries: &[u32],
    ) -> Result<(), HRESULT> {
        self.temporary
            .try_reserve(1)
            .map_err(|_| THUFUR_OUTOFMEMORY)?;
        // SAFETY: Reserving temporary storage before appending makes transfer
        // infallible after packet admission, even if append flushes a full batch.
        unsafe { self.append_many_written(kernel, packets, allocations, primaries)? };
        self.temporary.push(Temporary { owned, slot: None });
        Ok(())
    }
    /// # Safety
    /// The runtime retains the kernel handles and serializes this device's DDIs.
    pub(super) unsafe fn append(
        &mut self,
        kernel: Kernel,
        opcode: u32,
        words: &[u32],
        allocations: &[u32],
    ) -> Result<(), HRESULT> {
        // SAFETY: The same ownership and serialization apply to one packet.
        unsafe { self.append_many(kernel, &[(opcode, words)], allocations) }
    }
    /// # Safety
    /// The runtime retains all objects referenced by this indivisible group.
    pub(super) unsafe fn append_many(
        &mut self,
        kernel: Kernel,
        packets: &[(u32, &[u32])],
        allocations: &[u32],
    ) -> Result<(), HRESULT> {
        // SAFETY: No packet in this group writes a displayable allocation.
        unsafe { self.append_many_written(kernel, packets, allocations, &[]) }
    }
    /// # Safety
    /// Written primaries are retained allocation references and this packet
    /// actually writes them. The runtime retains every handle through the DDI.
    pub(super) unsafe fn append_written(
        &mut self,
        kernel: Kernel,
        opcode: u32,
        words: &[u32],
        allocations: &[u32],
        primaries: &[u32],
    ) -> Result<(), HRESULT> {
        // SAFETY: One packet uses the same admission and ownership conditions.
        unsafe { self.append_many_written(kernel, &[(opcode, words)], allocations, primaries) }
    }
    /// # Safety
    /// Same retained objects and write classification as append_written.
    pub(super) unsafe fn append_many_written(
        &mut self,
        kernel: Kernel,
        packets: &[(u32, &[u32])],
        allocations: &[u32],
        primaries: &[u32],
    ) -> Result<(), HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // Prepare command storage while queuing work; a later DO_NOT_WAIT
        // Map must be able to submit it without allocating GPU objects.
        // SAFETY: The retained runtime callbacks initialize this execution's
        // own command allocations, independently of the packet's resources.
        unsafe { self.initialize(kernel)? };
        let result = match self.pending.append_many(packets, allocations, primaries) {
            Ok(()) => Ok(()),
            Err(Error::Full) => {
                // SAFETY: This execution owns all pending packets and slots.
                unsafe {
                    self.flush(kernel)?;
                }
                self.pending
                    .append_many(packets, allocations, primaries)
                    .map_err(batch_error)
            }
            Err(error) => Err(batch_error(error)),
        };
        if result.is_ok() {
            for (opcode, words) in packets {
                self.pipelines.observe(*opcode, words);
            }
        }
        result
    }
    /// # Safety
    /// The runtime retains these handles through execution and cleanup.
    unsafe fn initialize(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        // SAFETY: Every successful callback result is recorded before the next
        // callback can fail, so context destruction can clean up partial setup.
        unsafe {
            self.ensure_fence(kernel)?;
            if self.slots.len() < FIRST_SLOTS {
                self.slots.resize_with(FIRST_SLOTS, Slot::default);
            }
            // Every packet comes through here, and slots are only added.
            while let Some(slot) = self.slots.get_mut(self.ready) {
                if slot.allocation == 0 {
                    slot.allocation =
                        kernel.allocate(crate::batch::BATCH_BYTES, core::ptr::null_mut())?;
                }
                if !slot.resident {
                    let paging = kernel.resident(&[slot.allocation], false)?;
                    slot.resident = true;
                    if paging != 0 {
                        kernel.wait_gpu(kernel.paging, paging)?;
                    }
                }
                if slot.address == 0 {
                    let (address, paging) = kernel.map(
                        slot.allocation,
                        crate::batch::BATCH_BYTES,
                        0,
                        MappingAccess::Command,
                    )?;
                    slot.address = address;
                    if paging != 0 {
                        kernel.wait_gpu(kernel.paging, paging)?;
                    }
                }
                if slot.cpu.is_null() {
                    slot.cpu = kernel.lock(slot.allocation)?;
                }
                self.ready += 1;
            }
            Ok(())
        }
    }
    /// # Safety
    /// The OS retains this aligned read-only monitored-fence mapping.
    unsafe fn completed(&self) -> u64 {
        if self.value.is_null() {
            return 0;
        }
        // SAFETY: Windows publishes monitored fences atomically. Only an atomic
        // load is performed through this otherwise read-only CPU mapping.
        unsafe { (*self.value).load(Ordering::Acquire) }
    }
    /// The serial the pending batch will receive.
    pub(super) fn next_serial(&self) -> u64 {
        self.serial + 1
    }
    /// # Safety
    /// This execution retains its context and monitored fence.
    pub(super) unsafe fn wait_serial(
        &mut self,
        kernel: Kernel,
        serial: u64,
    ) -> Result<(), HRESULT> {
        // SAFETY: The pending batch is submitted before waiting for its serial.
        unsafe {
            if serial > self.serial {
                self.flush(kernel)?;
            }
            if serial > self.completed() {
                kernel.wait_cpu(self.object, serial)?;
            }
            Ok(())
        }
    }
    /// # Safety
    /// This execution owns every residency reference recorded in this slot.
    unsafe fn retire(&mut self, kernel: Kernel, index: usize, wait: bool) -> Result<(), HRESULT> {
        // SAFETY: Evict only after the GPU has stopped accessing these handles.
        unsafe {
            let serial = self.slots[index].serial;
            if serial == 0 {
                return Ok(());
            }
            if serial > self.completed() {
                if !wait {
                    return Ok(());
                }
                kernel.wait_cpu(self.object, serial)?;
            }
            kernel.evict(&self.slots[index].references)?;
            self.slots[index].references.clear();
            self.slots[index].serial = 0;
            let mut i = 0;
            while i < self.temporary.len() {
                if self.temporary[i].slot == Some(index) {
                    self.recycle_upload(kernel, self.temporary[i].owned)?;
                    self.temporary.swap_remove(i);
                } else {
                    i += 1;
                }
            }
            Ok(())
        }
    }
    /// # Safety
    /// The device retains its runtime callbacks, allocations and context.
    pub(super) unsafe fn flush(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // SAFETY: This execution remains owned by the caller, outside Device
        // storage, while callbacks run. A failed submission is never replayed.
        let result = unsafe { self.flush_inner(kernel, true) }.map(|_| ());
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }
    /// # Safety
    /// The runtime retains this device and its pending allocation handles.
    pub(super) unsafe fn try_flush(&mut self, kernel: Kernel) -> Result<bool, HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // SAFETY: A busy command slot or residency pressure leaves the batch
        // pending. Neither case authorizes a CPU wait for this Map attempt.
        match unsafe { self.flush_inner(kernel, false) } {
            Ok(flushed) => Ok(flushed),
            Err(error) => {
                self.failed = Some(error);
                Err(error)
            }
        }
    }
    /// # Safety
    /// Same retained runtime objects as flush; this method has one active owner.
    unsafe fn flush_inner(&mut self, kernel: Kernel, wait: bool) -> Result<bool, HRESULT> {
        // SAFETY: Recorded fences protect CPU command writes and all leases.
        unsafe {
            for i in 0..self.presents.len() {
                self.retire_present(kernel, i, false)?;
            }
            for i in 0..self.slots.len() {
                self.retire(kernel, i, false)?;
            }
            if self.pending.bytes.is_empty() {
                return Ok(true);
            }
            self.initialize(kernel)?;
            let mut index = self.slots.iter().position(|slot| slot.serial == 0);
            if index.is_none() && wait && self.slots.len() < SLOTS {
                index = Some(self.slots.len());
                self.slots.push(Slot::default());
                self.initialize(kernel)?;
            }
            let index = match index {
                Some(index) => index,
                None if !wait => return Ok(false),
                None => (0..self.slots.len())
                    .min_by_key(|&i| self.slots[i].serial)
                    .ok_or(THUFUR_FAIL)?,
            };
            self.retire(kernel, index, true)?;
            let serial = self.serial.checked_add(1).ok_or(THUFUR_FAIL)?;
            let paging = match kernel.resident(&self.pending.allocations, false) {
                Err(THUFUR_OUTOFMEMORY) => {
                    if !wait {
                        return Ok(false);
                    }
                    for i in 0..self.slots.len() {
                        self.retire(kernel, i, true)?;
                    }
                    for i in 0..self.presents.len() {
                        self.retire_present(kernel, i, true)?;
                    }
                    kernel.resident(&self.pending.allocations, true)?
                }
                result => result?,
            };
            let slot = &mut self.slots[index];
            core::mem::swap(&mut slot.references, &mut self.pending.allocations);
            if paging != 0 {
                kernel.wait_gpu(kernel.paging, paging)?;
            }
            ptr::copy_nonoverlapping(
                self.pending.bytes.as_ptr(),
                slot.cpu,
                self.pending.bytes.len(),
            );
            // Record the serial before submission: failure after DMA admission
            // leaves this slot pinned until the context is destroyed.
            slot.serial = serial;
            kernel.submit(
                slot.address,
                self.pending.bytes.len(),
                &self.pending.primaries,
                self.object,
                serial,
            )?;
            for temporary in &mut self.temporary {
                if temporary.slot.is_none() {
                    temporary.slot = Some(index);
                }
            }
            self.serial = serial;
            self.pending.bytes.clear();
            self.pending.primaries.clear();
            self.pipelines.flushed();
            Ok(true)
        }
    }
    /// # Safety
    /// The runtime retains this device through the complete blocking wait.
    pub(super) unsafe fn finish(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        // SAFETY: Signal packets follow DMA retirement, so the last successful
        // serial covers every earlier packet on this context.
        unsafe {
            self.flush(kernel)?;
            for i in 0..self.slots.len() {
                self.retire(kernel, i, true)?;
            }
            for i in 0..self.presents.len() {
                self.retire_present(kernel, i, true)?;
            }
            Ok(())
        }
    }
    /// # Safety
    /// The OS has successfully destroyed the render context before this cleanup.
    pub(super) unsafe fn cleanup(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        // SAFETY: Context destruction also covers an admitted but unfenced DMA.
        // Continue releasing independent objects while preserving the first error.
        unsafe {
            let mut failure = None;
            for present in &self.presents {
                if let Err(error) = kernel.evict(&present.references) {
                    failure.get_or_insert(error);
                }
            }
            for slot in &mut self.slots {
                for result in [
                    kernel.evict(&slot.references),
                    if slot.address != 0 {
                        kernel.free_address(slot.address, crate::batch::BATCH_BYTES)
                    } else {
                        Ok(())
                    },
                    if slot.resident {
                        kernel.evict(&[slot.allocation])
                    } else {
                        Ok(())
                    },
                    if slot.allocation != 0 {
                        kernel.free_allocation(slot.allocation, !slot.cpu.is_null())
                    } else {
                        Ok(())
                    },
                ] {
                    if let Err(error) = result {
                        failure.get_or_insert(error);
                    }
                }
            }
            for temporary in &self.temporary {
                if let Err(error) = kernel.free_allocation(temporary.owned.allocation(), false) {
                    failure.get_or_insert(error);
                }
            }
            for page in self.house.allocations() {
                if let Err(error) = kernel.free_allocation(page, false) {
                    failure.get_or_insert(error);
                }
            }
            for upload in &self.uploads {
                if let Err(error) = kernel.free_allocation(upload.allocation, false) {
                    failure.get_or_insert(error);
                }
            }
            if let Err(error) = self.cleanup_objects(kernel) {
                failure.get_or_insert(error);
            }
            if let Err(error) = self.cleanup_ring(kernel) {
                failure.get_or_insert(error);
            }
            if let Err(error) = self.cleanup_stage(kernel) {
                failure.get_or_insert(error);
            }
            if self.object != 0
                && let Err(error) = kernel.destroy_fence(self.object)
            {
                failure.get_or_insert(error);
            }
            failure.map_or(Ok(()), Err)
        }
    }
}

pub(super) unsafe extern "system" fn flush(device: D3D10DDI_HDEVICE, flags: UINT) -> BOOL {
    // SAFETY: The runtime retains initialized device storage for this DDI.
    unsafe {
        let result = device::execute(device, |kernel, execution| {
            if flags & THUFUR_UMD_TRIM != 0 {
                execution.finish(kernel)
            } else {
                execution.flush(kernel)
            }
        });
        if result.is_err() {
            device::error(device, THUFUR_DEVICE_REMOVED);
            return 0;
        }
    }
    1
}
