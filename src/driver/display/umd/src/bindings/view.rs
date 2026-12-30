use super::{
    device,
    execution::{Execution, Kernel},
    format,
    raw::*,
    resource::{Resource, Storage},
};
use crate::protocol::allocation::resource as metadata;
use core::{cell::Cell, mem::size_of};
mod clear;
mod depth;
mod discard;
mod unordered;
pub(super) const UAV_SLOTS: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct UavSlots(pub [*const View; UAV_SLOTS]);

impl Default for UavSlots {
    fn default() -> Self {
        Self([core::ptr::null(); UAV_SLOTS])
    }
}
pub(super) use clear::{clear_unordered_float, clear_unordered_uint, clear_view};
pub(super) use depth::{clear_depth, create_depth, depth_size, destroy_depth};
pub(super) use discard::discard;
pub(super) use unordered::{
    copy_structure_count, create_unordered, destroy_unordered, set_compute_unordered,
    synchronize_unordered, unordered_size,
};

struct Range {
    dimension: D3D10DDIRESOURCE_TYPE,
    mips: [u32; 2],
    layers: [u32; 2],
}

pub(super) struct View {
    pub(super) id: u32,
    pub(super) resource: *const Storage,
    surface: Cell<u32>,
    format: u32,
    mips: [u32; 2],
    layers: [u32; 2],
    pub(super) flags: u32,
}
const DEFINE: [u32; 4] = [1187, 1189, 1185, 1245];
const DESTROY: [u32; 4] = [1188, 1190, 1186, 1246];
const WORDS: [usize; 4] = [7, 8, 8, 9];
const TABLE: [usize; 4] = [0, 1, 2, 11];
impl View {
    /// # Safety
    /// The runtime retains this view and its resource through the draw DDI.
    pub(super) unsafe fn pipeline_description(&self) -> [u32; 4] {
        // SAFETY: No callback runs while this retained metadata is borrowed.
        let resource = unsafe { (*self.resource).snapshot() };
        [
            self.format,
            resource.metadata.surface.format,
            resource.metadata.surface.samples,
            u32::from(resource.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER)
                | u32::from(self.layers[1] > 1) << 1
                | self.flags << 2,
        ]
    }

    fn words(&self, resource: Resource, kind: usize) -> [u32; 9] {
        if resource.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER {
            // Buffer descriptors use the same wire words for first/count.
            return [
                self.id,
                resource.metadata.id,
                self.format,
                1,
                self.mips[0],
                self.mips[1],
                if kind >= 2 { self.flags } else { 0 },
                0,
                0,
            ];
        }
        [
            self.id,
            resource.metadata.id,
            self.format,
            if kind >= 2 || resource.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D
            {
                resource.native_dimension()
            } else {
                3
            },
            self.mips[0],
            self.layers[0],
            if kind == 2 {
                self.mips[1]
            } else {
                self.layers[1]
            },
            if kind == 1 {
                self.flags
            } else if kind == 3 {
                0
            } else {
                self.layers[1]
            },
            0,
        ]
    }
    /// # Safety
    /// The runtime retains this typed view and resource through the GPU use.
    pub(super) unsafe fn refresh(
        &self,
        kind: usize,
        kernel: Kernel,
        execution: &mut Execution,
    ) -> Result<Resource, HRESULT> {
        // SAFETY: Recreate only this cotable entry. Bound native IDs remain
        // unchanged; earlier packets precede the ordered destroy/define pair.
        unsafe {
            let resource = (*self.resource).snapshot();
            if resource.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if self.surface.get() != resource.metadata.id {
                let words = self.words(resource, kind);
                execution.append_many(
                    kernel,
                    &[
                        (DESTROY[kind], &[self.id]),
                        (DEFINE[kind], &words[..WORDS[kind]]),
                    ],
                    &[resource.allocation],
                )?;
                self.surface.set(resource.metadata.id);
            }
            Ok(resource)
        }
    }
    /// # Safety
    /// The runtime retains this shader view and its resource through drawing.
    pub(super) unsafe fn refresh_shader(
        &self,
        kernel: Kernel,
        execution: &mut Execution,
    ) -> Result<Resource, HRESULT> {
        // SAFETY: This entry is a shader-resource cotable view.
        unsafe { self.refresh(2, kernel, execution) }
    }
}

/// # Safety
/// The runtime retains the resource and private storage for this validated view.
unsafe fn define(
    device: D3D10DDI_HDEVICE,
    storage: *mut View,
    pointer: *const Storage,
    format: DXGI_FORMAT,
    kind: usize,
    flags: u32,
    Range {
        dimension,
        mut mips,
        mut layers,
    }: Range,
) -> Result<(), HRESULT> {
    // SAFETY: Only copied metadata crosses allocation or native callbacks.
    unsafe {
        let resource = pointer
            .as_ref()
            .map(Storage::snapshot)
            .ok_or(THUFUR_INVALIDARG)?;
        if storage.is_null()
            || !storage.is_aligned()
            || dimension != resource.dimension()
                && !(dimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
                    && resource.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE)
        {
            return Err(THUFUR_INVALIDARG);
        }
        let buffer = dimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER;
        let format = if buffer
            && format == DXGI_FORMAT_DXGI_FORMAT_UNKNOWN
            && resource.metadata.surface.flags & metadata::STRUCTURED != 0
        {
            0
        } else {
            format::native(format)?
        };
        if buffer {
            if kind != 3 && flags & !1 != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if format == 0 && !matches!(flags, 0 | 2 | 4)
                || flags != 0
                    && format != 0
                    && (flags != 1
                        || format != 75
                        || resource.metadata.surface.flags & metadata::RAW_VIEWS == 0)
            {
                return Err(THUFUR_INVALIDARG);
            }
            let unit = if format == 0 {
                resource.metadata.surface.buffer_stride
            } else if format == 75
                && flags == 1
                && resource.metadata.surface.flags & metadata::RAW_VIEWS != 0
            {
                4
            } else {
                format::buffer_unit(format).ok_or(THUFUR_NOTIMPL)?
            };
            if unit == 0
                || kind == 3
                    && !matches!(format, 0 | 75)
                    && metadata::typed_uav_format(format).is_none()
            {
                return Err(THUFUR_NOTIMPL);
            }
            let elements = resource.metadata.surface.dimensions[0] / unit;
            if kind == 1 {
                return Err(THUFUR_NOTIMPL);
            }
            if mips[1] == 0 || mips[0] > elements || mips[1] > elements - mips[0] {
                return Err(THUFUR_INVALIDARG);
            }
            if mips[1]
                > if kind == 0 {
                    metadata::TEXTURE_DIMENSION
                } else {
                    metadata::BUFFER_ELEMENTS
                }
            {
                return Err(THUFUR_NOTIMPL);
            }
        }
        if kind == 3
            && (flags & !7 != 0
                || !buffer
                    && (flags != 0
                        || crate::protocol::allocation::resource::typed_uav_format(format)
                            .is_none()))
        {
            return Err(THUFUR_NOTIMPL);
        }
        if !buffer && kind == 2 && mips[1] == u32::MAX {
            mips[1] = resource.metadata.surface.levels.saturating_sub(mips[0]);
        }
        let volume_target =
            matches!(kind, 0 | 3) && dimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D;
        let total_layers = if volume_target {
            resource.metadata.surface.dimensions[2]
                .checked_shr(mips[0])
                .unwrap_or(0)
                .max(1)
        } else {
            resource.metadata.surface.layers.max(1)
        };
        if (kind >= 2 || volume_target) && layers[1] == u32::MAX {
            layers[1] = total_layers.saturating_sub(layers[0]);
        }
        if !buffer
            && (mips[0] >= resource.metadata.surface.levels
                || mips[1] == 0
                || mips[1] > resource.metadata.surface.levels - mips[0]
                || layers[0] >= total_layers
                || layers[1] == 0
                || layers[1] > total_layers - layers[0])
        {
            return Err(THUFUR_INVALIDARG);
        }
        let bind = match kind {
            0 => 24,
            1 => 25,
            3 => 33,
            _ => 23,
        };
        if !buffer
            && !(format::compatible(
                resource.metadata.surface.format,
                format,
                resource.metadata.surface.flags & (1 << 25) != 0,
            ) || kind == 3 && metadata::uav_cast(resource.metadata.surface.format, format))
            || resource.metadata.surface.flags & (1 << bind) == 0
            || format::depth(format) != (kind == 1)
        {
            return Err(THUFUR_NOTIMPL);
        }
        let view = device::execute(device, |kernel, execution| {
            let id = execution.object_id(device, kernel, TABLE[kind])?;
            let view = View {
                id,
                resource: pointer,
                surface: Cell::new(resource.metadata.id),
                format,
                mips,
                layers,
                flags,
            };
            let words = view.words(resource, kind);
            execution.append(
                kernel,
                DEFINE[kind],
                &words[..WORDS[kind]],
                &[resource.allocation],
            )?;
            execution.publish_object(TABLE[kind], id);
            Ok(view)
        })?;
        storage.write(view);
        Ok(())
    }
}

pub(super) extern "system" fn shader_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D11DDIARG_CREATESHADERRESOURCEVIEW,
) -> SIZE_T {
    size_of::<View>() as SIZE_T
}
pub(super) unsafe extern "system" fn create_shader(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11DDIARG_CREATESHADERRESOURCEVIEW,
    output: D3D10DDI_HSHADERRESOURCEVIEW,
    _runtime: D3D10DDI_HRTSHADERRESOURCEVIEW,
) {
    // SAFETY: Runtime-owned typed descriptors remain live through the define.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let mut flags = 0;
            let (mips, layers) = match args.ResourceDimension {
                D3D10DDIRESOURCE_TYPE_D3D11DDIRESOURCE_BUFFEREX => {
                    let view = args.__bindgen_anon_1.BufferEx;
                    flags = view.Flags;
                    (
                        [
                            view.__bindgen_anon_1.FirstElement,
                            view.__bindgen_anon_2.NumElements,
                        ],
                        [0, 1],
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER => {
                    let view = args.__bindgen_anon_1.Buffer;
                    (
                        [
                            view.__bindgen_anon_1.FirstElement,
                            view.__bindgen_anon_2.NumElements,
                        ],
                        [0, 1],
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE1D => {
                    let view = args.__bindgen_anon_1.Tex1D;
                    (
                        [view.MostDetailedMip, view.MipLevels],
                        [view.FirstArraySlice, view.ArraySize],
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D => {
                    let view = args.__bindgen_anon_1.Tex2D;
                    (
                        [view.MostDetailedMip, view.MipLevels],
                        [view.FirstArraySlice, view.ArraySize],
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D => {
                    let view = args.__bindgen_anon_1.Tex3D;
                    ([view.MostDetailedMip, view.MipLevels], [0, 1])
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE => {
                    let view = args.__bindgen_anon_1.TexCube;
                    if !view.First2DArrayFace.is_multiple_of(6) {
                        return Err(THUFUR_INVALIDARG);
                    }
                    let layers = if view.NumCubes == u32::MAX {
                        u32::MAX
                    } else {
                        view.NumCubes.checked_mul(6).ok_or(THUFUR_INVALIDARG)?
                    };
                    (
                        [view.MostDetailedMip, view.MipLevels],
                        [view.First2DArrayFace, layers],
                    )
                }
                _ => return Err(THUFUR_NOTIMPL),
            };
            define(
                device,
                output.pDrvPrivate.cast(),
                Storage::pointer(args.hDrvResource.pDrvPrivate)?,
                args.Format,
                2,
                flags,
                Range {
                    dimension: if args.ResourceDimension
                        == D3D10DDIRESOURCE_TYPE_D3D11DDIRESOURCE_BUFFEREX
                    {
                        D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER
                    } else {
                        args.ResourceDimension
                    },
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
pub(super) unsafe extern "system" fn destroy_shader(
    device: D3D10DDI_HDEVICE,
    view: D3D10DDI_HSHADERRESOURCEVIEW,
) {
    // SAFETY: This published view remains live for its one destruction call.
    unsafe {
        let id = (*view.pDrvPrivate.cast::<View>()).id;
        let result = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1186, &[id], &[])?;
            execution.release_object(2, id);
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn generate_mips(
    device: D3D10DDI_HDEVICE,
    handle: D3D10DDI_HSHADERRESOURCEVIEW,
) {
    // SAFETY: The runtime retains this typed view and its initialized resource.
    // Only validated native IDs and allocation handles cross submission.
    unsafe {
        let result = (|| {
            let pointer = handle.pDrvPrivate.cast::<View>();
            if pointer.is_null() || !pointer.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let view = &*pointer;
            let resource = (*view.resource).snapshot();
            if !resource.generate_mips || resource.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if format::integer(view.format) {
                return Err(THUFUR_NOTIMPL);
            }
            if view.mips[1] == 1 {
                return Ok(());
            }
            device::execute(device, |kernel, execution| {
                let resource = view.refresh_shader(kernel, execution)?;
                execution.append(kernel, 1181, &[view.id], &[resource.allocation])
            })
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

pub(super) extern "system" fn render_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D10DDIARG_CREATERENDERTARGETVIEW,
) -> SIZE_T {
    size_of::<View>() as SIZE_T
}

pub(super) unsafe extern "system" fn create_render(
    device: D3D10DDI_HDEVICE,
    args: *const D3D10DDIARG_CREATERENDERTARGETVIEW,
    output: D3D10DDI_HRENDERTARGETVIEW,
    _runtime: D3D10DDI_HRTRENDERTARGETVIEW,
) {
    // SAFETY: The runtime retains this description, resource and private view
    // storage. Views keep their resource alive through DestroyRenderTargetView.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let storage = output.pDrvPrivate.cast::<View>();
            let (mips, layers) = match args.ResourceDimension {
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER => {
                    let view = args.__bindgen_anon_1.Buffer;
                    (
                        [
                            view.__bindgen_anon_1.FirstElement,
                            view.__bindgen_anon_2.NumElements,
                        ],
                        [0, 1],
                    )
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE1D => {
                    let view = args.__bindgen_anon_1.Tex1D;
                    ([view.MipSlice, 1], [view.FirstArraySlice, view.ArraySize])
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D => {
                    let view = args.__bindgen_anon_1.Tex2D;
                    ([view.MipSlice, 1], [view.FirstArraySlice, view.ArraySize])
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D => {
                    let view = args.__bindgen_anon_1.Tex3D;
                    ([view.MipSlice, 1], [view.FirstW, view.WSize])
                }
                D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE => {
                    let view = args.__bindgen_anon_1.TexCube;
                    ([view.MipSlice, 1], [view.FirstArraySlice, view.ArraySize])
                }
                _ => return Err(THUFUR_NOTIMPL),
            };
            define(
                device,
                storage,
                Storage::pointer(args.hDrvResource.pDrvPrivate)?,
                args.Format,
                0,
                0,
                Range {
                    dimension: args.ResourceDimension,
                    mips,
                    layers,
                },
            )?;
            Ok(())
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn destroy_render(
    device: D3D10DDI_HDEVICE,
    view: D3D10DDI_HRENDERTARGETVIEW,
) {
    // SAFETY: This published view remains live for its one destruction call.
    unsafe {
        let id = (*view.pDrvPrivate.cast::<View>()).id;
        let result = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1188, &[id], &[])?;
            execution.release_object(0, id);
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn clear_render(
    device: D3D10DDI_HDEVICE,
    view: D3D10DDI_HRENDERTARGETVIEW,
    rgba: *mut FLOAT,
) {
    // SAFETY: The runtime retains this view, its resource and four clear values.
    // Only copied IDs and words cross runtime callbacks.
    unsafe {
        let result = (|| {
            let view = view
                .pDrvPrivate
                .cast::<View>()
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            let resource = (*view.resource).snapshot();
            if resource.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if rgba.is_null() || !rgba.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let color = rgba.cast::<[f32; 4]>().read();
            let words = [
                view.id,
                color[0].to_bits(),
                color[1].to_bits(),
                color[2].to_bits(),
                color[3].to_bits(),
            ];
            device::execute(device, |kernel, execution| {
                let resource = view.refresh(0, kernel, execution)?;
                execution.append_written(
                    kernel,
                    1176,
                    &words,
                    &[resource.allocation],
                    resource.written_primary().as_slice(),
                )
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
