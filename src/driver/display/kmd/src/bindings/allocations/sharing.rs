use super::super::objects;
use super::*;
use crate::protocol::node::Node;

pub(super) struct Open {
    device: HANDLE,
    allocation: *mut Allocation,
    life: UnsafeCell<Lifetime>,
    process: u32,
    access: u32,
    next: UnsafeCell<*mut Open>,
}

#[path = "permissions.rs"]
mod permissions;

/// # Safety
/// The caller holds the execution lock over `allocations`' live list.
pub(in crate::bindings) unsafe fn device_surface(
    mut allocation: *mut Allocation,
    device: HANDLE,
) -> Option<u32> {
    // SAFETY: The lock keeps the allocations and their opens linked.
    unsafe {
        while !allocation.is_null() {
            let mut open = *(*allocation).opens.get();
            while !open.is_null() {
                if (*open).device == device {
                    return (*allocation).surface.as_ref().map(|surface| surface.id);
                }
                open = *(*open).next.get();
            }
            allocation = *(*allocation).next.get();
        }
    }
    None
}
pub(super) use permissions::encode_restore;

struct Acquired {
    allocation: *mut Allocation,
    release: Option<(
        unsafe extern "C" fn(DXGKARGCB_RELEASEHANDLEDATA),
        DXGKARGCB_RELEASEHANDLEDATA,
    )>,
}

impl Drop for Acquired {
    fn drop(&mut self) {
        if let Some((callback, args)) = self.release {
            // SAFETY: This guard owns exactly one successful OS acquisition.
            // It drops at PASSIVE, after the binding transaction leaves locks.
            unsafe { callback(args) };
        }
    }
}

/// # Safety
/// Dxgkrnl retains the device-specific allocation handle during Present.
pub(in crate::bindings) unsafe fn present_description(
    device: HANDLE,
    handle: HANDLE,
) -> Result<Description, NTSTATUS> {
    // SAFETY: These handles come from the OS, not from command-buffer bytes.
    unsafe {
        let open = handle
            .cast::<Open>()
            .as_ref()
            .ok_or(THUFUR_INVALID_HANDLE)?;
        if open.device != device {
            return Err(THUFUR_INVALID_HANDLE);
        }
        Ok((*open.allocation).description)
    }
}

pub(in crate::bindings) unsafe extern "C" fn open(
    device: HANDLE,
    args: *const DXGKARG_OPENALLOCATION,
) -> NTSTATUS {
    // SAFETY: Dxgkrnl owns these handles through the callback. Its lookup
    // returns the non-device-specific handle previously published by create.
    unsafe {
        let adapter = match objects::device_adapter(device) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let Some(execution) = (&*adapter).execution.as_ref() else {
            return THUFUR_UNSUCCESSFUL;
        };
        let (Some(acquire), Some(release)) = execution.adapter().handle_lookup() else {
            return THUFUR_UNSUCCESSFUL;
        };
        bind(device, args, |handle| {
            let mut query: DXGKARGCB_GETHANDLEDATA = zeroed();
            query.hObject = handle;
            query.Type = _DXGK_HANDLE_TYPE_DXGK_HANDLE_ALLOCATION;
            let mut token = ptr::null_mut();
            let allocation = acquire(&query, &mut token).cast();
            Acquired {
                allocation,
                release: (!allocation.is_null()).then_some((
                    release,
                    DXGKARGCB_RELEASEHANDLEDATA {
                        ReleaseHandle: token,
                        Type: _DXGK_HANDLE_TYPE_DXGK_HANDLE_ALLOCATION,
                    },
                )),
            }
        })
    }
}

/// # Safety
/// Each lookup result is a live allocation retained through this transaction.
unsafe fn bind(
    device: HANDLE,
    args: *const DXGKARG_OPENALLOCATION,
    mut lookup: impl FnMut(D3DKMT_HANDLE) -> Acquired,
) -> NTSTATUS {
    // SAFETY: WDDM retains the device and queried allocation handles through
    // this call. Kernel pointers come only from Dxgkrnl's handle lookup.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &*args;
            let adapter = objects::device_adapter(device)?;
            let execution = (&*adapter).execution.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?;
            let flags = args.Flags.__bindgen_anon_1.__bindgen_anon_1;
            crate::bindings::record("OpenAllocationFlags", args.Flags.__bindgen_anon_1.Value);
            if flags.Reserved() != 0 || args.PrivateDriverSize != 0 {
                return Err(THUFUR_INVALID);
            }
            let count = args.NumAllocations;
            let rows = input(args.pOpenAllocation, count)?;
            let mut pending = Pending::new(count)?;
            let mut acquired = Pending::new(count)?;
            for row in rows {
                let lease = lookup(row.hAllocation);
                let a = lease.allocation;
                if a.is_null() || (*a).adapter != adapter {
                    return Err(THUFUR_INVALID_HANDLE);
                }
                let segment = execution.adapter().segment().1;
                let (description, resource) =
                    metadata(row.pPrivateDriverData, row.PrivateDriverDataSize, segment)?;
                if description != (*a).description
                    || match (&(*a).surface, resource) {
                        (None, None) => false,
                        (Some(s), Some(r)) => {
                            let ids = if flags.Create() != 0 {
                                (
                                    allocation::resource::UNASSIGNED,
                                    allocation::resource::UNASSIGNED,
                                )
                            } else {
                                ((*a).mob.id, s.id)
                            };
                            r.surface != s.definition || (r.mob, r.id) != ids
                        }
                        _ => true,
                    }
                {
                    return Err(THUFUR_INVALID);
                }
                pending.push(Open {
                    device,
                    allocation: a,
                    life: UnsafeCell::new(Lifetime::new()),
                    process: objects::device_process_tag(device),
                    access: if flags.ReadOnly() != 0 {
                        crate::protocol::registers::ACCESS_READ
                    } else {
                        crate::protocol::registers::ACCESS_READ_WRITE
                    },
                    next: UnsafeCell::new(ptr::null_mut()),
                })?;
                acquired.push(lease)?;
            }
            // Release the transaction before dropping OS handle leases, whose
            // callbacks may allow deferred allocation destruction to proceed.
            let _transaction = execution.transaction(Node::Render)?;
            permissions::validate(pending.items(), flags.Create() != 0)?;
            execution.with(Node::Render, |s| -> Result<(), NTSTATUS> {
                if !s.running() {
                    return Err(THUFUR_UNSUCCESSFUL);
                }
                objects::allocation_references(device, &mut s.shared.objects, count, true)?;
                for (i, p) in pending.items().iter().enumerate() {
                    if let Err(e) = (&mut *(*(**p).allocation).life.get()).retain(1) {
                        for old in &pending.items()[..i] {
                            (&mut *(*(**old).allocation).life.get())
                                .release(1)
                                .expect("unpublished open");
                        }
                        objects::allocation_references(device, &mut s.shared.objects, count, false)
                            .expect("unpublished device opens");
                        return Err(status(e));
                    }
                }
                Ok(())
            })?;
            if let Err(error) = permissions::open(execution, pending.items()) {
                execution.with(Node::Render, |s| {
                    for p in pending.items() {
                        (&mut *(*(**p).allocation).life.get())
                            .release(1)
                            .expect("unpublished open");
                    }
                    objects::allocation_references(device, &mut s.shared.objects, count, false)
                        .expect("unpublished device opens");
                });
                return Err(error);
            }
            for (i, p) in pending.items().iter().enumerate() {
                let a = &*(**p).allocation;
                if flags.Create() != 0
                    && let Some(surface) = &a.surface
                {
                    let data = allocation::resource::Resource {
                        description: a.description,
                        surface: surface.definition,
                        mob: a.mob.id,
                        id: surface.id,
                    }
                    .encode();
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        rows[i].pPrivateDriverData.cast(),
                        data.len(),
                    );
                }
                (*args.pOpenAllocation.add(i)).hDeviceSpecificAllocation = (*p).cast();
            }
            pending.commit();
            Ok(())
        })();
        let result = result.err().unwrap_or(THUFUR_SUCCESS);
        crate::bindings::record("OpenAllocationStatus", result as u32);
        result
    }
}

pub(in crate::bindings) unsafe extern "C" fn close(
    device: HANDLE,
    args: *const DXGKARG_CLOSEALLOCATION,
) -> NTSTATUS {
    // SAFETY: Open handles belong to this callback until successful close;
    // retirement marks reject a duplicate before any reference or free changes.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &*args;
            let count = args.NumAllocations;
            let handles = Handles::copy(args.pOpenHandleList, count)?;
            let rows = handles.items();
            let adapter = objects::device_adapter(device)?;
            let execution = (&*adapter).execution.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?;
            let _transaction = execution.transaction(Node::Render)?;
            execution.with(Node::Render, |_| -> Result<(), NTSTATUS> {
                for (i, handle) in rows.iter().enumerate() {
                    let result = (|| -> Result<(), NTSTATUS> {
                        let p = handle.cast::<Open>();
                        if p.is_null() || (*p).device != device {
                            return Err(THUFUR_INVALID_HANDLE);
                        }
                        (&mut *(*p).life.get()).retire().map_err(status)
                    })();
                    if result.is_err() {
                        for old in &rows[..i] {
                            (&mut *(*old.cast::<Open>()).life.get()).restore();
                        }
                        return result;
                    }
                }
                Ok(())
            })?;
            if let Err(error) = permissions::close(execution, rows) {
                execution.with(Node::Render, |_| {
                    for handle in rows {
                        (&mut *(*handle.cast::<Open>()).life.get()).restore();
                    }
                });
                return Err(error);
            }
            execution.with(Node::Render, |s| {
                for handle in rows {
                    (&mut *(*(*handle.cast::<Open>()).allocation).life.get())
                        .release(1)
                        .expect("open allocation reference");
                }
                objects::allocation_references(device, &mut s.shared.objects, count, false)
                    .expect("live device opens");
            });
            for handle in rows {
                free(handle.cast::<Open>());
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}
