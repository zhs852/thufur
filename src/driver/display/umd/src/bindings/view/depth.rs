use super::super::raw::*;
use super::{Range, Storage, View, define, device};
use core::mem::size_of;

pub(in crate::bindings) extern "system" fn depth_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D11DDIARG_CREATEDEPTHSTENCILVIEW,
) -> SIZE_T {
    size_of::<View>() as SIZE_T
}
pub(in crate::bindings) unsafe extern "system" fn create_depth(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11DDIARG_CREATEDEPTHSTENCILVIEW,
    output: D3D10DDI_HDEPTHSTENCILVIEW,
    _runtime: D3D10DDI_HRTDEPTHSTENCILVIEW,
) {
    // SAFETY: Runtime-owned descriptions, resources and private view storage
    // remain live. Only a complete supported descriptor reaches native state.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let (mips, layers) = match args.ResourceDimension {
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE1D => {
                    let view = args.__bindgen_anon_1.Tex1D;
                    ([view.MipSlice, 1], [view.FirstArraySlice, view.ArraySize])
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D => {
                    let view = args.__bindgen_anon_1.Tex2D;
                    ([view.MipSlice, 1], [view.FirstArraySlice, view.ArraySize])
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE => {
                    let view = args.__bindgen_anon_1.TexCube;
                    ([view.MipSlice, 1], [view.FirstArraySlice, view.ArraySize])
                }
                _ => return Err(THUFUR_NOTIMPL),
            };
            if args.Flags & !3 != 0 {
                return Err(THUFUR_NOTIMPL);
            }
            define(
                device,
                output.pDrvPrivate.cast(),
                Storage::pointer(args.hDrvResource.pDrvPrivate)?,
                args.Format,
                1,
                args.Flags,
                Range {
                    dimension: args.ResourceDimension,
                    mips,
                    layers,
                },
            )
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}
pub(in crate::bindings) unsafe extern "system" fn destroy_depth(
    device: D3D10DDI_HDEVICE,
    view: D3D10DDI_HDEPTHSTENCILVIEW,
) {
    // SAFETY: This initialized view remains owned through its destruction DDI.
    unsafe {
        let id = (*view.pDrvPrivate.cast::<View>()).id;
        if let Err(error) = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1190, &[id], &[])?;
            execution.release_object(1, id);
            Ok(())
        }) {
            device::error(device, error);
        }
    }
}
pub(in crate::bindings) unsafe extern "system" fn clear_depth(
    device: D3D10DDI_HDEVICE,
    view: D3D10DDI_HDEPTHSTENCILVIEW,
    flags: UINT,
    depth: FLOAT,
    stencil: UINT8,
) {
    // SAFETY: Copied view/resource state and native words cross the callbacks;
    // read-only aspects and CPU-mapped resources are rejected before admission.
    unsafe {
        let result = (|| {
            let view = view
                .pDrvPrivate
                .cast::<View>()
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            let resource = (*view.resource).snapshot();
            if flags & !3 != 0 || (flags & 1 != 0 && !depth.is_finite()) || resource.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            let flags = flags & if matches!(view.format, 61 | 80) { 3 } else { 1 };
            if flags & view.flags != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if flags == 0 {
                return Ok(());
            }
            device::execute(device, |kernel, execution| {
                let resource = view.refresh(1, kernel, execution)?;
                execution.append(
                    kernel,
                    1177,
                    &[
                        flags << 1 | u32::from(stencil) << 16,
                        view.id,
                        depth.clamp(0.0, 1.0).to_bits(),
                    ],
                    &[resource.allocation],
                )
            })
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}
