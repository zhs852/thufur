// Bindgen owns the generated SDK bitfield accessors; handwritten ABI code
// below retains the workspace unsafe-block documentation requirement.
mod raw {
    #![allow(
        non_camel_case_types,
        non_snake_case,
        non_upper_case_globals,
        dead_code,
        unused_imports,
        clippy::all,
        clippy::undocumented_unsafe_blocks
    )]
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
use raw::*;
mod caps;
mod compute;
#[cfg(target_pointer_width = "64")]
mod d3d12;
mod d3d9;
mod device;
mod draw;
mod dxgi;
mod execution;
mod format;
mod hazard;
mod query;
mod resource;
mod sampler;
mod shader;
mod stage;
mod state;
mod stream;
mod table;
mod vertex;
mod view;
struct Adapter {
    runtime: HANDLE,
    fl10_1: bool,
    fl11: bool,
    formats: [u8; crate::protocol::D3D12_FORMATS],
}

/// # Safety
/// `query` is the runtime's callback for its adapter `adapter`.
unsafe fn adapter_info(
    query: PFND3DDDI_QUERYADAPTERINFOCB,
    adapter: HANDLE,
) -> Result<crate::protocol::AdapterInfo, HRESULT> {
    let query = query.ok_or(THUFUR_INVALIDARG)?;
    let mut info = crate::protocol::AdapterInfo::default();
    // SAFETY: The caller vouches for the callback; the output is stack-owned.
    let result = unsafe {
        query(
            adapter,
            &D3DDDICB_QUERYADAPTERINFO {
                pPrivateDriverData: (&raw mut info).cast(),
                PrivateDriverDataSize: size_of_val(&info) as u32,
            },
        )
    };
    if result < 0 {
        return Err(result);
    }
    // Older hosts reported only the complete FL11 set. Otherwise the
    // driver's FL10.1 contract guaranteed four samples.
    let shift = crate::protocol::registers::FORMAT_SAMPLES_SHIFT;
    for (format, features) in info.d3d12_formats.iter_mut().enumerate() {
        let allowed = crate::protocol::allocation::resource::sample_counts(format as u32) as u8;
        let offered = match *features >> shift {
            0 if info.fl11_formats == 1 => allowed,
            0 => 4,
            counts => counts,
        };
        *features = (*features & ((1 << shift) - 1)) | ((allowed & offered) << shift);
    }
    Ok(info)
}

unsafe extern "system" fn close_adapter(adapter: D3D10DDI_HADAPTER) -> HRESULT {
    if adapter.pDrvPrivate.is_null() {
        return THUFUR_INVALIDARG;
    }
    // SAFETY: CloseAdapter returns the allocation published by OpenAdapter once.
    drop(unsafe { Box::from_raw(adapter.pDrvPrivate.cast::<Adapter>()) });
    THUFUR_OK
}
unsafe extern "system" fn versions(
    _adapter: D3D10DDI_HADAPTER,
    entries: *mut u32,
    supported: *mut u64,
) -> HRESULT {
    // SAFETY: The runtime supplies the in/out count and optional capacity.
    unsafe {
        if entries.is_null() {
            return THUFUR_INVALIDARG;
        }
        let capacity = *entries;
        *entries = 1;
        if !supported.is_null() {
            if capacity < 1 {
                return THUFUR_INVALIDARG;
            }
            *supported = THUFUR_DDI_SUPPORTED;
        }
    }
    THUFUR_OK
}

/// # Safety
/// The D3D runtime owns a writable D3D10DDIARG_OPENADAPTER and the v2 table
/// selected by this OpenAdapter10_2 entry point.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn OpenAdapter10_2(args: *mut D3D10DDIARG_OPENADAPTER) -> HRESULT {
    // SAFETY: Validated non-null OS-owned outputs use the generated WDK ABI.
    unsafe {
        if args.is_null() || (*args).__bindgen_anon_1.pAdapterFuncs_2.is_null() {
            return THUFUR_INVALIDARG;
        }
        let query = (*args)
            .pAdapterCallbacks
            .as_ref()
            .and_then(|callbacks| callbacks.pfnQueryAdapterInfoCb);
        let info = match adapter_info(query, (*args).hRTAdapter.handle) {
            Ok(info) => info,
            Err(error) => return error,
        };
        if info.device_fences > 1 || info.fl11_formats > 1 {
            return THUFUR_INVALIDARG;
        }
        // FL10.1 requires four samples for targets below 64 bits per pixel.
        let fl10_1 = info
            .d3d12_formats
            .iter()
            .enumerate()
            .all(|(index, &features)| {
                use crate::protocol::{allocation::resource, registers::FORMAT_SAMPLES_SHIFT};
                let format = index as u32;
                resource::sample_counts(format) == 0
                    || resource::texel_bytes(format).is_none_or(|bytes| bytes >= 8)
                    || (features >> FORMAT_SAMPLES_SHIFT) & 4 != 0
            });
        let adapter = Box::new(Adapter {
            runtime: (*args).hRTAdapter.handle,
            fl10_1,
            fl11: fl10_1 && info.device_fences == 1 && info.fl11_formats == 1,
            formats: info.d3d12_formats,
        });
        *(*args).__bindgen_anon_1.pAdapterFuncs_2 = D3D10_2DDI_ADAPTERFUNCS {
            pfnCalcPrivateDeviceSize: Some(device::private_size),
            pfnCreateDevice: Some(device::create),
            pfnCloseAdapter: Some(close_adapter),
            pfnGetSupportedVersions: Some(versions),
            pfnGetCaps: Some(caps::query),
        };
        (*args).hAdapter.pDrvPrivate = Box::into_raw(adapter).cast();
    }
    THUFUR_OK
}
