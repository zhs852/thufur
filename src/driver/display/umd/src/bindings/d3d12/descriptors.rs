//! Descriptors are 32 guest bytes. Shader-visible heaps are allocations the GPU
//! reads in place; other heaps are CPU memory the guest copies from. Views and
//! samplers intern to table indices, so a descriptor write sends nothing new.
use super::super::{format, raw::*};
use super::device::{DSV, Device, Image, RTV, Target, device};
use super::resource::Resource;
use crate::protocol::dx12::{DESCRIPTOR_BYTES, Descriptor, UAV_MAPPING, descriptor, view_class};
use crate::protocol::registers::{D3D12_ARRAY_VIEWS, D3D12_VIEW_ACCESS};

pub(super) struct DescriptorHeap {
    cpu: *mut u8,
    va: u64,
    bytes: u64,
    /// CPU-only descriptors live here.
    host: Vec<u8>,
    allocation: D3DKMT_HANDLE,
    samplers: bool,
}

/// DXGI's plain unsigned and signed integer view formats.
fn returns_of(format: DXGI_FORMAT) -> u32 {
    match format {
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_X32_TYPELESS_G8X24_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R32_UINT
        | DXGI_FORMAT_DXGI_FORMAT_X24_TYPELESS_G8_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R16_UINT
        | DXGI_FORMAT_DXGI_FORMAT_R8_UINT => 1,
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32B32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R32G32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R16G16_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R32_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R8G8_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R16_SINT
        | DXGI_FORMAT_DXGI_FORMAT_R8_SINT => 2,
        _ => 0,
    }
}

/// Whether a view reads a surface's stencil plane.
fn stencil_plane(format: DXGI_FORMAT) -> u32 {
    u32::from(matches!(
        format,
        DXGI_FORMAT_DXGI_FORMAT_X32_TYPELESS_G8X24_UINT
            | DXGI_FORMAT_DXGI_FORMAT_X24_TYPELESS_G8_UINT
    ))
}

fn shape_of(r: &Resource, layers: u32) -> u32 {
    match (r.samples > 1, layers == 1) {
        (false, true) => view_class::SINGLE,
        (true, true) => view_class::MULTISAMPLE_SINGLE,
        (false, false) => view_class::ARRAY,
        (true, false) => view_class::MULTISAMPLE_ARRAY,
    }
}

unsafe fn write(destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE, record: Descriptor) {
    // SAFETY: The caller passes a descriptor of 32 bytes in a live heap.
    unsafe { (destination.ptr as *mut Descriptor).write_unaligned(record) };
}

pub(super) extern "system" fn calc_size(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_DESCRIPTOR_HEAP_0001,
) -> u64 {
    size_of::<DescriptorHeap>() as u64
}

pub(super) unsafe extern "system" fn create(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_DESCRIPTOR_HEAP_0001,
    heap: D3D12DDI_HDESCRIPTORHEAP,
) -> HRESULT {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and private storage.
    unsafe {
        let args = &*args;
        let bytes = u64::from(args.NumDescriptors) * u64::from(DESCRIPTOR_BYTES);
        let visible = args.Flags
            & D3D12DDI_DESCRIPTOR_HEAP_FLAGS_D3D12DDI_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
            != 0;
        let mut out = DescriptorHeap {
            cpu: core::ptr::null_mut(),
            va: 0,
            bytes,
            host: Vec::new(),
            allocation: 0,
            samplers: args.Type
                == D3D12DDI_DESCRIPTOR_HEAP_TYPE_D3D12DDI_DESCRIPTOR_HEAP_TYPE_SAMPLER,
        };
        if visible {
            match visible_heap(d, bytes) {
                Ok((allocation, va, cpu)) => {
                    (out.allocation, out.va, out.cpu) = (allocation, va, cpu)
                }
                Err(error) => return error,
            }
        } else {
            out.host = vec![0; bytes as usize];
            out.cpu = out.host.as_mut_ptr();
        }
        heap.pDrvPrivate.cast::<DescriptorHeap>().write(out);
    }
    THUFUR_OK
}

unsafe fn visible_heap(d: &Device, bytes: u64) -> Result<(u32, u64, *mut u8), HRESULT> {
    // SAFETY: The runtime retains the device; the allocation is owned here.
    unsafe {
        let kernel = d.services();
        let allocation = kernel.allocate(bytes, core::ptr::null_mut())?;
        let paging = kernel.resident(&[allocation], false)?;
        let (va, mapped) = kernel.map_in_window(allocation, bytes, d.window_bits)?;
        let fence = paging.max(mapped);
        if fence != 0 {
            kernel.wait_cpu(d.paging_fence, fence)?;
        }
        Ok((allocation, va, kernel.lock(allocation)?))
    }
}

pub(super) unsafe extern "system" fn destroy(
    hdevice: D3D12DDI_HDEVICE,
    heap: D3D12DDI_HDESCRIPTORHEAP,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime destroys each heap once, after its GPU work.
    unsafe {
        let heap = heap.pDrvPrivate.cast::<DescriptorHeap>();
        if (*heap).allocation != 0 {
            let kernel = d.services();
            let bytes = (*heap)
                .bytes
                .next_multiple_of(crate::protocol::registers::PAGE_BYTES);
            let _ = kernel.free_address((*heap).va, bytes);
            let _ = kernel.free_allocation((*heap).allocation, true);
        }
        core::ptr::drop_in_place(heap);
    }
}

pub(super) extern "system" fn increment(
    _device: D3D12DDI_HDEVICE,
    _kind: D3D12DDI_DESCRIPTOR_HEAP_TYPE,
) -> u32 {
    DESCRIPTOR_BYTES
}

pub(super) unsafe extern "system" fn cpu_start(
    _device: D3D12DDI_HDEVICE,
    heap: D3D12DDI_HDESCRIPTORHEAP,
) -> D3D12DDI_CPU_DESCRIPTOR_HANDLE {
    D3D12DDI_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: The runtime retains the heap.
        ptr: unsafe { (*heap.pDrvPrivate.cast::<DescriptorHeap>()).cpu as u64 },
    }
}

pub(super) unsafe extern "system" fn gpu_start(
    _device: D3D12DDI_HDEVICE,
    heap: D3D12DDI_HDESCRIPTORHEAP,
) -> D3D12DDI_GPU_DESCRIPTOR_HANDLE {
    D3D12DDI_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: The runtime retains the heap.
        ptr: unsafe { (*heap.pDrvPrivate.cast::<DescriptorHeap>()).va },
    }
}

/// A shader-visible heap's VA, and whether it holds samplers.
pub(super) fn visible_heap_of(heap: D3D12DDI_HDESCRIPTORHEAP) -> (u64, bool) {
    // SAFETY: The runtime retains the heap.
    unsafe {
        let heap = &*heap.pDrvPrivate.cast::<DescriptorHeap>();
        (heap.va, heap.samplers)
    }
}

/// The allocation behind a descriptor heap, if the GPU reads it.
pub(super) unsafe fn allocation_of(heap: *mut core::ffi::c_void) -> Option<D3DKMT_HANDLE> {
    // SAFETY: The runtime retains the heap it names.
    let heap = unsafe { heap.cast::<DescriptorHeap>().as_ref()? };
    (heap.allocation != 0).then_some(heap.allocation)
}

/// The DX object a render target or depth descriptor holds.
pub(super) unsafe fn target_id(view: D3D12DDI_CPU_DESCRIPTOR_HANDLE) -> u32 {
    // SAFETY: The caller passes a descriptor the runtime validated.
    unsafe { (view.ptr as *const u32).read() }
}

pub(super) unsafe extern "system" fn create_rtv(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_RENDER_TARGET_VIEW_0002,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the descriptor's memory.
    unsafe {
        let args = &*args;
        let Some(r) = args.hDrvResource.pDrvPrivate.cast::<Resource>().as_ref() else {
            (destination.ptr as *mut u32).write(u32::MAX);
            return;
        };
        let Ok(native) = format::native(args.Format) else {
            d.fail(THUFUR_INVALIDARG);
            return;
        };
        let t = &args.__bindgen_anon_1.Tex2D;
        let dimension = if r.kind == 4 { 4 } else { 3 };
        let (first, count) =
            if args.ResourceDimension == D3D12DDI_RESOURCE_DIMENSION_D3D12DDI_RD_TEXTURE3D {
                let v = &args.__bindgen_anon_1.Tex3D;
                (v.FirstW, v.WSize)
            } else {
                (t.FirstArraySlice, t.ArraySize)
            };
        let count = count.max(1);
        let Ok(mut definitions) = d.definitions.lock() else {
            return;
        };
        let id = definitions.target(
            Target {
                surface: r.surface,
                words: [native, dimension, t.MipSlice, first, count],
                kind: RTV as u32,
            },
            &[r.surface, native, dimension, t.MipSlice, first, count],
        );
        (destination.ptr as *mut u32).write(id);
    }
}

pub(super) unsafe extern "system" fn create_dsv(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_DEPTH_STENCIL_VIEW,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the descriptor's memory.
    unsafe {
        let args = &*args;
        let Some(r) = args.hDrvResource.pDrvPrivate.cast::<Resource>().as_ref() else {
            (destination.ptr as *mut u32).write(u32::MAX);
            return;
        };
        let Ok(native) = format::native(args.Format) else {
            d.fail(THUFUR_INVALIDARG);
            return;
        };
        let t = &args.__bindgen_anon_1.Tex2D;
        let count = t.ArraySize.max(1);
        let flags = args.Flags as u32;
        let Ok(mut definitions) = d.definitions.lock() else {
            return;
        };
        let id = definitions.target(
            Target {
                surface: r.surface,
                words: [
                    native | flags << 24,
                    t.MipSlice,
                    t.FirstArraySlice,
                    count,
                    0,
                ],
                kind: DSV as u32,
            },
            &[
                r.surface,
                native,
                3,
                t.MipSlice,
                t.FirstArraySlice,
                count,
                flags,
            ],
        );
        (destination.ptr as *mut u32).write(id);
    }
}

/// How a shader decodes elements of a format.
fn typed_layout(dxgi: DXGI_FORMAT) -> Option<u32> {
    use crate::protocol::dx12::typed::*;
    Some(match dxgi {
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_FLOAT => layout(FLOAT, 4, 4),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_UINT => layout(UINT, 4, 4),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_SINT => layout(SINT, 4, 4),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_FLOAT => layout(FLOAT, 4, 3),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_UINT => layout(UINT, 4, 3),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_SINT => layout(SINT, 4, 3),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_FLOAT => layout(FLOAT, 2, 4),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UNORM => layout(UNORM, 2, 4),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SNORM => layout(SNORM, 2, 4),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT => layout(UINT, 2, 4),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SINT => layout(SINT, 2, 4),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_FLOAT => layout(FLOAT, 4, 2),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_UINT => layout(UINT, 4, 2),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_SINT => layout(SINT, 4, 2),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UNORM => layout(UNORM, 1, 4),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SNORM => layout(SNORM, 1, 4),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UINT => layout(UINT, 1, 4),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SINT => layout(SINT, 1, 4),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_FLOAT => layout(FLOAT, 2, 2),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_UNORM => layout(UNORM, 2, 2),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_SNORM => layout(SNORM, 2, 2),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_UINT => layout(UINT, 2, 2),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_SINT => layout(SINT, 2, 2),
        DXGI_FORMAT_DXGI_FORMAT_R32_FLOAT => layout(FLOAT, 4, 1),
        DXGI_FORMAT_DXGI_FORMAT_R32_UINT => layout(UINT, 4, 1),
        DXGI_FORMAT_DXGI_FORMAT_R32_SINT => layout(SINT, 4, 1),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_UNORM => layout(UNORM, 1, 2),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_SNORM => layout(SNORM, 1, 2),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_UINT => layout(UINT, 1, 2),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_SINT => layout(SINT, 1, 2),
        DXGI_FORMAT_DXGI_FORMAT_R16_FLOAT => layout(FLOAT, 2, 1),
        DXGI_FORMAT_DXGI_FORMAT_R16_UNORM => layout(UNORM, 2, 1),
        DXGI_FORMAT_DXGI_FORMAT_R16_SNORM => layout(SNORM, 2, 1),
        DXGI_FORMAT_DXGI_FORMAT_R16_UINT => layout(UINT, 2, 1),
        DXGI_FORMAT_DXGI_FORMAT_R16_SINT => layout(SINT, 2, 1),
        DXGI_FORMAT_DXGI_FORMAT_R8_UNORM => layout(UNORM, 1, 1),
        DXGI_FORMAT_DXGI_FORMAT_R8_SNORM => layout(SNORM, 1, 1),
        DXGI_FORMAT_DXGI_FORMAT_R8_UINT => layout(UINT, 1, 1),
        DXGI_FORMAT_DXGI_FORMAT_R8_SINT => layout(SINT, 1, 1),
        DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UNORM => layout(R10G10B10A2_UNORM, 4, 1),
        DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UINT => layout(R10G10B10A2_UINT, 4, 1),
        DXGI_FORMAT_DXGI_FORMAT_R11G11B10_FLOAT => layout(R11G11B10_FLOAT, 4, 1),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8A8_UNORM => layout(B8G8R8A8_UNORM, 4, 1),
        _ => return None,
    })
}

/// A typed buffer view's descriptor, whose elements a shader decodes itself.
fn typed_view(
    r: &Resource,
    dxgi: DXGI_FORMAT,
    first: u64,
    elements: u32,
) -> Result<Descriptor, HRESULT> {
    let layout = typed_layout(dxgi).ok_or(THUFUR_INVALIDARG)?;
    let unit = format::block_bytes(dxgi).ok_or(THUFUR_INVALIDARG)?;
    Ok(Descriptor {
        kind: descriptor::SRV_TYPED,
        view: layout,
        bytes: elements * unit,
        stride: unit,
        va: r.va + first * u64::from(unit),
        counter: 0,
    })
}

/// A clear's element for a typed buffer: raw values, or floats the format
/// converts, as little-endian words.
pub(super) fn typed_texel(shape: u32, values: [u32; 4], floating: bool) -> [u32; 4] {
    use crate::protocol::dx12::typed::*;
    let (encoding, bytes, count) = (shape & 255, shape >> 8 & 255, shape >> 16);
    let float = |i: usize| f32::from_bits(values[i]);
    let unorm =
        |i: usize, bits: u32| (float(i).clamp(0.0, 1.0) * ((1u32 << bits) - 1) as f32 + 0.5) as u32;
    let raw = |i: usize, bits: u32, value: u32| {
        let value = if floating { value } else { values[i] };
        value & (u32::MAX >> (32 - bits))
    };
    let whole = match encoding {
        R10G10B10A2_UNORM | R10G10B10A2_UINT => Some(
            (0..3).fold(0, |word, i| {
                let value = if encoding == R10G10B10A2_UNORM {
                    unorm(i, 10)
                } else {
                    float(i) as u32
                };
                word | raw(i, 10, value) << (i * 10)
            }) | raw(
                3,
                2,
                if encoding == R10G10B10A2_UNORM {
                    unorm(3, 2)
                } else {
                    float(3) as u32
                },
            ) << 30,
        ),
        R11G11B10_FLOAT => {
            let packed = |i: usize, shift: u32| half(float(i).max(0.0)) >> shift;
            Some(
                raw(0, 11, packed(0, 4))
                    | raw(1, 11, packed(1, 4)) << 11
                    | raw(2, 10, packed(2, 5)) << 22,
            )
        }
        B8G8R8A8_UNORM => {
            let channel = |i: usize| raw(i, 8, unorm(i, 8));
            Some(channel(2) | channel(1) << 8 | channel(0) << 16 | channel(3) << 24)
        }
        _ => None,
    };
    if let Some(word) = whole {
        return [word, 0, 0, 0];
    }
    let mut out = [0u8; 16];
    let bits = bytes * 8;
    for (i, &value) in values.iter().enumerate().take(count as usize) {
        let converted = match encoding {
            FLOAT if bytes == 2 => half(float(i)),
            FLOAT => value,
            UNORM => unorm(i, bits),
            SNORM => {
                let scale = ((1u32 << (bits - 1)) - 1) as f32;
                (float(i).clamp(-1.0, 1.0) * scale).round() as i32 as u32
            }
            SINT => float(i) as i32 as u32,
            _ => float(i) as u32,
        };
        let value = raw(i, bits, converted);
        let at = i * bytes as usize;
        out[at..at + bytes as usize].copy_from_slice(&value.to_le_bytes()[..bytes as usize]);
    }
    let word = |at: usize| u32::from_le_bytes([out[at], out[at + 1], out[at + 2], out[at + 3]]);
    [word(0), word(4), word(8), word(12)]
}

fn half(value: f32) -> u32 {
    let bits = value.to_bits();
    let sign = bits >> 16 & 0x8000;
    let exponent = (bits >> 23 & 255) as i32 - 127 + 15;
    let mantissa = bits >> 13 & 0x3ff;
    sign | match exponent {
        ..=0 => 0,
        31.. if value.is_nan() => 0x7e00,
        31.. => 0x7c00,
        _ => (exponent as u32) << 10 | mantissa,
    }
}

/// D3D12's default component mapping, which a UAV always reads and writes.
const IDENTITY_MAPPING: u32 = 0x1688;

/// A view's mapping over A4B4G4R4, placed as B4G4R4A4: copies turn its texels
/// as they turn that format's, so red lands where alpha reads, then green,
/// blue and alpha where red, green and blue read.
fn a4b4g4r4(mapping: u32) -> u32 {
    const STORED: [u32; 4] = [3, 0, 1, 2];
    (0..4).fold(mapping & !0xfff, |composed, i| {
        let source = mapping >> (3 * i) & 7;
        let source = STORED.get(source as usize).copied().unwrap_or(source);
        composed | source << (3 * i)
    })
}

/// How a shader reaches a texture view.
enum Access {
    /// Through its component mapping.
    Read(u32),
    /// As a UAV, over a volume's W slice count, whose first W slice is the
    /// range's first layer.
    Write(u32),
}

/// A texture view's descriptor, its table entries defined if they are new.
fn image_record(
    d: &Device,
    r: &Resource,
    format: DXGI_FORMAT,
    range: [u32; 4],
    shape: u32,
    access: Access,
) -> Result<Descriptor, HRESULT> {
    let (image, window, mapping) = match access {
        Access::Read(mapping) if format == DXGI_FORMAT_DXGI_FORMAT_A4B4G4R4_UNORM => {
            (descriptor::SRV_IMAGE, 0, a4b4g4r4(mapping))
        }
        Access::Read(mapping) => (descriptor::SRV_IMAGE, 0, mapping),
        Access::Write(window) => (descriptor::UAV_IMAGE, window, IDENTITY_MAPPING),
    };
    let [first_mip, mips, first_layer, layers] = range;
    let mut definitions = d.definitions.lock().map_err(|_| THUFUR_FAIL)?;
    // Backends without cube views project the direction into a face array.
    let shape = if shape == view_class::CUBE_ARRAY && definitions.features & D3D12_ARRAY_VIEWS == 0
    {
        view_class::ARRAY
    } else {
        shape
    };
    let mapping = if image == descriptor::UAV_IMAGE && definitions.features & D3D12_VIEW_ACCESS != 0
    {
        UAV_MAPPING
    } else {
        mapping
    };
    let mut define = |format| {
        let native = format::native(format)?;
        definitions
            .image(Image {
                surface: r.surface,
                words: [
                    native,
                    shape,
                    first_mip,
                    mips,
                    first_layer,
                    layers,
                    stencil_plane(format),
                    window,
                    mapping,
                ],
            })
            .ok_or(THUFUR_OUTOFMEMORY)
    };
    let view = define(format)?;
    // A UAV the host cannot read in place also gets an integer view of the
    // same texels, which a shader that loads from it decodes with the layout.
    let integer = super::device::packed(d, format).filter(|_| image == descriptor::UAV_IMAGE);
    let (bytes, stride) = match integer {
        Some(integer) => (
            define(integer)?,
            typed_layout(format).ok_or(THUFUR_INVALIDARG)?,
        ),
        None => (0, 0),
    };
    let class = shape | returns_of(format) << view_class::RETURNS_SHIFT;
    Ok(Descriptor {
        kind: image | class << descriptor::CLASS_SHIFT,
        view,
        bytes,
        stride,
        ..Descriptor::default()
    })
}

pub(super) unsafe extern "system" fn create_srv(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_SHADER_RESOURCE_VIEW_0002,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the descriptor's memory.
    unsafe {
        let args = &*args;
        let Some(r) = args.hDrvResource.pDrvPrivate.cast::<Resource>().as_ref() else {
            write(destination, Descriptor::default());
            return;
        };
        let u = &args.__bindgen_anon_1;
        let record = match args.ResourceDimension {
            D3D12DDI_RESOURCE_DIMENSION_D3D12DDI_RD_BUFFER => {
                let b = &u.Buffer;
                let raw = b.Flags & D3D12DDI_BUFFER_SRV_FLAGS_D3D12DDI_BUFFER_SRV_FLAG_RAW != 0;
                if raw || b.StructureByteStride != 0 {
                    let stride = if raw { 4 } else { b.StructureByteStride };
                    Ok(Descriptor {
                        kind: if raw {
                            descriptor::SRV_RAW
                        } else {
                            descriptor::SRV_STRUCTURED
                        },
                        bytes: b.NumElements * stride,
                        stride,
                        va: r.va + b.FirstElement * u64::from(stride),
                        ..Descriptor::default()
                    })
                } else {
                    typed_view(r, args.Format, b.FirstElement, b.NumElements)
                }
            }
            D3D12DDI_RESOURCE_DIMENSION_D3D12DDI_RD_TEXTURE3D => {
                let v = &u.Tex3D;
                image_record(
                    d,
                    r,
                    args.Format,
                    [v.MostDetailedMip, v.MipLevels, 0, 1],
                    view_class::VOLUME,
                    Access::Read(args.Shader4ComponentMapping),
                )
            }
            D3D12DDI_RESOURCE_DIMENSION_D3D12DDI_RD_TEXTURECUBE => {
                let c = &u.TexCube;
                image_record(
                    d,
                    r,
                    args.Format,
                    [
                        c.MostDetailedMip,
                        c.MipLevels,
                        c.First2DArrayFace,
                        6 * c.NumCubes.max(1),
                    ],
                    view_class::CUBE_ARRAY,
                    Access::Read(args.Shader4ComponentMapping),
                )
            }
            _ => {
                let t = &u.Tex2D;
                image_record(
                    d,
                    r,
                    args.Format,
                    [
                        t.MostDetailedMip,
                        t.MipLevels,
                        t.FirstArraySlice,
                        t.ArraySize.max(1),
                    ],
                    shape_of(r, t.ArraySize.max(1)),
                    Access::Read(args.Shader4ComponentMapping),
                )
            }
        };
        match record {
            Ok(record) => write(destination, record),
            Err(error) => d.fail(error),
        }
    }
}

pub(super) unsafe extern "system" fn create_cbv(
    _device: D3D12DDI_HDEVICE,
    args: *const D3D12DDI_CONSTANT_BUFFER_VIEW_DESC,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime owns the description and the descriptor's memory.
    unsafe {
        let args = &*args;
        write(
            destination,
            if args.BufferLocation == 0 {
                Descriptor::default()
            } else {
                Descriptor {
                    kind: descriptor::CBV,
                    bytes: args.SizeInBytes,
                    va: args.BufferLocation,
                    ..Descriptor::default()
                }
            },
        );
    }
}

pub(super) unsafe extern "system" fn create_uav(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_UNORDERED_ACCESS_VIEW_0002,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the descriptor's memory.
    unsafe {
        let args = &*args;
        let Some(r) = args.hDrvResource.pDrvPrivate.cast::<Resource>().as_ref() else {
            write(destination, Descriptor::default());
            return;
        };
        let u = &args.__bindgen_anon_1;
        let record = match args.ResourceDimension {
            D3D12DDI_RESOURCE_DIMENSION_D3D12DDI_RD_BUFFER => {
                let b = &u.Buffer;
                let raw = b.Flags & D3D12DDI_BUFFER_UAV_FLAGS_D3D12DDI_BUFFER_UAV_FLAG_RAW != 0;
                let counter = b
                    .hDrvCounterResource
                    .pDrvPrivate
                    .cast::<Resource>()
                    .as_ref()
                    .map_or(0, |c| c.va + b.CounterOffsetInBytes);
                if !raw && b.StructureByteStride == 0 {
                    typed_view(r, args.Format, b.FirstElement, b.NumElements).map(|typed| {
                        Descriptor {
                            kind: descriptor::UAV_TYPED,
                            counter,
                            ..typed
                        }
                    })
                } else {
                    let element = if raw { 4 } else { b.StructureByteStride };
                    Ok(Descriptor {
                        kind: if raw {
                            descriptor::UAV_RAW
                        } else {
                            descriptor::UAV_STRUCTURED
                        },
                        view: 0,
                        bytes: b.NumElements * element,
                        stride: element,
                        va: r.va + b.FirstElement * u64::from(element),
                        counter,
                    })
                }
            }
            D3D12DDI_RESOURCE_DIMENSION_D3D12DDI_RD_TEXTURE3D => {
                let v = &u.Tex3D;
                let depth = (r.depth >> v.MipSlice).max(1);
                let layers = if v.WSize == u32::MAX {
                    depth - v.FirstW
                } else {
                    v.WSize
                };
                image_record(
                    d,
                    r,
                    args.Format,
                    [v.MipSlice, 1, v.FirstW, 1],
                    view_class::VOLUME,
                    Access::Write(layers),
                )
            }
            _ => {
                let t = &u.Tex2D;
                image_record(
                    d,
                    r,
                    args.Format,
                    [t.MipSlice, 1, t.FirstArraySlice, t.ArraySize.max(1)],
                    shape_of(r, t.ArraySize.max(1)),
                    Access::Write(0),
                )
            }
        };
        match record {
            Ok(record) => write(destination, record),
            Err(error) => d.fail(error),
        }
    }
}

/// The words a sampler definition takes, after its index.
/// A sampler's definition words; `border` holds float or, with D3D12's
/// integer border flag, integer bits, which the device passes through.
#[allow(clippy::too_many_arguments)]
fn sampler_words(
    filter: u32,
    address: [u32; 3],
    bias: f32,
    anisotropy: u32,
    compare: u32,
    border: [u32; 4],
    lod: [f32; 2],
    non_normalized: bool,
) -> [u32; 11] {
    let anisotropic = filter & 0x40 != 0;
    [
        filter,
        address[0] | address[1] << 8 | address[2] << 16,
        bias.to_bits(),
        (if anisotropic { anisotropy } else { 1 }) | compare.max(1) << 8,
        border[0],
        border[1],
        border[2],
        border[3],
        lod[0].to_bits(),
        lod[1].to_bits(),
        non_normalized.into(),
    ]
}

fn define_sampler(d: &Device, words: [u32; 11], destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE) {
    let index = d.definitions.lock().ok().and_then(|mut l| l.sampler(words));
    match index {
        // SAFETY: The runtime owns the descriptor's memory.
        Some(view) => unsafe {
            write(
                destination,
                Descriptor {
                    kind: descriptor::SAMPLER,
                    view,
                    ..Descriptor::default()
                },
            )
        },
        None => d.fail(THUFUR_OUTOFMEMORY),
    }
}

pub(super) unsafe extern "system" fn create_sampler(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_SAMPLER,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description.
    let s = unsafe { &*(*args).pSamplerDesc };
    let words = sampler_words(
        s.Filter as u32,
        [s.AddressU as u32, s.AddressV as u32, s.AddressW as u32],
        s.MipLODBias,
        s.MaxAnisotropy,
        s.ComparisonFunc as u32,
        s.BorderColor.map(f32::to_bits),
        [s.MinLOD, s.MaxLOD],
        false,
    );
    define_sampler(d, words, destination);
}

/// DDI 0096's sampler, whose flags take an integer border color and
/// non-normalized coordinates.
pub(super) unsafe extern "system" fn create_sampler_0096(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_SAMPLER_0096,
    destination: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description. The border's bits are its
    // words whichever member holds it, so the integer flag needs nothing.
    let (s, border) = unsafe {
        let s = &*(*args).pSamplerDesc;
        (s, s.__bindgen_anon_1.UintBorderColor)
    };
    let flags = s.Flags as u32;
    let words = sampler_words(
        s.Filter as u32,
        [s.AddressU as u32, s.AddressV as u32, s.AddressW as u32],
        s.MipLODBias,
        s.MaxAnisotropy,
        s.ComparisonFunc as u32,
        border,
        [s.MinLOD, s.MaxLOD],
        flags & NON_NORMALIZED != 0,
    );
    define_sampler(d, words, destination);
}

const NON_NORMALIZED: u32 =
    D3D12DDI_SAMPLER_FLAGS_0096_D3D12DDI_SAMPLER_FLAG_NON_NORMALIZED_COORDINATES as u32;

/// A static sampler of either root signature form.
pub(super) struct StaticSampler {
    pub filter: u32,
    pub address: [u32; 3],
    pub bias: f32,
    pub anisotropy: u32,
    pub compare: u32,
    pub border: u32,
    pub lod: [f32; 2],
    pub register: u32,
    pub space: u32,
    pub visibility: u32,
    pub flags: u32,
}

macro_rules! static_sampler_from {
    ($type:ty, $flags:expr) => {
        impl From<&$type> for StaticSampler {
            fn from(s: &$type) -> Self {
                Self {
                    filter: s.Filter as u32,
                    address: [s.AddressU as u32, s.AddressV as u32, s.AddressW as u32],
                    bias: s.MipLODBias,
                    anisotropy: s.MaxAnisotropy,
                    compare: s.ComparisonFunc as u32,
                    border: s.BorderColor as u32,
                    lod: [s.MinLOD, s.MaxLOD],
                    register: s.ShaderRegister,
                    space: s.RegisterSpace,
                    visibility: s.ShaderVisibility as u32,
                    flags: $flags(s),
                }
            }
        }
    };
}
static_sampler_from!(D3D12DDI_STATIC_SAMPLER, |_| 0);
static_sampler_from!(
    D3D12DDI_STATIC_SAMPLER_0100,
    |s: &D3D12DDI_STATIC_SAMPLER_0100| s.Flags as u32
);

pub(super) fn static_sampler(d: &Device, s: &StaticSampler) -> Result<u32, HRESULT> {
    let (one, zero) = (1.0f32.to_bits(), 0);
    let border = match s.border as D3D12DDI_STATIC_BORDER_COLOR {
        D3D12DDI_STATIC_BORDER_COLOR_D3D12DDI_STATIC_BORDER_COLOR_TRANSPARENT_BLACK => [zero; 4],
        D3D12DDI_STATIC_BORDER_COLOR_D3D12DDI_STATIC_BORDER_COLOR_OPAQUE_WHITE => [one; 4],
        D3D12DDI_STATIC_BORDER_COLOR_D3D12DDI_STATIC_BORDER_COLOR_OPAQUE_WHITE_UINT => [1; 4],
        D3D12DDI_STATIC_BORDER_COLOR_D3D12DDI_STATIC_BORDER_COLOR_OPAQUE_BLACK_UINT => [0, 0, 0, 1],
        _ => [zero, zero, zero, one],
    };
    let words = sampler_words(
        s.filter,
        s.address,
        s.bias,
        s.anisotropy,
        s.compare,
        border,
        s.lod,
        s.flags & NON_NORMALIZED != 0,
    );
    d.definitions
        .lock()
        .map_err(|_| THUFUR_FAIL)?
        .sampler(words)
        .ok_or(THUFUR_OUTOFMEMORY)
}

pub(super) unsafe extern "system" fn copy_descriptors(
    _device: D3D12DDI_HDEVICE,
    to_ranges: u32,
    to_starts: *const D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    to_sizes: *const u32,
    from_ranges: u32,
    from_starts: *const D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    from_sizes: *const u32,
    _kind: D3D12DDI_DESCRIPTOR_HEAP_TYPE,
) {
    // SAFETY: The runtime validated that the ranges cover equal counts.
    unsafe {
        let size_at = |sizes: *const u32, at: u32| {
            if sizes.is_null() {
                1
            } else {
                *sizes.add(at as usize)
            }
        };
        let (mut to, mut to_used, mut from, mut from_used) = (0, 0, 0, 0);
        while to < to_ranges && from < from_ranges {
            let to_size = size_at(to_sizes, to);
            let from_size = size_at(from_sizes, from);
            let count = (to_size - to_used).min(from_size - from_used);
            core::ptr::copy(
                ((*from_starts.add(from as usize)).ptr as *const u8)
                    .add((from_used * DESCRIPTOR_BYTES) as usize),
                ((*to_starts.add(to as usize)).ptr as *mut u8)
                    .add((to_used * DESCRIPTOR_BYTES) as usize),
                (count * DESCRIPTOR_BYTES) as usize,
            );
            to_used += count;
            from_used += count;
            if to_used == to_size {
                (to, to_used) = (to + 1, 0);
            }
            if from_used == from_size {
                (from, from_used) = (from + 1, 0);
            }
        }
    }
}

pub(super) unsafe extern "system" fn copy_descriptors_simple(
    _device: D3D12DDI_HDEVICE,
    count: u32,
    to: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    from: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    _kind: D3D12DDI_DESCRIPTOR_HEAP_TYPE,
) {
    // SAFETY: The runtime validated both ranges.
    unsafe {
        core::ptr::copy(
            from.ptr as *const u8,
            to.ptr as *mut u8,
            (count * DESCRIPTOR_BYTES) as usize,
        );
    }
}
