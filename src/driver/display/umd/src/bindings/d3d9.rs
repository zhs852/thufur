use super::raw::*;

macro_rules! ddi {
    ($body:expr) => {
        $body.err().unwrap_or(THUFUR_OK)
    };
}

mod caps;
mod device;
mod draw;
mod format;
mod present;
mod query;
mod resource;
mod shader;
mod state;
mod unsupported;

struct Adapter {
    runtime: HANDLE,
    info: crate::protocol::AdapterInfo,
}

unsafe extern "system" fn close_adapter(adapter: HANDLE) -> HRESULT {
    if adapter.is_null() {
        return THUFUR_INVALIDARG;
    }
    // SAFETY: CloseAdapter returns the allocation published by OpenAdapter once.
    drop(unsafe { Box::from_raw(adapter.cast::<Adapter>()) });
    THUFUR_OK
}

/// # Safety
/// The D3D9 runtime owns a writable D3DDDIARG_OPENADAPTER and its function
/// table for this call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn OpenAdapter(args: *mut D3DDDIARG_OPENADAPTER) -> HRESULT {
    // SAFETY: Validated non-null OS-owned outputs use the generated WDK ABI.
    unsafe {
        let Some(args) = args.as_mut() else {
            return THUFUR_INVALIDARG;
        };
        // Interface names D3D9; the runtime offers interface versions from its
        // newest down until a driver accepts one. Flip-model swap chains need
        // WDDM 2.1's sync tokens: below 2.1.2 the runtime's proxy flip has no
        // front buffer and faults in its own Blt.
        if args.pAdapterFuncs.is_null()
            || args.Interface != 9
            || args.Version != THUFUR_D3D9_INTERFACE
        {
            return THUFUR_INVALIDARG;
        }
        let query = args
            .pAdapterCallbacks
            .as_ref()
            .and_then(|callbacks| callbacks.pfnQueryAdapterInfoCb);
        let info = match super::adapter_info(query, args.hAdapter) {
            Ok(info) => info,
            Err(error) => return error,
        };
        let adapter = Box::new(Adapter {
            runtime: args.hAdapter,
            info,
        });
        *args.pAdapterFuncs = D3DDDI_ADAPTERFUNCS {
            pfnGetCaps: Some(caps::query),
            pfnCreateDevice: Some(device::create),
            pfnCloseAdapter: Some(close_adapter),
        };
        args.DriverVersion = args.Version;
        args.hAdapter = Box::into_raw(adapter).cast();
    }
    THUFUR_OK
}
