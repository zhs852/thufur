use super::super::raw::*;
use super::{Execution, Kernel};
use crate::protocol::registers::PAGE_BYTES;
use crate::{bindings::resource::Resource, protocol::allocation::resource as metadata};
use core::ops::Range;
use std::collections::VecDeque;

const POOL_BYTES: u64 = 32 << 20;
const POOL_ENTRIES: usize = 32;

/// Several block-compressed 2048 by 2048 mip chains, or RGBA ones of 1024 by
/// 1024, between two waits for the device.
pub(in crate::bindings) const STAGE_BYTES: u32 = 16 << 20;
const STAGE_ALIGNMENT: u32 = 64;

/// Persistently mapped upload ring; avoids per-upload allocations and
/// mappings. Each run is reusable once the last batch reading it retires.
pub(in crate::bindings) struct Stage {
    pub(in crate::bindings) allocation: u32,
    pub(in crate::bindings) id: u32,
    cpu: *mut u8,
    head: u32,
    runs: VecDeque<(Range<u32>, u64)>,
}

#[derive(Clone, Copy)]
pub(in crate::bindings) enum Owned {
    Allocation(u32),
    Upload(Resource),
}
impl Owned {
    pub(super) fn allocation(self) -> u32 {
        match self {
            Self::Allocation(id) => id,
            Self::Upload(resource) => resource.allocation,
        }
    }
}

impl Execution {
    pub(in crate::bindings) fn stage(&self) -> Option<&Stage> {
        self.stage.as_ref()
    }

    /// # Safety
    /// The caller hands over a new buffer allocation that nothing else names.
    pub(in crate::bindings) unsafe fn open_stage(
        &mut self,
        kernel: Kernel,
        allocation: u32,
        id: u32,
    ) -> Result<(), HRESULT> {
        // SAFETY: The stage keeps one residency reference and one mapping
        // until the device's cleanup.
        unsafe {
            let paging = kernel.resident(&[allocation], false)?;
            if paging != 0 {
                kernel.wait_gpu(kernel.paging, paging)?;
            }
            self.stage = Some(Stage {
                allocation,
                id,
                cpu: kernel.lock(allocation)?,
                head: 0,
                runs: VecDeque::new(),
            });
        }
        Ok(())
    }

    /// # Safety
    /// This execution retains its context and monitored fence.
    pub(in crate::bindings) unsafe fn reserve_stage(
        &mut self,
        kernel: Kernel,
        bytes: u32,
    ) -> Result<Option<(u32, *mut u8)>, HRESULT> {
        let size = bytes.max(1).next_multiple_of(STAGE_ALIGNMENT);
        let Some(stage) = self.stage.as_mut().filter(|_| size <= STAGE_BYTES) else {
            return Ok(None);
        };
        let wrapped = stage.head + size > STAGE_BYTES;
        let start = if wrapped { 0 } else { stage.head };
        // A wrap also leaves behind what lies between the cursor and the end,
        // which is older than anything a later lap meets first.
        let mut readers = 0;
        while let Some((run, serial)) = stage.runs.front() {
            let behind = wrapped && run.start >= stage.head;
            if !behind && !(run.start < start + size && start < run.end) {
                break;
            }
            readers = readers.max(*serial);
            stage.runs.pop_front();
        }
        stage.runs.push_back((start..start + size, 0));
        stage.head = start + size;
        // SAFETY: The mapping covers the whole stage.
        let cpu = unsafe { stage.cpu.add(start as usize) };
        // SAFETY: The batch being built is submitted before its serial is
        // waited for.
        unsafe { self.wait_serial(kernel, readers)? };
        Ok(Some((start, cpu)))
    }

    pub(in crate::bindings) fn read_stage(&mut self) {
        let serial = self.next_serial();
        if let Some((_, reader)) = self.stage.as_mut().and_then(|stage| stage.runs.back_mut()) {
            *reader = serial;
        }
    }

    /// # Safety
    /// Context destruction has retired every use of the stage.
    pub(super) unsafe fn cleanup_stage(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        let Some(stage) = self.stage.take() else {
            return Ok(());
        };
        // SAFETY: The stage holds one residency reference and one CPU mapping.
        unsafe {
            kernel.evict(&[stage.allocation])?;
            kernel.free_allocation(stage.allocation, true)
        }
    }

    /// # Safety
    /// This execution owns the allocations and their monitored fence.
    pub(in crate::bindings) unsafe fn take_upload(
        &mut self,
        kernel: Kernel,
        requested: metadata::Resource,
    ) -> Result<Option<Resource>, HRESULT> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        // SAFETY: Only completed slots release their uploads to this pool.
        unsafe {
            for i in 0..self.slots.len() {
                self.retire(kernel, i, false)?;
            }
        }
        Ok(self
            .uploads
            .iter()
            .position(|resource| {
                resource.metadata.description == requested.description
                    && resource.metadata.surface == requested.surface
            })
            .map(|index| self.uploads.swap_remove(index)))
    }

    /// # Safety
    /// The corresponding slot has retired and dropped every residency lease.
    pub(super) unsafe fn recycle_upload(
        &mut self,
        kernel: Kernel,
        owned: Owned,
    ) -> Result<(), HRESULT> {
        // SAFETY: A failed release leaves ownership in the temporary list.
        unsafe {
            if let Owned::Upload(resource) = owned {
                let bytes = resource
                    .metadata
                    .description
                    .bytes
                    .next_multiple_of(PAGE_BYTES);
                if bytes <= POOL_BYTES {
                    while self.uploads.len() >= POOL_ENTRIES
                        || self
                            .uploads
                            .iter()
                            .map(|r| r.metadata.description.bytes.next_multiple_of(PAGE_BYTES))
                            .sum::<u64>()
                            + bytes
                            > POOL_BYTES
                    {
                        kernel.free_allocation(self.uploads[0].allocation, false)?;
                        self.uploads.remove(0);
                    }
                    if self.uploads.try_reserve(1).is_ok() {
                        self.uploads.push(resource);
                        return Ok(());
                    }
                }
            }
            kernel.free_allocation(owned.allocation(), false)?;
            // Slots retire by index, so an older slot may still list this
            // closed handle. The fence has passed it too; only Evict remains.
            self.forget_allocation(owned.allocation());
            Ok(())
        }
    }
}
