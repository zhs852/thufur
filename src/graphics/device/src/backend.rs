//! The render backend as the device calls it, one trait an interface. Handles
//! are the backend's own and opaque here; records are the C headers' and live
//! through the call that takes them.
use crate::base::*;
use std::{ffi::c_void, ptr::NonNull, rc::Rc};
use thufur_svga::{draw, queries, transfer};

#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(not(target_os = "macos"))]
pub(crate) mod vulkan;

pub type Handle = *mut c_void;

/// What the backend made of work one of its workers may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Done,
    /// A worker has the work; the backend wakes the device once it is done.
    Pending,
    /// The backend's error, a negative number.
    Failed(i32),
}

impl Status {
    /// The status a backend call returned: zero, positive while pending, or
    /// a negative error.
    pub fn of(status: i32) -> Self {
        match status {
            0 => Self::Done,
            status if status > 0 => Self::Pending,
            error => Self::Failed(error),
        }
    }

    /// The status as trace points and saved loads report it.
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

/// What the backend's draw queue holds off the device thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Queue {
    Empty,
    // The Vulkan backend queues no draws off the device thread yet.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Running,
    /// A queued draw waits for the device thread.
    Blocked,
}

pub type Wake = extern "C" fn(*mut c_void);

/// A backend object this device holds one reference to, released with it.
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

/// The backend's image workspace, lent until dropped.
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

/// A render backend: every interface the device calls, entered only by the
/// thread that holds the device.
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

    /// The open backend, for what outlives a borrow of the device.
    pub fn shared_backend(&self) -> Rc<dyn Backend> {
        Rc::clone(self.render.as_ref().expect("the backend is open"))
    }

    /// The backend's image workspace, or `None` while it is lent.
    pub fn workspace(&self) -> Option<Workspace> {
        let data = self.image_workspace().lend()?;
        Some(Workspace {
            backend: self.shared_backend(),
            data,
        })
    }

    /// Runs `fill` over the workspace, or returns `None` while it is busy.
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

    /// A node's completion timeline, resuming after `serial`.
    fn node(&self, node: u32, serial: u64) -> Handle;

    /// Seals the node's submission into a token, calling `wake` with `data`
    /// once it completes.
    fn seal(&self, node: Handle, token: &mut Handle, wake: Option<Wake>, data: *mut c_void)
    -> bool;
}

pub trait Segments {
    fn limit(&self) -> u64;

    fn destroy(&self, segment: Handle);

    fn create(&self, bytes: u64) -> Option<(Handle, *mut u8)>;

    /// Writes the pixels `part` of an image into the segment at `offset`,
    /// rows `pitch` apart, on the GPU: the image's rectangle `to` takes the
    /// rectangle `from` of a surface, scaled when their sizes differ. Zero
    /// once encoded.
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

    /// Copies rows of a buffer made by `buffer`, from `offset`, `pitch`
    /// apart in slices `slice` apart, into a box of one image of a surface,
    /// on the GPU: zero once encoded.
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

    /// The protocol's `FORMAT_*` features a D3D12 resource of an SVGA3D
    /// format has.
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

    /// Whether a D3D10/11 definition's textures now sit at a segment offset.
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

    /// The bytes and alignment a placed surface takes.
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

    /// Waits for everything queued so far.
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

    /// Fills segment bytes with a 32-bit value on the copy engine.
    fn fill_segment(
        &self,
        node: Handle,
        segment: Handle,
        offset: u64,
        bytes: u64,
        value: u32,
    ) -> i32;

    /// The bytes stream output has filled a buffer with, read by copies.
    fn fill(&self, buffer: Handle) -> Option<u64>;

    /// Staging the copy engine lends for a readback of `bytes` bytes.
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
    /// Levels filtered from the first, as mipmap generation makes them.
    pub const GENERATED: u32 = 1 << 10;
    /// Sampled views filter linearly.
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

    /// Whether draws fetch vertices of a `THUFUR_VERTEX_*` kind.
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
    /// Clears rectangles of slices of a level with an encoded `pixel`.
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

    /// Uploads the plan's regions of a level from staging `fill` writes.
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

    /// The plan's regions of a level, packed in plan order.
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

    /// Rows of a multisample image's samples.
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

    /// Names the callback that evicts a cached realization from `device`.
    fn configure(&self, evict: extern "C" fn(*mut c_void, u32) -> i32, device: *mut c_void) -> i32;

    fn buffer(&self, id: u32, bytes: u32, initial: Option<&[u8]>) -> Option<Buffer>;

    /// Staging the display lends for a readback of `bytes` bytes.
    fn read_buffer(&self, bytes: usize) -> Option<std::ptr::NonNull<u8>>;

    /// Regions of a completed display pass, one plan per plane.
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

    /// Binds the targets' buffers to a cursor, `buffers` taking the
    /// native buffers bound.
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

    /// The bytes stream output has filled a buffer with.
    fn fill(&self, buffer: Handle) -> Option<u64> {
        let mut bytes = 0;
        self.filled(buffer, &mut bytes, false).then_some(bytes)
    }

    fn restore_fill(&self, buffer: Handle, mut bytes: u64) -> bool {
        self.filled(buffer, &mut bytes, true)
    }

    /// A new stream-output cursor at `state`.
    fn context(&self, state: &queries::StreamState) -> Option<Handle>;
}

/// The traditional interface's lines a backend draws: antialiased and
/// stippled ones, and the widest aliased and antialiased line.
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

    /// Clears several color targets with one depth and stencil attachment.
    fn clear_group(&self, group: &ThufurTargetClear) -> bool;

    /// How many color targets a draw may write.
    fn maximum(&self) -> u32;

    /// The lines draws may ask for, of those the device offers.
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

    /// Defines a shader off the device thread, calling `wake` with `data`
    /// once done.
    fn shader_define(
        &self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        wake: extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> Status;

    /// Translates a definition a packet that has not started binds, beside
    /// others, calling `wake` with `data` when a translation ends: pending
    /// while it translates.
    fn shader_prefetch(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> Status;

    /// Starts reading a plan's regions of a level, `bytes` bytes packed in
    /// plan order, calling `wake` with `data` once done: done once started.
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

    /// Whether a started read finished, done with the backend's lent bytes.
    fn read_poll(&self) -> (Status, *const u8);

    /// A draw a backend worker may run, calling `wake` with `data` once
    /// done. `None` did nothing: the device runs the command again once
    /// `AsyncBatch::poll` no longer waits.
    fn draw(&self, draw: &ThufurDraw, wake: Wake, data: *mut c_void) -> Option<Status>;
}

pub trait ImageWorkspace {
    fn bytes(&self) -> usize;

    /// The workspace's bytes, or `None` while they are lent.
    fn lend(&self) -> Option<NonNull<u8>>;

    /// Ends the lease `lend` began.
    fn release(&self);
}

pub trait SurfaceState {
    /// The level's pixels of a depth surface, in the backend's words.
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

    /// Draws at once.
    fn draw(&self, draw: &ThufurDraw) -> Status;
}

pub trait AsyncGeometry {
    /// As `AsyncOps::draw`.
    fn draw(&self, draw: &ThufurGeometryDraw, wake: Wake, data: *mut c_void) -> Option<Status>;
}

pub trait ShaderModel5 {
    /// Whether shaders and draws have the features FL11.1 requires.
    fn supports_fl11(&self) -> bool;

    /// A positive error means the compiler is busy and calls `wake` with `data` later.
    fn shader(&self, stage: u32, tokens: &[u8], wake: Option<Wake>, data: *mut c_void)
    -> Io<Owned>;

    /// Whether the backend completes the device's fences itself.
    fn device_fences(&self) -> bool;

    /// Runs a compute dispatch, whose records live through the call. A
    /// positive error did nothing, as `AsyncOps::draw`'s `None`.
    fn dispatch(&self, dispatch: &ThufurSM5Dispatch) -> Io;

    /// A hidden UAV counter starting at `count`.
    fn counter(&self, count: u32) -> Io<Owned>;

    /// Sets a counter once the work before it has used it.
    fn reset_counter(&self, counter: &Owned, value: u32) -> Io;

    /// A counter's value, after the work that changes it completes.
    fn read_counter(&self, counter: &Owned) -> Io<u32>;

    /// Copies a counter into four bytes of a buffer.
    fn copy_counter(&self, counter: &Owned, buffer: Handle, offset: u32) -> Io;

    /// The buffers a traditional stage's shader declares.
    fn graphics_plan(&self, stage: u32, shader: u32, plan: &mut ThufurSM5GraphicsPlan) -> Io;

    /// The buffers a traditional stage binds for a draw.
    fn graphics_bindings(&self, stage: u32, shader: u32, memory: &[ThufurSM5Memory]) -> Io<Owned>;

    fn image_bindings(
        &self,
        stage: u32,
        shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[ThufurSM5Sampler],
    ) -> Io<Owned>;

    /// What a hull or domain stage binds for a patch draw.
    fn tessellation_bindings(&self, bindings: &ThufurTessellationBindings) -> Io<Owned>;

    /// The plan of an indirect draw, with the object that holds its
    /// arguments when it draws anything.
    fn indirect_draw(
        &self,
        input: &ThufurIndirectDrawInput,
    ) -> Io<(ThufurIndirectDrawPlan, Option<Owned>)>;
}
