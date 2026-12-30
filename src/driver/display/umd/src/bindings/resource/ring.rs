//! Shared CPU-visible ring for frequently discarded constant buffers, avoiding
//! per-discard allocations, mappings and surface IDs. Reclaiming a still-bound
//! slice copies it home to the resource's surface; the cursor skips slices
//! needed by the current batch so infrequently updated buffers do not force a
//! flush and GPU wait.
use super::super::execution::{Execution, Kernel};
use super::super::raw::*;
use super::{Resource, Storage, allocate, device, metadata};
use crate::protocol::allocation;
use core::ptr;
use std::collections::VecDeque;

const BYTES: u32 = 16 << 20;
const ALIGNMENT: u32 = 256;
/// One draw can bind at most this much of a constant buffer.
const SLICE_BYTES: u64 = 65536;
/// A slice whose CPU write has not finished cannot be reclaimed.
const MAPPED: u64 = u64::MAX;
const OTHER_BINDS: u64 =
    1 << 20 | 1 << 21 | 1 << 23 | 1 << 24 | 1 << 25 | 1 << 26 | metadata::BIND_UAV;

#[derive(Clone, Copy)]
pub(in crate::bindings) struct Version {
    sequence: u64,
    pub(in crate::bindings) id: u32,
    pub(in crate::bindings) allocation: u32,
    pub(in crate::bindings) base: u32,
}

struct Slice {
    start: u32,
    end: u32,
    serial: u64,
    owner: *const Storage,
}

pub(in crate::bindings) struct Ring {
    allocation: u32,
    id: u32,
    cpu: *mut u8,
    head: u32,
    first: u64,
    slices: VecDeque<Slice>,
}

impl Ring {
    fn slice(&mut self, sequence: u64) -> Option<&mut Slice> {
        let index = sequence.checked_sub(self.first)?;
        self.slices.get_mut(usize::try_from(index).ok()?)
    }

    fn release(&mut self, sequence: u64, serial: u64) {
        if let Some(slice) = self.slice(sequence) {
            slice.owner = ptr::null();
            slice.serial = match slice.serial {
                MAPPED => serial,
                read => read.max(serial),
            };
        }
    }

    /// # Safety
    /// The device retains the buffer a slice names.
    unsafe fn pass(&mut self) {
        let Some(slice) = self.slices.pop_front() else {
            return;
        };
        self.first += 1;
        self.head = slice.end;
        // SAFETY: A slice names its buffer only while that buffer reads it.
        if let Some(storage) = unsafe { slice.owner.as_ref() }
            && let Some(version) = storage.ring.get()
        {
            storage.ring.set(Some(Version {
                sequence: self.first + self.slices.len() as u64,
                ..version
            }));
        }
        self.slices.push_back(slice);
    }
}

/// Only a constant buffer is sure to be reached through its binding alone.
pub(super) fn eligible(resource: Resource) -> bool {
    let surface = resource.metadata.surface;
    surface.format == 37
        && surface.flags & (1 << 22) != 0
        && surface.flags & OTHER_BINDS == 0
        && (1..=SLICE_BYTES).contains(&resource.metadata.description.bytes)
}

/// # Safety
/// The runtime retains the device through these callbacks.
unsafe fn ensure(device: D3D10DDI_HDEVICE) -> Result<bool, HRESULT> {
    // SAFETY: The ring is internal storage that no runtime resource owns, and
    // it stays resident and CPU-mapped until the device's cleanup.
    unsafe {
        if device::execute(device, |_, execution| Ok(execution.ring.is_some()))? {
            return Ok(true);
        }
        let requested = metadata::Resource {
            description: allocation::Description {
                flags: allocation::CPU_VISIBLE,
                bytes: u64::from(BYTES),
                ..Default::default()
            },
            surface: metadata::Surface {
                flags: 1 << 12 | 1 << 22 | metadata::DYNAMIC,
                format: 37,
                levels: 1,
                dimensions: [BYTES, 1, 1],
                layers: 0,
                pitch: 0,
                samples: 1,
                buffer_stride: 0,
                sample_pattern: 0,
            },
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
        };
        let ring = match allocate(device, ptr::null_mut(), requested, None, false) {
            Ok(ring) => ring,
            Err(THUFUR_OUTOFMEMORY) => return Ok(false),
            Err(error) => return Err(error),
        };
        device::execute(device, |kernel, execution| {
            let paging = kernel.resident(&[ring.allocation], false)?;
            if paging != 0 {
                kernel.wait_gpu(kernel.paging, paging)?;
            }
            execution.ring = Some(Ring {
                allocation: ring.allocation,
                id: ring.metadata.id,
                cpu: kernel.lock(ring.allocation)?,
                head: 0,
                first: 0,
                slices: VecDeque::new(),
            });
            Ok(true)
        })
    }
}

/// # Safety
/// Runtime-owned resource storage remains pinned through this CPU-write DDI.
pub(super) unsafe fn take(
    device: D3D10DDI_HDEVICE,
    storage: &Storage,
    bytes: u32,
) -> Result<Option<*mut u8>, HRESULT> {
    // SAFETY: Reclaiming only touches resources the ring has not forgotten.
    unsafe {
        if !ensure(device)? {
            return Ok(None);
        }
        device::execute(device, |kernel, execution| {
            let mut ring = execution.ring.take().ok_or(THUFUR_FAIL)?;
            let result = reserve(kernel, execution, &mut ring, storage, bytes);
            execution.ring = Some(ring);
            result
        })
    }
}

/// # Safety
/// `ring` was taken out of `execution`, whose device retains every owner.
unsafe fn reserve(
    kernel: Kernel,
    execution: &mut Execution,
    ring: &mut Ring,
    storage: &Storage,
    bytes: u32,
) -> Result<Option<*mut u8>, HRESULT> {
    let size = bytes.next_multiple_of(ALIGNMENT);
    if let Some(previous) = storage.ring.take() {
        ring.release(previous.sequence, execution.next_serial());
    }
    let (mut readers, mut passed) = (0, 0);
    let start = loop {
        let wrapped = ring.head + size > BYTES;
        let start = if wrapped { 0 } else { ring.head };
        let Some(front) = ring.slices.front() else {
            break Some(start);
        };
        let behind = wrapped && front.start >= ring.head;
        if !behind && !(front.start < start + size && start < front.end) {
            break Some(start);
        }
        let length = front.end - front.start;
        // SAFETY: The caller retains this ring's owners and device.
        let serial = unsafe { vacate(kernel, execution, ring)? };
        // A CPU write or the batch being built still needs these bytes. Only
        // a whole lap of them is worth ending the batch for.
        let held = serial == MAPPED || serial == execution.next_serial();
        if held && passed < BYTES {
            passed += length;
            // SAFETY: The device retains the buffer named by the front slice.
            unsafe { ring.pass() };
        } else if serial == MAPPED {
            break None;
        } else {
            readers = readers.max(serial);
            ring.slices.pop_front();
            ring.first += 1;
        }
    };
    // SAFETY: Nothing reads the reclaimed bytes once these batches retire.
    unsafe { execution.wait_serial(kernel, readers)? };
    let Some(start) = start else {
        return Ok(None);
    };
    let sequence = ring.first + ring.slices.len() as u64;
    ring.slices.try_reserve(1).map_err(|_| THUFUR_OUTOFMEMORY)?;
    ring.slices.push_back(Slice {
        start,
        end: start + size,
        serial: MAPPED,
        owner: storage,
    });
    ring.head = start + size;
    storage.ring.set(Some(Version {
        sequence,
        id: ring.id,
        allocation: ring.allocation,
        base: start,
    }));
    // SAFETY: The slice lies inside the ring's retained CPU mapping.
    Ok(Some(unsafe { ring.cpu.add(start as usize) }))
}

/// # Safety
/// The front slice exists and its owner, if any, is live.
unsafe fn vacate(
    kernel: Kernel,
    execution: &mut Execution,
    ring: &mut Ring,
) -> Result<u64, HRESULT> {
    let slice = ring.slices.front().ok_or(THUFUR_FAIL)?;
    let (serial, owner) = (slice.serial, slice.owner);
    // SAFETY: A slice names its buffer only while that buffer reads it.
    let Some(storage) = unsafe { owner.as_ref() }.filter(|_| serial != MAPPED) else {
        return Ok(serial);
    };
    let version = storage.ring.get().ok_or(THUFUR_FAIL)?;
    // SAFETY: The copy orders after every draw that read the slice.
    unsafe { copy_home(kernel, execution, storage, version)? };
    let serial = execution.next_serial();
    ring.release(version.sequence, serial);
    Ok(serial)
}

/// # Safety
/// The resource and the ring's allocation are live.
unsafe fn copy_home(
    kernel: Kernel,
    execution: &mut Execution,
    storage: &Storage,
    version: Version,
) -> Result<(), HRESULT> {
    let resource = storage.snapshot();
    let region = [
        resource.metadata.id,
        0,
        version.id,
        0,
        resource.base(),
        0,
        0,
        resource.metadata.description.bytes as u32,
        1,
        1,
        version.base,
        0,
        0,
    ];
    // SAFETY: Both allocations are referenced through this ordered packet.
    unsafe {
        if let Some(predicate) = execution.predication {
            execution.append_many(
                kernel,
                &[
                    (1172, &[u32::MAX, 0]),
                    (1178, &region),
                    (1172, &[predicate.id, predicate.value]),
                ],
                &[
                    version.allocation,
                    resource.allocation,
                    predicate.allocation,
                ],
            )?;
        } else {
            execution.append(
                kernel,
                1178,
                &region,
                &[version.allocation, resource.allocation],
            )?;
        }
    }
    storage.ring.set(None);
    Ok(())
}

/// # Safety
/// The runtime retains the device and resource through this DDI.
pub(super) unsafe fn publish(
    device: D3D10DDI_HDEVICE,
    storage: &Storage,
    bytes: u32,
) -> Result<(), HRESULT> {
    let version = storage.ring.get().ok_or(THUFUR_FAIL)?;
    // SAFETY: The slice was reserved for this resource and is not yet shared.
    unsafe {
        device::execute(device, |kernel, execution| {
            execution.append(
                kernel,
                1101,
                &[version.id, 0, 0, version.base, 0, 0, bytes, 1, 1],
                &[version.allocation],
            )?;
            let serial = execution.next_serial();
            let ring = execution.ring.as_mut().ok_or(THUFUR_FAIL)?;
            ring.slice(version.sequence).ok_or(THUFUR_FAIL)?.serial = serial;
            Ok(())
        })
    }
}

/// # Safety
/// The runtime retains the device and resource through this DDI.
pub(super) unsafe fn settle(device: D3D10DDI_HDEVICE, storage: &Storage) -> Result<(), HRESULT> {
    let Some(version) = storage.ring.get() else {
        return Ok(());
    };
    // SAFETY: The copy orders after the slice's update.
    unsafe {
        device::execute(device, |kernel, execution| {
            copy_home(kernel, execution, storage, version)?;
            let serial = execution.next_serial();
            if let Some(ring) = execution.ring.as_mut() {
                ring.release(version.sequence, serial);
            }
            Ok(())
        })
    }
}

/// # Safety
/// The runtime retains the device and resource through this DDI.
pub(super) unsafe fn current(
    device: D3D10DDI_HDEVICE,
    storage: &Storage,
) -> Result<Option<*mut u8>, HRESULT> {
    let Some(version) = storage.ring.get() else {
        return Ok(None);
    };
    // SAFETY: The ring stays CPU-mapped while it holds the slice.
    unsafe {
        device::execute(device, |_, execution| {
            let ring = execution.ring.as_mut().ok_or(THUFUR_FAIL)?;
            let cpu = ring.cpu;
            ring.slice(version.sequence).ok_or(THUFUR_FAIL)?.serial = MAPPED;
            Ok(Some(cpu.add(version.base as usize)))
        })
    }
}

/// # Safety
/// A runtime-owned resource handle's private storage, or null.
pub(super) unsafe fn settle_handle(
    device: D3D10DDI_HDEVICE,
    handle: D3D10DDI_HRESOURCE,
) -> Result<(), HRESULT> {
    // SAFETY: The runtime retains the resource through this DDI.
    unsafe {
        match Storage::pointer(handle.pDrvPrivate)?.as_ref() {
            Some(storage) => settle(device, storage),
            None => Ok(()),
        }
    }
}

impl Execution {
    pub(in crate::bindings) fn forget_ring(&mut self, storage: &Storage) {
        let serial = self.next_serial();
        if let (Some(version), Some(ring)) = (storage.ring.take(), self.ring.as_mut()) {
            ring.release(version.sequence, serial);
        }
    }

    /// # Safety
    /// Context destruction has retired every use of the ring.
    pub(in crate::bindings) unsafe fn cleanup_ring(
        &mut self,
        kernel: Kernel,
    ) -> Result<(), HRESULT> {
        let Some(ring) = self.ring.take() else {
            return Ok(());
        };
        // SAFETY: The ring holds one residency reference and one CPU mapping.
        unsafe {
            kernel.evict(&[ring.allocation])?;
            kernel.free_allocation(ring.allocation, true)
        }
    }
}
