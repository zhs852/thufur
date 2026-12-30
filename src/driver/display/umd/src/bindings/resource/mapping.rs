use super::super::raw::*;
use super::{Resource, Storage, device};
use crate::protocol::svga3d::SVGA_3D_CMD_UPDATE_GB_SURFACE;
use core::ffi::c_void;

#[derive(Default)]
pub(super) struct Mapping {
    address: *mut c_void,
    mapped: Vec<bool>,
    active: u32,
    written: bool,
    /// The CPU writes a ring slice, which needs no unlock.
    sliced: bool,
}

pub(in crate::bindings) unsafe extern "system" fn busy(
    device: D3D10DDI_HDEVICE,
    resource: D3D10DDI_HRESOURCE,
) -> BOOL {
    // SAFETY: The runtime retains initialized private storage. Querying a
    // mapped resource is valid; only GPU references determine its busy state.
    unsafe {
        let result = (|| {
            let storage = Storage::pointer(resource.pDrvPrivate)?;
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let allocation = (*storage).snapshot().allocation;
            device::execute(device, |_, execution| execution.busy(allocation))
        })();
        match result {
            Ok(busy) => i32::from(busy),
            Err(error) => {
                device::error(device, error);
                // A failed query must not authorize deferred destruction.
                1
            }
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn map(
    device: D3D10DDI_HDEVICE,
    resource: D3D10DDI_HRESOURCE,
    subresource: UINT,
    kind: D3D10_DDI_MAP,
    flags: UINT,
    output: *mut D3D10DDI_MAPPED_SUBRESOURCE,
) {
    // SAFETY: Runtime-owned resource and output storage stay live for this DDI.
    // No resource borrow crosses a kernel callback or error notification.
    unsafe {
        let result = (|| {
            let storage = Storage::pointer(resource.pDrvPrivate)?;
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let mut resource = storage
                .as_ref()
                .map(Storage::snapshot)
                .ok_or(THUFUR_INVALIDARG)?;
            let layout = resource.subresource(subresource)?;
            let mut mapping = (*storage).mapping.take().ok_or(THUFUR_FAIL)?;
            let result = (|| {
                if mapping.mapped.is_empty() {
                    let count = (resource.metadata.surface.levels
                        * resource.metadata.surface.layers.max(1))
                        as usize;
                    mapping
                        .mapped
                        .try_reserve_exact(count)
                        .map_err(|_| THUFUR_OUTOFMEMORY)?;
                    mapping.mapped.resize(count, false);
                }
                if output.is_null()
                    || !output.is_aligned()
                    || subresource as usize >= mapping.mapped.len()
                    || mapping.mapped[subresource as usize]
                {
                    return Err(THUFUR_INVALIDARG);
                }
                if flags & !THUFUR_UMD_MAP_NO_WAIT != 0 {
                    return Err(THUFUR_NOTIMPL);
                }
                let no_wait = flags & THUFUR_UMD_MAP_NO_WAIT != 0;
                let access = match kind {
                    D3D10_DDI_MAP_D3D10_DDI_MAP_READ => THUFUR_UMD_CPU_READ,
                    D3D10_DDI_MAP_D3D10_DDI_MAP_WRITE => THUFUR_UMD_CPU_WRITE,
                    D3D10_DDI_MAP_D3D10_DDI_MAP_READWRITE => {
                        THUFUR_UMD_CPU_READ | THUFUR_UMD_CPU_WRITE
                    }
                    D3D10_DDI_MAP_D3D10_DDI_MAP_WRITE_DISCARD
                    | D3D10_DDI_MAP_D3D10_DDI_MAP_WRITE_NOOVERWRITE => THUFUR_UMD_CPU_WRITE,
                    _ => return Err(THUFUR_NOTIMPL),
                };
                if resource.map_access & access != access {
                    return Err(THUFUR_INVALIDARG);
                }
                let discard = kind == D3D10_DDI_MAP_D3D10_DDI_MAP_WRITE_DISCARD;
                let no_overwrite = kind == D3D10_DDI_MAP_D3D10_DDI_MAP_WRITE_NOOVERWRITE;
                if no_wait && (discard || no_overwrite) {
                    return Err(THUFUR_INVALIDARG);
                }
                if resource.usage == THUFUR_UMD_DYNAMIC && !discard && !no_overwrite {
                    return Err(THUFUR_INVALIDARG);
                }
                if (discard || no_overwrite)
                    && (resource.usage != THUFUR_UMD_DYNAMIC
                        || no_overwrite && resource.metadata.surface.format != 37)
                {
                    return Err(THUFUR_INVALIDARG);
                }
                // Not overwriting writes beside the bytes the buffer reads,
                // which stay in its slice: a copy home would land after them.
                let slice = if discard && mapping.active == 0 && super::ring::eligible(resource) {
                    super::ring::take(
                        device,
                        &*storage,
                        resource.metadata.description.bytes as u32,
                    )?
                } else if no_overwrite && mapping.active == 0 {
                    super::ring::current(device, &*storage)?
                } else {
                    None
                };
                if slice.is_none() {
                    super::ring::settle(device, &*storage)?;
                }
                if discard && slice.is_none() {
                    resource = super::rename::select(device, &*storage)?;
                }
                if let Some(slice) = slice {
                    mapping.address = slice.cast();
                    mapping.sliced = true;
                } else if mapping.active == 0 {
                    if !discard && !no_overwrite {
                        device::execute(device, |kernel, execution| {
                            // Staging copies already include writeback, so polling
                            // never queues another copy or overwrites a CPU lease.
                            if no_wait {
                                if !execution.try_flush(kernel)?
                                    || execution.busy(resource.allocation)?
                                {
                                    return Err(THUFUR_STILL_DRAWING);
                                }
                                Ok(())
                            } else {
                                execution.wait_allocation(kernel, resource.allocation)
                            }
                        })?;
                    }
                    let (handle, callbacks) = device::kernel(device);
                    let (Some(lock), Some(unlock)) =
                        ((*callbacks).pfnLock2Cb, (*callbacks).pfnUnlock2Cb)
                    else {
                        return Err(THUFUR_NOTIMPL);
                    };
                    let mut args: D3DDDICB_LOCK2 = core::mem::zeroed();
                    args.hAllocation = resource.allocation;
                    let result = lock(handle, &mut args);
                    if result < 0 {
                        return Err(result);
                    }
                    if args.pData.is_null() {
                        unlock(
                            handle,
                            &D3DDDICB_UNLOCK2 {
                                hAllocation: resource.allocation,
                            },
                        );
                        return Err(THUFUR_FAIL);
                    }
                    mapping.address = args.pData;
                }
                mapping.mapped[subresource as usize] = true;
                mapping.active += 1;
                mapping.written |= access & THUFUR_UMD_CPU_WRITE != 0;
                (*storage).info.set(Resource {
                    mapped: mapping.active,
                    ..resource
                });
                output.write(D3D10DDI_MAPPED_SUBRESOURCE {
                    pData: mapping
                        .address
                        .cast::<u8>()
                        .add(layout.offset as usize)
                        .cast(),
                    RowPitch: layout.row_pitch,
                    DepthPitch: layout.slice_pitch,
                });
                Ok(())
            })();
            (*storage).mapping.set(Some(mapping));
            result
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn unmap(
    device: D3D10DDI_HDEVICE,
    resource: D3D10DDI_HRESOURCE,
    subresource: UINT,
) {
    // SAFETY: The runtime retains this mapped resource through Unlock2Cb.
    unsafe {
        let result = (|| {
            let storage = Storage::pointer(resource.pDrvPrivate)?;
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let resource = storage
                .as_ref()
                .map(Storage::snapshot)
                .ok_or(THUFUR_INVALIDARG)?;
            let mut mapping = (*storage).mapping.take().ok_or(THUFUR_FAIL)?;
            let result = (|| {
                if subresource as usize >= mapping.mapped.len()
                    || !mapping.mapped[subresource as usize]
                {
                    return Err(THUFUR_INVALIDARG);
                }
                if mapping.active > 1 {
                    mapping.mapped[subresource as usize] = false;
                    mapping.active -= 1;
                    (*storage).info.set(Resource {
                        mapped: mapping.active,
                        ..resource
                    });
                    return Ok(());
                }
                if core::mem::take(&mut mapping.sliced) {
                    mapping.mapped[subresource as usize] = false;
                    mapping.active = 0;
                    mapping.address = core::ptr::null_mut();
                    mapping.written = false;
                    (*storage).info.set(Resource {
                        mapped: 0,
                        ..resource
                    });
                    return super::ring::publish(
                        device,
                        &*storage,
                        resource.metadata.description.bytes as u32,
                    );
                }
                let (handle, callbacks) = device::kernel(device);
                let callback = (*callbacks).pfnUnlock2Cb.ok_or(THUFUR_NOTIMPL)?;
                let result = callback(
                    handle,
                    &D3DDDICB_UNLOCK2 {
                        hAllocation: resource.allocation,
                    },
                );
                if result < 0 {
                    return Err(result);
                }
                mapping.mapped[subresource as usize] = false;
                mapping.active = 0;
                mapping.address = core::ptr::null_mut();
                (*storage).info.set(Resource {
                    mapped: 0,
                    ..resource
                });
                if core::mem::take(&mut mapping.written) {
                    device::execute(device, |kernel, execution| {
                        execution.append(
                            kernel,
                            SVGA_3D_CMD_UPDATE_GB_SURFACE,
                            &[resource.metadata.id],
                            &[resource.allocation],
                        )
                    })?;
                }
                Ok(())
            })();
            (*storage).mapping.set(Some(mapping));
            result
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
