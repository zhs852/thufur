use super::{device, entry, resource};
use crate::bindings::{device as owner, raw::*};

/// # Safety
/// DXGI retains the handle array and initialized resources through this call.
/// A housed buffer shares its page, so it is neither offered nor discarded.
unsafe fn allocations(
    resources: *const DXGI_DDI_HRESOURCE,
    count: u32,
) -> Result<Vec<Option<u32>>, HRESULT> {
    if count != 0 && (resources.is_null() || !resources.is_aligned()) {
        return Err(THUFUR_INVALIDARG);
    }
    let mut handles = Vec::new();
    handles
        .try_reserve_exact(count as usize)
        .map_err(|_| THUFUR_OUTOFMEMORY)?;
    for i in 0..count as usize {
        // SAFETY: Each validated handle points to caller-retained private storage.
        let resource = unsafe { resource(*resources.add(i))? };
        if resource.mapped != 0
            || resource.usage == THUFUR_UMD_IMMUTABLE
            || resource.metadata.description.flags & crate::protocol::allocation::PRIMARY != 0
        {
            return Err(THUFUR_INVALIDARG);
        }
        handles.push(resource.slot.is_none().then_some(resource.allocation));
    }
    Ok(handles)
}

pub(in crate::bindings) unsafe extern "system" fn offer(
    args: *mut DXGI_DDI_ARG_OFFERRESOURCES,
) -> HRESULT {
    // SAFETY: All runtime inputs are copied before releasing residency leases.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            if !(_D3DDDI_OFFER_PRIORITY_D3DDDI_OFFER_PRIORITY_LOW
                ..=_D3DDDI_OFFER_PRIORITY_D3DDDI_OFFER_PRIORITY_HIGH)
                .contains(&args.Priority)
            {
                return Err(THUFUR_INVALIDARG);
            }
            let handles: Vec<u32> = allocations(args.pResources, args.Resources)?
                .into_iter()
                .flatten()
                .collect();
            if handles.is_empty() {
                return Ok(THUFUR_OK);
            }
            let (runtime, kernel) = owner::kernel(device);
            let callback = (*kernel).pfnOfferAllocationsCb.ok_or(THUFUR_NOTIMPL)?;
            // WDDM defers the offer until submitted users complete. Pending
            // packets must be submitted, but no CPU fence wait is required.
            owner::execute(device, |kernel, execution| execution.flush(kernel))?;
            let offer = D3DDDICB_OFFERALLOCATIONS {
                pResources: core::ptr::null(),
                HandleList: handles.as_ptr(),
                NumAllocations: handles.len() as u32,
                Priority: args.Priority,
            };
            Ok(callback(runtime, &offer))
        })
    }
}

pub(in crate::bindings) unsafe extern "system" fn reclaim(
    args: *mut DXGI_DDI_ARG_RECLAIMRESOURCES,
) -> HRESULT {
    // SAFETY: Callback outputs stay private until the entire reclaim succeeds.
    unsafe {
        entry(args, |args| {
            let device = device(args.hDevice)?;
            if !args.pDiscarded.is_null() && !args.pDiscarded.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let listed = allocations(args.pResources, args.Resources)?;
            let handles: Vec<u32> = listed.iter().copied().flatten().collect();
            if !args.pDiscarded.is_null() {
                core::ptr::write_bytes(args.pDiscarded, 0, listed.len());
            }
            if handles.is_empty() {
                return Ok(THUFUR_OK);
            }
            let mut discarded = Vec::new();
            if !args.pDiscarded.is_null() {
                discarded
                    .try_reserve_exact(handles.len())
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                discarded.resize(handles.len(), 0);
            }
            let result = owner::execute(device, |kernel, _| {
                kernel.reclaim(
                    &handles,
                    if args.pDiscarded.is_null() {
                        core::ptr::null_mut()
                    } else {
                        discarded.as_mut_ptr()
                    },
                )
            })?;
            if result >= 0 && !args.pDiscarded.is_null() {
                let owned = listed.iter().enumerate().filter(|(_, h)| h.is_some());
                for ((index, _), discarded) in owned.zip(discarded) {
                    *args.pDiscarded.add(index) = discarded;
                }
            }
            Ok(result)
        })
    }
}
