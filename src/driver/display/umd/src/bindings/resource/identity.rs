use super::super::raw::*;
use super::{Resource, Storage, allocation, device, metadata};

fn assign(storage: &Storage, identity: Resource) {
    storage.info.set(Resource {
        allocation: identity.allocation,
        metadata: identity.metadata,
        presentation_address: identity.presentation_address,
        presentation_writable: identity.presentation_writable,
        ..storage.snapshot()
    });
}

/// # Safety
/// Every handle names live resource storage on this retained device.
pub(in crate::bindings) unsafe fn rotate(
    device: D3D10DDI_HDEVICE,
    handles: &[DXGI_DDI_HRESOURCE],
) -> Result<(), HRESULT> {
    // SAFETY: All validation and fallible work precedes changing any identity or
    // edge. No runtime callback can observe a partially updated permutation.
    unsafe {
        type Member = (*const Storage, Resource);
        let mut resources: [Option<Member>; THUFUR_UMD_ROTATION_LIMIT as usize] =
            [None; THUFUR_UMD_ROTATION_LIMIT as usize];
        if handles.len() > resources.len() {
            return Err(THUFUR_INVALIDARG);
        }
        for (index, handle) in handles.iter().enumerate() {
            let pointer = Storage::pointer(*handle as *mut _)?.cast_const();
            if pointer.is_null() || !pointer.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let resource = (*pointer).snapshot();
            if resource.mapped != 0
                || resources[..index]
                    .iter()
                    .flatten()
                    .any(|(p, r)| *p == pointer || r.allocation == resource.allocation)
            {
                return Err(THUFUR_INVALIDARG);
            }
            // Swap-chain buffers are DEFAULT 2D resources, so none can acquire
            // rename versions or CPU map leases after joining the permutation.
            if resource.usage != 0
                || resource.dimension() != D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
            {
                return Err(THUFUR_NOTIMPL);
            }
            if let Some((_, first)) = resources[0] {
                let a = first.metadata.description;
                let b = resource.metadata.description;
                let x = first.metadata.surface;
                let y = resource.metadata.surface;
                // DXGI rotates scanout primaries with ordinary backbuffers.
                // Scanout roles and refresh rates travel with the allocation;
                // storage layout, bindings and map access must still match.
                if (
                    a.flags & !allocation::PRIMARY,
                    a.bytes,
                    a.width,
                    a.height,
                    a.format,
                    a.pitch,
                ) != (
                    b.flags & !allocation::PRIMARY,
                    b.bytes,
                    b.width,
                    b.height,
                    b.format,
                    b.pitch,
                ) || (
                    x.flags & !metadata::SCREEN_TARGET,
                    x.format,
                    x.levels,
                    x.dimensions,
                    x.layers,
                    x.pitch,
                ) != (
                    y.flags & !metadata::SCREEN_TARGET,
                    y.format,
                    y.levels,
                    y.dimensions,
                    y.layers,
                    y.pitch,
                ) || first.map_access != resource.map_access
                    || first.generate_mips != resource.generate_mips
                {
                    return Err(THUFUR_INVALIDARG);
                }
            }
            resources[index] = Some((pointer, resource));
        }
        if handles.len() < 2 {
            return Ok(());
        }
        device::execute(device, |kernel, _| {
            (*kernel.callbacks).pfnDeallocate2Cb.ok_or(THUFUR_NOTIMPL)?;
            for index in 0..handles.len() {
                let (destination, _) = resources[index].unwrap();
                let (_, identity) = resources[(index + 1) % handles.len()].unwrap();
                assign(&*destination, identity);
            }
            Ok(())
        })
    }
}
