use super::{
    device,
    raw::*,
    resource::{Resource, Storage},
    view::View,
};

/// # Safety
/// The runtime retains initialized resource storage through this notification.
unsafe fn readable(handle: D3D10DDI_HRESOURCE) -> Result<Resource, HRESULT> {
    let storage = Storage::pointer(handle.pDrvPrivate)?;
    if storage.is_null() || !storage.is_aligned() {
        return Err(THUFUR_INVALIDARG);
    }
    // SAFETY: Checked private storage is retained by the runtime; copy its state.
    let resource = unsafe { (*storage).snapshot() };
    if resource.mapped != 0 {
        return Err(THUFUR_INVALIDARG);
    }
    Ok(resource)
}

pub(super) unsafe extern "system" fn resource(
    device: D3D10DDI_HDEVICE,
    resource: D3D10DDI_HRESOURCE,
) {
    // SAFETY: The runtime retains the device and buffer for its next input bind.
    unsafe {
        let result = readable(resource).and_then(|resource| {
            if resource.metadata.surface.format != 37 {
                return Err(THUFUR_INVALIDARG);
            }
            // SO and IA share native buffer storage. Native CPU consumers sync
            // pending SO writes at use, so this notification needs no CPU wait.
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn shader_view(
    device: D3D10DDI_HDEVICE,
    view: D3D10DDI_HSHADERRESOURCEVIEW,
    resource: D3D10DDI_HRESOURCE,
) {
    // SAFETY: The runtime retains both initialized handles until the next bind.
    unsafe {
        let result = (|| {
            readable(resource)?;
            let view = view.pDrvPrivate.cast::<View>();
            if view.is_null() || !view.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            if (*view).resource != Storage::pointer(resource.pDrvPrivate)?.cast_const() {
                return Err(THUFUR_INVALIDARG);
            }
            // Native target changes end earlier render passes before sampling.
            // Binding/drawing also refreshes renamed views; no packet is needed.
            Ok(())
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
