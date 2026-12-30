//! Backend handles are opaque; C header records are borrowed only for the
//! duration of the call.
use crate::base::*;
use std::{ffi::c_void, ptr::NonNull, rc::Rc};
use thufur_svga::{draw, queries, transfer};

#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(not(target_os = "macos"))]
pub(crate) mod vulkan;

pub type Handle = *mut c_void;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Done,
    /// A worker has the work; the backend wakes the device once it is done.
    Pending,
    Failed(i32),
}

impl Status {
    pub fn of(status: i32) -> Self {
        match status {
            0 => Self::Done,
            status if status > 0 => Self::Pending,
            error => Self::Failed(error),
        }
    }

    pub fn code(self) -> i32 {
        match self {
            Self::Done => 0,
            Self::Pending => 1,
            Self::Failed(error) => error,
        }
    }

    pub fn failed(self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Queue {
    Empty,
    // The Vulkan backend queues no draws off the device thread yet.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Running,
    Blocked,
}

pub type Wake = extern "C" fn(*mut c_void);

pub struct Owned {
    handle: Handle,
    release: extern "C" fn(Handle),
}

impl Owned {
    pub fn new(handle: Handle, release: extern "C" fn(Handle)) -> Self {
        Self { handle, release }
    }

    pub fn handle(&self) -> Handle {
        self.handle
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        (self.release)(self.handle);
    }
}

pub struct Workspace {
    backend: Rc<dyn Backend>,
    data: NonNull<u8>,
}

impl Workspace {
    fn api(&self) -> &dyn ImageWorkspace {
        &*self.backend
    }
}

impl std::ops::Deref for Workspace {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: The workspace lends its bytes until its release.
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.api().bytes()) }
    }
}

impl std::ops::DerefMut for Workspace {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: As for `deref`, and the lease is this value's alone.
        unsafe { std::slice::from_raw_parts_mut(self.data.as_ptr(), self.api().bytes()) }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.api().release();
    }
}

/// Entered only by the thread that holds the device.
pub trait Backend:
    Completion
    + Segments
    + Spaces
    + Copies
    + Batch
    + AsyncBatch
    + Core
    + DepthTextures
    + Formats
    + DepthStencil
    + ImageIo
    + MipStorage
    + Mipmaps
    + Recovery
    + Blits
    + Multisample
    + Pipelines
    + Queries
    + QuerySnapshots
    + Residency
    + Stream
    + Targets
    + Geometry
    + Shaders
    + AsyncOps
    + ImageWorkspace
    + SurfaceState
    + Renderer
    + AsyncGeometry
    + ShaderModel5
    + Send
{
}

impl State {
    fn render(&self) -> &dyn Backend {
        self.render.as_deref().expect("the backend is open")
    }

    pub fn shared_backend(&self) -> Rc<dyn Backend> {
        Rc::clone(self.render.as_ref().expect("the backend is open"))
    }

    pub fn workspace(&self) -> Option<Workspace> {
        let data = self.image_workspace().lend()?;
        Some(Workspace {
            backend: self.shared_backend(),
            data,
        })
    }

    pub fn workspace_with<T>(&self, fill: impl FnOnce(&mut [u8]) -> T) -> Option<T> {
        self.workspace().map(|mut workspace| fill(&mut workspace))
    }

    pub fn completion(&self) -> &dyn Completion {
        self.render()
    }

    pub fn segments(&self) -> &dyn Segments {
        self.render()
    }

    pub fn spaces(&self) -> &dyn Spaces {
        self.render()
    }

    pub fn copies(&self) -> &dyn Copies {
        self.render()
    }

    pub fn batch(&self) -> &dyn Batch {
        self.render()
    }

    pub fn async_batch(&self) -> &dyn AsyncBatch {
        self.render()
    }

    pub fn backend(&self) -> &dyn Core {
        self.render()
    }

    pub fn depth_textures(&self) -> &dyn DepthTextures {
        self.render()
    }

    pub fn formats(&self) -> &dyn Formats {
        self.render()
    }

    pub fn depth_stencil(&self) -> &dyn DepthStencil {
        self.render()
    }

    pub fn image_regions(&self) -> &dyn ImageIo {
        self.render()
    }

    pub fn mip_storage(&self) -> &dyn MipStorage {
        self.render()
    }

    pub fn mipmaps(&self) -> &dyn Mipmaps {
        self.render()
    }

    pub fn recovery(&self) -> &dyn Recovery {
        self.render()
    }

    pub fn blits(&self) -> &dyn Blits {
        self.render()
    }

    pub fn multisample(&self) -> &dyn Multisample {
        self.render()
    }

    pub fn pipelines(&self) -> &dyn Pipelines {
        self.render()
    }

    pub fn queries(&self) -> &dyn Queries {
        self.render()
    }

    pub fn query_snapshot(&self) -> &dyn QuerySnapshots {
        self.render()
    }

    pub fn residency(&self) -> &dyn Residency {
        self.render()
    }

    pub fn stream(&self) -> &dyn Stream {
        self.render()
    }

    pub fn targets(&self) -> &dyn Targets {
        self.render()
    }

    pub fn geometry(&self) -> &dyn Geometry {
        self.render()
    }

    pub fn shaders(&self) -> &dyn Shaders {
        self.render()
    }

    pub fn async_ops(&self) -> &dyn AsyncOps {
        self.render()
    }

    pub fn image_workspace(&self) -> &dyn ImageWorkspace {
        self.render()
    }

    pub fn state(&self) -> &dyn SurfaceState {
        self.render()
    }

    pub fn renderer(&self) -> &dyn Renderer {
        self.render()
    }

    pub fn async_geometry(&self) -> &dyn AsyncGeometry {
        self.render()
    }

    pub fn sm5_api(&self) -> &dyn ShaderModel5 {
        self.render()
    }
}

pub trait Completion {
    fn destroy(&self, node: Handle);

    fn begin(&self, node: Handle, serial: u64) -> bool;

    fn poll(&self, token: Handle) -> i32;

    fn release(&self, token: Handle);

    fn node(&self, node: u32, serial: u64) -> Handle;

    fn seal(&self, node: Handle, token: &mut Handle, wake: Option<Wake>, data: *mut c_void)
    -> bool;
}

pub trait Segments {
    fn limit(&self) -> u64;

    fn destroy(&self, segment: Handle);

    fn create(&self, bytes: u64) -> Option<(Handle, *mut u8)>;

    /// Copies `from` of a surface into `to` of `part` in the segment (scaling
    /// if sizes differ). Returns zero once encoded.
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
    ) -> i32;

    /// Copies rows from a `buffer`-created buffer into a surface image box on
    /// the GPU. Returns zero once encoded.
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
    ) -> i32;

    /// Hazard tracked if the GPU writes it.
    fn buffer(&self, segment: Handle, offset: u64, bytes: u32, tracked: bool) -> Option<Buffer>;
}

pub trait Spaces {
    fn destroy(&self, space: Handle);

    fn forget(&self, slot: u32);

    /// The bits of a window; zero without placement sparse buffers.
    fn window_bits(&self) -> u32;

    fn binding_tier(&self) -> u32;

    fn features(&self) -> u64;

    /// Whether a tile unmapped from a texture stays readable through it until
    /// the texture maps a tile again.
    fn unmapped_tiles_linger(&self) -> bool;

    fn format_features(&self, format: u32) -> u64;

    fn create(&self, segment: Handle) -> Option<Handle>;

    fn map(&self, space: Handle, va: u64, offset: u64, bytes: u64) -> R;

    /// `spare` is a page of the same window with nothing mapped, or `u64::MAX`.
    fn unmap(&self, space: Handle, va: u64, bytes: u64, spare: u64) -> R;

    fn window(&self, space: Handle, va: u64) -> Option<Handle>;

    fn stream_target(&self, space: Handle, va: u64, filled: u64) -> Option<Handle>;

    fn view(&self, space: Handle, index: u32, view: &ThufurSpaceView) -> R;

    fn clear_view(&self, space: Handle, index: u32);

    fn sampler(&self, space: Handle, index: u32, sampler: &ThufurSM5Sampler) -> R;

    fn root(&self, space: Handle, block: &mut ThufurRootBlock);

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
    ) -> R;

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
    ) -> bool;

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
    ) -> Option<(u64, u32)>;

    /// A reserved texture's tile shape, as `dx12::Tiling` encodes it.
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
    ) -> u64;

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
    ) -> R;

    fn tiles(&self, space: Handle, slot: u32, operations: &[ThufurTileOp]) -> R;

    fn barrier(&self) -> R;

    fn copy_buffer(&self, space: Handle, to: u64, from: u64, bytes: u64) -> R;

    fn fill(&self, space: Handle, va: u64, bytes: u64, pattern: &[u8], unit: u32) -> R;

    fn finish(&self) -> R;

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
    ) -> R;
}

pub trait Copies {
    fn copy(&self, node: Handle, segment: Handle, source: u64, target: u64, bytes: u64) -> i32;

    fn poll(&self, node: Handle) -> i32;

    fn fill_segment(
        &self,
        node: Handle,
        segment: Handle,
        offset: u64,
        bytes: u64,
        value: u32,
    ) -> i32;

    fn fill(&self, buffer: Handle) -> Option<u64>;

    fn read_buffer(&self, completion: Handle, bytes: usize) -> Option<std::ptr::NonNull<u8>>;

    /// Starts reading all planes of a completed copy source: done
    /// once started, pending while the source's copy is not yet complete.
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
    ) -> Status;

    fn read_poll(&self, completion: Handle) -> Status;
}

pub trait Batch {
    fn begin(&self) -> i32;

    fn finish(&self) -> i32;
}

pub trait AsyncBatch {
    fn submit(&self) -> i32;

    fn poll(&self) -> i32;

    fn pause(&self) -> i32;
}

pub trait Core {
    fn reset(&self);

    fn surface_destroy(&self, slot: u32);

    fn allocated_bytes(&self) -> u64;
}

pub trait DepthTextures {
    fn prepare(&self, slot: u32, compare: u32) -> i32;
}

/// What a backend does with images of a device format: SVGA3D's per-format
/// DX capability bits (`SVGA3D_DXFMT_*`), then the backend's own.
pub mod format_support {
    pub const SUPPORTED: u32 = 1;
    pub const SAMPLED: u32 = 1 << 1;
    pub const COLOR_TARGET: u32 = 1 << 2;
    pub const DEPTH_TARGET: u32 = 1 << 3;
    pub const BLENDED: u32 = 1 << 4;
    pub const MIPPED: u32 = 1 << 5;
    pub const ARRAY: u32 = 1 << 6;
    pub const VOLUME: u32 = 1 << 7;
    pub const VERTEX: u32 = 1 << 8;
    pub const MULTISAMPLE: u32 = 1 << 9;
    pub const GENERATED: u32 = 1 << 10;
    pub const FILTERED: u32 = 1 << 11;
}

pub trait Formats {
    fn define(&self, slot: u32, width: u32, height: u32, format: u32) -> i32;

    /// Which `format_support` bits images of a device format have, of
    /// those the device offers, with color views encoding sRGB if `srgb`;
    /// the device asks the backend's sample counts for multisampling and
    /// `fetches` for vertex buffers.
    fn support(&self, _format: u32, _srgb: bool) -> u32 {
        u32::MAX
    }

    fn fetches(&self, _kind: u32) -> bool {
        true
    }
}

pub trait DepthStencil {
    fn define(&self, slot: u32, width: u32, height: u32) -> i32;

    fn clear(&self, clear: &ThufurDepthStencilClear) -> bool;
}

pub trait ImageIo {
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
    ) -> bool;
}

pub trait MipStorage {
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
    ) -> i32;

    #[allow(clippy::too_many_arguments)]
    fn clear(
        &self,
        slot: u32,
        level: u32,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool;

    fn compressed(&self, format: u32) -> i32;

    fn upload(&self, slot: u32, face: u32, level: u32, data: &[u8]) -> i32;

    #[allow(clippy::too_many_arguments)]
    fn upload_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        total: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> i32;
}

pub trait Mipmaps {
    fn generate(&self, slot: u32, filter: u32) -> i32;

    fn generate_view(&self, slot: u32, format: u32, range: draw::TextureView) -> bool;

    fn read(&self, slot: u32, face: u32, level: u32, data: &mut [u8]) -> i32;

    fn read_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        data: &mut [u8],
    ) -> i32;
}

pub trait Recovery {
    fn recover(&self) -> i32;
}

pub trait Blits {
    fn blit(&self, blit: &ThufurBlit) -> i32;
}

pub trait Multisample {
    fn copy(&self, source: u32, source_face: u32, target: u32, target_face: u32) -> i32;

    fn resolve(
        &self,
        source: u32,
        source_face: u32,
        target: u32,
        target_face: u32,
        target_level: u32,
        format: u32,
    ) -> bool;

    fn define(
        &self,
        slot: u32,
        width: u32,
        height: u32,
        format: u32,
        samples: u32,
        layers: u32,
    ) -> i32;

    fn counts(&self, format: u32) -> u32;

    fn transfer(
        &self,
        slot: u32,
        face: u32,
        row: u32,
        rows: u32,
        data: &mut [u8],
        upload: bool,
    ) -> i32;
}

pub trait Pipelines {
    fn begin(&self, lease: &ThufurPipelineLease) -> i32;

    fn end(&self, succeeded: u32) -> i32;

    fn release(&self, context: u32, slot: u32);

    fn state(&self, context: u32, stream: &mut ThufurStateStream) -> i32;

    fn compute(&self, shader: Handle, wake: Option<Wake>, data: Handle) -> i32;

    fn select(&self, context: u32, slot: u32) -> i32;

    fn built(&self) -> i32;
}

pub trait Queries {
    fn select(&self, context: u32) -> bool;

    fn read(&self, context: u32, samples: &mut u64) -> bool;
}

pub trait QuerySnapshots {
    fn take(&self, context: u32, stream: Handle, snapshot: &mut Handle) -> bool;

    fn poll(&self, snapshot: Handle, samples: &mut u64, state: &mut queries::StreamState) -> bool;

    fn release(&self, snapshot: Handle);

    fn timestamp(&self, snapshot: &mut Handle) -> bool;

    fn select_statistics(&self, context: u32, pixel: u32) -> bool;

    fn statistics(&self, snapshot: Handle, statistics: &mut ThufurPipelineStatistics) -> bool;
}

pub trait Residency {
    fn pin(&self, id: u32, pinned: bool);

    fn scanout_wait(&self);

    fn scanout_read(&self, lease: Handle, pixels: &mut [u8]) -> bool;

    fn display_prepare(&self) -> bool;

    fn update(&self, id: u32, cpu_bytes: u64) -> i32;

    fn remove(&self, id: u32) -> i32;

    fn command(&self, begin: bool) -> bool;

    fn touch(&self, id: u32);

    fn cpu(&self, old_bytes: u64, new_bytes: u64) -> bool;

    fn cpu_finish(&self, commit: bool);

    /// Starts a display pass from a surface into a scanout lease, opaque
    /// unless `alpha` keeps the surface's, calling `done` with `data` and
    /// whether it completed. An `ordered` pass follows the work submitted
    /// before it; otherwise the surface's writer must have retired.
    fn scanout_begin(
        &self,
        slot: u32,
        lease: Handle,
        alpha: bool,
        ordered: bool,
        done: extern "C" fn(*mut c_void, bool),
        data: *mut c_void,
    ) -> bool;

    fn configure(&self, evict: extern "C" fn(*mut c_void, u32) -> i32, device: *mut c_void) -> i32;

    fn buffer(&self, id: u32, bytes: u32, initial: Option<&[u8]>) -> Option<Buffer>;

    fn read_buffer(&self, bytes: usize) -> Option<std::ptr::NonNull<u8>>;

    fn read(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plans: &[transfer::Plan],
        count: u32,
        data: &mut [u8],
    ) -> i32;
}

pub trait Stream {
    fn filled(&self, buffer: Handle, bytes: &mut u64, write: bool) -> bool;

    fn release_buffer(&self, buffer: Handle);

    fn release_context(&self, context: Handle);

    fn state(&self, context: Handle, state: &mut queries::StreamState) -> bool;

    fn bind(&self, context: Handle, targets: &ThufurStreamTargets, buffers: &mut [Handle]) -> bool;

    fn sync(&self) -> bool;

    fn replace_buffer(&self, buffer: Handle, handle: &mut Handle, data: &mut Handle) -> bool;

    fn copy_view(
        &self,
        buffer: Handle,
        offset: u64,
        slot: u32,
        width: u32,
        count: u32,
        unit: u32,
    ) -> bool;

    fn buffer(&self, bytes: u32, initial: &[u8]) -> Option<Buffer>;

    fn fill(&self, buffer: Handle) -> Option<u64> {
        let mut bytes = 0;
        self.filled(buffer, &mut bytes, false).then_some(bytes)
    }

    fn restore_fill(&self, buffer: Handle, mut bytes: u64) -> bool {
        self.filled(buffer, &mut bytes, true)
    }

    fn context(&self, state: &queries::StreamState) -> Option<Handle>;
}

/// `widths` holds the widest aliased and antialiased line.
#[derive(Clone, Copy)]
pub struct Lines {
    pub smooth: bool,
    pub stippled: bool,
    pub widths: [f32; 2],
}

pub trait Targets {
    #[allow(clippy::too_many_arguments)]
    fn clear_buffer(
        &self,
        buffer: Handle,
        first: u32,
        count: u32,
        pixel: &[u8],
        rectangles: &[ThufurClearRect],
    ) -> bool;

    fn clear_group(&self, group: &ThufurTargetClear) -> bool;

    fn maximum(&self) -> u32;

    fn lines(&self) -> Lines {
        Lines {
            smooth: true,
            stippled: true,
            widths: [f32::MAX; 2],
        }
    }
}

pub trait Geometry {
    fn draw(&self, draw: &ThufurGeometryDraw) -> i32;

    fn bindings(
        &self,
        stage: u32,
        shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[draw::Sampler],
    ) -> Option<Handle>;

    fn release_bindings(&self, bindings: Handle);
}

pub trait Shaders {
    fn define(&self, slot: u32, stage: u32, tokens: &[u8]) -> Status;

    fn destroy(&self, slot: u32, stage: u32) -> i32;
}

pub trait AsyncOps {
    fn discard(&self);

    fn poll(&self) -> Status;

    fn queued(&self) -> Queue;

    fn shader_define(
        &self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        wake: extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> Status;

    fn shader_prefetch(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> Status;

    /// Returns `Status::Done` once the read has started.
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
    ) -> Status;

    fn read_poll(&self) -> (Status, *const u8);

    /// `None` means nothing was queued; retry once `AsyncBatch::poll` no longer
    /// waits.
    fn draw(&self, draw: &ThufurDraw, wake: Wake, data: *mut c_void) -> Option<Status>;
}

pub trait ImageWorkspace {
    fn bytes(&self) -> usize;

    fn lend(&self) -> Option<NonNull<u8>>;

    fn release(&self);
}

pub trait SurfaceState {
    fn read(&self, slot: u32, level: u32, data: &mut [u8]) -> i32;

    fn write(&self, slot: u32, level: u32, data: &[u8]) -> i32;
}

pub trait Renderer {
    fn upload(&self, slot: u32, pixels: &[u8]) -> i32;

    /// Whether primitive IDs count the list primitives an index cut
    /// discards, so a draw whose pixel shader reads them cannot restart
    /// natively.
    fn cuts_count_primitives(&self) -> bool;

    fn readback(&self, slot: u32, pixels: &mut [u8]) -> bool;

    fn draw(&self, draw: &ThufurDraw) -> Status;
}

pub trait AsyncGeometry {
    /// As `AsyncOps::draw`.
    fn draw(&self, draw: &ThufurGeometryDraw, wake: Wake, data: *mut c_void) -> Option<Status>;
}

pub trait ShaderModel5 {
    fn supports_fl11(&self) -> bool;

    /// A positive error means the compiler is busy and calls `wake` with `data` later.
    fn shader(&self, stage: u32, tokens: &[u8], wake: Option<Wake>, data: *mut c_void)
    -> Io<Owned>;

    fn device_fences(&self) -> bool;

    /// A positive error means nothing was queued (same retry contract as
    /// `AsyncOps::draw`'s `None`).
    fn dispatch(&self, dispatch: &ThufurSM5Dispatch) -> Io;

    fn counter(&self, count: u32) -> Io<Owned>;

    fn reset_counter(&self, counter: &Owned, value: u32) -> Io;

    fn read_counter(&self, counter: &Owned) -> Io<u32>;

    fn copy_counter(&self, counter: &Owned, buffer: Handle, offset: u32) -> Io;

    fn graphics_plan(&self, stage: u32, shader: u32, plan: &mut ThufurSM5GraphicsPlan) -> Io;

    fn graphics_bindings(&self, stage: u32, shader: u32, memory: &[ThufurSM5Memory]) -> Io<Owned>;

    fn image_bindings(
        &self,
        stage: u32,
        shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[ThufurSM5Sampler],
    ) -> Io<Owned>;

    fn tessellation_bindings(&self, bindings: &ThufurTessellationBindings) -> Io<Owned>;

    fn indirect_draw(
        &self,
        input: &ThufurIndirectDrawInput,
    ) -> Io<(ThufurIndirectDrawPlan, Option<Owned>)>;
}
