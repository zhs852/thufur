use super::*;

#[derive(Default)]
pub(super) struct Present {
    pub(super) serial: u64,
    pub(super) preparing: bool,
    pub(super) references: Vec<u32>,
}

impl Execution {
    /// # Safety
    /// This device retains the monitored fence and each recorded allocation.
    pub(super) unsafe fn retire_present(
        &mut self,
        kernel: Kernel,
        index: usize,
        wait: bool,
    ) -> Result<(), HRESULT> {
        // SAFETY: Only the marker after Present permits releasing its lease.
        unsafe {
            if self.presents[index].preparing {
                return if wait { Err(THUFUR_FAIL) } else { Ok(()) };
            }
            let serial = self.presents[index].serial;
            if serial > self.completed() {
                if !wait {
                    return Ok(());
                }
                kernel.wait_cpu(self.object, serial)?;
            }
            kernel.evict(&self.presents[index].references)?;
            self.presents[index].references.clear();
            self.presents[index].serial = 0;
            Ok(())
        }
    }

    /// # Safety
    /// The runtime retains the allocations through Present. The returned lease
    /// must be completed after the callback, including on callback failure.
    pub(in crate::bindings) unsafe fn begin_present(
        &mut self,
        kernel: Kernel,
        allocations: &[u32],
    ) -> Result<usize, HRESULT> {
        // SAFETY: Present owns a separate residency reference without occupying
        // an immutable DMA slot. Render retirement cannot evict its allocations.
        unsafe {
            self.flush(kernel)?;
            self.ensure_fence(kernel)?;
            let index = self.next_present;
            self.retire_present(kernel, index, true)?;
            self.presents[index]
                .references
                .try_reserve(allocations.len())
                .map_err(|_| THUFUR_OUTOFMEMORY)?;
            let mut references = core::mem::take(&mut self.presents[index].references);
            references.extend_from_slice(allocations);
            references.sort_unstable();
            references.dedup();
            let paging = match kernel.resident(&references, false) {
                Err(THUFUR_OUTOFMEMORY) => {
                    self.finish(kernel)?;
                    kernel.resident(&references, true)?
                }
                result => result?,
            };
            self.presents[index].references = references;
            self.presents[index].preparing = true;
            self.next_present = (index + 1) % self.presents.len();
            if paging != 0
                && let Err(error) = kernel.wait_gpu(kernel.paging, paging)
            {
                self.failed = Some(error);
                return Err(error);
            }
            Ok(index)
        }
    }

    /// # Safety
    /// The matching runtime Present callback has returned, so its work precedes
    /// this context marker. No allocation or execution borrow crosses it.
    pub(in crate::bindings) unsafe fn end_present(
        &mut self,
        kernel: Kernel,
        index: usize,
    ) -> Result<(), HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if !self
            .presents
            .get(index)
            .is_some_and(|present| present.preparing)
        {
            return Err(THUFUR_INVALIDARG);
        }
        // SAFETY: The retained device owns reentrant Blt commands too. Submit
        // them before the marker can release this Present's residency.
        unsafe { self.flush(kernel)? };
        let Some(serial) = self.serial.checked_add(1) else {
            self.failed = Some(THUFUR_DEVICE_REMOVED);
            return Err(THUFUR_DEVICE_REMOVED);
        };
        self.presents[index].serial = serial;
        self.presents[index].preparing = false;
        self.serial = serial;
        // SAFETY: Record the unsignaled serial first. Failure retains residency
        // until context destruction, as for an admitted but unfenced render DMA.
        if let Err(error) = unsafe { kernel.signal(self.object, serial) } {
            self.failed = Some(error);
            return Err(error);
        }
        Ok(())
    }
}
