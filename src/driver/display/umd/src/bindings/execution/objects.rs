//! Lazy native cotables; growth preserves live records before releasing old MOBs.
use super::super::{raw::*, resource};
use super::{Execution, Kernel};

#[derive(Clone, Copy)]
struct Backing {
    allocation: u32,
    bytes: u32,
    resident: bool,
    published: bool,
}
#[derive(Default)]
struct Table {
    backing: Option<Backing>,
    live: Vec<u64>,
}
#[derive(Default)]
pub(super) struct Objects {
    context: Option<u32>,
    tables: [Table; 12],
    spare: Option<Backing>,
}
const ENTRY: [u32; 12] = [32, 32, 32, 1024, 128, 16, 32, 64, 2048, 16, 32, 64];

impl Execution {
    pub(in crate::bindings) fn context_id(&self) -> u32 {
        self.objects.context.unwrap()
    }
    /// # Safety
    /// This execution has exclusive ownership while runtime callbacks run.
    pub(in crate::bindings) unsafe fn object_id(
        &mut self,
        device: D3D10DDI_HDEVICE,
        kernel: Kernel,
        kind: usize,
    ) -> Result<u32, HRESULT> {
        // SAFETY: An unpublished backing has no native command referring to
        // it. Release it after a recoverable allocation/residency failure so
        // the runtime can retry creation without replacing the device.
        unsafe {
            let result = self.object_id_inner(device, kernel, kind);
            if result.is_err() && self.objects.spare.is_some_and(|b| !b.published) {
                let backing = self.objects.spare.as_mut().unwrap();
                if backing.resident {
                    kernel.evict(&[backing.allocation])?;
                    backing.resident = false;
                }
                kernel.free_allocation(backing.allocation, false)?;
                self.objects.spare = None;
            }
            result
        }
    }

    /// # Safety
    /// Same exclusive execution and retained runtime objects as object_id.
    unsafe fn object_id_inner(
        &mut self,
        device: D3D10DDI_HDEVICE,
        kernel: Kernel,
        kind: usize,
    ) -> Result<u32, HRESULT> {
        if self.objects.spare.is_some() || kind >= ENTRY.len() {
            return Err(THUFUR_FAIL);
        }
        // SAFETY: All successful allocation/residency results enter owned
        // storage before a later operation can fail or queue native work.
        unsafe {
            if self.objects.context.is_none() {
                self.objects.context = Some(kernel.native_context()?);
            }
            let table = &self.objects.tables[kind];
            if let Some((word, bits)) = table
                .live
                .iter()
                .enumerate()
                .find(|(_, bits)| **bits != u64::MAX)
            {
                return Ok((word * 64 + (!bits).trailing_zeros() as usize) as u32);
            }
            let old = table.backing;
            let bytes = old.map_or((ENTRY[kind] * 64).max(4096), |b| b.bytes * 2);
            if bytes > 16 << 20
                || self
                    .objects
                    .tables
                    .iter()
                    .filter_map(|t| t.backing)
                    .map(|b| b.bytes)
                    .sum::<u32>()
                    + bytes
                    - old.map_or(0, |b| b.bytes)
                    > 64 << 20
            {
                return Err(THUFUR_OUTOFMEMORY);
            }
            let words = (bytes / ENTRY[kind] / 64) as usize;
            let table = &mut self.objects.tables[kind];
            table
                .live
                .try_reserve(words - table.live.len())
                .map_err(|_| THUFUR_OUTOFMEMORY)?;
            if old.is_some() {
                self.finish(kernel)?;
            }
            let (allocation, mob) = resource::internal_buffer(device, bytes)?;
            self.objects.spare = Some(Backing {
                allocation,
                bytes,
                resident: false,
                published: false,
            });
            let paging = kernel.resident(&[allocation], false)?;
            self.objects.spare.as_mut().unwrap().resident = true;
            if paging != 0 {
                kernel.wait_gpu(kernel.paging, paging)?;
            }
            let context = self.objects.context.unwrap();
            self.append(
                kernel,
                if old.is_some() { 1237 } else { 1207 },
                &[context, mob, kind as u32, old.map_or(0, |b| b.bytes)],
                &[allocation],
            )?;
            self.objects.spare.as_mut().unwrap().published = true;
            // Growth changes the active backing. Its rare blocking wait avoids
            // retaining old table allocations throughout ordinary submissions.
            if old.is_some() {
                self.finish(kernel)?;
            }
            let new = self.objects.spare.take();
            self.objects.tables[kind].backing = new;
            self.objects.tables[kind].live.resize(words, 0);
            if let Some(old) = old {
                self.objects.spare = Some(Backing {
                    published: false,
                    ..old
                });
                kernel.evict(&[old.allocation])?;
                self.objects.spare.as_mut().unwrap().resident = false;
                kernel.free_allocation(old.allocation, false)?;
                self.objects.spare = None;
            }
            Ok(old.map_or(0, |b| b.bytes) / ENTRY[kind])
        }
    }

    /// # Safety
    /// Same exclusive execution and retained runtime objects as object_id.
    #[cfg(target_pointer_width = "64")]
    pub(in crate::bindings) unsafe fn object_reserve(
        &mut self,
        device: D3D10DDI_HDEVICE,
        kernel: Kernel,
        kind: usize,
        count: u32,
    ) -> Result<(), HRESULT> {
        // SAFETY: As object_id; a full table grows on the next request.
        unsafe {
            if self.objects.context.is_none() {
                self.objects.context = Some(kernel.native_context()?);
            }
            while (self.objects.tables[kind].live.len() as u32) * 64 < count {
                let live = &mut self.objects.tables[kind].live;
                live.iter_mut().for_each(|bits| *bits = u64::MAX);
                self.object_id(device, kernel, kind)?;
            }
            Ok(())
        }
    }

    pub(in crate::bindings) fn publish_object(&mut self, kind: usize, id: u32) {
        self.objects.tables[kind].live[id as usize / 64] |= 1 << (id % 64);
    }
    pub(in crate::bindings) fn release_object(&mut self, kind: usize, id: u32) {
        self.pipelines.release(kind, id);
        self.objects.tables[kind].live[id as usize / 64] &= !(1 << (id % 64));
    }
    pub(in crate::bindings) fn release_shader(&mut self, allocation: u32) {
        self.pipelines.release_shader(allocation);
    }

    /// # Safety
    /// Native context destruction has ended every cotable access.
    pub(super) unsafe fn cleanup_objects(&mut self, kernel: Kernel) -> Result<(), HRESULT> {
        // SAFETY: Every backing is uniquely owned, including interrupted growth.
        unsafe {
            let mut failure = None;
            for backing in self
                .objects
                .tables
                .iter()
                .filter_map(|t| t.backing)
                .chain(self.objects.spare)
            {
                if backing.resident
                    && let Err(error) = kernel.evict(&[backing.allocation])
                {
                    failure.get_or_insert(error);
                }
                if let Err(error) = kernel.free_allocation(backing.allocation, false) {
                    failure.get_or_insert(error);
                }
            }
            failure.map_or(Ok(()), Err)
        }
    }
}
