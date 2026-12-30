use super::{device, raw::*};
use core::{mem::size_of, ptr};

/// # Safety
/// T is a zero-valid WDK POD capability structure. The runtime retains a
/// writable pData buffer with the supplied size for the complete query.
unsafe fn clear<T>(args: &D3D10_2DDIARG_GETCAPS) -> HRESULT {
    let output = args.pData.cast::<T>();
    if output.is_null() || !output.is_aligned() || (args.DataSize as usize) < size_of::<T>() {
        return THUFUR_INVALIDARG;
    }
    // SAFETY: The selected WDK POD fits the validated runtime-owned buffer.
    // Trailing buffer bytes belong to the caller.
    unsafe { ptr::write_bytes(output, 0, 1) };
    THUFUR_OK
}

pub(super) unsafe extern "system" fn query(
    adapter: D3D10DDI_HADAPTER,
    args: *const D3D10_2DDIARG_GETCAPS,
) -> HRESULT {
    // SAFETY: The runtime retains the query and its output. Every supported
    // selector below names the corresponding zero-valid WDK POD type.
    unsafe {
        let Some(args) = args.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        let Some(adapter) = adapter.pDrvPrivate.cast::<super::Adapter>().as_ref() else {
            return THUFUR_INVALIDARG;
        };
        match args.Type {
            D3D10_2DDICAPS_TYPE_D3D11DDICAPS_THREADING => clear::<THUFUR_UMD_THREADING_CAPS>(args),
            D3D10_2DDICAPS_TYPE_D3D11DDICAPS_SHADER => {
                let result = clear::<THUFUR_UMD_SHADER_CAPS>(args);
                if result == THUFUR_OK && adapter.fl11 {
                    (*args.pData.cast::<THUFUR_UMD_SHADER_CAPS>()).Caps = THUFUR_UMD_SHADER_COMPUTE;
                }
                result
            }
            D3D10_2DDICAPS_TYPE_D3D11DDICAPS_3DPIPELINESUPPORT => {
                let result = clear::<THUFUR_UMD_PIPELINE_CAPS>(args);
                if result == THUFUR_OK {
                    (*args.pData.cast::<THUFUR_UMD_PIPELINE_CAPS>()).Caps = THUFUR_UMD_PIPELINE_10_0
                        | if adapter.fl10_1 {
                            THUFUR_UMD_PIPELINE_10_1
                        } else {
                            0
                        }
                        | if adapter.fl11 {
                            THUFUR_UMD_PIPELINE_11_0 | THUFUR_UMD_PIPELINE_11_1
                        } else {
                            0
                        };
                }
                result
            }
            D3D10_2DDICAPS_TYPE_D3D11_1DDICAPS_D3D11_OPTIONS => {
                let result = clear::<THUFUR_UMD_OPTIONS>(args);
                if result == THUFUR_OK {
                    (*args.pData.cast::<THUFUR_UMD_OPTIONS>()).OutputMergerLogicOp = 1;
                }
                result
            }
            D3D10_2DDICAPS_TYPE_D3D11_1DDICAPS_SHADER_MIN_PRECISION_SUPPORT => {
                clear::<THUFUR_UMD_PRECISION>(args)
            }
            _ => THUFUR_NOTIMPL,
        }
    }
}

/// # Safety
/// The runtime retains one writable counter-info structure through this query.
pub(super) unsafe extern "system" fn counter_info(
    device: D3D10DDI_HDEVICE,
    output: *mut D3D10DDI_COUNTER_INFO,
) {
    // SAFETY: Zeroes explicitly report the absence of device-dependent counters,
    // including after device removal, without submitting or creating GPU state.
    unsafe {
        if output.is_null() || !output.is_aligned() {
            device::error(device, THUFUR_INVALIDARG);
        } else {
            ptr::write_bytes(output, 0, 1);
        }
    }
}

/// # Safety
/// The runtime retains one writable BOOL through this capability query.
pub(super) unsafe extern "system" fn direct_flip(
    device: D3D10DDI_HDEVICE,
    _application: D3D10DDI_HRESOURCE,
    _desktop: D3D10DDI_HRESOURCE,
    flags: UINT,
    supported: *mut BOOL,
) {
    // SAFETY: Direct Flip is not exposed. Declining it requires no resource
    // inspection, kernel callbacks or execution storage.
    unsafe {
        if supported.is_null()
            || !supported.is_aligned()
            || flags & !THUFUR_UMD_DIRECT_FLIP_FLAGS != 0
        {
            device::error(device, THUFUR_INVALIDARG);
        } else {
            supported.write(0);
        }
    }
}
