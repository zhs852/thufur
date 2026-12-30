use super::super::{raw::*, resource::Storage};
use super::{View, device};

pub(in crate::bindings) unsafe extern "system" fn discard(
    device: D3D10DDI_HDEVICE,
    kind: D3D11DDI_HANDLETYPE,
    handle: *mut core::ffi::c_void,
    rectangles: *const D3D10_DDI_RECT,
    count: UINT,
) {
    // SAFETY: The runtime retains the initialized resource/view and optional
    // rectangle list. Validation copies metadata without entering the kernel.
    unsafe {
        let result = (|| {
            let resource = match kind {
                D3D11DDI_HANDLETYPE_D3D10DDI_HT_RESOURCE => {
                    let pointer = Storage::pointer(handle)?;
                    if pointer.is_null() || !pointer.is_aligned() {
                        return Err(THUFUR_INVALIDARG);
                    }
                    (*pointer).snapshot()
                }
                D3D11DDI_HANDLETYPE_D3D10DDI_HT_SHADERRESOURCEVIEW
                | D3D11DDI_HANDLETYPE_D3D10DDI_HT_RENDERTARGETVIEW
                | D3D11DDI_HANDLETYPE_D3D10DDI_HT_DEPTHSTENCILVIEW => {
                    let pointer = handle.cast::<View>();
                    if pointer.is_null() || !pointer.is_aligned() {
                        return Err(THUFUR_INVALIDARG);
                    }
                    (*(*pointer).resource).snapshot()
                }
                _ => return Err(THUFUR_NOTIMPL),
            };
            if !matches!(resource.usage, 0 | THUFUR_UMD_DYNAMIC) || resource.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if !rectangles.is_null() && count != 0 {
                if !rectangles.is_aligned()
                    || (count as usize)
                        .checked_mul(core::mem::size_of::<D3D10_DDI_RECT>())
                        .is_none_or(|bytes| bytes > isize::MAX as usize)
                {
                    return Err(THUFUR_INVALIDARG);
                }
                let rectangles = core::slice::from_raw_parts(rectangles, count as usize);
                if rectangles
                    .iter()
                    .any(|r| r.left > r.right || r.top > r.bottom)
                {
                    return Err(THUFUR_INVALIDARG);
                }
            }
            // D3D permits retaining discarded contents. Keep pending readers,
            // rename leases and native caches intact; subsequent writes already
            // preserve ordering without extra packets, allocations or waits.
            Ok(())
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}
