use super::*;
use core::ptr;

pub(in crate::bindings) extern "system" fn unordered_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D11DDIARG_CREATEUNORDEREDACCESSVIEW,
) -> SIZE_T {
    size_of::<View>() as SIZE_T
}

pub(in crate::bindings) unsafe extern "system" fn create_unordered(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11DDIARG_CREATEUNORDEREDACCESSVIEW,
    output: D3D11DDI_HUNORDEREDACCESSVIEW,
    _runtime: D3D11DDI_HRTUNORDEREDACCESSVIEW,
) {
    // SAFETY: Runtime-owned resource, descriptor and private output remain
    // live through the shared view's transactional publication.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let (mips, layers, flags) = match args.ResourceDimension {
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER => {
                    let view = args.__bindgen_anon_1.Buffer;
                    ([view.FirstElement, view.NumElements], [0, 1], view.Flags)
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE1D => {
                    let view = args.__bindgen_anon_1.Tex1D;
                    (
                        [view.MipSlice, 1],
                        [view.FirstArraySlice, view.ArraySize],
                        0,
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D => {
                    let view = args.__bindgen_anon_1.Tex2D;
                    (
                        [view.MipSlice, 1],
                        [view.FirstArraySlice, view.ArraySize],
                        0,
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D => {
                    let view = args.__bindgen_anon_1.Tex3D;
                    ([view.MipSlice, 1], [view.FirstW, view.WSize], 0)
                }
                _ => return Err(THUFUR_NOTIMPL),
            };
            define(
                device,
                output.pDrvPrivate.cast(),
                Storage::pointer(args.hDrvResource.pDrvPrivate)?,
                args.Format,
                3,
                flags,
                Range {
                    dimension: args.ResourceDimension,
                    mips,
                    layers,
                },
            )
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn destroy_unordered(
    device: D3D10DDI_HDEVICE,
    handle: D3D11DDI_HUNORDEREDACCESSVIEW,
) {
    // SAFETY: The runtime releases this published view once after unbinding.
    unsafe {
        let result = (|| {
            let view = handle
                .pDrvPrivate
                .cast::<View>()
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            device::execute(device, |kernel, execution| {
                execution.append(kernel, DESTROY[3], &[view.id], &[])?;
                execution.release_object(TABLE[3], view.id);
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn set_compute_unordered(
    device: D3D10DDI_HDEVICE,
    start: UINT,
    count: UINT,
    handles: *const D3D11DDI_HUNORDEREDACCESSVIEW,
    counts: *const UINT,
) {
    // SAFETY: The runtime retains each bound view and resource until unbound.
    unsafe {
        let result = (|| {
            if start > UAV_SLOTS as u32
                || count > UAV_SLOTS as u32 - start
                || count != 0 && (handles.is_null() || !handles.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [u32::MAX; 1 + UAV_SLOTS];
            let mut bindings = [ptr::null(); UAV_SLOTS];
            words[0] = start;
            for i in 0..count as usize {
                if let Some(view) = handles.add(i).read().pDrvPrivate.cast::<View>().as_ref() {
                    words[i + 1] = view.id;
                    bindings[i] = view as *const View;
                }
            }
            device::execute(device, |kernel, execution| {
                for pointer in &bindings[..count as usize] {
                    if let Some(view) = pointer.as_ref() {
                        view.refresh(3, kernel, execution)?;
                    }
                }
                if !counts.is_null() {
                    if !counts.is_aligned() {
                        return Err(THUFUR_INVALIDARG);
                    }
                    for (i, pointer) in bindings[..count as usize].iter().enumerate() {
                        if let Some(view) = pointer.as_ref() {
                            let value = counts.add(i).read();
                            if view.flags & 6 != 0 && value != u32::MAX {
                                execution.append(kernel, 1258, &[view.id, value], &[])?;
                            }
                        }
                    }
                }
                execution.append(kernel, 1268, &words[..1 + count as usize], &[])?;
                execution.compute_uavs.0[start as usize..(start + count) as usize]
                    .copy_from_slice(&bindings[..count as usize]);
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn copy_structure_count(
    device: D3D10DDI_HDEVICE,
    destination: D3D10DDI_HRESOURCE,
    offset: UINT,
    source: D3D11DDI_HUNORDEREDACCESSVIEW,
) {
    // SAFETY: The runtime retains the destination allocation and source view
    // while their GPU copy is encoded and referenced by this DMA submission.
    unsafe {
        let result = (|| {
            let storage = Storage::pointer(destination.pDrvPrivate)?;
            let target = storage.as_ref().ok_or(THUFUR_INVALIDARG)?.snapshot();
            let view = source
                .pDrvPrivate
                .cast::<View>()
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            if view.flags & 6 == 0
                || target.metadata.surface.format != 37
                || target.mapped != 0
                || target.usage == THUFUR_UMD_IMMUTABLE
                || offset & 3 != 0
                || u64::from(offset) + 4 > u64::from(target.metadata.surface.dimensions[0])
            {
                return Err(THUFUR_INVALIDARG);
            }
            device::execute(device, |kernel, execution| {
                let resource = view.refresh(3, kernel, execution)?;
                execution.append(
                    kernel,
                    1249,
                    &[view.id, target.metadata.id, offset],
                    &[resource.allocation, target.allocation],
                )
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

/// # Safety
/// The runtime retains bound UAVs. References has eight remaining entries.
pub(in crate::bindings) unsafe fn synchronize_unordered(
    kernel: Kernel,
    execution: &mut Execution,
    pixel: bool,
    references: &mut [u32],
    used: &mut usize,
) -> Result<(), HRESULT> {
    // SAFETY: Copy bound pointers before callbacks so no execution borrow
    // crosses allocation, residency or native view publication.
    unsafe {
        for pointer in if pixel {
            execution.pixel_uavs.0
        } else {
            execution.compute_uavs.0
        } {
            if let Some(view) = pointer.as_ref() {
                let resource = view.refresh(3, kernel, execution)?;
                references[*used] = resource.allocation;
                *used += 1;
            }
        }
    }
    Ok(())
}
