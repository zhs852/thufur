//! Heaps are single allocations mapped into a VA window. Buffers are VAs in
//! them and textures are surfaces placed at VAs.
use super::super::{format, raw::*};
use super::device::{Device, device};
use crate::protocol::{
    allocation::resource::display_format,
    dx12::{Placement, SURFACE_TILED, Tiling},
    registers as ext,
};

pub(super) struct Heap {
    /// The runtime's resource, which owns the allocation in the kernel.
    pub runtime: HANDLE,
    pub allocation: D3DKMT_HANDLE,
    pub cpu: *mut u8,
    pub va: u64,
    pub bytes: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Resource {
    pub va: u64,
    pub bytes: u64,
    /// The placed surface of a texture, or `u32::MAX`.
    pub surface: u32,
    pub dxgi: DXGI_FORMAT,
    pub format: u32,
    pub kind: u32,
    pub width: u32,
    pub height: u32,
    /// Depth of a volume, otherwise array size.
    pub depth: u32,
    pub mips: u32,
    pub samples: u32,
    pub allocation: D3DKMT_HANDLE,
    /// A reserved resource: its VA range has no allocation of its own, and it
    /// frees that range itself.
    pub reserved: bool,
    pub tiling: Tiling,
}

impl Resource {
    pub fn is_buffer(&self) -> bool {
        self.surface == u32::MAX
    }

    /// The mip, layer and plane of a subresource.
    pub fn subresource(&self, index: u32) -> (u32, u32, u32) {
        let layers = if self.kind == 4 { 1 } else { self.depth };
        let per_plane = self.mips * layers;
        let plane = index / per_plane;
        let rest = index % per_plane;
        (rest % self.mips, rest / self.mips, plane)
    }
}

fn kind_of(args: &D3D12DDIARG_CREATERESOURCE_0088) -> u32 {
    match args.ResourceType {
        D3D12DDI_RESOURCE_TYPE_D3D12DDI_RT_TEXTURE3D => 4,
        _ if args.DepthOrArraySize > 1 => 5,
        _ => 2,
    }
}

/// The full mip chain's length when a description leaves it to the driver.
fn mip_count(args: &D3D12DDIARG_CREATERESOURCE_0088) -> u32 {
    if args.MipLevels != 0 {
        return u32::from(args.MipLevels);
    }
    let depth = if args.ResourceType == D3D12DDI_RESOURCE_TYPE_D3D12DDI_RT_TEXTURE3D {
        u64::from(args.DepthOrArraySize)
    } else {
        1
    };
    let largest = args.Width.max(u64::from(args.Height)).max(depth);
    64 - largest.leading_zeros()
}

fn placement(d: &Device, args: &D3D12DDIARG_CREATERESOURCE_0088) -> Result<Placement, HRESULT> {
    // An R32 or R16 resource a depth view may target keeps depth storage, as
    // D3D11's does, so that view finds its format: a typeless one, or a typed
    // one whose castable formats list the depth format, as Dozen creates its
    // depth images under relaxed casting.
    let depth =
        args.Flags & D3D12DDI_RESOURCE_FLAGS_0003_D3D12DDI_RESOURCE_FLAG_0003_DEPTH_STENCIL != 0;
    let format = match format::native(args.Format)? {
        75 | 77 | 78 | 131 if depth => 76,
        87..=91 | 133 if depth => 8,
        format => format,
    };
    let samples = args.SampleDesc.Count.max(1);
    if samples > 1 && (!samples.is_power_of_two() || d.legacy.sample_counts(format) & samples == 0)
    {
        return Err(THUFUR_NOTIMPL);
    }
    Ok(Placement {
        format,
        width: args.Width as u32,
        height: args.Height.max(1),
        depth: u32::from(args.DepthOrArraySize).max(1),
        kind: kind_of(args),
        mips: mip_count(args),
        samples,
        tiling: false,
    })
}

/// DDI 0075's description as 0088's. Nothing reads the initial state.
fn widen(args: &D3D12DDIARG_CREATERESOURCE_0075) -> D3D12DDIARG_CREATERESOURCE_0088 {
    D3D12DDIARG_CREATERESOURCE_0088 {
        ReuseBufferGPUVA: args.ReuseBufferGPUVA,
        ResourceType: args.ResourceType,
        Width: args.Width,
        Height: args.Height,
        DepthOrArraySize: args.DepthOrArraySize,
        MipLevels: args.MipLevels,
        Format: args.Format,
        SampleDesc: args.SampleDesc,
        Layout: args.Layout,
        Flags: args.Flags,
        InitialBarrierLayout: D3D12DDI_BARRIER_LAYOUT_D3D12DDI_BARRIER_LAYOUT_UNDEFINED,
        pRowMajorLayout: args.pRowMajorLayout,
        SamplerFeedbackMipRegion: args.SamplerFeedbackMipRegion,
        NumCastableFormats: 0,
        pCastableFormats: core::ptr::null(),
    }
}

pub(super) unsafe extern "system" fn allocation_info_0075(
    device: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATERESOURCE_0075,
    flags: D3D12DDI_RESOURCE_OPTIMIZATION_FLAGS,
    alignment: u32,
    nodes: u32,
    info: *mut D3D12DDI_RESOURCE_ALLOCATION_INFO_0022,
) {
    // SAFETY: The runtime's arguments, as for the newer form.
    unsafe { allocation_info(device, &widen(&*args), flags, alignment, nodes, info) }
}

pub(super) unsafe extern "system" fn allocation_info(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATERESOURCE_0088,
    _flags: D3D12DDI_RESOURCE_OPTIMIZATION_FLAGS,
    _alignment: u32,
    _nodes: u32,
    info: *mut D3D12DDI_RESOURCE_ALLOCATION_INFO_0022,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the output.
    unsafe {
        let args = &*args;
        let info = &mut *info;
        *info = core::mem::zeroed();
        info.ResourceDataAlignment = ext::PAGE_BYTES as u32;
        info.AdditionalDataHeaderAlignment = 1;
        info.AdditionalDataAlignment = 1;
        // A texture's layout belongs to the device, under its one opaque name.
        info.Layout = if args.Layout == D3D12DDI_TEXTURE_LAYOUT_D3D12DDI_TL_UNDEFINED {
            D3D12DDI_TEXTURE_LAYOUT_D3D12DDI_TL_DEVICE_DEPENDENT_SWIZZLE_0
        } else {
            args.Layout
        };
        info.ResourceDataSize = resource_bytes(d, args).unwrap_or(u64::MAX);
    }
}

pub(super) unsafe extern "system" fn existing_allocation_info(
    _device: D3D12DDI_HDEVICE,
    resource: D3D12DDI_HRESOURCE,
    info: *mut D3D12DDI_RESOURCE_ALLOCATION_INFO_0022,
) {
    // SAFETY: The runtime retains the resource and owns the output.
    unsafe {
        let r = &*resource.pDrvPrivate.cast::<Resource>();
        let info = &mut *info;
        *info = core::mem::zeroed();
        info.ResourceDataAlignment = ext::PAGE_BYTES as u32;
        info.AdditionalDataHeaderAlignment = 1;
        info.AdditionalDataAlignment = 1;
        info.ResourceDataSize = r.bytes;
    }
}

/// A placed texture's layout is opaque; nothing addresses it from the CPU.
pub(super) unsafe extern "system" fn subresource_info(
    _device: D3D12DDI_HDEVICE,
    _resource: D3D12DDI_HRESOURCE,
    _subresource: u32,
    info: *mut D3D12DDI_SUBRESOURCE_INFO,
) {
    // SAFETY: The runtime owns the output.
    unsafe { *info = core::mem::zeroed() };
}

/// Serves every DDI: the description, which DDI 0088 changed, is not read.
pub(super) extern "system" fn calc_sizes(
    _device: D3D12DDI_HDEVICE,
    _heap: *const D3D12DDIARG_CREATEHEAP_0001,
    _resource: *const D3D12DDIARG_CREATERESOURCE_0075,
    _session: D3D12DDI_HPROTECTEDRESOURCESESSION_0030,
) -> D3D12DDI_HEAP_AND_RESOURCE_SIZES {
    D3D12DDI_HEAP_AND_RESOURCE_SIZES {
        Heap: size_of::<Heap>() as u64,
        Resource: size_of::<Resource>() as u64,
    }
}

fn resource_bytes(d: &Device, args: &D3D12DDIARG_CREATERESOURCE_0088) -> Result<u64, HRESULT> {
    let bytes = if args.ResourceType == D3D12DDI_RESOURCE_TYPE_D3D12DDI_RT_BUFFER {
        args.Width
    } else {
        d.placed_bytes(placement(d, args)?)?
    };
    Ok(bytes.next_multiple_of(ext::PAGE_BYTES))
}

/// A plain render target of a displayable format. DXGI may share it with DWM,
/// whose D3D11 device names kernel surfaces, so it is one from the start. One
/// that lists castable formats stays placed: it is viewed as them, which a
/// placed surface serves, while as a kernel surface Mesa's OpenGL read it back
/// empty (Blender's regions, a readback after a clear).
fn display_surface(
    d: &Device,
    args: &D3D12DDIARG_CREATERESOURCE_0088,
    runtime: HANDLE,
) -> Result<Option<super::super::resource::Resource>, HRESULT> {
    let plain = args.ResourceType == D3D12DDI_RESOURCE_TYPE_D3D12DDI_RT_TEXTURE2D
        && args.DepthOrArraySize == 1
        && mip_count(args) == 1
        && args.SampleDesc.Count <= 1
        && args.Flags & D3D12DDI_RESOURCE_FLAGS_0003_D3D12DDI_RESOURCE_FLAG_0003_RENDER_TARGET != 0
        && args.NumCastableFormats == 0
        && format::native(args.Format)
            .ok()
            .and_then(display_format)
            .is_some();
    if !plain {
        return Ok(None);
    }
    // SAFETY: The description is stack-owned and only read through the call.
    unsafe {
        let mut mip: D3D10DDI_MIPINFO = core::mem::zeroed();
        mip.TexelWidth = args.Width as u32;
        mip.TexelHeight = args.Height;
        mip.TexelDepth = 1;
        mip.PhysicalWidth = mip.TexelWidth;
        mip.PhysicalHeight = mip.TexelHeight;
        mip.PhysicalDepth = 1;
        let mut d3d11: D3D11DDIARG_CREATERESOURCE = core::mem::zeroed();
        d3d11.pMipInfoList = &mip;
        d3d11.ResourceDimension = D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D;
        d3d11.BindFlags = THUFUR_UMD_BIND_PRESENT | THUFUR_UMD_BIND_SHADER_RESOURCE | 0x20;
        d3d11.MiscFlags = THUFUR_UMD_MISC_SHARED;
        d3d11.Format = args.Format;
        d3d11.SampleDesc = args.SampleDesc;
        d3d11.SampleDesc.Count = 1;
        d3d11.SampleDesc.Quality = 0;
        d3d11.MipLevels = 1;
        d3d11.ArraySize = 1;
        let description = super::super::resource::describe(&d3d11)?;
        super::super::resource::allocate(d.legacy_handle(), runtime, description, None, false)
            .map(Some)
    }
}

unsafe fn heap_create(
    d: &Device,
    args: &D3D12DDIARG_CREATEHEAP_0001,
    resource: Option<&D3D12DDIARG_CREATERESOURCE_0088>,
    runtime: HANDLE,
) -> Result<Heap, HRESULT> {
    // SAFETY: The runtime retains the device; each step's result is owned here.
    unsafe {
        // A committed resource's heap leaves its size to the resource.
        let bytes = match (args.ByteSize, resource) {
            (u64::MAX, Some(resource)) => resource_bytes(d, resource)?,
            (bytes, _) => bytes,
        };
        let kernel = d.services();
        let cpu_visible = args.CPUPageProperty
            != D3D12DDI_CPU_PAGE_PROPERTY_D3D12DDI_CPU_PAGE_PROPERTY_NOT_AVAILABLE
            || args.MemoryPool == D3D12DDI_MEMORY_POOL_D3D12DDI_MEMORY_POOL_L0;
        let allocation = kernel.allocate(bytes, runtime)?;
        let paging = kernel.resident(&[allocation], false)?;
        let (va, mapped) = kernel.map_in_window(allocation, bytes, d.window_bits)?;
        let fence = paging.max(mapped);
        if fence != 0 {
            kernel.wait_cpu(d.paging_fence, fence)?;
        }
        let cpu = if cpu_visible {
            kernel.lock(allocation)?
        } else {
            core::ptr::null_mut()
        };
        Ok(Heap {
            runtime,
            allocation,
            cpu,
            va,
            bytes: bytes.next_multiple_of(ext::PAGE_BYTES),
        })
    }
}

/// Defines a texture's surface at its VA for every queue.
fn place(d: &Device, resource: &mut Resource) -> Result<(), HRESULT> {
    let mut definitions = d.definitions.lock().map_err(|_| THUFUR_FAIL)?;
    resource.surface = definitions
        .surface(d.first_surface)
        .ok_or(THUFUR_OUTOFMEMORY)?;
    let flags = 0x40 | if resource.reserved { SURFACE_TILED } else { 0 };
    definitions.space(
        ext::D12_SURFACE,
        &[
            resource.surface,
            resource.va as u32,
            (resource.va >> 32) as u32,
            crate::protocol::allocation::resource::storage_format(resource.format),
            flags,
            resource.width,
            resource.height,
            resource.depth,
            resource.kind,
            resource.mips,
            resource.samples,
        ],
    );
    Ok(())
}

pub(super) unsafe extern "system" fn create_0075(
    device: D3D12DDI_HDEVICE,
    heap_args: *const D3D12DDIARG_CREATEHEAP_0001,
    heap: D3D12DDI_HHEAP,
    runtime: D3D12DDI_HRTRESOURCE,
    resource_args: *const D3D12DDIARG_CREATERESOURCE_0075,
    clear: *const D3D12DDI_CLEAR_VALUES,
    session: D3D12DDI_HPROTECTEDRESOURCESESSION_0030,
    resource: D3D12DDI_HRESOURCE,
) -> HRESULT {
    // SAFETY: The runtime's arguments, as for the newer form.
    unsafe {
        let wide = resource_args.as_ref().map(widen);
        let wide = wide.as_ref().map_or(core::ptr::null(), core::ptr::from_ref);
        create(
            device, heap_args, heap, runtime, wide, clear, session, resource,
        )
    }
}

pub(super) unsafe extern "system" fn create(
    hdevice: D3D12DDI_HDEVICE,
    heap_args: *const D3D12DDIARG_CREATEHEAP_0001,
    heap: D3D12DDI_HHEAP,
    runtime: D3D12DDI_HRTRESOURCE,
    resource_args: *const D3D12DDIARG_CREATERESOURCE_0088,
    _clear: *const D3D12DDI_CLEAR_VALUES,
    _session: D3D12DDI_HPROTECTEDRESOURCESESSION_0030,
    resource: D3D12DDI_HRESOURCE,
) -> HRESULT {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the descriptions and the private storage.
    let result = unsafe {
        (|| {
            let heap_args = heap_args.as_ref();
            let resource_args = resource_args.as_ref();
            let heap = heap.pDrvPrivate.cast::<Heap>();
            let resource = resource.pDrvPrivate.cast::<Resource>();
            if heap_args.is_some()
                && let Some(args) = resource_args
                && let Some(made) = display_surface(d, args, runtime.handle)?
            {
                // A heap starts resident, so the app's Evict has a residency
                // to release, as for every other heap.
                let kernel = d.services();
                let paging = kernel.resident(&[made.allocation], false)?;
                if paging != 0 {
                    kernel.wait_cpu(d.paging_fence, paging)?;
                }
                heap.write(Heap {
                    runtime: runtime.handle,
                    allocation: made.allocation,
                    cpu: core::ptr::null_mut(),
                    va: 0,
                    bytes: made.metadata.description.bytes,
                });
                resource.write(Resource {
                    va: 0,
                    bytes: made.metadata.description.bytes,
                    surface: made.metadata.id,
                    dxgi: args.Format,
                    format: format::native(args.Format)?,
                    kind: 2,
                    width: args.Width as u32,
                    height: args.Height,
                    depth: 1,
                    mips: 1,
                    samples: 1,
                    allocation: made.allocation,
                    reserved: false,
                    tiling: Tiling::default(),
                });
                return Ok(());
            }
            let own = match heap_args {
                Some(args) => {
                    heap.write(heap_create(d, args, resource_args, runtime.handle)?);
                    Some(&*heap)
                }
                None => None,
            };
            let Some(args) = resource_args else {
                return Ok(());
            };
            let placement_of = &args.ReuseBufferGPUVA.BaseAddress.UMD;
            // A placed resource names the buffer the runtime made of its heap,
            // and a reserved one names nothing.
            let home = placement_of
                .hResource
                .pDrvPrivate
                .cast::<Resource>()
                .as_ref();
            let reserved = own.is_none() && home.is_none();
            let is_buffer = args.ResourceType == D3D12DDI_RESOURCE_TYPE_D3D12DDI_RT_BUFFER;
            let tiling = if reserved && !is_buffer {
                d.tiling(placement(d, args)?)?
            } else {
                Tiling::default()
            };
            let (va, bytes, allocation) = match (own, home) {
                (Some(heap), _) => (heap.va, heap.bytes, heap.allocation),
                (None, Some(home)) => (
                    home.va + placement_of.Offset,
                    home.bytes - placement_of.Offset,
                    home.allocation,
                ),
                (None, None) => {
                    let bytes = if is_buffer {
                        args.Width.next_multiple_of(ext::PAGE_BYTES)
                    } else {
                        tiling.pages() * ext::PAGE_BYTES
                    };
                    let va = d.services().reserve_in_window(bytes, d.window_bits)?;
                    (va, bytes, 0)
                }
            };
            let mut out = Resource {
                va,
                bytes,
                surface: u32::MAX,
                dxgi: args.Format,
                format: 0,
                kind: 0,
                width: args.Width as u32,
                height: args.Height.max(1),
                depth: u32::from(args.DepthOrArraySize).max(1),
                mips: mip_count(args),
                samples: args.SampleDesc.Count.max(1),
                allocation,
                reserved,
                tiling,
            };
            if !is_buffer {
                let p = placement(d, args)?;
                (out.format, out.kind) = (p.format, p.kind);
                place(d, &mut out)?;
            }
            resource.write(out);
            Ok(())
        })()
    };
    match result {
        Ok(()) => THUFUR_OK,
        Err(error) => error,
    }
}

/// How many levels of a reserved texture share tiles, and how many tiles.
pub(super) unsafe extern "system" fn mip_packing(
    _device: D3D12DDI_HDEVICE,
    resource: D3D12DDI_HRESOURCE,
    packed_mips: *mut u32,
    packed_tiles: *mut u32,
) {
    // SAFETY: The runtime retains the resource and owns the outputs.
    unsafe {
        let r = &*resource.pDrvPrivate.cast::<Resource>();
        *packed_mips = if r.is_buffer() {
            0
        } else {
            r.mips.saturating_sub(r.tiling.first_packed)
        };
        *packed_tiles = if *packed_mips == 0 {
            0
        } else {
            r.tiling.packed_tiles
        };
    }
}

pub(super) unsafe extern "system" fn destroy(
    hdevice: D3D12DDI_HDEVICE,
    heap: D3D12DDI_HHEAP,
    resource: D3D12DDI_HRESOURCE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime destroys each object once, after its GPU work.
    unsafe {
        if let Some(r) = resource.pDrvPrivate.cast::<Resource>().as_ref()
            && r.surface != u32::MAX
            && let Ok(mut definitions) = d.definitions.lock()
        {
            definitions.surface_gone(r.surface);
            if r.surface >= d.first_surface {
                definitions.surface_free(r.surface, d.first_surface);
                definitions.space(ext::D12_SURFACE_DESTROY, &[r.surface]);
            }
        }
        if let Some(r) = resource.pDrvPrivate.cast::<Resource>().as_ref()
            && r.reserved
        {
            let _ = d.services().free_address(r.va, r.bytes);
        }
        if let Some(h) = heap.pDrvPrivate.cast::<Heap>().as_ref() {
            let kernel = d.services();
            if h.va != 0 {
                let _ = kernel.free_address(h.va, h.bytes);
            }
            if !h.cpu.is_null() {
                let _ = kernel.unlock(h.allocation);
            }
            let _ = kernel.free_resource(h.runtime);
        }
    }
}

pub(super) unsafe extern "system" fn map(
    _device: D3D12DDI_HDEVICE,
    heap: D3D12DDI_HHEAP,
    data: *mut *mut core::ffi::c_void,
) -> HRESULT {
    // SAFETY: The runtime owns the output; a heap the CPU reads stays mapped.
    unsafe {
        let h = &*heap.pDrvPrivate.cast::<Heap>();
        if h.cpu.is_null() {
            return THUFUR_INVALIDARG;
        }
        *data = h.cpu.cast();
    }
    THUFUR_OK
}

pub(super) extern "system" fn unmap(_device: D3D12DDI_HDEVICE, _heap: D3D12DDI_HHEAP) {}

pub(super) unsafe extern "system" fn virtual_address(
    _device: D3D12DDI_HDEVICE,
    resource: D3D12DDI_HRESOURCE,
) -> u64 {
    // SAFETY: The runtime retains the resource.
    unsafe { (*resource.pDrvPrivate.cast::<Resource>()).va }
}

/// Residency: the runtime's objects name what holds an allocation by type.
unsafe fn allocation_of(object: &D3D12DDI_HANDLE_AND_TYPE) -> Option<D3DKMT_HANDLE> {
    // SAFETY: The runtime retains the objects it names.
    unsafe {
        match object.Type {
            D3D12DDI_HANDLETYPE_D3D12DDI_HT_HEAP => {
                Some(object.Handle.cast::<Heap>().as_ref()?.allocation)
            }
            D3D12DDI_HANDLETYPE_D3D12DDI_HT_DESCRIPTOR_HEAP => {
                super::descriptors::allocation_of(object.Handle)
            }
            _ => None,
        }
    }
}

pub(super) unsafe extern "system" fn make_resident(
    hdevice: D3D12DDI_HDEVICE,
    args: *mut D3D12DDIARG_MAKERESIDENT_0001,
) -> HRESULT {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the object list and the fence output.
    unsafe {
        let args = &mut *args;
        let objects = core::slice::from_raw_parts(args.pObjects, args.NumObjects as usize);
        let allocations: Vec<_> = objects.iter().filter_map(|o| allocation_of(o)).collect();
        match d.services().resident(&allocations, false) {
            Ok(fence) => {
                if !args.pPagingFenceValue.is_null() {
                    *args.pPagingFenceValue = fence;
                }
                THUFUR_OK
            }
            Err(error) => error,
        }
    }
}

pub(super) unsafe extern "system" fn evict(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_EVICT,
) -> HRESULT {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the object list.
    unsafe {
        let args = &*args;
        let objects = core::slice::from_raw_parts(args.pObjects, args.NumObjects as usize);
        let allocations: Vec<_> = objects.iter().filter_map(|o| allocation_of(o)).collect();
        match d.services().evict(&allocations) {
            Ok(()) => THUFUR_OK,
            Err(error) => error,
        }
    }
}

pub(super) unsafe extern "system" fn allocation_handle(
    _device: D3D12DDI_HDEVICE,
    resource: D3D10DDI_HRESOURCE,
) -> D3DKMT_HANDLE {
    // SAFETY: The runtime retains the resource.
    unsafe {
        resource
            .pDrvPrivate
            .cast::<Resource>()
            .as_ref()
            .map_or(0, |r| r.allocation)
    }
}

/// Offering discards nothing, so whatever was offered still holds its bytes.
pub(super) unsafe extern "system" fn reclaim(
    _device: D3D12DDI_HDEVICE,
    args: *mut D3D12DDIARG_RECLAIMRESOURCES_0001,
) -> HRESULT {
    // SAFETY: The runtime passes one answer for each object.
    unsafe {
        let a = &*args;
        if !a.pDiscarded.is_null() {
            core::ptr::write_bytes(a.pDiscarded, 0, a.NumObjects as usize);
        }
    }
    THUFUR_OK
}

/// No other device can share a heap yet.
pub(super) extern "system" fn open(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_OPENHEAP_0003,
    _heap: D3D12DDI_HHEAP,
    _runtime: D3D12DDI_HRTRESOURCE,
    _session: D3D12DDI_HPROTECTEDRESOURCESESSION_0030,
    _resource: D3D12DDI_HRESOURCE,
) -> HRESULT {
    THUFUR_NOTIMPL
}
