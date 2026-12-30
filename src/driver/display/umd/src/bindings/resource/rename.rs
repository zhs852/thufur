use super::super::raw::*;
use super::{Resource, Storage, allocate, device, metadata};
use crate::protocol::registers::PAGE_BYTES;

const MIN_BACKINGS: usize = 3;
const MAX_BACKINGS: usize = 512;
const POOL_BYTES: u64 = 32 << 20;
/// Each version is a surface, and the adapter has 32768: the versions of all of
/// a device's resources leave room for the resources themselves.
pub(in crate::bindings) const DEVICE_VERSIONS: usize = 8192;

#[derive(Default)]
pub(super) struct Pool {
    pub(super) backings: Vec<Resource>,
    next: usize,
}
/// # Safety
/// Runtime-owned resource storage remains pinned through this CPU-write DDI.
pub(super) unsafe fn select(
    device: D3D10DDI_HDEVICE,
    storage: &Storage,
) -> Result<Resource, HRESULT> {
    let current = storage.snapshot();
    let mut pool = storage.pool.take().ok_or(THUFUR_FAIL)?;
    // SAFETY: Taking the pool out of private storage prevents mutable aliases
    // on callback reentry. Allocation callbacks run with execution restored in
    // the device, allowing the runtime to trim/flush while allocating a version.
    let result = unsafe {
        (|| {
            let bytes = current
                .metadata
                .description
                .bytes
                .checked_next_multiple_of(PAGE_BYTES)
                .ok_or(THUFUR_INVALIDARG)?;
            // Preserve three versions for large resources; let smaller ones
            // batch discards without waiting after every third GPU use.
            let limit = POOL_BYTES
                .checked_div(bytes)
                .ok_or(THUFUR_INVALIDARG)?
                .clamp(MIN_BACKINGS as u64, MAX_BACKINGS as u64) as usize;
            if pool.backings.is_empty() {
                pool.backings
                    .try_reserve(1)
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                pool.backings.push(current);
            }
            let free = device::execute(device, |_, execution| {
                for n in 0..pool.backings.len() {
                    let index = (pool.next + n) % pool.backings.len();
                    if !execution.busy(pool.backings[index].allocation)? {
                        return Ok(Some(index));
                    }
                }
                Ok(None)
            })?;
            if let Some(index) = free {
                pool.next = (index + 1) % pool.backings.len();
                return Ok(pool.backings[index]);
            }
            let spare = device::execute(device, |_, execution| {
                Ok(execution.versions < DEVICE_VERSIONS)
            })?;
            if pool.backings.len() < limit && spare {
                pool.backings
                    .try_reserve(1)
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                let requested = metadata::Resource {
                    mob: metadata::UNASSIGNED,
                    id: metadata::UNASSIGNED,
                    ..current.metadata
                };
                match allocate(device, current.runtime, requested, None, true) {
                    Ok(mut backing) => {
                        backing.map_access = current.map_access;
                        backing.usage = current.usage;
                        pool.backings.push(backing);
                        pool.next = 0;
                        device::execute(device, |_, execution| {
                            execution.versions += 1;
                            Ok(())
                        })?;
                        return Ok(backing);
                    }
                    Err(THUFUR_OUTOFMEMORY) => {}
                    Err(error) => return Err(error),
                }
            }
            let index = pool.next % pool.backings.len();
            device::execute(device, |kernel, execution| {
                execution.wait_allocation(kernel, pool.backings[index].allocation)
            })?;
            pool.next = (index + 1) % pool.backings.len();
            Ok(pool.backings[index])
        })()
    };
    storage.pool.set(Some(pool));
    result
}
