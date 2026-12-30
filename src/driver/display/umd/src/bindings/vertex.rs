use super::{
    device,
    execution::{Execution, Kernel},
    raw::*,
    resource::Storage,
};
use core::mem::size_of;
struct Layout {
    id: u32,
}
#[derive(Clone, Copy, Default)]
pub(super) struct Buffer {
    resource: *const Storage,
    native: u32,
    stride: u32,
    offset: u32,
}
#[derive(Clone, Copy, Default)]
pub(super) struct Index {
    resource: *const Storage,
    native: u32,
    format: u32,
    offset: u32,
}

pub(super) fn format(value: DXGI_FORMAT) -> Result<u32, HRESULT> {
    match value {
        // DX vertex declarations name these storage aliases explicitly.
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_FLOAT => Ok(123),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8A8_UNORM => Ok(141),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8X8_UNORM => Ok(142),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SNORM
        | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R11G11B10_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SNORM
        | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_SNORM
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R32_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R8G8_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8_SNORM
        | DXGI_FORMAT_DXGI_FORMAT_R8G8_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R16_FLOAT
        | DXGI_FORMAT_DXGI_FORMAT_R16_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R16_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R16_SNORM
        | DXGI_FORMAT_DXGI_FORMAT_R16_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R8_UNORM
        | DXGI_FORMAT_DXGI_FORMAT_R8_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R8_SNORM
        | DXGI_FORMAT_DXGI_FORMAT_R8_SINT => super::format::native(value),
        _ => Err(THUFUR_NOTIMPL),
    }
}
pub(super) extern "system" fn private_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D10DDIARG_CREATEELEMENTLAYOUT,
) -> SIZE_T {
    size_of::<Layout>() as SIZE_T
}
pub(super) unsafe extern "system" fn create(
    device: D3D10DDI_HDEVICE,
    args: *const D3D10DDIARG_CREATEELEMENTLAYOUT,
    output: D3D10DDI_HELEMENTLAYOUT,
    _runtime: D3D10DDI_HRTELEMENTLAYOUT,
) {
    // SAFETY: The runtime retains typed elements and private storage. Nothing
    // is published before the entire descriptor and native define are accepted.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let storage = output.pDrvPrivate.cast::<Layout>();
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            if args.NumElements == 0 {
                storage.write(Layout { id: u32::MAX });
                return Ok(());
            }
            if args.NumElements > 32 {
                return Err(THUFUR_NOTIMPL);
            }
            if args.pVertexElements.is_null() || !args.pVertexElements.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [0; 193];
            let mut registers = 0u32;
            for i in 0..args.NumElements as usize {
                let element = &*args.pVertexElements.add(i);
                if element.InputSlot >= 32
                    || element.InputRegister >= 32
                    || element.AlignedByteOffset > 2048
                    || !(0..=1).contains(&element.InputSlotClass)
                    || element.InputSlotClass == 0 && element.InstanceDataStepRate != 0
                {
                    return Err(THUFUR_NOTIMPL);
                }
                if registers & (1 << element.InputRegister) != 0 {
                    return Err(THUFUR_INVALIDARG);
                }
                registers |= 1 << element.InputRegister;
                words[1 + i * 6..][..6].copy_from_slice(&[
                    element.InputSlot,
                    element.AlignedByteOffset,
                    format(element.Format)?,
                    element.InputSlotClass as u32,
                    element.InstanceDataStepRate,
                    element.InputRegister,
                ]);
            }
            let id = device::execute(device, |kernel, execution| {
                let id = execution.object_id(device, kernel, 3)?;
                words[0] = id;
                execution.append(
                    kernel,
                    1191,
                    &words[..1 + args.NumElements as usize * 6],
                    &[],
                )?;
                execution.publish_object(3, id);
                Ok(id)
            })?;
            storage.write(Layout { id });
            Ok(())
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn destroy(
    device: D3D10DDI_HDEVICE,
    layout: D3D10DDI_HELEMENTLAYOUT,
) {
    // SAFETY: This initialized layout remains live through its destruction DDI.
    unsafe {
        let id = layout.pDrvPrivate.cast::<Layout>().read().id;
        if id == u32::MAX {
            return;
        }
        let result = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1192, &[id], &[])?;
            execution.release_object(3, id);
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn set_layout(
    device: D3D10DDI_HDEVICE,
    layout: D3D10DDI_HELEMENTLAYOUT,
) {
    // SAFETY: The runtime retains the optional layout for this binding call.
    unsafe {
        let id = layout
            .pDrvPrivate
            .cast::<Layout>()
            .as_ref()
            .map_or(u32::MAX, |l| l.id);
        if let Err(result) = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1157, &[id], &[])
        }) {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn buffers(
    device: D3D10DDI_HDEVICE,
    start: UINT,
    count: UINT,
    buffers: *const D3D10DDI_HRESOURCE,
    strides: *const UINT,
    offsets: *const UINT,
) {
    // SAFETY: The runtime retains all count entries through this DDI. Native
    // binding itself can realize buffers, so its packet also pins each input.
    unsafe {
        let result = (|| {
            if start > 32
                || count > 32 - start
                || count != 0
                    && (buffers.is_null()
                        || !buffers.is_aligned()
                        || strides.is_null()
                        || !strides.is_aligned()
                        || offsets.is_null()
                        || !offsets.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [0; 97];
            words[0] = start;
            let mut resources = [Buffer::default(); 32];
            let mut refs = [0; 32];
            let mut used = 0;
            for i in 0..count as usize {
                words[1 + i * 3] = u32::MAX;
                let pointer = Storage::pointer(buffers.add(i).read().pDrvPrivate)?;
                if let Some(buffer) = pointer.as_ref() {
                    let buffer = buffer.snapshot();
                    let stride = strides.add(i).read();
                    let offset = offsets.add(i).read();
                    if buffer.metadata.surface.format != 37
                        || buffer.metadata.surface.flags & (1 << 20) == 0
                        || stride > 2048
                        || u64::from(offset) > buffer.metadata.description.bytes
                    {
                        return Err(THUFUR_INVALIDARG);
                    }
                    words[1 + i * 3..][..3].copy_from_slice(&[buffer.metadata.id, stride, offset]);
                    resources[i] = Buffer {
                        resource: pointer,
                        native: buffer.metadata.id,
                        stride,
                        offset,
                    };
                    refs[used] = buffer.allocation;
                    used += 1;
                }
            }
            device::execute(device, |kernel, execution| {
                execution.append(
                    kernel,
                    1158,
                    &words[..1 + count as usize * 3],
                    &refs[..used],
                )?;
                execution.vertex_buffers[start as usize..(start + count) as usize]
                    .copy_from_slice(&resources[..count as usize]);
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn index(
    device: D3D10DDI_HDEVICE,
    buffer: D3D10DDI_HRESOURCE,
    format: DXGI_FORMAT,
    offset: UINT,
) {
    // SAFETY: The runtime retains the optional index buffer through binding.
    unsafe {
        let result = (|| {
            let pointer = Storage::pointer(buffer.pDrvPrivate)?;
            let mut words = [u32::MAX, 77, 0];
            let mut refs = [0];
            let mut binding = Index::default();
            let mut used = 0;
            if let Some(buffer) = pointer.as_ref() {
                let buffer = buffer.snapshot();
                let (format, bytes) = match format {
                    DXGI_FORMAT_DXGI_FORMAT_R32_UINT => (77, 4),
                    DXGI_FORMAT_DXGI_FORMAT_R16_UINT => (89, 2),
                    _ => return Err(THUFUR_NOTIMPL),
                };
                if buffer.metadata.surface.format != 37
                    || buffer.metadata.surface.flags & (1 << 21) == 0
                    || u64::from(offset) > buffer.metadata.description.bytes
                    || !offset.is_multiple_of(bytes)
                {
                    return Err(THUFUR_INVALIDARG);
                }
                words = [buffer.metadata.id, format, offset];
                refs[0] = buffer.allocation;
                used = 1;
                binding = Index {
                    resource: pointer,
                    native: buffer.metadata.id,
                    format,
                    offset,
                };
            }
            device::execute(device, |kernel, execution| {
                execution.append(kernel, 1159, &words, &refs[..used])?;
                execution.index = binding;
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

/// # Safety
/// Bound input resources remain retained by the runtime through this draw.
pub(super) unsafe fn synchronize(
    kernel: Kernel,
    execution: &mut Execution,
    refs: &mut [u32],
    used: &mut usize,
) -> Result<(), HRESULT> {
    // SAFETY: Copy bindings before callbacks, then publish each cached native
    // ID only after its replacement packet has been queued successfully.
    unsafe {
        for i in 0..32 {
            let mut binding = execution.vertex_buffers[i];
            if let Some(storage) = binding.resource.as_ref() {
                let resource = storage.snapshot();
                if resource.mapped != 0 {
                    return Err(THUFUR_INVALIDARG);
                }
                if binding.native != resource.metadata.id {
                    execution.append(
                        kernel,
                        1158,
                        &[
                            i as u32,
                            resource.metadata.id,
                            binding.stride,
                            binding.offset,
                        ],
                        &[resource.allocation],
                    )?;
                    binding.native = resource.metadata.id;
                    execution.vertex_buffers[i] = binding;
                }
                refs[*used] = resource.allocation;
                *used += 1;
            }
        }
        let mut binding = execution.index;
        if let Some(storage) = binding.resource.as_ref() {
            let resource = storage.snapshot();
            if resource.mapped != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            if binding.native != resource.metadata.id {
                execution.append(
                    kernel,
                    1159,
                    &[resource.metadata.id, binding.format, binding.offset],
                    &[resource.allocation],
                )?;
                binding.native = resource.metadata.id;
                execution.index = binding;
            }
            refs[*used] = resource.allocation;
            *used += 1;
        }
        Ok(())
    }
}

/// # Safety
/// The runtime retains the buffer bound in vertex slot zero.
pub(super) unsafe fn automatic(execution: &Execution) -> Result<(), HRESULT> {
    // SAFETY: A bound runtime resource remains initialized through drawing.
    unsafe {
        let binding = execution.vertex_buffers[0];
        let buffer = binding
            .resource
            .as_ref()
            .ok_or(THUFUR_INVALIDARG)?
            .snapshot();
        if binding.stride == 0 || buffer.metadata.surface.flags & (1 << 26) == 0 {
            return Err(THUFUR_INVALIDARG);
        }
        Ok(())
    }
}
