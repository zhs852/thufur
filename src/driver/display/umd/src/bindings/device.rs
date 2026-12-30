use super::{
    execution::{Execution, Kernel},
    raw::*,
    table,
};
use core::{cell::Cell, mem::size_of, ptr};

pub(super) struct Device {
    adapter: HANDLE,
    pub(super) formats: [u8; crate::protocol::D3D12_FORMATS],
    runtime: HANDLE,
    kernel: *const D3DDDI_DEVICECALLBACKS,
    core: D3D10DDI_HRTCORELAYER,
    error: unsafe extern "system" fn(D3D10DDI_HRTCORELAYER, HRESULT),
    destroy_context: unsafe extern "system" fn(HANDLE, *const D3DDDICB_DESTROYCONTEXT) -> HRESULT,
    destroy_queue: unsafe extern "system" fn(HANDLE, *const D3DDDI_DESTROYPAGINGQUEUE) -> HRESULT,
    context: HANDLE,
    queue: D3DKMT_HANDLE,
    paging: D3DKMT_HANDLE,
    present: PFNDDXGIDDI_PRESENTCB,
    execution: Cell<Option<Box<Execution>>>,
}

impl Device {
    pub(super) fn sample_counts(&self, format: u32) -> u32 {
        self.formats.get(format as usize).map_or(0, |&flags| {
            u32::from(flags) >> crate::protocol::registers::FORMAT_SAMPLES_SHIFT
        })
    }

    pub(super) fn context(&self) -> HANDLE {
        self.context
    }

    /// What the D3D11 helpers need of a D3D12 queue or a D3D9 device, which
    /// share their allocations, execution and object tables. `context` may be
    /// null for allocation alone.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn for_d3d12(
        adapter: HANDLE,
        runtime: HANDLE,
        kernel: *const D3DDDI_DEVICECALLBACKS,
        error: unsafe extern "system" fn(D3D10DDI_HRTCORELAYER, HRESULT),
        destroy_context: unsafe extern "system" fn(
            HANDLE,
            *const D3DDDICB_DESTROYCONTEXT,
        ) -> HRESULT,
        destroy_queue: unsafe extern "system" fn(
            HANDLE,
            *const D3DDDI_DESTROYPAGINGQUEUE,
        ) -> HRESULT,
        context: HANDLE,
        queue: D3DKMT_HANDLE,
        paging: D3DKMT_HANDLE,
    ) -> Self {
        Self {
            adapter,
            formats: [0; crate::protocol::D3D12_FORMATS],
            runtime,
            kernel,
            core: D3D10DDI_HRTCORELAYER {
                handle: core::ptr::null_mut(),
            },
            error,
            destroy_context,
            destroy_queue,
            context,
            queue,
            paging,
            present: None,
            execution: Cell::new(Some(Box::default())),
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: The runtime retains its handles and callbacks through
        // DestroyDevice, including cleanup of an unsuccessful CreateDevice.
        unsafe {
            let mut result = THUFUR_OK;
            let kernel = self.services();
            let mut execution = self.execution.take();
            if let Some(execution) = execution.as_mut()
                && let Err(error) = execution.finish(kernel)
            {
                result = error;
            }
            let mut context_result = THUFUR_OK;
            if !self.context.is_null() {
                context_result = (self.destroy_context)(
                    self.runtime,
                    &D3DDDICB_DESTROYCONTEXT {
                        hContext: self.context,
                    },
                );
            }
            if context_result >= 0 {
                if let Some(execution) = execution.as_mut()
                    && let Err(error) = execution.cleanup(kernel)
                    && result >= 0
                {
                    result = error;
                }
            } else if result >= 0 {
                result = context_result;
            }
            if self.queue != 0 {
                let queue_result = (self.destroy_queue)(
                    self.runtime,
                    &D3DDDI_DESTROYPAGINGQUEUE {
                        hPagingQueue: self.queue,
                    },
                );
                if result >= 0 {
                    result = queue_result;
                }
            }
            if result < 0 {
                (self.error)(self.core, result);
            }
        }
    }
}

impl Device {
    fn services(&self) -> Kernel {
        Kernel {
            adapter: self.adapter,
            runtime: self.runtime,
            callbacks: self.kernel,
            context: self.context,
            queue: self.queue,
            paging: self.paging,
        }
    }
}

pub(super) unsafe extern "system" fn private_size(
    _adapter: D3D10DDI_HADAPTER,
    args: *const D3D10DDIARG_CALCPRIVATEDEVICESIZE,
) -> SIZE_T {
    // SAFETY: The runtime retains this typed input for the query.
    unsafe {
        match args.as_ref() {
            Some(args) if args.Interface == THUFUR_DDI_INTERFACE => size_of::<Device>() as SIZE_T,
            _ => 0,
        }
    }
}

pub(super) unsafe extern "system" fn create(
    adapter: D3D10DDI_HADAPTER,
    args: *mut D3D10DDIARG_CREATEDEVICE,
) -> HRESULT {
    // SAFETY: The runtime supplies D3D11.1 input, callback tables and private
    // storage of the size reported above. Nothing is published until all
    // kernel objects exist. A local Device cleans up on every early return.
    unsafe {
        let Some(args) = args.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        let Some(adapter) = adapter.pDrvPrivate.cast::<super::Adapter>().as_ref() else {
            return THUFUR_INVALIDARG;
        };
        let flags = THUFUR_UMD_CREATE_FLAGS
            | if adapter.fl11 {
                THUFUR_UMD_CREATE_FL11
            } else if adapter.fl10_1 {
                THUFUR_UMD_CREATE_FL10_1
            } else {
                0
            };
        if args.Interface != THUFUR_DDI_INTERFACE || args.Flags & !flags != 0 {
            return THUFUR_INVALIDARG;
        }
        let storage = args.hDrvDevice.pDrvPrivate.cast::<Device>();
        let functions = args.__bindgen_anon_1.p11_1DeviceFuncs;
        let dxgi = args.DXGIBaseDDI.__bindgen_anon_1.pDXGIDDIBaseFunctions3;
        if storage.is_null() || !storage.is_aligned() || functions.is_null() || dxgi.is_null() {
            return THUFUR_INVALIDARG;
        }
        let Some(kernel) = args.pKTCallbacks.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        let Some(core) = args.__bindgen_anon_2.p11UMCallbacks.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        let (
            Some(create_context),
            Some(destroy_context),
            Some(create_queue),
            Some(destroy_queue),
            Some(error),
        ) = (
            kernel.pfnCreateContextVirtualCb,
            kernel.pfnDestroyContextCb,
            kernel.pfnCreatePagingQueueCb,
            kernel.pfnDestroyPagingQueueCb,
            core.pfnSetErrorCb,
        )
        else {
            return THUFUR_NOTIMPL;
        };
        let mut device = Device {
            adapter: adapter.runtime,
            formats: adapter.formats,
            runtime: args.hRTDevice.handle,
            kernel: args.pKTCallbacks,
            core: args.hRTCoreLayer,
            error,
            destroy_context,
            destroy_queue,
            context: ptr::null_mut(),
            queue: 0,
            paging: 0,
            present: args
                .DXGIBaseDDI
                .pDXGIBaseCallbacks
                .as_ref()
                .and_then(|callbacks| callbacks.pfnPresentCb),
            execution: Cell::new(Some(Box::default())),
        };
        let mut context: D3DDDICB_CREATECONTEXTVIRTUAL = core::mem::zeroed();
        context.EngineAffinity = 1;
        let result = create_context(device.runtime, &mut context);
        if result < 0 {
            return result;
        }
        device.context = context.hContext;
        if device.context.is_null() {
            return THUFUR_FAIL;
        }
        let mut queue: D3DDDICB_CREATEPAGINGQUEUE = core::mem::zeroed();
        queue.Priority = D3DDDI_PAGINGQUEUE_PRIORITY_D3DDDI_PAGINGQUEUE_PRIORITY_NORMAL;
        let result = create_queue(device.runtime, &mut queue);
        if result < 0 {
            return result;
        }
        device.queue = queue.hPagingQueue;
        device.paging = queue.hSyncObject;
        if device.queue == 0
            || queue.hSyncObject == 0
            || queue.FenceValueCPUVirtualAddress.is_null()
        {
            return THUFUR_FAIL;
        }
        storage.write(device);
        functions.write(table::device());
        dxgi.write(table::dxgi());
    }
    THUFUR_OK
}

/// # Safety
/// The runtime serializes this device's DDIs because concurrent execution and
/// concurrent creation are not advertised. Device storage remains pinned across
/// callbacks; taking the execution out prevents mutable aliases on reentry.
pub(super) unsafe fn execute<T>(
    device: D3D10DDI_HDEVICE,
    action: impl FnOnce(Kernel, &mut Execution) -> Result<T, HRESULT>,
) -> Result<T, HRESULT> {
    // SAFETY: No reference to Device or its Cell crosses a runtime callback.
    unsafe {
        let storage = device.pDrvPrivate.cast::<Device>();
        let kernel = (*storage).services();
        let mut execution = (*storage).execution.take().ok_or(THUFUR_FAIL)?;
        let result = action(kernel, &mut execution);
        (*storage).execution.set(Some(execution));
        result
    }
}

/// # Safety
/// The runtime retains both the initialized device and its callback table.
pub(super) unsafe fn kernel(device: D3D10DDI_HDEVICE) -> (HANDLE, *const D3DDDI_DEVICECALLBACKS) {
    // SAFETY: Copy the handle and table pointer before any runtime callback.
    unsafe {
        let storage = device.pDrvPrivate.cast::<Device>();
        ((*storage).runtime, (*storage).kernel)
    }
}

/// # Safety
/// The runtime retains this initialized device through the presentation DDI.
pub(super) unsafe fn presentation(
    device: D3D10DDI_HDEVICE,
) -> (HANDLE, HANDLE, PFNDDXGIDDI_PRESENTCB) {
    // SAFETY: Copy all values before entering a reentrant runtime callback.
    unsafe {
        let storage = device.pDrvPrivate.cast::<Device>();
        ((*storage).runtime, (*storage).context, (*storage).present)
    }
}

pub(super) fn aligned(storage: *mut core::ffi::c_void) -> bool {
    !storage.is_null() && storage.cast::<Device>().is_aligned()
}

/// # Safety
/// The runtime retains initialized device storage for this capability query.
pub(super) unsafe fn sample_counts(device: D3D10DDI_HDEVICE, format: u32) -> u32 {
    // SAFETY: Copy immutable discovery state without entering a callback.
    unsafe { (*device.pDrvPrivate.cast::<Device>()).sample_counts(format) }
}

/// # Safety
/// The runtime retains initialized device storage until DestroyDevice returns.
pub(super) unsafe fn error(device: D3D10DDI_HDEVICE, result: HRESULT) {
    // SAFETY: Copy the callback and handle before calling the runtime, which
    // may reenter the UMD. No borrow of device storage crosses that call.
    unsafe {
        let storage = device.pDrvPrivate.cast::<Device>();
        let (callback, core) = ((*storage).error, (*storage).core);
        callback(core, result);
    }
}

pub(super) unsafe extern "system" fn destroy(device: D3D10DDI_HDEVICE) {
    // SAFETY: The runtime calls this once, after the device's other objects
    // have retired. It owns the backing storage and frees it after return.
    unsafe { ptr::drop_in_place(device.pDrvPrivate.cast::<Device>()) };
}

pub(super) unsafe extern "system" fn relocate(
    _device: D3D10DDI_HDEVICE,
    functions: *mut D3D11_1DDI_DEVICEFUNCS,
) {
    // SAFETY: The runtime supplies replacement function-table storage.
    unsafe { functions.write(table::device()) };
}
