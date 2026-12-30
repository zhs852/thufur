use super::{AdapterContext, adapter::command_status, allocate, execution, free, raw::*};
#[cfg(feature = "diagnostics")]
use crate::diagnostics::{Event as TraceEvent, record as trace};
use crate::{
    objects,
    page_table::Root,
    protocol::{node::Node, registers::*},
};
use core::{cell::UnsafeCell, ptr};

struct Process {
    adapter: *mut AdapterContext,
    id: u32,
    tag: u32,
    dxgk: HANDLE,
}
struct Device {
    adapter: *mut AdapterContext,
    process: *mut Process,
    logical: UnsafeCell<objects::Device>,
}
struct Context {
    node: Node,
    device: *mut Device,
    id: u32,
}

/// # Safety
/// Dxgkrnl retains this typed context and its parent device during Present.
pub(super) unsafe fn context_device(context: HANDLE) -> Result<HANDLE, NTSTATUS> {
    if context.is_null() {
        return Err(THUFUR_INVALID_HANDLE);
    }
    // SAFETY: Only OS-owned context handles reach this entry point.
    unsafe { Ok((*context.cast::<Context>()).device.cast()) }
}

#[derive(Clone, Copy)]
pub(super) struct SubmissionIdentity {
    pub node: Node,
    pub context: u32,
    pub process: usize,
}

/// # Safety
/// WDDM retains the typed context and its parents through SubmitCommandVirtual.
pub(super) unsafe fn submission_identity(
    adapter: HANDLE,
    context: HANDLE,
) -> Result<SubmissionIdentity, NTSTATUS> {
    // SAFETY: These are OS-owned KMD handles, never values decoded from DMA.
    unsafe {
        let c = &*context.cast::<Context>();
        let d = &*c.device;
        if d.adapter != adapter.cast() {
            return Err(THUFUR_INVALID);
        }
        Ok(SubmissionIdentity {
            node: c.node,
            context: c.id,
            process: (*d.process).dxgk as usize,
        })
    }
}

fn status(error: objects::Error) -> NTSTATUS {
    match error {
        objects::Error::Full => THUFUR_NO_MEMORY,
        objects::Error::InUse => THUFUR_BUSY,
        objects::Error::Invalid => THUFUR_INVALID,
    }
}

/// # Safety
/// WDDM retains this device handle through the allocation callback.
pub(super) unsafe fn device_adapter(device: HANDLE) -> Result<*mut AdapterContext, NTSTATUS> {
    if device.is_null() {
        return Err(THUFUR_INVALID_HANDLE);
    }
    // SAFETY: A nonnull device is a live typed KMD handle owned by WDDM.
    unsafe { Ok((*device.cast::<Device>()).adapter) }
}

/// # Safety
/// WDDM retains this typed device and its parent process through the callback.
pub(super) unsafe fn device_process_tag(device: HANDLE) -> u32 {
    // SAFETY: The device has already passed the adapter/handle check.
    unsafe { (*(*device.cast::<Device>()).process).tag }
}

/// # Safety
/// The caller holds a live device and serializes mutation with execution.with.
pub(super) unsafe fn allocation_references(
    device: HANDLE,
    objects: &mut objects::Objects,
    count: u32,
    retain: bool,
) -> Result<(), NTSTATUS> {
    // SAFETY: The execution lock uniquely borrows this device's logical state.
    unsafe {
        let d = &mut *(*device.cast::<Device>()).logical.get();
        if retain {
            objects.retain_allocations(d, count)
        } else {
            objects.release_allocations(d, count)
        }
        .map_err(status)
    }
}

/// # Safety
/// handle is a live process handle supplied by Dxgkrnl for this adapter.
pub(super) unsafe fn device_space(adapter: HANDLE, device: HANDLE) -> Result<u32, NTSTATUS> {
    // SAFETY: The device has already passed the adapter/handle check.
    unsafe { process_id(adapter, (*device.cast::<Device>()).process.cast()) }
}

pub(super) unsafe fn process_id(adapter: HANDLE, handle: HANDLE) -> Result<u32, NTSTATUS> {
    if handle.is_null() {
        return Err(THUFUR_INVALID);
    }
    // SAFETY: The OS retains this typed process through its paging callbacks.
    unsafe {
        let process = &*handle.cast::<Process>();
        if process.adapter != adapter.cast() {
            return Err(THUFUR_INVALID);
        }
        Ok(process.id)
    }
}

pub(super) unsafe extern "C" fn create_process(
    adapter: HANDLE,
    args: *mut DXGKARG_CREATEPROCESS,
) -> NTSTATUS {
    // SAFETY: Dxgkrnl supplies this adapter and writable argument; a process
    // handle owns its allocation until DestroyProcess after all child devices.
    unsafe {
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        let (id, tag) = match execution.with(Node::Render, |s| {
            if !s.running() {
                return Err(THUFUR_UNSUCCESSFUL);
            }
            let id = s.shared.objects.create_process().map_err(status)?;
            Ok((id, s.shared.objects.process_tag(id).unwrap()))
        }) {
            Ok(id) => id,
            Err(e) => return e,
        };
        match allocate(Process {
            adapter: adapter.cast(),
            id,
            tag,
            dxgk: (*args).hDxgkProcess,
        }) {
            Ok(p) => {
                (*args).hKmdProcess = p.cast();
                THUFUR_SUCCESS
            }
            Err(e) => {
                execution
                    .with(Node::Render, |s| s.shared.objects.destroy_process(id))
                    .expect("unpublished process");
                e
            }
        }
    }
}

pub(super) unsafe extern "C" fn destroy_process(adapter: HANDLE, process: HANDLE) -> NTSTATUS {
    // SAFETY: The OS returns its live KMD handle, exactly once on successful
    // destruction. Failure retains the handle and its children unchanged.
    unsafe {
        let p = &*process.cast::<Process>();
        if p.adapter != adapter.cast() {
            return THUFUR_INVALID;
        }
        let root = &*p.adapter;
        let Some(execution) = &root.execution else {
            return THUFUR_UNSUCCESSFUL;
        };
        match execution.with(Node::Render, |s| s.shared.objects.destroy_process(p.id)) {
            Ok(()) => {
                free(process.cast::<Process>());
                THUFUR_SUCCESS
            }
            Err(e) => status(e),
        }
    }
}

pub(super) unsafe extern "C" fn create_device(
    adapter: HANDLE,
    args: *mut DXGKARG_CREATEDEVICE,
) -> NTSTATUS {
    // SAFETY: WDDM 2.0 supplies the process's live KMD handle; the device retains
    // it through the safe process reference count until DestroyDevice succeeds.
    unsafe {
        let process = (*args).hKmdProcess.cast::<Process>();
        super::record("CreateDevice", 1);
        super::record("CreateDeviceSystem", u32::from(process.is_null()));
        if process.is_null() || (*process).adapter != adapter.cast() {
            return THUFUR_INVALID;
        }
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        let mut logical = match execution.with(Node::Render, |s| {
            if !s.running() {
                return Err(THUFUR_UNSUCCESSFUL);
            }
            s.shared
                .objects
                .create_device((*process).id)
                .map_err(status)
        }) {
            Ok(d) => d,
            Err(e) => return e,
        };
        let p = ExAllocatePool2(
            THUFUR_NONPAGED,
            core::mem::size_of::<Device>() as u64,
            super::TAG,
        )
        .cast::<Device>();
        if p.is_null() {
            execution
                .with(Node::Render, |s| {
                    s.shared.objects.destroy_device(&mut logical)
                })
                .expect("unpublished device");
            return THUFUR_NO_MEMORY;
        }
        p.write(Device {
            adapter: adapter.cast(),
            process,
            logical: UnsafeCell::new(logical),
        });
        (*args).hDevice = p.cast();
        THUFUR_SUCCESS
    }
}

pub(super) unsafe extern "C" fn destroy_device(device: HANDLE) -> NTSTATUS {
    // SAFETY: The OS keeps the device and its adapter live through this call.
    unsafe {
        let d = &*device.cast::<Device>();
        let root = &*d.adapter;
        let Some(execution) = &root.execution else {
            return THUFUR_UNSUCCESSFUL;
        };
        match execution.with(Node::Render, |s| {
            s.shared.objects.destroy_device(&mut *d.logical.get())
        }) {
            Ok(()) => {
                free(device.cast::<Device>());
                THUFUR_SUCCESS
            }
            Err(e) => status(e),
        }
    }
}

pub(super) unsafe extern "C" fn create_context(
    device: HANDLE,
    args: *mut DXGKARG_CREATECONTEXT,
) -> NTSTATUS {
    // SAFETY: This live device is owned by WDDM; the new context allocation is
    // unpublished until both local admission and host context creation succeed.
    unsafe {
        super::record("CreateContextFlags", (*args).Flags.__bindgen_anon_1.Value);
        super::record("CreateContextNode", (*args).NodeOrdinal);
        super::record("CreateContextAffinity", (*args).EngineAffinity);
        let Some(node) = Node::from_ordinal((*args).NodeOrdinal) else {
            return THUFUR_INVALID;
        };
        if (*args).EngineAffinity != 1 {
            return THUFUR_INVALID;
        }
        if (*args)
            .Flags
            .__bindgen_anon_1
            .__bindgen_anon_1
            .VirtualAddressing()
            == 0
        {
            return THUFUR_NOT_SUPPORTED;
        }
        let traditional = match (*args).PrivateDriverDataSize {
            0 => false,
            4 if (*args).pPrivateDriverData.cast::<u32>().read_unaligned()
                == crate::protocol::context::TRADITIONAL_ID =>
            {
                node == Node::Render
            }
            _ => return THUFUR_INVALID,
        };
        let d = &*device.cast::<Device>();
        let root = &*d.adapter;
        let Some(execution) = &root.execution else {
            return THUFUR_UNSUCCESSFUL;
        };
        let p = match allocate(Context {
            node,
            device: device.cast(),
            id: 0,
        }) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let result = execution.command(node, |s| {
            if !s.running() {
                return Err(THUFUR_UNSUCCESSFUL);
            }
            let id = s
                .shared
                .objects
                .create_context(&mut *d.logical.get(), node)
                .map_err(status)?;
            if let Err(e) = s
                .engine
                .queue
                .context(id, Some(((*d.process).id, (*d.process).tag)))
                .map_err(command_status)
            {
                s.shared
                    .objects
                    .destroy_context(&mut *d.logical.get(), id)
                    .expect("unpublished context");
                return Err(e);
            }
            Ok(id)
        });
        let id = match result {
            Ok(id) => id,
            Err(e) => {
                free(p);
                return e;
            }
        };
        if node == Node::Render
            && let Err(error) = execution.dx_context(id, true)
        {
            execution.with(node, |s| {
                s.shared
                    .objects
                    .destroy_context(&mut *d.logical.get(), id)
                    .expect("unpublished DX context");
            });
            free(p);
            return error;
        }
        if traditional {
            if let Err(error) = execution.traditional_context(id, true, false) {
                let _ = execution.dx_context(id, false);
                execution.with(node, |s| {
                    s.shared
                        .objects
                        .destroy_context(&mut *d.logical.get(), id)
                        .expect("unpublished traditional context");
                });
                free(p);
                return error;
            }
            execution.with(node, |s| s.shared.objects.set_traditional(id));
        }
        (*p).id = id;
        (*args).hContext = p.cast();
        let info = &mut (*args).ContextInfo;
        ptr::write_bytes(info, 0, 1);
        info.DmaBufferSize = MAX_DMA_BYTES;
        info.AllocationListSize =
            if (*args).Flags.__bindgen_anon_1.__bindgen_anon_1.GdiContext() != 0 {
                256
            } else {
                16
            };
        info.DmaBufferSegmentSet = crate::aperture::SEGMENT_SET;
        info.Caps
            .__bindgen_anon_1
            .__bindgen_anon_1
            .set_NoPatchingRequired(1);
        info.Caps
            .__bindgen_anon_1
            .__bindgen_anon_1
            .set_DriverManagesResidency(u32::from(
                (*args)
                    .Flags
                    .__bindgen_anon_1
                    .__bindgen_anon_1
                    .SystemContext()
                    == 0,
            ));
        THUFUR_SUCCESS
    }
}

pub(super) unsafe extern "C" fn set_root(adapter: HANDLE, args: *const DXGKARG_SETROOTPAGETABLE) {
    // SAFETY: The OS retains this context and its parents through the PASSIVE
    // level-1 callback. Successful binding records its root under the state lock.
    unsafe {
        let args = &*args;
        let c = &*args.hContext.cast::<Context>();
        let d = &*c.device;
        if d.adapter != adapter.cast() {
            return;
        }
        let Some(execution) = (&*d.adapter).execution.as_ref() else {
            return;
        };
        let root = Root {
            address: args.Address.SegmentOffset,
            entries: args.NumEntries,
        };
        #[cfg(feature = "diagnostics")]
        trace(TraceEvent::Root, u64::from(c.id), root.address);
        let result = if args.Address.SegmentId != 1 || args.Address.Padding != 0 {
            Err(THUFUR_INVALID)
        } else {
            execution.bind_root(c.node, c.id, (*d.process).id, root)
        };
        super::record("RootStatus", result.err().unwrap_or(THUFUR_SUCCESS) as u32);
        #[cfg(feature = "diagnostics")]
        trace(
            TraceEvent::Rooted,
            u64::from(c.id),
            result.err().unwrap_or(THUFUR_SUCCESS) as u64,
        );
    }
}

pub(super) unsafe extern "C" fn destroy_context(context: HANDLE) -> NTSTATUS {
    // SAFETY: Dxgkrnl retains the context, device and adapter until this call
    // succeeds; host rejection preserves both the ID and all object handles.
    unsafe {
        let c = &*context.cast::<Context>();
        let d = &*c.device;
        let root = &*d.adapter;
        let Some(execution) = &root.execution else {
            return THUFUR_UNSUCCESSFUL;
        };
        let result = (|| {
            let lost = execution.command(c.node, |s| {
                if !s.running() && !s.host_state_lost() {
                    return Err(THUFUR_BUSY);
                }
                if s.engine.storage.context_pending(c.id) {
                    return Err(THUFUR_BUSY);
                }
                Ok(s.host_state_lost())
            })?;
            if !lost {
                if c.node == Node::Render {
                    if execution.with(c.node, |s| s.shared.objects.traditional(c.id)) {
                        execution.traditional_context(c.id, false, false)?;
                    }
                    execution.dx_context(c.id, false)?;
                }
                execution.remove_context(c.node, c.id)?;
            } else if c.node == Node::Render {
                // Completed adapter reset already joined every native user.
                execution.discard_dx_state(c.id);
            }
            let result = execution.command(c.node, |s| {
                if !s.running() && !s.host_state_lost() {
                    return Err(THUFUR_BUSY);
                }
                if s.engine.storage.context_pending(c.id) {
                    return Err(THUFUR_BUSY);
                }
                s.shared
                    .objects
                    .destroy_context(&mut *d.logical.get(), c.id)
                    .map_err(status)
            });
            if result.is_err() {
                execution.fail_global_objects();
            }
            result
        })();
        match result {
            Ok(()) => {
                free(context.cast::<Context>());
                THUFUR_SUCCESS
            }
            Err(e) => e,
        }
    }
}
