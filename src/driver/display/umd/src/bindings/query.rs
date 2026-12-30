use super::{device, raw::*};
use core::{cell::Cell, ffi::c_void, mem::size_of, ptr};
mod native;
use native::Native;

struct Query {
    event: Cell<Option<u64>>,
    native: Option<Native>,
    query_type: D3D10DDI_QUERY,
    active: Cell<bool>,
}

#[derive(Clone, Copy)]
pub(super) struct Predicate {
    pub(super) id: u32,
    pub(super) value: u32,
    pub(super) allocation: u32,
}

pub(super) extern "system" fn private_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D10DDIARG_CREATEQUERY,
) -> SIZE_T {
    size_of::<Query>() as SIZE_T
}

pub(super) unsafe extern "system" fn create(
    device: D3D10DDI_HDEVICE,
    args: *const D3D10DDIARG_CREATEQUERY,
    output: D3D10DDI_HQUERY,
    _runtime: D3D10DDI_HRTQUERY,
) {
    // SAFETY: The runtime retains the query description and private storage.
    unsafe {
        let result = (|| {
            let storage = output.pDrvPrivate.cast::<Query>();
            if args.is_null() || !args.is_aligned() || storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let kind = match (*args).Query {
                D3D10DDI_QUERY_D3D10DDI_QUERY_EVENT => None,
                D3D10DDI_QUERY_D3D10DDI_QUERY_TIMESTAMP => Some(1),
                D3D10DDI_QUERY_D3D10DDI_QUERY_TIMESTAMPDISJOINT => Some(2),
                D3D10DDI_QUERY_D3D10DDI_QUERY_PIPELINESTATS
                | D3D10DDI_QUERY_D3D11DDI_QUERY_PIPELINESTATS => Some(3),
                D3D10DDI_QUERY_D3D10DDI_QUERY_OCCLUSION => Some(7),
                D3D10DDI_QUERY_D3D10DDI_QUERY_OCCLUSIONPREDICATE => Some(4),
                D3D10DDI_QUERY_D3D10DDI_QUERY_STREAMOUTPUTSTATS => Some(5),
                D3D10DDI_QUERY_D3D10DDI_QUERY_STREAMOVERFLOWPREDICATE => Some(6),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOUTPUTSTATS_STREAM0 => Some(8),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOUTPUTSTATS_STREAM1 => Some(9),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOUTPUTSTATS_STREAM2 => Some(10),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOUTPUTSTATS_STREAM3 => Some(11),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOVERFLOWPREDICATE_STREAM0 => Some(12),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOVERFLOWPREDICATE_STREAM1 => Some(13),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOVERFLOWPREDICATE_STREAM2 => Some(14),
                D3D10DDI_QUERY_D3D11DDI_QUERY_STREAMOVERFLOWPREDICATE_STREAM3 => Some(15),
                _ => return Err(THUFUR_NOTIMPL),
            };
            if (*args).MiscFlags & !THUFUR_QUERY_HINT != 0
                || (*args).MiscFlags != 0 && kind != Some(4)
            {
                return Err(THUFUR_NOTIMPL);
            }
            device::execute(device, |kernel, execution| execution.ensure_fence(kernel))?;
            let native = if let Some(kind) = kind {
                Some(Native::create(device, kind, (*args).MiscFlags)?)
            } else {
                None
            };
            storage.write(Query {
                event: Cell::new(None),
                native,
                query_type: (*args).Query,
                active: Cell::new(false),
            });
            Ok(())
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(super) unsafe extern "system" fn begin(device: D3D10DDI_HDEVICE, query: D3D10DDI_HQUERY) {
    // SAFETY: Runtime-retained private storage is snapshotted before callbacks.
    unsafe {
        let result = (|| {
            let storage = query.pDrvPrivate.cast::<Query>();
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let native = (*storage).native.ok_or(THUFUR_NOTIMPL)?;
            if native.kind == 1 || (*storage).active.get() {
                return Err(THUFUR_INVALIDARG);
            }
            device::execute(device, |kernel, execution| {
                if execution.predication.is_some_and(|p| p.id == native.id) {
                    return Err(THUFUR_INVALIDARG);
                }
                execution.append(kernel, 1169, &[native.id], &[native.allocation])?;
                if native.kind == 3 {
                    execution.pipeline_statistics += 1;
                }
                Ok(())
            })?;
            (*storage).active.set(true);
            (*storage).event.set(None);
            Ok(())
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(super) unsafe extern "system" fn end(device: D3D10DDI_HDEVICE, query: D3D10DDI_HQUERY) {
    // SAFETY: A copied fence value is independent of the query's later lifetime.
    unsafe {
        let storage = query.pDrvPrivate.cast::<Query>();
        let result = (|| {
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let native = (*storage).native;
            let active = (*storage).active.get();
            let event = device::execute(device, |kernel, execution| {
                if let Some(native) = native {
                    if execution.predication.is_some_and(|p| p.id == native.id) {
                        return Err(THUFUR_INVALIDARG);
                    }
                    let packets: [(u32, &[u32]); 2] = [(1169, &[native.id]), (1170, &[native.id])];
                    execution.append_many(
                        kernel,
                        &packets[usize::from(active || native.kind == 1)..],
                        &[native.allocation],
                    )?;
                    if native.kind == 3 && active {
                        execution.pipeline_statistics = execution
                            .pipeline_statistics
                            .checked_sub(1)
                            .ok_or(THUFUR_FAIL)?;
                    }
                }
                execution.event(kernel)
            })?;
            (*storage).active.set(false);
            (*storage).event.set(Some(event));
            Ok(())
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(super) unsafe extern "system" fn data(
    device: D3D10DDI_HDEVICE,
    query: D3D10DDI_HQUERY,
    output: *mut c_void,
    bytes: UINT,
    flags: UINT,
) {
    // SAFETY: Output capacity is checked before submission and written only
    // after the captured fence completes. No query borrow crosses callbacks.
    unsafe {
        let result = (|| {
            let storage = query.pDrvPrivate.cast::<Query>();
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let native = (*storage).native;
            if native.is_some_and(|query| query.flags & THUFUR_QUERY_HINT != 0) {
                return Err(THUFUR_INVALIDARG);
            }
            let expected = if (*storage).query_type == D3D10DDI_QUERY_D3D10DDI_QUERY_PIPELINESTATS {
                size_of::<THUFUR_UMD_PIPELINE_STATISTICS10>()
            } else {
                native.map_or(size_of::<BOOL>(), Native::bytes)
            };
            if flags & !THUFUR_QUERY_NO_FLUSH != 0
                || if output.is_null() {
                    bytes != 0
                } else {
                    bytes as usize != expected
                }
            {
                return Err(THUFUR_INVALIDARG);
            }
            let event = (*storage).event.get().ok_or(THUFUR_STILL_DRAWING)?;
            let value = device::execute(device, |kernel, execution| {
                if !execution.event_ready(kernel, event, flags & THUFUR_QUERY_NO_FLUSH == 0)? {
                    return Err(THUFUR_STILL_DRAWING);
                }
                native.map(|query| query.read(kernel)).transpose()
            })?;
            if let Some(value) = value {
                if !output.is_null() {
                    ptr::copy_nonoverlapping(value.as_ptr(), output.cast(), bytes as usize);
                }
            } else if !output.is_null() {
                ptr::write_unaligned(output.cast::<BOOL>(), 1);
            }
            Ok(())
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(super) unsafe extern "system" fn predicate(
    device: D3D10DDI_HDEVICE,
    query: D3D10DDI_HQUERY,
    value: BOOL,
) {
    // SAFETY: Copy the optional query's native identity before runtime callbacks.
    unsafe {
        let result = (|| {
            let value = u32::from(value != 0);
            let predicate = if query.pDrvPrivate.is_null() {
                None
            } else {
                let storage = query.pDrvPrivate.cast::<Query>();
                if !storage.is_aligned() {
                    return Err(THUFUR_INVALIDARG);
                }
                let native = (*storage).native.ok_or(THUFUR_INVALIDARG)?;
                if !matches!(native.kind, 4 | 6 | 12..=15)
                    || (*storage).active.get()
                    || (*storage).event.get().is_none()
                {
                    return Err(THUFUR_INVALIDARG);
                }
                Some(Predicate {
                    id: native.id,
                    value,
                    allocation: native.allocation,
                })
            };
            device::execute(device, |kernel, execution| {
                let allocation = [predicate.map_or(0, |p| p.allocation)];
                execution.append(
                    kernel,
                    1172,
                    &[predicate.map_or(u32::MAX, |p| p.id), value],
                    if predicate.is_some() {
                        &allocation
                    } else {
                        &[]
                    },
                )?;
                execution.predication = predicate;
                Ok(())
            })
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(super) unsafe extern "system" fn destroy(device: D3D10DDI_HDEVICE, query: D3D10DDI_HQUERY) {
    // SAFETY: Native destruction transfers result storage to ordered retirement;
    // an EVENT retains no GPU pointer to its runtime-owned private bytes.
    unsafe {
        let query = query.pDrvPrivate.cast::<Query>().read();
        if let Some(native) = query.native {
            let result = native.destroy(device).and_then(|()| {
                if native.kind == 3 && query.active.get() {
                    device::execute(device, |_, execution| {
                        execution.pipeline_statistics = execution
                            .pipeline_statistics
                            .checked_sub(1)
                            .ok_or(THUFUR_FAIL)?;
                        Ok(())
                    })
                } else {
                    Ok(())
                }
            });
            if let Err(error) = result {
                device::error(device, error);
            }
        }
    }
}
