use super::super::raw::*;
use super::{View, device};
use crate::protocol::{
    clear::Rect,
    registers::{CLEAR_HEADER_WORDS, CLEAR_RECTS, CLEAR_VIEW},
};

unsafe fn clear_unordered(
    device: D3D10DDI_HDEVICE,
    handle: D3D11DDI_HUNORDEREDACCESSVIEW,
    values: *const u32,
    floating: bool,
) {
    // SAFETY: The runtime retains the view, resource and four input values;
    // only copied words and allocation references cross submission callbacks.
    unsafe {
        let result = (|| {
            let view = handle
                .pDrvPrivate
                .cast::<View>()
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            if values.is_null()
                || !values.is_aligned()
                || floating
                    && crate::protocol::allocation::resource::typed_uav_format(view.format)
                        .is_none_or(|f| f.shader_return() != 5)
            {
                return Err(THUFUR_INVALIDARG);
            }
            let color = values.cast::<[u32; 4]>().read();
            device::execute(device, |kernel, execution| {
                let resource = view.refresh(3, kernel, execution)?;
                execution.append_written(
                    kernel,
                    if floating { 1248 } else { 1247 },
                    &[view.id, color[0], color[1], color[2], color[3]],
                    &[resource.allocation],
                    resource.written_primary().as_slice(),
                )
            })
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn clear_unordered_uint(
    device: D3D10DDI_HDEVICE,
    view: D3D11DDI_HUNORDEREDACCESSVIEW,
    values: *const UINT,
) {
    // SAFETY: The callback borrows the runtime's view and four uint values.
    unsafe { clear_unordered(device, view, values, false) }
}

pub(in crate::bindings) unsafe extern "system" fn clear_unordered_float(
    device: D3D10DDI_HDEVICE,
    view: D3D11DDI_HUNORDEREDACCESSVIEW,
    values: *const FLOAT,
) {
    // SAFETY: Float and uint values share four-byte alignment and bit storage.
    unsafe { clear_unordered(device, view, values.cast(), true) }
}

pub(in crate::bindings) unsafe extern "system" fn clear_view(
    device: D3D10DDI_HDEVICE,
    kind: D3D11DDI_HANDLETYPE,
    handle: *mut core::ffi::c_void,
    color: *const FLOAT,
    rectangles: *const D3D10_DDI_RECT,
    count: UINT,
) {
    // SAFETY: The runtime retains the typed view, resource, four color values
    // and rectangle list. Only copied IDs/words cross submission callbacks.
    unsafe {
        let result = (|| {
            let kind = match kind {
                D3D11DDI_HANDLETYPE_D3D10DDI_HT_RENDERTARGETVIEW => 0,
                D3D11DDI_HANDLETYPE_D3D10DDI_HT_DEPTHSTENCILVIEW => 1,
                D3D11DDI_HANDLETYPE_D3D11DDI_HT_UNORDEREDACCESSVIEW => 3,
                _ => return Err(THUFUR_NOTIMPL),
            };
            let pointer = handle.cast::<View>();
            if pointer.is_null() || !pointer.is_aligned() || color.is_null() || !color.is_aligned()
            {
                return Err(THUFUR_INVALIDARG);
            }
            let view = &*pointer;
            let resource = (*view.resource).snapshot();
            if resource.mapped != 0 || kind == 1 && view.flags & 1 != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if resource.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D
                || kind == 1 && !matches!(view.format, 76 | 134)
                || kind == 3
                    && !matches!(view.format, 0 | 75)
                    && crate::protocol::allocation::resource::typed_uav_format(view.format)
                        .is_none()
            {
                return Err(THUFUR_NOTIMPL);
            }
            let buffer = resource.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER;
            let width = if buffer {
                if kind == 3 && view.format == 0 {
                    // Untyped ClearView rectangles count DWORDs, not structures.
                    view.mips[1]
                        .checked_mul(resource.metadata.surface.buffer_stride / 4)
                        .ok_or(THUFUR_INVALIDARG)?
                } else {
                    view.mips[1]
                }
            } else {
                (resource.metadata.surface.dimensions[0] >> view.mips[0]).max(1)
            };
            let height = if buffer {
                1
            } else {
                (resource.metadata.surface.dimensions[1] >> view.mips[0]).max(1)
            };
            let whole = rectangles.is_null() || count == 0;
            let input = if whole {
                &[][..]
            } else {
                if !rectangles.is_aligned()
                    || (count as usize)
                        .checked_mul(core::mem::size_of::<D3D10_DDI_RECT>())
                        .is_none_or(|bytes| bytes > isize::MAX as usize)
                {
                    return Err(THUFUR_INVALIDARG);
                }
                core::slice::from_raw_parts(rectangles, count as usize)
            };
            let clip = |r: &D3D10_DDI_RECT| {
                Rect::clipped([r.left, r.top, r.right, r.bottom], width, height)
            };
            if !whole && !input.iter().any(|r| clip(r).is_some()) {
                return Ok(());
            }
            let color = color.cast::<[f32; 4]>().read().map(f32::to_bits);
            device::execute(device, |kernel, execution| {
                let resource = view.refresh(kind, kernel, execution)?;
                let mut words = [0; CLEAR_HEADER_WORDS + CLEAR_RECTS * 4];
                words[0] = kind as u32 + 1;
                words[1] = view.id;
                words[2..6].copy_from_slice(&color);
                let mut rectangles = input.iter().filter_map(clip).peekable();
                loop {
                    let mut count = 0;
                    for rect in rectangles.by_ref().take(CLEAR_RECTS) {
                        let at = CLEAR_HEADER_WORDS + count * 4;
                        words[at..at + 4].copy_from_slice(&rect.words());
                        count += 1;
                    }
                    words[6] = count as u32;
                    execution.append_written(
                        kernel,
                        CLEAR_VIEW,
                        &words[..CLEAR_HEADER_WORDS + count * 4],
                        &[resource.allocation],
                        resource.written_primary().as_slice(),
                    )?;
                    if rectangles.peek().is_none() {
                        break;
                    }
                }
                Ok(())
            })
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}
