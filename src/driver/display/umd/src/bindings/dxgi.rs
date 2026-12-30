use super::{
    device,
    raw::*,
    resource::{Resource, Storage},
};
mod blt;
mod offer;
pub(super) use blt::{blt, blt1};
pub(super) use offer::{offer, reclaim};

/// # Safety
/// DXGI retains an initialized resource's driver-private storage for this call.
unsafe fn resource(handle: DXGI_DDI_HRESOURCE) -> Result<Resource, HRESULT> {
    let storage = Storage::pointer(handle as *mut _)?;
    if storage.is_null() || !storage.is_aligned() {
        return Err(THUFUR_INVALIDARG);
    }
    // SAFETY: Snapshot before any callback; no resource borrow crosses it.
    Ok(unsafe { (*storage).snapshot() })
}

/// # Safety
/// `args` is null or points at the arguments the runtime passed this call.
unsafe fn entry<A: Copy>(
    args: *const A,
    body: impl FnOnce(A) -> Result<HRESULT, HRESULT>,
) -> HRESULT {
    if args.is_null() || !args.is_aligned() {
        return THUFUR_INVALIDARG;
    }
    // SAFETY: Checked above; the caller vouches for the arguments.
    body(unsafe { *args }).unwrap_or_else(|error| error)
}

fn device(handle: DXGI_DDI_HDEVICE) -> Result<D3D10DDI_HDEVICE, HRESULT> {
    let device = D3D10DDI_HDEVICE {
        pDrvPrivate: handle as *mut _,
    };
    device::aligned(device.pDrvPrivate)
        .then_some(device)
        .ok_or(THUFUR_INVALIDARG)
}

/// # Safety
/// Same retained resource storage as resource().
unsafe fn allocation(handle: DXGI_DDI_HRESOURCE) -> Result<u32, HRESULT> {
    // SAFETY: DXGI retains the initialized resource for the DDI.
    let resource = unsafe { resource(handle)? };
    if resource.mapped != 0 {
        return Err(THUFUR_INVALIDARG);
    }
    if !matches!(resource.metadata.description.format, 21 | 22 | 32) {
        return Err(THUFUR_NOTIMPL);
    }
    Ok(resource.allocation)
}

pub(super) unsafe extern "system" fn present(args: *mut DXGI_DDI_ARG_PRESENT) -> HRESULT {
    // SAFETY: DXGI supplies typed arguments and retains device/resources until
    // return. Only copied handles and opaque context cross the runtime callback.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            if args.SrcSubResourceIndex != 0 || args.DstSubResourceIndex != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if !matches!(args.Flags.__bindgen_anon_1.Value, 1 | 2)
                || args.FlipInterval > DXGI_DDI_FLIP_INTERVAL_TYPE_DXGI_DDI_FLIP_INTERVAL_FOUR
            {
                return Err(THUFUR_NOTIMPL);
            }
            let flip = args.Flags.__bindgen_anon_1.Value == 2;
            let source = allocation(args.hSurfaceToPresent)?;
            let destination = if args.hDstResource == 0 {
                0
            } else {
                allocation(args.hDstResource)?
            };
            let (runtime, context, callback) = device::presentation(device);
            let callback = callback.ok_or(THUFUR_NOTIMPL)?;
            if !flip {
                super::resource::map_presentation(device, args.hSurfaceToPresent, false)?;
                if destination != 0 {
                    super::resource::map_presentation(device, args.hDstResource, true)?;
                }
            }
            let allocations = [source, destination];
            let allocations = if destination == 0 {
                &allocations[..1]
            } else {
                &allocations[..]
            };
            let slot = device::execute(device, |kernel, execution| {
                execution.begin_present(kernel, allocations)
            })?;
            let mut present: DXGIDDICB_PRESENT = core::mem::zeroed();
            present.hSrcAllocation = source;
            present.hDstAllocation = destination;
            present.pDXGIContext = args.pDXGIContext;
            present.hContext = context;
            let result = callback(runtime, &mut present);
            device::execute(device, |kernel, execution| {
                execution.end_present(kernel, slot)
            })?;
            Ok(result)
        })
    }
}

pub(super) unsafe extern "system" fn resolve_shared(
    args: *mut DXGI_DDI_ARG_RESOLVESHAREDRESOURCE,
) -> HRESULT {
    // SAFETY: DXGI retains the device and initialized resource through this
    // notification. No resource borrow crosses submission callbacks.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            if resource(args.hResource)?.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            // Shared resources open one device-global surface, so there is no
            // private image to merge. Submit its writes before the runtime
            // transfers ownership; inter-device synchronization belongs to the
            // runtime.
            device::execute(device, |kernel, execution| execution.flush(kernel))?;
            Ok(THUFUR_OK)
        })
    }
}

pub(super) unsafe extern "system" fn priority(
    args: *mut DXGI_DDI_ARG_SETRESOURCEPRIORITY,
) -> HRESULT {
    // SAFETY: Runtime-owned typed inputs remain live through the callback.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            let resource = resource(args.hResource)?;
            if resource.runtime.is_null() {
                return Err(THUFUR_INVALIDARG);
            }
            let (runtime, kernel) = device::kernel(device);
            let callback = (*kernel).pfnSetPriorityCb.ok_or(THUFUR_NOTIMPL)?;
            let mut priority: D3DDDICB_SETPRIORITY = core::mem::zeroed();
            // The runtime root includes every dynamic allocation version.
            priority.hResource = resource.runtime;
            priority.pPriorities = &args.Priority;
            Ok(callback(runtime, &mut priority))
        })
    }
}

pub(super) unsafe extern "system" fn display_mode(
    args: *mut DXGI_DDI_ARG_SETDISPLAYMODE,
) -> HRESULT {
    // SAFETY: DXGI retains the primary and device through the runtime mode
    // callback; no resource/device borrow crosses submission or mode selection.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            let primary = resource(args.hResource)?;
            if args.SubResourceIndex != 0
                || primary.mapped != 0
                || primary.metadata.description.flags & crate::protocol::allocation::PRIMARY == 0
            {
                return Err(THUFUR_INVALIDARG);
            }
            let (runtime, kernel) = device::kernel(device);
            let callback = (*kernel).pfnSetDisplayModeCb.ok_or(THUFUR_NOTIMPL)?;
            device::execute(device, |kernel, execution| execution.flush(kernel))?;
            let mut mode: D3DDDICB_SETDISPLAYMODE = core::mem::zeroed();
            mode.hPrimaryAllocation = primary.allocation;
            Ok(callback(runtime, &mut mode))
        })
    }
}

pub(super) unsafe extern "system" fn residency(
    args: *mut DXGI_DDI_ARG_QUERYRESOURCERESIDENCY,
) -> HRESULT {
    // SAFETY: DXGI retains resource handles and output capacity. The callback
    // writes temporary statuses, so a failed query leaves caller outputs intact.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            let count = u32::try_from(args.Resources as usize).map_err(|_| THUFUR_INVALIDARG)?;
            if count == 0 {
                return Ok(THUFUR_OK);
            }
            if args.pResources.is_null()
                || !args.pResources.is_aligned()
                || args.pStatus.is_null()
                || !args.pStatus.is_aligned()
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut handles = Vec::new();
            let mut statuses = Vec::new();
            handles
                .try_reserve_exact(count as usize)
                .map_err(|_| THUFUR_OUTOFMEMORY)?;
            statuses
                .try_reserve_exact(count as usize)
                .map_err(|_| THUFUR_OUTOFMEMORY)?;
            for i in 0..count as usize {
                // Only the current rendering version participates in this
                // approximation; earlier work retains discarded versions independently.
                handles.push(resource(*args.pResources.add(i))?.allocation);
            }
            statuses.resize(count as usize, 0);
            let (runtime, kernel) = device::kernel(device);
            let callback = (*kernel).pfnQueryResidencyCb.ok_or(THUFUR_NOTIMPL)?;
            let mut query: D3DDDICB_QUERYRESIDENCY = core::mem::zeroed();
            query.NumAllocations = count;
            query.HandleList = handles.as_ptr();
            query.pResidencyStatus = statuses.as_mut_ptr();
            let result = callback(runtime, &query);
            if result < 0 {
                return Err(result);
            }
            let mut aggregate = THUFUR_OK;
            for status in &mut statuses {
                *status = match *status {
                    _D3DDDI_RESIDENCYSTATUS_D3DDDI_RESIDENCYSTATUS_RESIDENTINGPUMEMORY => {
                        DXGI_DDI_RESIDENCY_DXGI_DDI_RESIDENCY_FULLY_RESIDENT
                    }
                    _D3DDDI_RESIDENCYSTATUS_D3DDDI_RESIDENCYSTATUS_RESIDENTINSHAREDMEMORY => {
                        if aggregate == THUFUR_OK {
                            aggregate = THUFUR_SHARED_RESIDENT;
                        }
                        DXGI_DDI_RESIDENCY_DXGI_DDI_RESIDENCY_RESIDENT_IN_SHARED_MEMORY
                    }
                    _D3DDDI_RESIDENCYSTATUS_D3DDDI_RESIDENCYSTATUS_NOTRESIDENT => {
                        aggregate = THUFUR_NOT_RESIDENT;
                        DXGI_DDI_RESIDENCY_DXGI_DDI_RESIDENCY_EVICTED_TO_DISK
                    }
                    _ => return Err(THUFUR_FAIL),
                };
            }
            core::ptr::copy_nonoverlapping(statuses.as_ptr(), args.pStatus, count as usize);
            Ok(aggregate)
        })
    }
}

/// # Safety
/// DXGI retains every listed resource and its device through identity rotation.
pub(super) unsafe extern "system" fn rotate(
    args: *mut DXGI_DDI_ARG_ROTATE_RESOURCE_IDENTITIES,
) -> HRESULT {
    // SAFETY: Validate the bounded runtime array before reading private storage.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            if args.Resources > THUFUR_UMD_ROTATION_LIMIT
                || args.Resources != 0
                    && (args.pResources.is_null() || !args.pResources.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            if args.Resources == 0 {
                return Ok(THUFUR_OK);
            }
            super::resource::rotate(
                device,
                core::slice::from_raw_parts(args.pResources, args.Resources as usize),
            )?;
            Ok(THUFUR_OK)
        })
    }
}
