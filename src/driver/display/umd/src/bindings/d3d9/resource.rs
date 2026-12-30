use super::super::{execution::MappingAccess, raw::*, resource as d3d11};
use super::device::Device;
use super::format;
use crate::protocol::allocation::{self, resource as metadata};
use crate::protocol::svga3d::{
    SVGA_3D_CMD_GENERATE_MIPMAPS, SVGA_3D_CMD_READBACK_GB_SURFACE, SVGA_3D_CMD_UPDATE_GB_SURFACE,
};
use core::{cell::Cell, ffi::c_void, ptr};

const RENDER_TARGET: u32 = 1;
const Z_BUFFER: u32 = 1 << 1;
const DYNAMIC: u32 = 1 << 2;
const AUTOGEN_MIPMAP: u32 = 1 << 4;
const SHARED: u32 = 1 << 11;
const PRIMARY: u32 = 1 << 15;
const CUBE_MAP: u32 = 1 << 17;
const VOLUME: u32 = 1 << 18;
const VERTEX_BUFFER: u32 = 1 << 19;
const INDEX_BUFFER: u32 = 1 << 20;
const LOCK_NO_OVERWRITE: u32 = 1 << 2;
const LOCK_DISCARD: u32 = 1 << 3;
const LOCK_RANGE: u32 = 1 << 4;
const LOCK_AREA: u32 = 1 << 5;
const LOCK_BOX: u32 = 1 << 6;
const LOCK_DO_NOT_WAIT: u32 = 1 << 9;
const SYSTEM_MEMORY: u32 = 1;
const A8R8G8B8: u32 = 21;
const X8R8G8B8: u32 = 22;

#[derive(Clone, Copy)]
struct Memory {
    data: *mut u8,
    pitch: u32,
    slice: u32,
}

struct Version {
    allocation: u32,
    metadata: metadata::Resource,
    cpu: *mut u8,
}

const VERSION_BYTES: u64 = 32 << 20;

pub(super) struct Resource {
    runtime: HANDLE,
    pub(super) allocation: u32,
    original: u32,
    metadata: metadata::Resource,
    flags: u32,
    memory: Vec<Memory>,
    cpu: *mut u8,
    pub(super) written: Cell<bool>,
    presented: u64,
    presented_writable: bool,
    versions: Vec<Version>,
}

impl Resource {
    pub(super) fn internal(allocation: u32, metadata: metadata::Resource) -> Self {
        Self {
            runtime: ptr::null_mut(),
            allocation,
            original: allocation,
            metadata,
            flags: 0,
            memory: Vec::new(),
            cpu: ptr::null_mut(),
            written: Cell::new(false),
            presented: 0,
            presented_writable: false,
            versions: Vec::new(),
        }
    }
    pub(super) fn surface(&self) -> u32 {
        self.metadata.id
    }
    pub(super) fn svga_format(&self) -> u32 {
        self.metadata.surface.format
    }
    pub(super) fn system(&self) -> bool {
        self.allocation == 0
    }
    pub(super) fn targetable(&self) -> bool {
        self.flags & (RENDER_TARGET | Z_BUFFER) != 0
    }
    pub(super) fn primary(&self) -> bool {
        self.flags & PRIMARY != 0
    }
    fn levels(&self) -> u32 {
        self.metadata.surface.levels
    }
    pub(super) fn face_level(&self, index: u32) -> Result<(u32, u32), HRESULT> {
        let faces = if self.metadata.surface.flags & 1 != 0 {
            6
        } else {
            1
        };
        (index < self.levels() * faces)
            .then(|| (index / self.levels(), index % self.levels()))
            .ok_or(THUFUR_INVALIDARG)
    }
    pub(super) fn extent(&self, index: u32) -> Option<[u32; 3]> {
        Some(self.metadata.surface.subresource(index)?.dimensions)
    }
    /// # Safety
    /// For an allocation, `cpu` is its live mapping.
    unsafe fn bytes(&self, index: u32) -> Option<Memory> {
        if self.system() {
            return self.memory.get(index as usize).copied();
        }
        let s = self.metadata.surface.subresource(index)?;
        Some(Memory {
            // SAFETY: The subresource lies inside the mapped allocation.
            data: unsafe { self.cpu.add(s.offset as usize) },
            pitch: s.row_pitch,
            slice: s.slice_pitch,
        })
    }

    /// Points a dynamic resource the GPU may still read at an idle version,
    /// so a discard leaves queued draws their bytes; waits when the device
    /// has no version to spare.
    ///
    /// # Safety
    /// The runtime retains the device and the resource.
    unsafe fn rename(&mut self, d: &Device) -> Result<(), HRESULT> {
        // SAFETY: Every allocation named is this resource's own.
        unsafe {
            let busy = |allocation: u32| d.execute(|_, execution| execution.busy(allocation));
            if !busy(self.allocation)? {
                return Ok(());
            }
            let mut idle = None;
            for (i, version) in self.versions.iter().enumerate() {
                if !busy(version.allocation)? {
                    idle = Some(i);
                    break;
                }
            }
            let index = match idle {
                Some(index) => index,
                None => {
                    let limit = (VERSION_BYTES / self.metadata.description.bytes.max(1))
                        .clamp(3, 512) as usize;
                    let spare =
                        d.execute(|_, execution| Ok(execution.versions < d3d11::DEVICE_VERSIONS))?;
                    let requested = metadata::Resource {
                        mob: metadata::UNASSIGNED,
                        id: metadata::UNASSIGNED,
                        ..self.metadata
                    };
                    let made = if self.versions.len() + 1 < limit && spare {
                        match d3d11::allocate(d.handle(), ptr::null_mut(), requested, None, true) {
                            Ok(made) => Some(made),
                            Err(THUFUR_OUTOFMEMORY) => None,
                            Err(error) => return Err(error),
                        }
                    } else {
                        None
                    };
                    let Some(made) = made else {
                        let allocation = self.allocation;
                        return d.execute(|kernel, execution| {
                            execution.wait_allocation(kernel, allocation)
                        });
                    };
                    d.execute(|_, execution| {
                        execution.versions += 1;
                        Ok(())
                    })?;
                    self.versions.push(Version {
                        allocation: made.allocation,
                        metadata: made.metadata,
                        cpu: ptr::null_mut(),
                    });
                    self.versions.len() - 1
                }
            };
            let version = &mut self.versions[index];
            core::mem::swap(&mut self.allocation, &mut version.allocation);
            core::mem::swap(&mut self.metadata, &mut version.metadata);
            core::mem::swap(&mut self.cpu, &mut version.cpu);
            Ok(())
        }
    }

    /// # Safety
    /// The device retains the allocation.
    unsafe fn map(&mut self, d: &Device) -> Result<(), HRESULT> {
        if self.system() || !self.cpu.is_null() {
            return Ok(());
        }
        let allocation = self.allocation;
        // SAFETY: The runtime retains the allocation through this lock.
        self.cpu = unsafe { d.execute(|kernel, _| kernel.lock(allocation))? };
        Ok(())
    }

    /// # Safety
    /// The device retains the allocation.
    pub(super) unsafe fn settle(
        &mut self,
        d: &Device,
        read: bool,
        wait: bool,
    ) -> Result<(), HRESULT> {
        if self.system() {
            return Ok(());
        }
        let allocation = self.allocation;
        // SAFETY: The runtime retains the device and allocation.
        unsafe {
            if read && self.written.get() {
                d.emit(
                    &[(SVGA_3D_CMD_READBACK_GB_SURFACE, &[self.surface()])],
                    &[allocation],
                )?;
                self.written.set(false);
            }
            let busy = d.execute(|_, execution| execution.busy(allocation))?;
            if busy {
                if !wait {
                    return Err(THUFUR_WAS_STILL_DRAWING);
                }
                d.execute(|kernel, execution| execution.wait_allocation(kernel, allocation))?;
            }
            self.map(d)
        }
    }

    /// # Safety
    /// The device retains the allocation; its GPU VA range is its own.
    pub(super) unsafe fn map_presentation(
        &mut self,
        d: &Device,
        access: MappingAccess,
    ) -> Result<(), HRESULT> {
        let write = access == MappingAccess::Write;
        if self.presented != 0 && (!write || self.presented_writable) {
            return Ok(());
        }
        let (allocation, bytes, address) = (
            self.allocation,
            self.metadata.description.bytes,
            self.presented,
        );
        // SAFETY: The allocation is live and only this resource uses its GPU address.
        let address = unsafe {
            d.execute(|kernel, _| {
                let (address, paging) = kernel.map(allocation, bytes, address, access)?;
                if paging != 0 {
                    kernel.wait_gpu(kernel.paging, paging)?;
                }
                Ok(address)
            })?
        };
        self.presented = address;
        self.presented_writable |= write;
        Ok(())
    }

    /// Shared resources may be GPU-only.
    pub(super) fn mappable(&self) -> bool {
        self.system() || self.metadata.description.flags & allocation::CPU_VISIBLE != 0
    }

    /// The caller must free the returned staging resource.
    ///
    /// # Safety
    /// The runtime retains the device.
    pub(super) unsafe fn staging(&self, d: &Device) -> Result<Resource, HRESULT> {
        let mut requested = metadata::Resource {
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
            ..self.metadata
        };
        requested.description.flags |= allocation::CPU_VISIBLE;
        // SAFETY: A live device allocates driver-owned storage without a runtime handle.
        let made = unsafe { d3d11::allocate(d.handle(), ptr::null_mut(), requested, None, true)? };
        let mut staging = Resource::internal(made.allocation, made.metadata);
        staging.flags = self.flags & !SHARED;
        Ok(staging)
    }

    /// Windows defers destruction past queued commands that use the allocation.
    ///
    /// # Safety
    /// The runtime retains the device; nothing else holds the resource.
    pub(super) unsafe fn free(self, d: &Device) -> Result<(), HRESULT> {
        let (allocation, cpu) = (self.allocation, self.cpu);
        // SAFETY: This is the last owner. Pending references are flushed before release.
        unsafe {
            d.execute(|kernel, execution| {
                if !cpu.is_null() {
                    kernel.unlock(allocation)?;
                }
                if execution.names(allocation) {
                    execution.flush(kernel)?;
                }
                execution.forget_allocation(allocation);
                Ok(())
            })?;
            let result = d3d11::release(d.handle(), ptr::null_mut(), allocation);
            if result < 0 { Err(result) } else { Ok(()) }
        }
    }

    /// # Safety
    /// The device retains the allocation.
    pub(super) unsafe fn updated(&self, d: &Device) -> Result<(), HRESULT> {
        if self.system() {
            return Ok(());
        }
        // SAFETY: A non-system resource has a live surface and allocation.
        unsafe {
            d.emit(
                &[(SVGA_3D_CMD_UPDATE_GB_SURFACE, &[self.surface()])],
                &[self.allocation],
            )
        }
    }

    /// # Safety
    /// Both resources are settled for this access.
    pub(super) unsafe fn copy_rows(
        &self,
        index: u32,
        from: [u32; 2],
        target: &Resource,
        target_index: u32,
        to: [u32; 2],
        size: [u32; 3],
    ) -> Result<(), HRESULT> {
        let format = self.svga_format();
        let [row, rows] =
            metadata::row_layout(format, size[0], size[1]).ok_or(THUFUR_INVALIDARG)?;
        let block = if metadata::compressed_bytes(format).is_some() {
            4
        } else {
            1
        };
        let unit = metadata::row_layout(format, block, block).ok_or(THUFUR_INVALIDARG)?[0];
        // SAFETY: Both mappings and runtime memory cover their subresources.
        unsafe {
            let (s, t) = (
                self.bytes(index).ok_or(THUFUR_INVALIDARG)?,
                target.bytes(target_index).ok_or(THUFUR_INVALIDARG)?,
            );
            for z in 0..size[2] {
                for y in 0..rows {
                    let source = s.data.add(
                        (z * s.slice + (from[1] / block + y) * s.pitch + from[0] / block * unit)
                            as usize,
                    );
                    let destination = t.data.add(
                        (z * t.slice + (to[1] / block + y) * t.pitch + to[0] / block * unit)
                            as usize,
                    );
                    ptr::copy(source, destination, row as usize);
                }
            }
        }
        Ok(())
    }
}

/// # Safety
/// The runtime retains the resource through the DDI.
pub(super) unsafe fn of<'a>(handle: HANDLE) -> Result<&'a mut Resource, HRESULT> {
    // SAFETY: The handle is this module's boxed resource.
    unsafe { handle.cast::<Resource>().as_mut().ok_or(THUFUR_INVALIDARG) }
}

fn describe(
    flags: u32,
    d3d: u32,
    levels: u32,
    surface: &D3DDDI_SURFACEINFO,
) -> Result<metadata::Surface, HRESULT> {
    let buffer = matches!(d3d, format::VERTEX_DATA | format::INDEX16 | format::INDEX32)
        || flags & (VERTEX_BUFFER | INDEX_BUFFER) != 0;
    if buffer {
        let index = flags & INDEX_BUFFER != 0 || matches!(d3d, format::INDEX16 | format::INDEX32);
        let hints = (4 * u64::from(flags & DYNAMIC != 0)) | if index { 8 } else { 16 };
        return Ok(metadata::Surface {
            flags: hints,
            format: format::BUFFER,
            levels: 1,
            dimensions: [surface.Width, 1, 1],
            layers: 0,
            pitch: 0,
            samples: 1,
            sample_pattern: 0,
            buffer_stride: 0,
        });
    }
    let svga = format::find(d3d).ok_or(THUFUR_NOTAVAILABLE)?.svga;
    let mut hints = 32u64;
    if flags & RENDER_TARGET != 0 {
        hints |= 64;
    }
    if flags & Z_BUFFER != 0 {
        hints = 128;
    }
    if flags & DYNAMIC != 0 {
        hints |= 4;
    }
    if flags & AUTOGEN_MIPMAP != 0 {
        hints |= 1 << 10;
    }
    if flags & CUBE_MAP != 0 {
        hints |= 1;
    }
    let volume = flags & VOLUME != 0;
    if volume {
        hints |= 1 << 15;
    }
    // An opener reads a shared surface through D3D11 views: DWM samples
    // flip-model back buffers, so they carry the shader-resource and
    // render-target binds D3D11 surfaces have.
    if flags & SHARED != 0 {
        hints |= 1 << 23;
        if flags & RENDER_TARGET != 0 {
            hints |= 1 << 24;
        }
    }
    Ok(metadata::Surface {
        flags: hints,
        format: svga,
        levels: levels.max(1),
        dimensions: [
            surface.Width,
            surface.Height.max(1),
            if volume { surface.Depth.max(1) } else { 1 },
        ],
        layers: 0,
        pitch: 0,
        samples: 1,
        sample_pattern: 0,
        buffer_stride: 0,
    })
}

struct Request<'a> {
    format: u32,
    pool: u32,
    samples: u32,
    surfaces: &'a [D3DDDI_SURFACEINFO],
    levels: u32,
    flags: u32,
    source: u32,
    runtime: HANDLE,
}

/// # Safety
/// The runtime retains the device and the typed input.
unsafe fn create_with(device: HANDLE, request: Request) -> Result<*mut Resource, HRESULT> {
    let Request {
        format,
        pool,
        samples,
        surfaces,
        levels,
        flags,
        source,
        runtime,
    } = request;
    // SAFETY: Runtime-owned inputs stay live; nothing is published on error.
    unsafe {
        let d = Device::of(device)?;
        if samples > 1 {
            return Err(THUFUR_NOTAVAILABLE);
        }
        let first = surfaces.first().ok_or(THUFUR_INVALIDARG)?;
        let surface = describe(flags, format, levels, first)?;
        let bytes = surface.bytes().ok_or(THUFUR_INVALIDARG)?;
        let mut resource = Resource {
            runtime,
            allocation: 0,
            original: 0,
            metadata: metadata::Resource {
                description: allocation::Description::default(),
                surface,
                mob: metadata::UNASSIGNED,
                id: metadata::UNASSIGNED,
            },
            flags,
            memory: Vec::new(),
            cpu: ptr::null_mut(),
            written: Cell::new(false),
            presented: 0,
            presented_writable: false,
            versions: Vec::new(),
        };
        if pool == SYSTEM_MEMORY {
            for s in surfaces {
                resource.memory.push(Memory {
                    data: s.pSysMem.cast_mut().cast(),
                    pitch: s.SysMemPitch,
                    slice: s.SysMemSlicePitch,
                });
            }
            return Ok(Box::into_raw(Box::new(resource)));
        }
        let primary = flags & PRIMARY != 0;
        // NotLockable only promises the application will not lock; the
        // runtime still reads render targets back through the CPU. Windows
        // cannot share a CPU-visible allocation, so a shared one is GPU-only,
        // as D3D11's are.
        let cpu = if flags & SHARED == 0 || primary {
            allocation::CPU_VISIBLE
        } else {
            0
        };
        // A single-level BGRA image carries its layout, as DXGI's do: the OS
        // describes Present's source and destination by it.
        let image = matches!(format, A8R8G8B8 | X8R8G8B8)
            && surface.levels == 1
            && flags & (CUBE_MAP | VOLUME | VERTEX_BUFFER | INDEX_BUFFER) == 0;
        let description = if image {
            let primary = if primary { allocation::PRIMARY } else { 0 };
            let [width, height, _] = surface.dimensions;
            let described = allocation::Description::surface(width, height, format, cpu | primary)
                .ok_or(THUFUR_INVALIDARG)?;
            // A pitched guest-backed surface, as D3D11 makes them.
            resource.metadata.surface.flags |= 1 << 12;
            resource.metadata.surface.pitch = described.pitch;
            described
        } else if primary {
            return Err(THUFUR_INVALIDARG);
        } else {
            allocation::Description {
                flags: cpu,
                bytes,
                ..Default::default()
            }
        };
        resource.metadata.description = description;
        let allocated = d3d11::allocate(
            d.handle(),
            runtime,
            resource.metadata,
            primary.then_some(source),
            false,
        )?;
        resource.allocation = allocated.allocation;
        resource.original = allocated.allocation;
        resource.metadata = allocated.metadata;
        resource.written.set(resource.targetable());
        Ok(Box::into_raw(Box::new(resource)))
    }
}

pub(super) unsafe extern "system" fn create(
    device: HANDLE,
    args: *mut D3DDDIARG_CREATERESOURCE,
) -> HRESULT {
    // SAFETY: The runtime retains its typed arguments through the DDI.
    unsafe {
        let Some(a) = args.as_mut() else {
            return THUFUR_INVALIDARG;
        };
        let surfaces = core::slice::from_raw_parts(a.pSurfList, a.SurfCount as usize);
        let request = Request {
            format: a.Format as u32,
            pool: a.Pool as u32,
            samples: a.MultisampleType as u32,
            surfaces,
            levels: a.MipLevels,
            flags: a.Flags.__bindgen_anon_1.Value,
            source: a.VidPnSourceId,
            runtime: a.hResource,
        };
        match create_with(device, request) {
            Ok(resource) => {
                a.hResource = resource.cast();
                THUFUR_OK
            }
            Err(error) => error,
        }
    }
}

pub(super) unsafe extern "system" fn create2(
    device: HANDLE,
    args: *mut D3DDDIARG_CREATERESOURCE2,
) -> HRESULT {
    // SAFETY: As for CreateResource.
    unsafe {
        let Some(a) = args.as_mut() else {
            return THUFUR_INVALIDARG;
        };
        let surfaces = core::slice::from_raw_parts(a.pSurfList, a.SurfCount as usize);
        let request = Request {
            format: a.Format as u32,
            pool: a.Pool as u32,
            samples: a.MultisampleType as u32,
            surfaces,
            levels: a.MipLevels,
            flags: a.Flags.__bindgen_anon_1.Value,
            source: a.VidPnSourceId,
            runtime: a.hResource,
        };
        match create_with(device, request) {
            Ok(resource) => {
                a.hResource = resource.cast();
                THUFUR_OK
            }
            Err(error) => error,
        }
    }
}

pub(super) unsafe extern "system" fn open(
    device: HANDLE,
    args: *mut D3DDDIARG_OPENRESOURCE,
) -> HRESULT {
    // SAFETY: The runtime has opened the allocation and retains its metadata
    // through the call.
    unsafe {
        let Some(a) = args.as_mut() else {
            return THUFUR_INVALIDARG;
        };
        let result = (|| {
            Device::of(device)?;
            if a.NumAllocations != 1 {
                return Err(THUFUR_NOTIMPL);
            }
            let info = a
                .__bindgen_anon_1
                .pOpenAllocationInfo
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            let metadata = d3d11::decode(info.pPrivateDriverData, info.PrivateDriverDataSize)?;
            if info.hAllocation == 0 || metadata.mob == metadata::UNASSIGNED {
                return Err(THUFUR_INVALIDARG);
            }
            let s = metadata.surface;
            if s.layers > 1 || s.dimensions[2] != 1 || s.flags & 1 != 0 {
                return Err(THUFUR_NOTIMPL);
            }
            let mut resource = Resource::internal(info.hAllocation, metadata);
            resource.runtime = a.hResource;
            // The SVGA render-target and depth hints.
            resource.flags = SHARED
                | if s.flags & 64 != 0 { RENDER_TARGET } else { 0 }
                | if s.flags & 128 != 0 { Z_BUFFER } else { 0 };
            // Another device may have drawn it.
            resource.written.set(resource.targetable());
            Ok(Box::into_raw(Box::new(resource)))
        })();
        match result {
            Ok(resource) => {
                a.hResource = resource.cast();
                THUFUR_OK
            }
            Err(error) => error,
        }
    }
}

pub(super) unsafe extern "system" fn destroy(device: HANDLE, resource: HANDLE) -> HRESULT {
    // SAFETY: The runtime destroys a published resource once, unbound.
    unsafe {
        let Ok(d) = Device::of(device) else {
            return THUFUR_INVALIDARG;
        };
        if resource.is_null() {
            return THUFUR_INVALIDARG;
        }
        let resource = Box::from_raw(resource.cast::<Resource>());
        if resource.system() {
            return THUFUR_OK;
        }
        let mut held = vec![(resource.allocation, resource.cpu)];
        held.extend(resource.versions.iter().map(|v| (v.allocation, v.cpu)));
        let spares = resource.versions.len();
        let result = d.execute(|kernel, execution| {
            for &(allocation, cpu) in &held {
                if !cpu.is_null() {
                    kernel.unlock(allocation)?;
                }
                // Deallocation closes the handle now: submit a batch naming it.
                if execution.names(allocation) {
                    execution.flush(kernel)?;
                }
                execution.forget_allocation(allocation);
            }
            execution.versions = execution.versions.saturating_sub(spares);
            Ok(())
        });
        if let Err(error) = result {
            return error;
        }
        // The runtime's resource owns the first allocation, wherever renames
        // left it; versions stand alone.
        let mut result = d3d11::release(d.handle(), resource.runtime, resource.original);
        for &(allocation, _) in &held {
            if allocation != resource.original {
                let released = d3d11::release(d.handle(), ptr::null_mut(), allocation);
                if result >= 0 {
                    result = released;
                }
            }
        }
        if result < 0 { result } else { THUFUR_OK }
    }
}

pub(super) unsafe extern "system" fn lock(device: HANDLE, args: *mut D3DDDIARG_LOCK) -> HRESULT {
    // SAFETY: The runtime retains the resource and output through the DDI.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_mut().ok_or(THUFUR_INVALIDARG)?;
            let r = of(a.hResource)?;
            let flags = a.Flags.__bindgen_anon_1.Value;
            let overwrite = flags & (LOCK_NO_OVERWRITE | LOCK_DISCARD) != 0;
            let read = flags & LOCK_DISCARD == 0;
            if flags & LOCK_DISCARD != 0 && r.flags & DYNAMIC != 0 {
                r.rename(d)?;
            }
            r.settle(d, read, !overwrite && flags & LOCK_DO_NOT_WAIT == 0)
                .or_else(|error| {
                    if overwrite && error == THUFUR_WAS_STILL_DRAWING {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })?;
            if overwrite {
                r.map(d)?;
            }
            let memory = r.bytes(a.SubResourceIndex).ok_or(THUFUR_INVALIDARG)?;
            let mut offset = 0usize;
            let format = r.svga_format();
            if flags & LOCK_RANGE != 0 {
                offset = a.__bindgen_anon_1.Range.Offset as usize;
            } else if flags & (LOCK_AREA | LOCK_BOX) != 0 {
                let (left, top, front) = if flags & LOCK_BOX != 0 {
                    let b = a.__bindgen_anon_1.Box;
                    (b.Left, b.Top, b.Front)
                } else {
                    let rect = a.__bindgen_anon_1.Area;
                    (rect.left as u32, rect.top as u32, 0)
                };
                let block = if metadata::compressed_bytes(format).is_some() {
                    4
                } else {
                    1
                };
                let unit = metadata::row_layout(format, block, block).ok_or(THUFUR_INVALIDARG)?[0];
                offset = (front * memory.slice + top / block * memory.pitch + left / block * unit)
                    as usize;
            }
            a.pSurfData = memory.data.add(offset).cast::<c_void>();
            a.Pitch = memory.pitch;
            a.SlicePitch = memory.slice;
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}

pub(super) unsafe extern "system" fn unlock(
    device: HANDLE,
    args: *const D3DDDIARG_UNLOCK,
) -> HRESULT {
    // SAFETY: The runtime retains the resource through the DDI.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            of(a.hResource)?.updated(d)
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}

/// UpdateTexture: every level of the source from the destination's size down.
pub(super) unsafe extern "system" fn texture_blt(
    device: HANDLE,
    args: *const D3DDDIARG_TEXBLT,
) -> HRESULT {
    // SAFETY: The runtime retains both resources through the DDI.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let source = &*(of(a.hSrcResource)? as *const Resource);
            let target = of(a.hDstResource)?;
            if source.svga_format() != target.svga_format() {
                return Err(THUFUR_INVALIDARG);
            }
            target.settle(d, false, true)?;
            let skip = source
                .levels()
                .checked_sub(target.levels())
                .ok_or(THUFUR_INVALIDARG)?;
            let rect = a.SrcRect;
            for level in 0..target.levels() {
                let from = a.CubeMapFace * source.levels() + level + skip;
                let to = a.CubeMapFace * target.levels() + level;
                let [w, h, depth] = source.extent(from).ok_or(THUFUR_INVALIDARG)?;
                let shift = |v: i32| (v.max(0) as u32) >> level;
                let x = shift(rect.left);
                let y = shift(rect.top);
                let width = (shift(rect.right).min(w).saturating_sub(x)).max(1);
                let height = (shift(rect.bottom).min(h).saturating_sub(y)).max(1);
                source.copy_rows(
                    from,
                    [x, y],
                    target,
                    to,
                    [
                        (a.DstPoint.x.max(0) as u32) >> level,
                        (a.DstPoint.y.max(0) as u32) >> level,
                    ],
                    [width, height, depth],
                )?;
            }
            target.updated(d)
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}

pub(super) unsafe extern "system" fn generate_mips(
    device: HANDLE,
    args: *const D3DDDIARG_GENERATEMIPSUBLEVELS,
) -> HRESULT {
    // SAFETY: The runtime retains the resource through the DDI.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let r = of(a.hResource)?;
            let filter = if a.Filter as u32 == 1 { 1 } else { 2 };
            r.written.set(true);
            d.emit(
                &[(SVGA_3D_CMD_GENERATE_MIPMAPS, &[r.surface(), filter])],
                &[r.allocation],
            )
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}

pub(super) unsafe extern "system" fn buffer_blt1(
    device: HANDLE,
    args: *const D3DDDIARG_BUFFERBLT1,
) -> HRESULT {
    // SAFETY: The runtime retains both buffers through the DDI.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let source = &mut *(of(a.hSrcResource)? as *mut Resource);
            let target = of(a.hDstResource)?;
            let range = a.SrcRange;
            let fits = |r: &Resource, offset: u32| {
                r.extent(0)
                    .zip(offset.checked_add(range.Size))
                    .is_some_and(|([width, ..], end)| end <= width)
            };
            if !fits(source, range.Offset) || !fits(target, a.Offset) {
                return Err(THUFUR_INVALIDARG);
            }
            if range.Size == 0 {
                return Ok(());
            }
            source.settle(d, true, true)?;
            target.settle(d, true, true)?;
            source.copy_rows(
                0,
                [range.Offset, 0],
                target,
                0,
                [a.Offset, 0],
                [range.Size, 1, 1],
            )?;
            target.updated(d)
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}

pub(super) unsafe extern "system" fn texture_blt1(
    device: HANDLE,
    args: *const D3DDDIARG_TEXBLT1,
) -> HRESULT {
    // SAFETY: The runtime retains the argument; TexBlt takes its fields.
    unsafe {
        let Some(a) = args.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        let blt = D3DDDIARG_TEXBLT {
            hDstResource: a.hDstResource,
            hSrcResource: a.hSrcResource,
            CubeMapFace: a.CubeMapFace,
            DstPoint: a.DstPoint,
            SrcRect: a.SrcRect,
        };
        texture_blt(device, &blt)
    }
}
