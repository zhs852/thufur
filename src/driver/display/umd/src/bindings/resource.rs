//! One KMD-owned surface per resource; private storage publishes only on success.
use super::{device, raw::*};
use crate::protocol::allocation::{self, resource as metadata};
use core::{
    cell::Cell,
    ffi::c_void,
    mem::{align_of, size_of},
};
mod description;
mod house;
mod identity;
mod mapping;
mod rename;
mod ring;
mod transfer;
mod upload;
pub(in crate::bindings) use description::decode;
pub(in crate::bindings) use description::describe;
pub(super) use house::House;
pub(super) use identity::rotate;
pub(super) use mapping::{busy, map, unmap};
pub(in crate::bindings) use rename::DEVICE_VERSIONS;
pub(super) use ring::Ring;
pub(super) use transfer::{copy_box, copy_region, present_box, resolve, update};
use upload::{initialize, initialize_shared};

#[derive(Clone, Copy)]
pub(super) struct Resource {
    pub(super) runtime: HANDLE,
    pub(super) allocation: D3DKMT_HANDLE,
    pub(super) metadata: metadata::Resource,
    map_access: u32,
    pub(super) mapped: u32,
    pub(super) usage: u32,
    pub(super) generate_mips: bool,
    presentation_address: u64,
    presentation_writable: bool,
    /// Where a housed buffer lies in its shared page (house.rs).
    pub(super) slot: Option<u32>,
}
impl Resource {
    fn new(
        runtime: HANDLE,
        allocation: D3DKMT_HANDLE,
        metadata: metadata::Resource,
        slot: Option<u32>,
    ) -> Self {
        Self {
            runtime,
            allocation,
            metadata,
            map_access: 0,
            mapped: 0,
            usage: 0,
            generate_mips: false,
            presentation_address: 0,
            presentation_writable: false,
            slot,
        }
    }
    /// The byte offset of a buffer's contents in its surface.
    pub(super) fn base(self) -> u32 {
        self.slot.unwrap_or(0)
    }
    fn subresource(&self, index: u32) -> Result<metadata::Subresource, HRESULT> {
        self.metadata
            .surface
            .subresource(index)
            .ok_or(THUFUR_INVALIDARG)
    }

    fn copy_words(
        &self,
        subresource: u32,
        [x, y, z, width, height, depth]: [u32; 6],
        source: u32,
        source_subresource: u32,
        [left, top, front]: [u32; 3],
    ) -> [u32; 13] {
        [
            self.metadata.id,
            subresource,
            source,
            source_subresource,
            self.base() + x,
            y,
            z,
            width,
            height,
            depth,
            left,
            top,
            front,
        ]
    }

    pub(super) fn dimension(self) -> D3D10DDIRESOURCE_TYPE {
        if self.metadata.surface.format == 37 {
            D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER
        } else if self.metadata.surface.flags & (1 << 18) != 0 {
            D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE1D
        } else if self.metadata.surface.flags & (1 << 15) != 0 {
            D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D
        } else if self.metadata.surface.flags & 1 != 0 {
            D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE
        } else {
            D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
        }
    }
    pub(super) fn native_dimension(self) -> u32 {
        match self.dimension() {
            D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE => 3,
            dimension => dimension as u32,
        }
    }

    pub(super) fn written_primary(self) -> Option<u32> {
        (self.metadata.description.flags & allocation::PRIMARY != 0
            || self.metadata.surface.flags & metadata::SCREEN_TARGET != 0)
            .then_some(self.allocation)
    }
}

/// # Safety
/// The runtime retains the device; the caller takes ownership of the buffer.
pub(super) unsafe fn internal_buffer(
    device: D3D10DDI_HDEVICE,
    bytes: u32,
) -> Result<(u32, u32), HRESULT> {
    let requested = metadata::Resource {
        description: allocation::Description {
            flags: allocation::CPU_VISIBLE,
            bytes: u64::from(bytes),
            ..Default::default()
        },
        surface: metadata::Surface {
            flags: 1 << 12,
            format: 37,
            levels: 1,
            dimensions: [bytes, 1, 1],
            layers: 0,
            pitch: 0,
            samples: 1,
            buffer_stride: 0,
            sample_pattern: 0,
        },
        mob: metadata::UNASSIGNED,
        id: metadata::UNASSIGNED,
    };
    // SAFETY: No runtime resource owns this internal driver allocation.
    let buffer = unsafe { allocate(device, core::ptr::null_mut(), requested, None, false)? };
    Ok((buffer.allocation, buffer.metadata.mob))
}

pub(super) struct Storage {
    info: Cell<Resource>,
    pool: Cell<Option<rename::Pool>>,
    mapping: Cell<Option<mapping::Mapping>>,
    ring: Cell<Option<ring::Version>>,
}
impl Storage {
    fn private_bytes() -> SIZE_T {
        (size_of::<Self>() + align_of::<Self>() - 1) as SIZE_T
    }
    pub(super) fn pointer(raw: *mut c_void) -> Result<*mut Self, HRESULT> {
        if !raw.cast::<usize>().is_aligned() {
            return Err(THUFUR_INVALIDARG);
        }
        // The x86 runtime provides pointer-aligned private regions. Reserve
        // padding and place the Rust value at its own alignment within them.
        let bytes = raw.cast::<u8>();
        Ok(bytes
            .wrapping_add(bytes.align_offset(align_of::<Self>()))
            .cast())
    }
    fn new(info: Resource) -> Self {
        Self {
            info: Cell::new(info),
            pool: Cell::new(Some(rename::Pool::default())),
            mapping: Cell::new(Some(mapping::Mapping::default())),
            ring: Cell::new(None),
        }
    }
    pub(super) fn snapshot(&self) -> Resource {
        self.info.get()
    }
    /// # Safety
    /// The runtime retains the resource through this DDI.
    unsafe fn snapshot_of(handle: D3D10DDI_HRESOURCE) -> Result<Resource, HRESULT> {
        // SAFETY: As this function's.
        unsafe { Self::pointer(handle.pDrvPrivate)?.as_ref() }
            .map(Self::snapshot)
            .ok_or(THUFUR_INVALIDARG)
    }
    /// The allocation, surface and byte offset a constant binding reads now.
    pub(super) fn constant(&self) -> (D3DKMT_HANDLE, u32, u32) {
        let resource = self.snapshot();
        self.ring.get().map_or(
            (resource.allocation, resource.metadata.id, resource.base()),
            |version| (version.allocation, version.id, version.base),
        )
    }
}

/// # Safety
/// DXGI has validated this live resource and retains it through Present.
pub(super) unsafe fn map_presentation(
    device: D3D10DDI_HDEVICE,
    resource: DXGI_DDI_HRESOURCE,
    write: bool,
) -> Result<(), HRESULT> {
    // SAFETY: Snapshot before callbacks; the allocation owns its GPUVA range.
    unsafe {
        let storage = Storage::pointer(resource as *mut _)?;
        let mut info = (*storage).snapshot();
        if info.presentation_address != 0 && (!write || info.presentation_writable) {
            return Ok(());
        }
        let address = device::execute(device, |kernel, _| {
            let (address, paging) = kernel.map(
                info.allocation,
                info.metadata.description.bytes,
                info.presentation_address,
                if write {
                    super::execution::MappingAccess::Write
                } else {
                    super::execution::MappingAccess::Read
                },
            )?;
            if paging != 0 {
                kernel.wait_gpu(kernel.paging, paging)?;
            }
            Ok(address)
        })?;
        info.presentation_address = address;
        info.presentation_writable |= write;
        (*storage).info.set(info);
        Ok(())
    }
}

// The KMD enforces the configured segment's smaller M4 limit. This is only
// the protocol-wide ceiling for parsing UMD metadata before that OS callback.
const SEGMENT_CEILING: u64 = (allocation::RESOURCE_BYTES as u64) * 4;

/// # Safety
/// This device and runtime resource retain the supplied OS allocation.
pub(in crate::bindings) unsafe fn release(
    device: D3D10DDI_HDEVICE,
    runtime: HANDLE,
    allocation: D3DKMT_HANDLE,
) -> HRESULT {
    // SAFETY: Copy callback and handles before entering the runtime.
    unsafe {
        let (handle, kernel) = device::kernel(device);
        let Some(deallocate) = (*kernel).pfnDeallocate2Cb else {
            return THUFUR_NOTIMPL;
        };
        // D3D11.1 runtime resource handles use the WDDM 2.0 callback. The
        // legacy callback rejects them even after their GPU work has retired.
        let mut args: D3DDDICB_DEALLOCATE2 = core::mem::zeroed();
        args.hResource = runtime;
        if runtime.is_null() {
            args.NumAllocations = 1;
            args.HandleList = &allocation;
        }
        deallocate(handle, &args)
    }
}

/// # Safety
/// The runtime retains the device and optional resource handle. The returned
/// allocation is owned by the caller; unsuccessful metadata validation frees it.
pub(in crate::bindings) unsafe fn allocate(
    device: D3D10DDI_HDEVICE,
    runtime: HANDLE,
    requested: metadata::Resource,
    primary: Option<u32>,
    existing: bool,
) -> Result<Resource, HRESULT> {
    // SAFETY: Stack-owned SDK data remains live through its callback; U2 returns
    // IDs in this exact byte buffer without a per-resource private blob.
    unsafe {
        let mut data = requested.encode();
        let (handle, kernel) = device::kernel(device);
        let (Some(callback), Some(_)) = ((*kernel).pfnAllocateCb, (*kernel).pfnDeallocate2Cb)
        else {
            return Err(THUFUR_NOTIMPL);
        };
        let mut info: D3DDDI_ALLOCATIONINFO2 = core::mem::zeroed();
        info.pPrivateDriverData = data.as_mut_ptr().cast();
        info.PrivateDriverDataSize = data.len() as u32;
        if let Some(source) = primary {
            info.VidPnSourceId = source;
            info.Flags.__bindgen_anon_1.set_Primary(1);
        }
        let mut args: D3DDDICB_ALLOCATE = core::mem::zeroed();
        args.hResource = runtime;
        args.NumAllocations = 1;
        args.__bindgen_anon_1.pAllocationInfo2 = &mut info;
        let result = callback(handle, &mut args);
        // Creation may fail for want of memory, but the runtime removes the
        // device for any other error, the video memory one included.
        if result == THUFUR_OUT_OF_VIDEO_MEMORY {
            return Err(THUFUR_OUTOFMEMORY);
        }
        if result < 0 {
            return Err(result);
        }
        if info.hAllocation == 0 {
            return Err(THUFUR_FAIL);
        }
        let metadata = metadata::Resource::decode(&data, SEGMENT_CEILING).filter(|m| {
            m.mob != metadata::UNASSIGNED
                && m.description == requested.description
                && m.surface == requested.surface
        });
        let Some(metadata) = metadata else {
            let cleanup = release(
                device,
                if existing {
                    core::ptr::null_mut()
                } else {
                    runtime
                },
                info.hAllocation,
            );
            return Err(if cleanup < 0 { cleanup } else { THUFUR_FAIL });
        };
        Ok(Resource::new(runtime, info.hAllocation, metadata, None))
    }
}

pub(super) extern "system" fn private_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D11DDIARG_CREATERESOURCE,
) -> SIZE_T {
    Storage::private_bytes()
}
pub(super) extern "system" fn opened_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D10DDIARG_OPENRESOURCE,
) -> SIZE_T {
    Storage::private_bytes()
}

pub(super) unsafe extern "system" fn create(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11DDIARG_CREATERESOURCE,
    output: D3D10DDI_HRESOURCE,
    runtime: D3D10DDI_HRTRESOURCE,
) {
    // SAFETY: The runtime retains typed inputs, callbacks and resource storage.
    // A failed CreateResource will not receive DestroyResource, so cleanup
    // happens before reporting the error. Private storage stays unpublished.
    unsafe {
        let mut owned = None;
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let storage = Storage::pointer(output.pDrvPrivate)?;
            if storage.is_null() {
                return Err(THUFUR_INVALIDARG);
            }
            let requested = describe(args)?;
            if args.SampleDesc.Count > 1
                && device::sample_counts(device, requested.surface.format) & args.SampleDesc.Count
                    == 0
            {
                return Err(THUFUR_NOTIMPL);
            }
            if args.Usage == THUFUR_UMD_IMMUTABLE && args.pInitialDataUP.is_null() {
                return Err(THUFUR_INVALIDARG);
            }
            let housed = if house::eligible(args, &requested) {
                house::take(device, runtime.handle, requested)?
            } else {
                None
            };
            let mut resource = match housed {
                Some(resource) => resource,
                None => allocate(
                    device,
                    runtime.handle,
                    requested,
                    args.pPrimaryDesc.as_ref().map(|p| p.VidPnSourceId),
                    false,
                )?,
            };
            owned = Some(resource);
            resource.map_access = args.MapFlags;
            resource.usage = args.Usage;
            resource.generate_mips = args.MiscFlags & THUFUR_UMD_GEN_MIPS != 0;
            if !args.pInitialDataUP.is_null() {
                if !args.pInitialDataUP.is_aligned() {
                    return Err(THUFUR_INVALIDARG);
                }
                let data = core::slice::from_raw_parts(
                    args.pInitialDataUP,
                    (requested.surface.levels * requested.surface.layers.max(1)) as usize,
                );
                // A shared page is written only by ordered copies.
                if requested.description.flags & allocation::CPU_VISIBLE != 0
                    && resource.slot.is_none()
                {
                    initialize(device, resource, data)?;
                } else {
                    initialize_shared(device, resource, data)?;
                }
            }
            storage.write(Storage::new(resource));
            if let Some(primary) = args.pPrimaryDesc.as_mut() {
                primary.DriverFlags = 0;
            }
            Ok(())
        })();
        if let Err(result) = result {
            let cleanup = match owned {
                Some(resource) if resource.slot.is_some() => {
                    device::execute(device, |_, execution| {
                        execution.house.free(&resource);
                        Ok(())
                    })
                    .err()
                    .unwrap_or(THUFUR_OK)
                }
                Some(resource) => release(device, runtime.handle, resource.allocation),
                None => THUFUR_OK,
            };
            device::error(device, if cleanup < 0 { cleanup } else { result });
        }
    }
}

pub(super) unsafe extern "system" fn open(
    device: D3D10DDI_HDEVICE,
    args: *const D3D10DDIARG_OPENRESOURCE,
    output: D3D10DDI_HRESOURCE,
    runtime: D3D10DDI_HRTRESOURCE,
) {
    // SAFETY: The runtime has opened these OS allocations and retains the
    // returned per-allocation metadata. U2 needs no per-resource private blob.
    unsafe {
        let mut owned = None;
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            if args.NumAllocations != 1 || args.PrivateDriverDataSize != 0 {
                return Err(THUFUR_NOTIMPL);
            }
            let info = args
                .__bindgen_anon_1
                .pOpenAllocationInfo2
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            owned = (info.hAllocation != 0).then_some(info.hAllocation);
            let metadata = decode(info.pPrivateDriverData, info.PrivateDriverDataSize)?;
            let storage = Storage::pointer(output.pDrvPrivate)?;
            if storage.is_null() || info.hAllocation == 0 || metadata.mob == metadata::UNASSIGNED {
                return Err(THUFUR_INVALIDARG);
            }
            if metadata.surface.layers > 1
                || metadata.surface.dimensions[2] != 1
                || metadata.surface.flags & 1 != 0
            {
                return Err(THUFUR_NOTIMPL);
            }
            storage.write(Storage::new(Resource::new(
                runtime.handle,
                info.hAllocation,
                metadata,
                None,
            )));
            Ok(())
        })();
        if let Err(result) = result {
            let cleanup = if let Some(allocation) = owned {
                release(device, runtime.handle, allocation)
            } else if !runtime.handle.is_null() {
                release(device, runtime.handle, 0)
            } else {
                THUFUR_OK
            };
            device::error(device, if cleanup < 0 { cleanup } else { result });
        }
    }
}

pub(super) unsafe extern "system" fn destroy(
    device: D3D10DDI_HDEVICE,
    resource: D3D10DDI_HRESOURCE,
) {
    // SAFETY: The runtime calls this once for a successfully published resource.
    unsafe {
        let storage = match Storage::pointer(resource.pDrvPrivate) {
            Ok(pointer) if !pointer.is_null() => &*pointer,
            result => {
                device::error(device, result.err().unwrap_or(THUFUR_INVALIDARG));
                return;
            }
        };
        let snapshot = storage.snapshot();
        // Metadata is safe to drop even when device removal leaves OS-owned
        // allocations for device cleanup. Do not leak a rename vector on error.
        let pool = storage.pool.take();
        let _mapping = storage.mapping.take();
        if snapshot.mapped != 0 {
            let (handle, callbacks) = device::kernel(device);
            let result = (*callbacks)
                .pfnUnlock2Cb
                .map(|f| {
                    f(
                        handle,
                        &D3DDDICB_UNLOCK2 {
                            hAllocation: snapshot.allocation,
                        },
                    )
                })
                .unwrap_or(THUFUR_NOTIMPL);
            if result < 0 {
                device::error(device, result);
                return;
            }
        }
        if snapshot.slot.is_some() {
            let freed = device::execute(device, |_, execution| {
                execution.forget_ring(storage);
                execution.house.free(&snapshot);
                Ok(())
            });
            if let Err(error) = freed {
                device::error(device, error);
            }
            return;
        }
        let submitted = device::execute(device, |kernel, execution| {
            // Deallocate2 closes CPU handles now, so a batch that names one is
            // submitted first; VidMm keeps submitted GPU users alive. Retired
            // slots must not Evict these closed handles.
            let backings = pool.iter().flat_map(|pool| &pool.backings);
            if execution.names(snapshot.allocation)
                || backings.into_iter().any(|b| execution.names(b.allocation))
            {
                execution.flush(kernel)?;
            }
            execution.forget_allocation(snapshot.allocation);
            execution.forget_ring(&*storage);
            if let Some(pool) = &pool {
                for backing in &pool.backings {
                    execution.forget_allocation(backing.allocation);
                }
                execution.versions = execution
                    .versions
                    .saturating_sub(pool.backings.len().saturating_sub(1));
            }
            Ok(())
        });
        if submitted.is_err() {
            device::error(device, THUFUR_DEVICE_REMOVED);
            return;
        }
        let result = release(device, snapshot.runtime, snapshot.allocation);
        if result < 0 {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn copy(
    device: D3D10DDI_HDEVICE,
    destination: D3D10DDI_HRESOURCE,
    source: D3D10DDI_HRESOURCE,
) {
    // SAFETY: The runtime retains both resource objects through the DDI.
    unsafe {
        let result = (|| {
            ring::settle_handle(device, source)?;
            ring::settle_handle(device, destination)?;
            let source = Storage::snapshot_of(source)?;
            let destination = Storage::snapshot_of(destination)?;
            if source.mapped != 0
                || destination.mapped != 0
                || destination.usage == THUFUR_UMD_IMMUTABLE
                || (source.allocation, source.slot) == (destination.allocation, destination.slot)
            {
                return Err(THUFUR_INVALIDARG);
            }
            // A housed buffer is a range of its page, not the whole surface.
            if source.slot.is_some() || destination.slot.is_some() {
                let size = source.metadata.surface.dimensions;
                if source.metadata.surface.format != destination.metadata.surface.format
                    || size != destination.metadata.surface.dimensions
                {
                    return Err(THUFUR_INVALIDARG);
                }
                return copy_box(
                    device,
                    (destination, 0),
                    [0; 3],
                    (source, 0),
                    [0, 0, 0, size[0], 1, 1],
                    true,
                );
            }
            let conversion = metadata::conversion_blocks(
                source.metadata.surface.format,
                destination.metadata.surface.format,
            );
            let dimensions_match = if conversion.is_some() {
                (0..source.metadata.surface.levels).all(|level| {
                    let [w, h, d] = source
                        .metadata
                        .surface
                        .dimensions
                        .map(|n| (n >> level).max(1));
                    let [tw, th, td] = destination
                        .metadata
                        .surface
                        .dimensions
                        .map(|n| (n >> level).max(1));
                    metadata::row_layout(source.metadata.surface.format, w, h)
                        == metadata::row_layout(destination.metadata.surface.format, tw, th)
                        && d == td
                })
            } else {
                source.metadata.surface.dimensions == destination.metadata.surface.dimensions
            };
            if source.native_dimension() != destination.native_dimension()
                || conversion.is_none()
                    && !metadata::copy_compatible(
                        source.metadata.surface.format,
                        destination.metadata.surface.format,
                    )
                || !dimensions_match
                || source.metadata.surface.levels != destination.metadata.surface.levels
                || source.metadata.surface.samples != destination.metadata.surface.samples
                || conversion.is_some() && source.metadata.surface.samples > 1
                || source.metadata.surface.layers.max(1)
                    != destination.metadata.surface.layers.max(1)
            {
                return Err(THUFUR_NOTIMPL);
            }
            device::execute(device, |kernel, execution| {
                let copy = [destination.metadata.id, source.metadata.id];
                let readback = [destination.metadata.id];
                let command = if conversion.is_some() { 1243 } else { 1179 };
                let packets = [(command, copy.as_slice()), (1104, readback.as_slice())];
                let count = if destination.usage == THUFUR_UMD_STAGING {
                    2
                } else {
                    1
                };
                execution.append_many_written(
                    kernel,
                    &packets[..count],
                    &[source.allocation, destination.allocation],
                    destination.written_primary().as_slice(),
                )
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
