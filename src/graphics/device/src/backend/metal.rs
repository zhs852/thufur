//! The Metal backend: a library loaded at run time whose interface tables,
//! each from its entry point and checked against this build's layout, carry
//! the calls of the device's traits.
use super::*;
use crate::{module::Module, report};
use std::{
    ffi::{CStr, c_void},
    ptr::{self, NonNull},
};

/// A backend interface table and the entry point that gives it.
trait Table: Sized + 'static {
    const SYMBOL: &'static CStr;
    fn size(&self) -> u32;
}

/// The module's table `T`, refused when the module lacks it or lays it out
/// otherwise than this build does.
fn table<T: Table>(module: &Module) -> Result<&'static T, String> {
    let mismatch = || {
        format!(
            "Thufur host backend does not match this build: {}",
            T::SYMBOL.to_string_lossy()
        )
    };
    let entry = module.symbol(T::SYMBOL).ok_or_else(mismatch)?;
    // SAFETY: The module exports `SYMBOL` as an entry point returning
    // its table.
    let entry: extern "C" fn() -> *const T = unsafe { std::mem::transmute(entry) };
    // SAFETY: The entry point gives null or a table that lives as long
    // as the module, which `Tables` keeps beside it.
    unsafe { entry().as_ref() }
        .filter(|table| table.size() as usize == size_of::<T>())
        .ok_or_else(mismatch)
}

macro_rules! tables {
    ($($get:ident: $table:ty = $symbol:literal;)*) => {
        $(impl Table for $table {
            const SYMBOL: &'static CStr = $symbol;

            fn size(&self) -> u32 {
                self.size
            }
        })*

        /// Each table lives as long as the library.
        struct Tables {
            $($get: &'static $table,)*
            module: Module,
        }

        impl Tables {
            fn take(module: Module) -> Result<Self, String> {
                Ok(Self {
                    $($get: table::<$table>(&module)?,)*
                    module,
                })
            }
        }
    };
}

tables! {
    image_regions: ThufurSVGA3DImageIO = c"thufur_svga3d_image_io";
    image_workspace: ThufurSVGA3DImageWorkspace = c"thufur_svga3d_image_workspace";
    residency: ThufurSVGA3DResidency = c"thufur_svga3d_residency";
    async_ops: ThufurSVGA3DAsyncOps = c"thufur_svga3d_async_ops";
    backend: ThufurSVGA3DBackend = c"thufur_svga3d_backend";
    state: ThufurSVGA3DState = c"thufur_svga3d_state";
    multisample: ThufurSVGAMultisample = c"thufur_svga3d_multisample";
    queries: ThufurSVGA3DQuery = c"thufur_svga3d_query";
    query_snapshot: ThufurSVGA3DQuerySnapshot = c"thufur_svga3d_query_snapshot";
    mipmaps: ThufurSVGA3DMipmaps = c"thufur_svga3d_mipmaps";
    shaders: ThufurSVGA3DShaders = c"thufur_svga3d_shaders";
    renderer: ThufurSVGA3DRenderer = c"thufur_svga3d_renderer";
    formats: ThufurSVGA3DFormats = c"thufur_svga3d_formats";
    mip_storage: ThufurSVGA3DMipStorage = c"thufur_svga3d_mip_storage";
    blits: ThufurSVGABlit = c"thufur_svga3d_blit";
    depth_stencil: ThufurSVGA3DDepthStencil = c"thufur_svga3d_depth_stencil";
    depth_textures: ThufurSVGA3DDepthTextures = c"thufur_svga3d_depth_textures";
    targets: ThufurSVGATargets = c"thufur_svga3d_targets";
    batch: ThufurSVGA3DBatch = c"thufur_svga3d_batch";
    async_batch: ThufurSVGA3DAsyncBatch = c"thufur_svga3d_async_batch";
    completion: ThufurSVGA3DCompletion = c"thufur_svga3d_completion";
    segments: ThufurSVGA3DSegment = c"thufur_svga3d_segment";
    spaces: ThufurSVGA3DSpaces = c"thufur_svga3d_spaces";
    copies: ThufurSVGA3DCopy = c"thufur_svga3d_copy";
    recovery: ThufurSVGA3DRecovery = c"thufur_svga3d_recovery";
    geometry: ThufurSVGAGeometry = c"thufur_svga3d_geometry";
    pipelines: ThufurSVGA3DPipelines = c"thufur_svga3d_pipelines";
    async_geometry: ThufurSVGA3DAsyncGeometry = c"thufur_svga3d_async_geometry";
    stream: ThufurSVGA3DStream = c"thufur_svga3d_stream";
    sm5_api: ThufurSVGA3DSM5 = c"thufur_svga3d_sm5";
}

/// The loaded library, its tables and its context.
pub struct Metal {
    tables: Tables,
    context: *mut c_void,
}

// SAFETY: The context's calls come from the thread that holds the device;
// the library's own workers keep to themselves.
unsafe impl Send for Metal {}

impl Backend for Metal {}

impl Metal {
    /// The library at `path` with a context for `graphics_bytes` of memory,
    /// and its shader self-test's result, refusing a library that does not
    /// match this build or holds fewer images than `images`.
    pub fn open(path: &CStr, graphics_bytes: u64, images: u32) -> Result<(Self, u32), String> {
        let module = Module::open(path).map_err(|reason| {
            format!(
                "Cannot load Thufur host backend: {}",
                reason.to_string_lossy()
            )
        })?;
        let tables = Tables::take(module)?;
        let set_report = tables
            .module
            .symbol(c"thufur_svga3d_set_report")
            .ok_or("Thufur host backend does not match this build: thufur_svga3d_set_report")?;
        // SAFETY: The module exports the setter as this entry point.
        let set_report: extern "C" fn(report::BackendReport) =
            unsafe { std::mem::transmute(set_report) };
        set_report(report::backend_report);
        if images > 64 {
            let entry = tables.module.symbol(c"thufur_svga3d_image_capacity");
            let capacity = entry.map(|entry| {
                // SAFETY: The module exports the capacity as this entry point.
                let entry: extern "C" fn() -> u32 = unsafe { std::mem::transmute(entry) };
                entry()
            });
            if capacity.is_none_or(|capacity| capacity < images) {
                return Err("Thufur backend does not support selected image capacity".into());
            }
        }
        let mut selftest = 0;
        let context = (tables.backend.create.unwrap())(graphics_bytes, &mut selftest);
        if context.is_null() {
            return Err("Thufur host backend allocation or shader self-test failed".into());
        }
        Ok((Self { tables, context }, selftest))
    }
}

impl Drop for Metal {
    fn drop(&mut self) {
        (self.tables.backend.destroy.unwrap())(self.context);
    }
}

/// The native buffer a backend call made with its CPU mapping, if it did.
fn native_buffer(status: i32, handle: Handle, data: *mut c_void) -> Option<Buffer> {
    let data = NonNull::new(data.cast())?;
    (status == 0).then_some(Buffer::Native { handle, data })
}

/// A readback buffer a backend lends for the current command.
fn lent(data: *mut c_void) -> Option<NonNull<u8>> {
    NonNull::new(data.cast())
}

/// The object a call made, which `release` returns.
fn owned(status: i32, handle: Handle, release: Option<extern "C" fn(Handle)>) -> Io<Owned> {
    match status {
        0 if handle.is_null() => Err(-libc::EIO),
        0 => Ok(Owned::new(handle, release.unwrap())),
        error => Err(error),
    }
}

impl Completion for Metal {
    fn destroy(&self, node: Handle) {
        (self.tables.completion.destroy.unwrap())(self.context, node)
    }

    fn begin(&self, node: Handle, serial: u64) -> bool {
        (self.tables.completion.begin.unwrap())(self.context, node, serial) == 0
    }

    fn poll(&self, token: Handle) -> i32 {
        (self.tables.completion.poll.unwrap())(self.context, token)
    }

    fn release(&self, token: Handle) {
        (self.tables.completion.release.unwrap())(self.context, token)
    }

    fn node(&self, node: u32, serial: u64) -> Handle {
        (self.tables.completion.node.unwrap())(self.context, node, serial)
    }

    fn seal(
        &self,
        node: Handle,
        token: &mut Handle,
        wake: Option<Wake>,
        data: *mut c_void,
    ) -> bool {
        (self.tables.completion.seal.unwrap())(self.context, node, token, wake, data) == 0
    }
}

impl Segments for Metal {
    fn limit(&self) -> u64 {
        (self.tables.segments.limit.unwrap())(self.context)
    }

    fn destroy(&self, segment: Handle) {
        (self.tables.segments.destroy.unwrap())(self.context, segment)
    }

    fn create(&self, bytes: u64) -> Option<(Handle, *mut u8)> {
        let mut cpu = ptr::null_mut();
        let segment = (self.tables.segments.create.unwrap())(self.context, bytes, &mut cpu);
        (!segment.is_null()).then_some((segment, cpu.cast()))
    }

    #[allow(clippy::too_many_arguments)]
    fn store(
        &self,
        segment: Handle,
        sid: u32,
        from: &ThufurBlitRect,
        to: &ThufurBlitRect,
        part: &ThufurBlitRect,
        offset: u64,
        pitch: u32,
    ) -> i32 {
        (self.tables.segments.store.unwrap())(
            self.context,
            segment,
            sid,
            from,
            to,
            part,
            offset,
            pitch,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn load(
        &self,
        buffer: Handle,
        offset: u32,
        pitch: u32,
        slice: u32,
        sid: u32,
        face: u32,
        level: u32,
        image: &[u32; 6],
    ) -> i32 {
        (self.tables.segments.load.unwrap())(
            self.context,
            buffer,
            offset,
            pitch,
            slice,
            sid,
            face,
            level,
            image.as_ptr(),
        )
    }

    fn buffer(&self, segment: Handle, offset: u64, bytes: u32, tracked: bool) -> Option<Buffer> {
        let (mut handle, mut data) = (ptr::null_mut(), ptr::null_mut());
        let status = (self.tables.segments.buffer.unwrap())(
            self.context,
            segment,
            offset,
            bytes,
            u32::from(tracked),
            &mut handle,
            &mut data,
        );
        native_buffer(status, handle, data)
    }
}

impl Spaces for Metal {
    fn destroy(&self, space: Handle) {
        (self.tables.spaces.destroy.unwrap())(self.context, space)
    }

    fn forget(&self, slot: u32) {
        (self.tables.spaces.forget.unwrap())(self.context, slot)
    }

    fn window_bits(&self) -> u32 {
        (self.tables.spaces.window_bits.unwrap())(self.context)
    }

    fn binding_tier(&self) -> u32 {
        (self.tables.spaces.binding_tier.unwrap())(self.context)
    }

    fn features(&self) -> u64 {
        (self.tables.spaces.features.unwrap())(self.context)
    }

    fn unmapped_tiles_linger(&self) -> bool {
        true
    }

    fn format_features(&self, format: u32) -> u64 {
        (self.tables.spaces.format_features.unwrap())(self.context, format)
    }

    fn create(&self, segment: Handle) -> Option<Handle> {
        let space = (self.tables.spaces.create.unwrap())(self.context, segment);
        (!space.is_null()).then_some(space)
    }

    fn map(&self, space: Handle, va: u64, offset: u64, bytes: u64) -> R {
        let status = (self.tables.spaces.map.unwrap())(self.context, space, va, offset, bytes);
        if status == 0 {
            Ok(())
        } else {
            Err(c"VA mapping failed")
        }
    }

    fn unmap(&self, space: Handle, va: u64, bytes: u64, spare: u64) -> R {
        let status = (self.tables.spaces.unmap.unwrap())(self.context, space, va, bytes, spare);
        if status == 0 {
            Ok(())
        } else {
            Err(c"VA unmapping failed")
        }
    }

    fn window(&self, space: Handle, va: u64) -> Option<Handle> {
        let window = (self.tables.spaces.window.unwrap())(self.context, space, va);
        (!window.is_null()).then_some(window)
    }

    fn stream_target(&self, space: Handle, va: u64, filled: u64) -> Option<Handle> {
        let target = (self.tables.spaces.stream_target.unwrap())(self.context, space, va, filled);
        (!target.is_null()).then_some(target)
    }

    fn view(&self, space: Handle, index: u32, view: &ThufurSpaceView) -> R {
        let status = (self.tables.spaces.view.unwrap())(self.context, space, index, view);
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 view is invalid")
        }
    }

    fn clear_view(&self, space: Handle, index: u32) {
        (self.tables.spaces.view.unwrap())(self.context, space, index, std::ptr::null());
    }

    fn sampler(&self, space: Handle, index: u32, sampler: &ThufurSM5Sampler) -> R {
        let status = (self.tables.spaces.sampler.unwrap())(self.context, space, index, sampler);
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 sampler is invalid")
        }
    }

    fn root(&self, space: Handle, block: &mut ThufurRootBlock) {
        (self.tables.spaces.root.unwrap())(self.context, space, block);
    }

    #[allow(clippy::too_many_arguments)]
    fn place(
        &self,
        segment: Handle,
        slot: u32,
        offset: u64,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> R {
        let status = (self.tables.spaces.place.unwrap())(
            self.context,
            segment,
            slot,
            offset,
            format,
            width,
            height,
            depth,
            kind,
            mips,
            samples,
        );
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 surface cannot be placed")
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self,
        segment: Handle,
        slot: u32,
        offset: u64,
        room: u64,
        size: [u32; 3],
        kind: thufur_svga::mips::TextureKind,
        format: u32,
        levels: u32,
        samples: u32,
        atomic_views: bool,
    ) -> bool {
        let [width, height, depth] = size;
        (self.tables.spaces.settle.unwrap())(
            self.context,
            segment,
            slot,
            offset,
            room,
            width,
            height,
            depth,
            kind as u32,
            format,
            levels,
            samples,
            atomic_views.into(),
        ) == 0
    }

    #[allow(clippy::too_many_arguments)]
    fn placed_size(
        &self,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> Option<(u64, u32)> {
        let mut alignment = 0;
        let bytes = (self.tables.spaces.placed_size.unwrap())(
            self.context,
            format,
            width,
            height,
            depth,
            kind,
            mips,
            samples,
            &mut alignment,
        );
        (bytes != 0).then_some((bytes, alignment))
    }

    #[allow(clippy::too_many_arguments)]
    fn tiling(
        &self,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> u64 {
        (self.tables.spaces.tiling.unwrap())(
            self.context,
            format,
            width,
            height,
            depth,
            kind,
            mips,
            samples,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn place_tiled(
        &self,
        space: Handle,
        slot: u32,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> R {
        let status = (self.tables.spaces.place_tiled.unwrap())(
            self.context,
            space,
            slot,
            format,
            width,
            height,
            depth,
            kind,
            mips,
            samples,
        );
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 reserved texture cannot be created")
        }
    }

    fn tiles(&self, space: Handle, slot: u32, operations: &[ThufurTileOp]) -> R {
        let count = operations.len() as u32;
        let status = (self.tables.spaces.tiles.unwrap())(
            self.context,
            space,
            slot,
            operations.as_ptr(),
            count,
        );
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 tile mapping failed")
        }
    }

    fn barrier(&self) -> R {
        let status = (self.tables.spaces.barrier.unwrap())(self.context);
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 barrier failed")
        }
    }

    fn copy_buffer(&self, space: Handle, to: u64, from: u64, bytes: u64) -> R {
        let status =
            (self.tables.spaces.copy_buffer.unwrap())(self.context, space, to, from, bytes);
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 buffer copy failed")
        }
    }

    fn fill(&self, space: Handle, va: u64, bytes: u64, pattern: &[u8], unit: u32) -> R {
        let status = (self.tables.spaces.fill.unwrap())(
            self.context,
            space,
            va,
            bytes,
            pattern.as_ptr().cast(),
            unit,
        );
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 fill failed")
        }
    }

    fn finish(&self) -> R {
        if (self.tables.spaces.finish.unwrap())(self.context) == 0 {
            Ok(())
        } else {
            Err(c"D3D12 work failed")
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_image(
        &self,
        space: Handle,
        slot: u32,
        plane: u32,
        face: u32,
        mip: u32,
        region: &[u32; 6],
        va: u64,
        row: u32,
        image: u32,
        to_image: u32,
    ) -> R {
        let status = (self.tables.spaces.copy_image.unwrap())(
            self.context,
            space,
            slot,
            plane,
            face,
            mip,
            region.as_ptr(),
            va,
            row,
            image,
            to_image,
        );
        if status == 0 {
            Ok(())
        } else {
            Err(c"D3D12 image copy failed")
        }
    }
}

impl Copies for Metal {
    fn copy(&self, node: Handle, segment: Handle, source: u64, target: u64, bytes: u64) -> i32 {
        (self.tables.copies.copy.unwrap())(self.context, node, segment, source, target, bytes)
    }

    fn poll(&self, node: Handle) -> i32 {
        (self.tables.copies.poll.unwrap())(self.context, node)
    }

    fn fill_segment(
        &self,
        node: Handle,
        segment: Handle,
        offset: u64,
        bytes: u64,
        value: u32,
    ) -> i32 {
        (self.tables.copies.fill.unwrap())(self.context, node, segment, offset, bytes, value)
    }

    fn fill(&self, buffer: Handle) -> Option<u64> {
        let mut bytes = 0;
        ((self.tables.copies.filled.unwrap())(self.context, buffer, &mut bytes) == 0)
            .then_some(bytes)
    }

    fn read_buffer(&self, completion: Handle, bytes: usize) -> Option<std::ptr::NonNull<u8>> {
        lent((self.tables.copies.read_buffer.unwrap())(
            self.context,
            completion,
            bytes,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_begin(
        &self,
        completion: Handle,
        slot: u32,
        face: u32,
        level: u32,
        plans: &[transfer::Plan],
        count: u32,
        data: &mut [u8],
    ) -> Status {
        let begin = self.tables.copies.read_begin.unwrap();
        Status::of(begin(
            self.context,
            completion,
            slot,
            face,
            level,
            plans.as_ptr(),
            count,
            data.as_mut_ptr().cast(),
            data.len(),
        ))
    }

    fn read_poll(&self, completion: Handle) -> Status {
        Status::of((self.tables.copies.read_poll.unwrap())(
            self.context,
            completion,
        ))
    }
}

impl Batch for Metal {
    fn begin(&self) -> i32 {
        (self.tables.batch.begin.unwrap())(self.context)
    }

    fn finish(&self) -> i32 {
        (self.tables.batch.finish.unwrap())(self.context)
    }
}

impl AsyncBatch for Metal {
    fn submit(&self) -> i32 {
        (self.tables.async_batch.submit.unwrap())(self.context)
    }

    fn poll(&self) -> i32 {
        (self.tables.async_batch.poll.unwrap())(self.context)
    }

    fn pause(&self) -> i32 {
        (self.tables.async_batch.pause.unwrap())(self.context)
    }
}

impl Core for Metal {
    fn reset(&self) {
        (self.tables.backend.reset.unwrap())(self.context)
    }

    fn surface_destroy(&self, slot: u32) {
        (self.tables.backend.surface_destroy.unwrap())(self.context, slot)
    }

    fn allocated_bytes(&self) -> u64 {
        (self.tables.backend.allocated_bytes.unwrap())(self.context)
    }
}

impl DepthTextures for Metal {
    fn prepare(&self, slot: u32, compare: u32) -> i32 {
        (self.tables.depth_textures.prepare.unwrap())(self.context, slot, compare)
    }
}

impl Formats for Metal {
    fn define(&self, slot: u32, width: u32, height: u32, format: u32) -> i32 {
        (self.tables.formats.define.unwrap())(self.context, slot, width, height, format)
    }
}

impl DepthStencil for Metal {
    fn define(&self, slot: u32, width: u32, height: u32) -> i32 {
        (self.tables.depth_stencil.define.unwrap())(self.context, slot, width, height)
    }

    fn clear(&self, clear: &ThufurDepthStencilClear) -> bool {
        (self.tables.depth_stencil.clear.unwrap())(self.context, clear) == 0
    }
}

impl ImageIo for Metal {
    #[allow(clippy::too_many_arguments)]
    fn transfer_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        data: &mut [u8],
        upload: bool,
    ) -> bool {
        let transfer = self.tables.image_regions.transfer.unwrap();
        let (bytes, upload) = (data.len(), upload.into());
        let data = data.as_mut_ptr().cast();
        transfer(
            self.context,
            slot,
            face,
            level,
            plan,
            count,
            data,
            bytes,
            upload,
        ) == 0
    }
}

impl MipStorage for Metal {
    #[allow(clippy::too_many_arguments)]
    fn define(
        &self,
        slot: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        format: u32,
        levels: u32,
        flags: u32,
    ) -> i32 {
        (self.tables.mip_storage.define.unwrap())(
            self.context,
            slot,
            width,
            height,
            depth,
            kind,
            format,
            levels,
            flags,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn clear(
        &self,
        slot: u32,
        level: u32,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool {
        let clear = self.tables.mip_storage.clear.unwrap();
        let (bytes, count_rectangles) = (pixel.len(), rectangles.len() as u32);
        clear(
            self.context,
            slot,
            level,
            first,
            count,
            pixel.as_ptr().cast(),
            bytes,
            rectangles.as_ptr(),
            count_rectangles,
        ) == 0
    }

    fn compressed(&self, format: u32) -> i32 {
        (self.tables.mip_storage.compressed.unwrap())(self.context, format)
    }

    fn upload(&self, slot: u32, face: u32, level: u32, data: &[u8]) -> i32 {
        let upload = self.tables.mip_storage.upload.unwrap();
        upload(
            self.context,
            slot,
            face,
            level,
            data.as_ptr().cast(),
            data.len(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        total: usize,
        mut fill: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> i32 {
        type Fill<'a> = &'a mut dyn FnMut(&mut [u8]) -> bool;
        extern "C" fn trampoline(fill: *mut c_void, data: *mut c_void, bytes: usize) -> i32 {
            // SAFETY: The backend passes back the closure and lends its
            // staging for the call.
            let (fill, data) = unsafe {
                (
                    &mut *fill.cast::<Fill>(),
                    std::slice::from_raw_parts_mut(data.cast::<u8>(), bytes),
                )
            };
            if fill(data) { 0 } else { -1 }
        }
        let upload = self.tables.mip_storage.upload_regions.unwrap();
        let fill = (&raw mut fill).cast();
        upload(
            self.context,
            slot,
            face,
            level,
            plan,
            count,
            total,
            Some(trampoline),
            fill,
        )
    }
}

impl Mipmaps for Metal {
    fn generate(&self, slot: u32, filter: u32) -> i32 {
        (self.tables.mipmaps.generate.unwrap())(self.context, slot, filter)
    }

    fn generate_view(&self, slot: u32, format: u32, range: draw::TextureView) -> bool {
        (self.tables.mipmaps.generate_view.unwrap())(self.context, slot, format, range) == 0
    }

    fn read(&self, slot: u32, face: u32, level: u32, data: &mut [u8]) -> i32 {
        (self.tables.mipmaps.read.unwrap())(
            self.context,
            slot,
            face,
            level,
            data.as_mut_ptr().cast(),
            data.len(),
        )
    }

    fn read_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        data: &mut [u8],
    ) -> i32 {
        let read = self.tables.mipmaps.read_regions.unwrap();
        read(
            self.context,
            slot,
            face,
            level,
            plan,
            count,
            data.as_mut_ptr().cast(),
            data.len(),
        )
    }
}

impl Recovery for Metal {
    fn recover(&self) -> i32 {
        (self.tables.recovery.recover.unwrap())(self.context)
    }
}

impl Blits for Metal {
    fn blit(&self, blit: &ThufurBlit) -> i32 {
        (self.tables.blits.blit.unwrap())(self.context, blit)
    }
}

impl Multisample for Metal {
    fn copy(&self, source: u32, source_face: u32, target: u32, target_face: u32) -> i32 {
        (self.tables.multisample.copy.unwrap())(
            self.context,
            source,
            source_face,
            target,
            target_face,
        )
    }

    fn resolve(
        &self,
        source: u32,
        source_face: u32,
        target: u32,
        target_face: u32,
        target_level: u32,
        format: u32,
    ) -> bool {
        (self.tables.multisample.resolve.unwrap())(
            self.context,
            source,
            source_face,
            target,
            target_face,
            target_level,
            format,
        ) == 0
    }

    fn define(
        &self,
        slot: u32,
        width: u32,
        height: u32,
        format: u32,
        samples: u32,
        layers: u32,
    ) -> i32 {
        (self.tables.multisample.define.unwrap())(
            self.context,
            slot,
            width,
            height,
            format,
            samples,
            layers,
        )
    }

    fn counts(&self, format: u32) -> u32 {
        (self.tables.multisample.counts.unwrap())(self.context, format)
    }

    fn transfer(
        &self,
        slot: u32,
        face: u32,
        row: u32,
        rows: u32,
        data: &mut [u8],
        upload: bool,
    ) -> i32 {
        let transfer = self.tables.multisample.transfer.unwrap();
        transfer(
            self.context,
            slot,
            face,
            row,
            rows,
            data.as_mut_ptr().cast(),
            data.len(),
            upload.into(),
        )
    }
}

impl Pipelines for Metal {
    fn begin(&self, lease: &ThufurPipelineLease) -> i32 {
        (self.tables.pipelines.begin.unwrap())(self.context, lease)
    }

    fn end(&self, succeeded: u32) -> i32 {
        (self.tables.pipelines.end.unwrap())(self.context, succeeded)
    }

    fn release(&self, context: u32, slot: u32) {
        (self.tables.pipelines.release.unwrap())(self.context, context, slot)
    }

    fn state(&self, context: u32, stream: &mut ThufurStateStream) -> i32 {
        (self.tables.pipelines.state.unwrap())(self.context, context, stream)
    }

    fn compute(&self, shader: Handle, wake: Option<Wake>, data: Handle) -> i32 {
        (self.tables.pipelines.compute.unwrap())(self.context, shader, wake, data)
    }

    fn select(&self, context: u32, slot: u32) -> i32 {
        (self.tables.pipelines.select.unwrap())(self.context, context, slot)
    }

    fn built(&self) -> i32 {
        (self.tables.pipelines.built.unwrap())(self.context)
    }
}

impl Queries for Metal {
    fn select(&self, context: u32) -> bool {
        (self.tables.queries.select.unwrap())(self.context, context) == 0
    }

    fn read(&self, context: u32, samples: &mut u64) -> bool {
        (self.tables.queries.read.unwrap())(self.context, context, samples) == 0
    }
}

impl QuerySnapshots for Metal {
    fn take(&self, context: u32, stream: Handle, snapshot: &mut Handle) -> bool {
        (self.tables.query_snapshot.take.unwrap())(self.context, context, stream, snapshot) == 0
    }

    fn poll(&self, snapshot: Handle, samples: &mut u64, state: &mut queries::StreamState) -> bool {
        (self.tables.query_snapshot.poll.unwrap())(self.context, snapshot, samples, state) == 0
    }

    fn release(&self, snapshot: Handle) {
        (self.tables.query_snapshot.release.unwrap())(self.context, snapshot)
    }

    fn timestamp(&self, snapshot: &mut Handle) -> bool {
        (self.tables.query_snapshot.timestamp.unwrap())(self.context, snapshot) == 0
    }

    fn select_statistics(&self, context: u32, pixel: u32) -> bool {
        (self.tables.query_snapshot.select_statistics.unwrap())(self.context, context, pixel) == 0
    }

    fn statistics(&self, snapshot: Handle, statistics: &mut ThufurPipelineStatistics) -> bool {
        (self.tables.query_snapshot.statistics.unwrap())(self.context, snapshot, statistics) == 0
    }
}

impl Residency for Metal {
    fn pin(&self, id: u32, pinned: bool) {
        (self.tables.residency.pin.unwrap())(self.context, id, pinned)
    }

    fn scanout_wait(&self) {
        (self.tables.residency.scanout_wait.unwrap())(self.context)
    }

    fn scanout_read(&self, lease: Handle, pixels: &mut [u8]) -> bool {
        let read = self.tables.residency.scanout_read.unwrap();
        read(
            self.context,
            lease,
            pixels.as_mut_ptr().cast(),
            pixels.len() as u64,
        ) == 0
    }

    fn display_prepare(&self) -> bool {
        (self.tables.residency.display_prepare.unwrap())(self.context) == 0
    }

    fn update(&self, id: u32, cpu_bytes: u64) -> i32 {
        (self.tables.residency.update.unwrap())(self.context, id, cpu_bytes)
    }

    fn remove(&self, id: u32) -> i32 {
        (self.tables.residency.remove.unwrap())(self.context, id)
    }

    fn command(&self, begin: bool) -> bool {
        (self.tables.residency.command.unwrap())(self.context, begin) == 0
    }

    fn touch(&self, id: u32) {
        (self.tables.residency.touch.unwrap())(self.context, id)
    }

    fn cpu(&self, old_bytes: u64, new_bytes: u64) -> bool {
        (self.tables.residency.cpu.unwrap())(self.context, old_bytes, new_bytes) == 0
    }

    fn cpu_finish(&self, commit: bool) {
        (self.tables.residency.cpu_finish.unwrap())(self.context, commit)
    }

    fn scanout_begin(
        &self,
        slot: u32,
        lease: Handle,
        alpha: bool,
        ordered: bool,
        done: extern "C" fn(*mut c_void, bool),
        data: *mut c_void,
    ) -> bool {
        let begin = self.tables.residency.scanout_begin.unwrap();
        begin(self.context, slot, lease, alpha, ordered, Some(done), data) == 0
    }

    fn configure(&self, evict: extern "C" fn(*mut c_void, u32) -> i32, device: *mut c_void) -> i32 {
        (self.tables.residency.configure.unwrap())(self.context, Some(evict), device)
    }

    fn buffer(&self, id: u32, bytes: u32, initial: Option<&[u8]>) -> Option<Buffer> {
        let buffer = self.tables.residency.buffer.unwrap();
        let initial = initial.map_or(std::ptr::null(), |data| data.as_ptr().cast());
        let (mut handle, mut data) = (std::ptr::null_mut(), std::ptr::null_mut());
        let status = buffer(self.context, id, bytes, initial, &mut handle, &mut data);
        native_buffer(status, handle, data)
    }

    fn read_buffer(&self, bytes: usize) -> Option<std::ptr::NonNull<u8>> {
        lent((self.tables.residency.read_buffer.unwrap())(
            self.context,
            bytes,
        ))
    }

    fn read(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plans: &[transfer::Plan],
        count: u32,
        data: &mut [u8],
    ) -> i32 {
        let read = self.tables.residency.read.unwrap();
        read(
            self.context,
            slot,
            face,
            level,
            plans.as_ptr(),
            count,
            data.as_mut_ptr().cast(),
            data.len(),
        )
    }
}

impl Stream for Metal {
    fn filled(&self, buffer: Handle, bytes: &mut u64, write: bool) -> bool {
        (self.tables.stream.filled.unwrap())(self.context, buffer, bytes, write) == 0
    }

    fn release_buffer(&self, buffer: Handle) {
        (self.tables.stream.release_buffer.unwrap())(self.context, buffer)
    }

    fn release_context(&self, context: Handle) {
        (self.tables.stream.release_context.unwrap())(self.context, context)
    }

    fn state(&self, context: Handle, state: &mut queries::StreamState) -> bool {
        (self.tables.stream.state.unwrap())(self.context, context, state) == 0
    }

    fn bind(&self, context: Handle, targets: &ThufurStreamTargets, buffers: &mut [Handle]) -> bool {
        (self.tables.stream.bind.unwrap())(self.context, context, targets, buffers.as_mut_ptr())
            == 0
    }

    fn sync(&self) -> bool {
        (self.tables.stream.sync.unwrap())(self.context) == 0
    }

    fn replace_buffer(&self, buffer: Handle, handle: &mut Handle, data: &mut Handle) -> bool {
        (self.tables.stream.replace_buffer.unwrap())(self.context, buffer, handle, data) == 0
    }

    fn copy_view(
        &self,
        buffer: Handle,
        offset: u64,
        slot: u32,
        width: u32,
        count: u32,
        unit: u32,
    ) -> bool {
        (self.tables.stream.copy_view.unwrap())(
            self.context,
            buffer,
            offset,
            slot,
            width,
            count,
            unit,
        ) == 0
    }

    fn buffer(&self, bytes: u32, initial: &[u8]) -> Option<Buffer> {
        let buffer = self.tables.stream.buffer.unwrap();
        let (mut handle, mut data) = (std::ptr::null_mut(), std::ptr::null_mut());
        let initial = initial.as_ptr().cast();
        let status = buffer(self.context, bytes, initial, &mut handle, &mut data);
        native_buffer(status, handle, data)
    }

    fn context(&self, state: &queries::StreamState) -> Option<Handle> {
        let context = (self.tables.stream.context.unwrap())(self.context, state);
        (!context.is_null()).then_some(context)
    }
}

impl Targets for Metal {
    #[allow(clippy::too_many_arguments)]
    fn clear_buffer(
        &self,
        buffer: Handle,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool {
        let clear = self.tables.targets.clear_buffer.unwrap();
        let (bytes, count_rectangles) = (pixel.len() as u32, rectangles.len() as u32);
        clear(
            self.context,
            buffer,
            first,
            count,
            pixel.as_ptr().cast(),
            bytes,
            rectangles.as_ptr(),
            count_rectangles,
        ) == 0
    }

    fn clear_group(&self, group: &ThufurTargetClear) -> bool {
        (self.tables.targets.clear.unwrap())(self.context, group) == 0
    }

    fn maximum(&self) -> u32 {
        (self.tables.targets.maximum.unwrap())(self.context)
    }
}

impl Geometry for Metal {
    fn draw(&self, draw: &ThufurGeometryDraw) -> i32 {
        (self.tables.geometry.draw.unwrap())(self.context, draw)
    }

    fn bindings(
        &self,
        stage: u32,
        shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[draw::Sampler],
    ) -> Option<Handle> {
        let bindings = self.tables.geometry.bindings.unwrap();
        let count = resources.len() as u32;
        let handle = bindings(
            self.context,
            stage,
            shader,
            resources.as_ptr(),
            count,
            samplers.as_ptr(),
        );
        (!handle.is_null()).then_some(handle)
    }

    fn release_bindings(&self, bindings: Handle) {
        (self.tables.geometry.release_bindings.unwrap())(bindings);
    }
}

impl Shaders for Metal {
    fn define(&self, slot: u32, stage: u32, tokens: &[u8]) -> Status {
        let define = self.tables.shaders.define.unwrap();
        Status::of(define(
            self.context,
            slot,
            stage,
            tokens.as_ptr(),
            tokens.len(),
        ))
    }

    fn destroy(&self, slot: u32, stage: u32) -> i32 {
        (self.tables.shaders.destroy.unwrap())(self.context, slot, stage)
    }
}

impl AsyncOps for Metal {
    fn discard(&self) {
        (self.tables.async_ops.discard.unwrap())(self.context);
    }

    fn poll(&self) -> Status {
        Status::of((self.tables.async_ops.poll.unwrap())(self.context))
    }

    fn queued(&self) -> Queue {
        match (self.tables.async_ops.queued.unwrap())(self.context) {
            0 => Queue::Empty,
            1 => Queue::Running,
            _ => Queue::Blocked,
        }
    }

    fn shader_define(
        &self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        wake: extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> Status {
        let define = self.tables.async_ops.shader_define.unwrap();
        Status::of(define(
            self.context,
            slot,
            stage,
            tokens.as_ptr(),
            tokens.len(),
            Some(wake),
            data,
        ))
    }

    fn shader_prefetch(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> Status {
        let prefetch = self.tables.async_ops.shader_prefetch.unwrap();
        Status::of(prefetch(
            self.context,
            stage,
            tokens.as_ptr(),
            tokens.len(),
            Some(wake),
            data,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_begin(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        bytes: usize,
        wake: Wake,
        data: *mut c_void,
    ) -> Status {
        let begin = self.tables.async_ops.read_begin.unwrap();
        Status::of(begin(
            self.context,
            slot,
            face,
            level,
            plan,
            count,
            bytes,
            Some(wake),
            data,
        ))
    }

    fn read_poll(&self) -> (Status, *const u8) {
        let mut data = std::ptr::null();
        let status = (self.tables.async_ops.read_poll.unwrap())(self.context, &mut data);
        (Status::of(status), data.cast())
    }

    fn draw(&self, draw: &ThufurDraw, wake: Wake, data: *mut c_void) -> Option<Status> {
        Some(Status::of((self.tables.async_ops.draw.unwrap())(
            self.context,
            draw,
            Some(wake),
            data,
        )))
    }
}

impl ImageWorkspace for Metal {
    fn bytes(&self) -> usize {
        self.tables.image_workspace.bytes
    }

    fn lend(&self) -> Option<NonNull<u8>> {
        NonNull::new((self.tables.image_workspace.acquire.unwrap())(self.context).cast())
    }

    fn release(&self) {
        (self.tables.image_workspace.release.unwrap())(self.context);
    }
}

impl SurfaceState for Metal {
    fn read(&self, slot: u32, level: u32, data: &mut [u8]) -> i32 {
        (self.tables.state.read.unwrap())(
            self.context,
            slot,
            level,
            data.as_mut_ptr().cast(),
            data.len(),
        )
    }

    fn write(&self, slot: u32, level: u32, data: &[u8]) -> i32 {
        (self.tables.state.write.unwrap())(
            self.context,
            slot,
            level,
            data.as_ptr().cast(),
            data.len(),
        )
    }
}

impl Renderer for Metal {
    fn cuts_count_primitives(&self) -> bool {
        true
    }

    fn upload(&self, slot: u32, pixels: &[u8]) -> i32 {
        (self.tables.renderer.upload.unwrap())(
            self.context,
            slot,
            pixels.as_ptr().cast(),
            pixels.len(),
        )
    }

    fn readback(&self, slot: u32, pixels: &mut [u8]) -> bool {
        let readback = self.tables.renderer.readback.unwrap();
        readback(self.context, slot, pixels.as_mut_ptr().cast(), pixels.len()) == 0
    }

    fn draw(&self, draw: &ThufurDraw) -> Status {
        Status::of((self.tables.renderer.draw.unwrap())(self.context, draw))
    }
}

impl AsyncGeometry for Metal {
    fn draw(&self, draw: &ThufurGeometryDraw, wake: Wake, data: *mut c_void) -> Option<Status> {
        Some(Status::of((self.tables.async_geometry.draw.unwrap())(
            self.context,
            draw,
            Some(wake),
            data,
        )))
    }
}

impl ShaderModel5 for Metal {
    fn supports_fl11(&self) -> bool {
        true
    }

    fn shader(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: Option<Wake>,
        data: *mut c_void,
    ) -> Io<Owned> {
        let mut handle = ptr::null_mut();
        let call = self.tables.sm5_api.shader.unwrap();
        let status = call(
            self.context,
            stage,
            tokens.as_ptr(),
            tokens.len(),
            wake,
            data,
            &mut handle,
        );
        owned(status, handle, self.tables.sm5_api.release_shader)
    }

    fn device_fences(&self) -> bool {
        (self.tables.sm5_api.device_fences.unwrap())(self.context) == 1
    }

    fn dispatch(&self, dispatch: &ThufurSM5Dispatch) -> Io {
        status((self.tables.sm5_api.dispatch.unwrap())(
            self.context,
            dispatch,
        ))
    }

    fn counter(&self, count: u32) -> Io<Owned> {
        let mut handle = ptr::null_mut();
        let status =
            (self.tables.sm5_api.create_counter.unwrap())(self.context, count, &mut handle);
        owned(status, handle, self.tables.sm5_api.release_counter)
    }

    fn reset_counter(&self, counter: &Owned, value: u32) -> Io {
        status((self.tables.sm5_api.reset_counter.unwrap())(
            self.context,
            counter.handle,
            value,
        ))
    }

    fn read_counter(&self, counter: &Owned) -> Io<u32> {
        let mut value = 0;
        status((self.tables.sm5_api.read_counter.unwrap())(
            self.context,
            counter.handle,
            &mut value,
        ))?;
        Ok(value)
    }

    fn copy_counter(&self, counter: &Owned, buffer: Handle, offset: u32) -> Io {
        let call = self.tables.sm5_api.copy_counter.unwrap();
        status(call(self.context, counter.handle, buffer, offset))
    }

    fn graphics_plan(&self, stage: u32, shader: u32, plan: &mut ThufurSM5GraphicsPlan) -> Io {
        status((self.tables.sm5_api.graphics_plan.unwrap())(
            self.context,
            stage,
            shader,
            plan,
        ))
    }

    fn graphics_bindings(&self, stage: u32, shader: u32, memory: &[ThufurSM5Memory]) -> Io<Owned> {
        let mut handle = ptr::null_mut();
        let call = self.tables.sm5_api.graphics_bindings.unwrap();
        let count = memory.len() as u32;
        let status = call(
            self.context,
            stage,
            shader,
            memory.as_ptr(),
            count,
            &mut handle,
        );
        owned(status, handle, self.tables.sm5_api.release_graphics)
    }

    fn image_bindings(
        &self,
        stage: u32,
        shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[ThufurSM5Sampler],
    ) -> Io<Owned> {
        let mut handle = ptr::null_mut();
        let call = self.tables.sm5_api.image_bindings.unwrap();
        let (count, samplers) = (resources.len() as u32, samplers.as_ptr());
        let status = call(
            self.context,
            stage,
            shader,
            resources.as_ptr(),
            count,
            samplers,
            &mut handle,
        );
        owned(status, handle, self.tables.sm5_api.release_graphics)
    }

    fn tessellation_bindings(&self, bindings: &ThufurTessellationBindings) -> Io<Owned> {
        let mut handle = ptr::null_mut();
        let call = self.tables.sm5_api.tessellation_bindings.unwrap();
        let status = call(self.context, bindings, &mut handle);
        owned(status, handle, self.tables.sm5_api.release_graphics)
    }

    fn indirect_draw(
        &self,
        input: &ThufurIndirectDrawInput,
    ) -> Io<(ThufurIndirectDrawPlan, Option<Owned>)> {
        let mut plan = ThufurIndirectDrawPlan::zeroed();
        status((self.tables.sm5_api.indirect_draw.unwrap())(
            self.context,
            input,
            &mut plan,
        ))?;
        let owned = match plan.handle.is_null() {
            true if plan.vertices != 0 => return Err(-libc::EIO),
            true => None,
            false => Some(owned(0, plan.handle, self.tables.sm5_api.release_graphics)?),
        };
        Ok((plan, owned))
    }
}
