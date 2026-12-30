use crate::{
    abi::*,
    backend::{Handle, Status},
    base::Zeroed,
};
use std::{ffi::c_int, marker::PhantomPinned, ptr::NonNull};
use thufur_svga::{draw, fog, guest, lighting, memory, mips, screen, transfer};
use zerocopy::FromZeros;

pub const VMSVGA3D_CONTEXT_SLOTS: u32 = 256;
pub const VMSVGA3D_DRAW_RANGES: u32 = draw::RANGES as u32;
pub const VMSVGA3D_RASTER_REQUIRED: u64 = 36169569403928878;
pub const VMSVGA3D_RENDER_SLOTS: u32 = 32768;
pub const VMSVGA3D_SHADER_BYTES: u32 = 262144;
pub const VMSVGA3D_SHADER_CONSTANTS: u32 = 256;
pub const VMSVGA3D_SHADER_IDS: u32 = 5000;
pub const VMSVGA3D_SHADER_SLOTS: u32 = 20000;
pub const VMSVGA3D_SURFACE_MAX_DIMENSION: u32 = 16384;
pub const VMSVGA3D_SURFACE_SLOTS: u32 = 32768;
pub const VMSVGA3D_TRANSFER_RECTS: u32 = transfer::RECTS as u32;
pub const VMSVGA_DX_CONTEXT_BYTES: u32 = 8192;
pub const VMSVGA_DX_COTABLES: u32 = 11;
pub const VMSVGA_DX_TABLE_BUDGET: u32 = 67108864;
pub const VMSVGA_DX_UAV_TABLE: u32 = 11;
pub const VMSVGA_OTABLE_CONTEXT: u32 = 2;
pub const VMSVGA_OTABLE_COUNT: u32 = 6;
pub const VMSVGA_OTABLE_DXCONTEXT: u32 = 5;
pub const VMSVGA_OTABLE_MAX_BYTES: u32 = 16777216;
pub const VMSVGA_OTABLE_MOB: u32 = 0;
pub const VMSVGA_OTABLE_SCREEN: u32 = 4;
pub const VMSVGA_OTABLE_SHADER: u32 = 3;
pub const VMSVGA_OTABLE_SURFACE: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, FromZeros)]
#[repr(u32)]
pub enum ContextKind {
    Legacy = 0,
    Dx = 1,
}

/// Whose staging a transfer's readback fills: the copy engine's, the
/// display's, or the transfer's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Readback {
    None = 0,
    Display,
    Copy,
}

#[derive(Clone, Default)]
pub struct Gmr {
    pub ranges: Option<std::sync::Arc<Vec<memory::Range>>>,
    pub length: u64,
    pub cursor: memory::Cursor,
}

#[derive(Clone, Copy, FromZeros)]
pub struct Surface {
    pub guest_id: u32,
    pub defined: bool,
    pub realization_missing: bool,
    /// Its bytes stay in its segment allocation: never a copy. A placed
    /// texture is in the backend's layout and the CPU never reads or writes it; a
    /// placed buffer's bytes are its allocation's.
    pub placed: bool,
    pub dirty: bool,
    pub cache: bool,
    pub paging_invalidated: bool,
    pub display_writer: u64,
    pub render_user: u64,
    pub initial: bool,
    pub flags: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub samples: u32,
    pub scanout_readers: u32,
    pub content_generation: u64,
    pub stream_filled: u64,
    pub stream_initialized: bool,
    pub stream_user: u64,
    pub touch_epoch: u64,
    pub render_mips: bool,
    pub atomic_views: bool,
    pub luminance_texture: bool,
    pub luminance_dirty: bool,
    pub autogen_filter: u32,
    pub autogen_dirty: bool,
    /// A VA window's storage, which the CPU cannot read.
    pub gpu_only: bool,
    pub mip_layout: mips::Layout,
}

#[derive(Default)]
pub enum Buffer {
    #[default]
    None,
    Cpu(Box<[u8]>),
    /// A native buffer of the backend's, with the CPU mapping the backend
    /// gave of the buffer's bytes: the backend's memory, or the guest's
    /// segment under a placed buffer. Both stay valid until the device
    /// releases the handle, and the surface forgets them together.
    Native {
        handle: Handle,
        data: NonNull<u8>,
    },
    /// A VA window's native buffer, which the CPU cannot read.
    Window(Handle),
}

impl Buffer {
    pub fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn handle(&self) -> Option<Handle> {
        match *self {
            Self::Native { handle, .. } | Self::Window(handle) => Some(handle),
            Self::None | Self::Cpu(_) => None,
        }
    }

    pub fn native(&self) -> Handle {
        self.handle().unwrap_or(std::ptr::null_mut())
    }
}

#[derive(Default)]
pub struct Storage {
    pub buffer: Buffer,
    pub mips: Option<Box<[u8]>>,
}

pub struct Slot {
    pub surface: Surface,
    pub storage: Storage,
}

impl Slot {
    /// The bytes of a buffer the CPU can read: its `width` of them.
    pub fn buffer_bytes(&self) -> Option<&[u8]> {
        match &self.storage.buffer {
            Buffer::Cpu(bytes) => Some(bytes),
            // SAFETY: The backend's mapping holds the buffer's `width`
            // bytes while the surface holds its handle.
            Buffer::Native { data, .. } => Some(unsafe {
                std::slice::from_raw_parts(data.as_ptr(), self.surface.width as usize)
            }),
            Buffer::None | Buffer::Window(_) => None,
        }
    }

    pub fn buffer_bytes_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.storage.buffer {
            Buffer::Cpu(bytes) => Some(bytes),
            // SAFETY: As for `buffer_bytes`; the device alone writes the
            // mapping, through the slot this borrows exclusively.
            Buffer::Native { data, .. } => Some(unsafe {
                std::slice::from_raw_parts_mut(data.as_ptr(), self.surface.width as usize)
            }),
            Buffer::None | Buffer::Window(_) => None,
        }
    }
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            surface: Surface::zeroed(),
            storage: Storage::default(),
        }
    }
}

#[derive(Clone, Copy, FromZeros)]
pub struct Context {
    pub guest_id: u32,
    pub kind: ContextKind,
    pub texture_views: [u32; 20],
    pub defined: bool,
    pub target: u32,
    pub target_face: u32,
    pub target_level: u32,
    pub depth_target: u32,
    pub viewport: [u32; 4],
    pub depth_face: u32,
    pub depth_level: u32,
    pub stencil_face: u32,
    pub stencil_level: u32,
    pub color_targets: [u32; 7],
    pub color_faces: [u32; 7],
    pub color_levels: [u32; 7],
    pub color_layers: [u32; 8],
    pub depth_layers: u32,
    pub query_active: bool,
    pub query_failed: bool,
    pub query_statistics: bool,
    pub query_samples: u64,
    pub stencil_target: u32,
    pub depth_stencil: ThufurDepthStencilState,
    pub cull_face: u32,
    pub front_winding: u32,
    pub dither: bool,
    pub texture: [u32; 20],
    pub texture_set: [u32; 20],
    pub raster_set: u64,
    pub shade_mode: u32,
    pub last_pixel: u32,
    pub fill_mode: [u32; 2],
    pub lines: guest::LineState,
    pub blend: [u32; THUFUR_BLEND_COUNT as usize],
    pub blend_set: u32,
    pub scissor: [u32; 4],
    pub clip_planes: [[u32; 4]; 6],
    pub clip_mask: u32,
    pub clip_disabled: u32,
    pub scissor_enabled: bool,
    pub scissor_set: bool,
    pub alpha_test: [u32; 3],
    pub alpha_test_set: u32,
    pub raster_error: bool,
    pub material: [u32; 17],
    pub back_material: [u32; 17],
    pub transforms: [[u32; 16]; 6],
    pub transform_set: u32,
    pub vertex_blend: u32,
    pub indexed_blend: u32,
    pub tween_factor: u32,
    pub lighting: lighting::Lighting,
    pub fixed_stage_set: [u32; 8],
    pub filters: [u32; 2],
    pub address: [u32; 2],
    pub mip_filter: u32,
    pub combiner: [[u32; 6]; 8],
    pub texture_factor: u32,
    pub second_sampler: [u32; 5],
    pub texture_matrix: [[u32; 16]; 8],
    pub texture_transform: [u32; 8],
    pub texture_matrix_set: [u32; 8],
    pub fixed_slots: [[u16; 2]; 12],
    pub fog: fog::State,
    pub positiont_slots: [u16; 2],
    pub legacy_defaults: bool,
    pub material_set: bool,
    pub bound: [u16; 2],
    pub constants: [[[u32; 4]; 256]; 2],
    /// How many vectors of each bank a DX draw's shaders loaded.
    pub dx_constant_extent: [u16; 2],
    pub state_errors: [u64; 13],
    pub vertex_counts: [u32; 3],
    pub vertex_errors: u32,
    pub vertex_decls: [[u32; 2]; 32],
    pub vertex_streams: [[u32; 3]; 32],
    pub vertex_divisors: [u32; 32],
    pub combiner_arg0: [[u32; 2]; 8],
    pub combiner_constant: [u32; 8],
    pub depth_range: [u32; 2],
    pub viewport_set: bool,
    pub specular: bool,
    pub local_viewer: bool,
    pub coordinate_index: [u32; 8],
    pub coordinate_generation: [u32; 8],
    pub coordinate_wrap: [u32; 16],
    pub extra_sampler: [[u32; 5]; 18],
    pub sampler_lod_bias: [u32; 20],
    pub sampler_mip_base: [u32; 20],
    pub sampler_anisotropy: [u32; 20],
    pub sampler_border: [u32; 20],
    pub sampler_gamma: [u32; 20],
    pub sampler_address_w: [u32; 20],
    pub sampler_views: [draw::TextureView; 20],
    pub sampler_formats: [u32; 20],
    pub sampler_buffer_elements: [u32; 20],
    pub sampler_compare: [u32; 20],
    pub sampler_min_lod: [f32; 20],
    pub sampler_max_lod: [f32; 20],
    pub primitive_period: u32,
    pub dx_output: bool,
    pub color_srgb: u32,
    pub color_blend: [[u32; THUFUR_BLEND_COUNT as usize]; 8],
    pub color_formats: [u32; 8],
    pub dx_viewport: [f32; 4],
    pub blend_color: [f32; 4],
    pub dx_viewports: [[f32; 6]; 16],
    pub dx_scissors: [[i32; 4]; 16],
    pub dx_viewport_count: u32,
    pub depth_bias: f32,
    pub depth_bias_slope: f32,
    pub depth_bias_clamp: f32,
    pub output_gamma: u32,
    pub sample_mask: u32,
    pub color_mask: [u32; 7],
    pub bump: [[u32; 6]; 20],
    pub integer_constants: [[u32; 64]; 2],
    pub boolean_constants: [u16; 2],
    pub points: guest::PointState,
    pub multisample_antialias: u32,
    pub alpha_to_coverage: u32,
}

/// The context slots. A clear or a draw takes its context out of its slot
/// for the call, so that it borrows the context and the device apart: a slot
/// is empty only for that long, and reaching it meanwhile is a bug.
pub struct Contexts(Vec<Option<Box<Context>>>);

impl Contexts {
    const OUT: &str = "the context is out for its clear or draw";

    pub fn new() -> Self {
        let slot = |_| Some(Context::boxed());
        Self((0..VMSVGA3D_CONTEXT_SLOTS).map(slot).collect())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn get(&self, slot: usize) -> Option<&Context> {
        self.0.get(slot).map(|c| &**c.as_ref().expect(Self::OUT))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Context> {
        self.0.iter().map(|c| &**c.as_ref().expect(Self::OUT))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Context> {
        self.0
            .iter_mut()
            .map(|c| &mut **c.as_mut().expect(Self::OUT))
    }

    pub fn take(&mut self, slot: usize) -> Box<Context> {
        self.0[slot].take().expect(Self::OUT)
    }

    pub fn put(&mut self, slot: usize, context: Box<Context>) {
        self.0[slot] = Some(context);
    }

    pub fn replace(&mut self, slot: usize, context: Box<Context>) -> Box<Context> {
        self.0[slot].replace(context).expect(Self::OUT)
    }
}

impl std::ops::Index<usize> for Contexts {
    type Output = Context;

    fn index(&self, slot: usize) -> &Context {
        self.0[slot].as_deref().expect(Self::OUT)
    }
}

impl std::ops::IndexMut<usize> for Contexts {
    fn index_mut(&mut self, slot: usize) -> &mut Context {
        self.0[slot].as_deref_mut().expect(Self::OUT)
    }
}

pub struct ShaderSlots {
    /// The slot each legacy context's shader IDs hold, plus one, by stage.
    /// It stays outside `Context`, which a DX draw rebuilds whole.
    pub ids: Box<[[[u16; VMSVGA3D_SHADER_IDS as usize]; 2]; VMSVGA3D_CONTEXT_SLOTS as usize]>,
    /// The slots in use, and those a load has claimed, by stage.
    pub slots: [[u64; 313]; 3],
    pub claims: [[u64; 313]; 3],
    pub tokens: [Vec<Option<Box<[u8]>>>; 3],
    pub vertex_inputs: Box<[[u32; 8]; VMSVGA3D_SHADER_SLOTS as usize]>,
    pub textures: Box<[[u32; VMSVGA3D_SHADER_SLOTS as usize]; 3]>,
    pub pixel_profiles: Box<[u8; VMSVGA3D_SHADER_SLOTS as usize]>,
}

impl ShaderSlots {
    pub fn new() -> Self {
        let slots = VMSVGA3D_SHADER_SLOTS as usize;
        Self {
            ids: Zeroed::boxed(),
            slots: [[0; 313]; 3],
            claims: [[0; 313]; 3],
            tokens: std::array::from_fn(|_| vec![None; slots]),
            vertex_inputs: Zeroed::boxed(),
            textures: Zeroed::boxed(),
            pixel_profiles: Zeroed::boxed(),
        }
    }
}

#[derive(Default)]
pub struct Screen {
    pub definition: screen::Definition,
    pub bytes: u32,
    pub pixels: Option<Box<[u8]>>,
    pub bound: bool,
    pub pass: Option<crate::svga3d::TargetPass>,
    /// The image, by its guest ID, of an update awaiting the next pass.
    pub pending: Option<u32>,
    /// The image, by its guest ID, the newest pass showed.
    pub image: Option<u32>,
    /// The newest lease a pass filled, which its pixels have yet to copy.
    pub shown: Option<std::ptr::NonNull<std::ffi::c_void>>,
}

#[derive(Clone, Copy, FromZeros)]
pub struct ScreenView {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub x: i32,
    pub y: i32,
    pub pixels: *mut u8,
}

#[derive(Default)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixels: Option<Box<[u8]>>,
}

#[derive(Default)]
pub struct CursorState {
    pub id: c_int,
    pub x: c_int,
    pub y: c_int,
    pub on: c_int,
    pub screen_id: u32,
    pub count: u32,
    pub shape: Option<crate::CursorImage>,
    /// The memory object CURSOR_MOBID last named, and the CURSOR4 position
    /// registers that SUBMIT applies: on, x, y and the screen.
    pub mob: u32,
    pub pending: [u32; 4],
    /// Whether the memory object is still to be defined by a queued
    /// command buffer, as the driver names it before that buffer runs.
    pub unresolved: bool,
}

#[derive(Clone, Copy, FromZeros)]
pub struct Diagnostic {
    pub offset: u32,
    pub words: u32,
    pub data: [u32; 16],
    pub time_ms: i64,
}

#[derive(Clone, Copy, FromZeros)]
pub struct Rect {
    pub x: c_int,
    pub y: c_int,
    pub w: c_int,
    pub h: c_int,
}

/// A page of the device's FIFO, which SVGA II's BAR 2 maps into the guest:
/// the translator maps only memory on 4 KiB bounds.
#[derive(Clone, Copy)]
#[repr(C, align(4096))]
pub struct FifoPage(pub [u32; 1024]);

/// The device. Backends and hosts call back into it during its own calls, so
/// it is not `Unpin`: a reference to it promises no exclusive access.
pub struct State {
    pub host: crate::host::HostLink,
    pub mode: Mode,
    pub invalidated: bool,
    pub enable: bool,
    pub config: bool,
    pub cursor: CursorState,
    pub scratch: Box<[u32]>,
    pub new_width: c_int,
    pub new_height: c_int,
    pub new_depth: c_int,
    pub pitchlock: u32,
    pub gmrfb: transfer::GmrFramebuffer,
    pub gmrfb_defined: bool,
    pub screen_objects: bool,
    pub display_count: u32,
    pub auto_resize: bool,
    /// Whether the host shows no display's picture, as seamless mode with
    /// every window captured does, so the displays publish at a slow pace.
    pub desktop_paced: bool,
    pub screens: [Screen; 8],
    pub guest: u32,
    pub svgaid: u32,
    pub svga3: bool,
    /// Whether the capabilities offer guest-backed objects, command buffers
    /// and DX.
    pub objects: bool,
    pub devcap: u32,
    pub command_high: u32,
    pub command_prepend_high: u32,
    pub command_contexts: u32,
    pub command_dx_context: u32,
    pub command_active: bool,
    pub command_waiting: bool,
    pub shaders_translating: bool,
    pub readback_active: bool,
    pub draw_pending: bool,
    pub shader_pending: u32,
    pub draw_result: Status,
    pub draw_count: u32,
    pub draw_ranges: u32,
    pub commands: Option<Box<crate::svga::command_buffers::Commands>>,
    pub readback_source: Readback,
    /// Slots copies invalidated, unrealized at the next safe turn.
    pub paging_invalidations: Vec<u32>,
    pub command_serial: u64,
    pub extension: Option<Box<crate::extension::Extension>>,
    pub command_timer: Option<crate::TimerHandle>,
    pub command_waker: Option<Box<crate::Waker>>,
    pub target_timer: Option<crate::TimerHandle>,
    pub fence_goal: u32,
    /// What the BUSY register reports: commands or GPU work are
    /// outstanding.
    pub syncing: bool,
    pub irq_mask: u32,
    pub irq_status: u32,
    pub batch_active: bool,
    pub batch_failed: bool,
    pub batch_pass: u64,
    pub batch_commands: u32,
    pub batch_draws: u32,
    pub stat_errors: u64,
    pub diagnostic_next: u32,
    pub diagnostic_count: u32,
    pub diagnostic_reason: String,
    pub diagnostic_seen_count: u32,
    pub diagnostic_seen: [u64; 64],
    pub diagnostic_shader_crc: [u32; 3],
    pub diagnostic_shader_reported: [bool; 3],
    pub diagnostic_command_valid: bool,
    pub diagnostic: [Diagnostic; 8],
    pub render: Option<std::rc::Rc<dyn crate::backend::Backend>>,
    pub buffer_capacity: u32,
    pub image_capacity: u32,
    pub graphics_memory_mb: u32,
    pub pipeline_preparing: *const ThufurPipelineLease,
    pub buffer_bytes: u64,
    pub resource_bytes: u64,
    pub content_generation: u64,
    pub stream_generation: u64,
    pub stream_pending: bool,
    pub stream_written: bool,
    pub auto_draw: bool,
    pub draws_queued: bool,
    pub contexts: Contexts,
    pub shader: ShaderSlots,
    /// The spare context a DX draw builds its state in before it takes the
    /// slot's place.
    pub draw_context: Option<Box<Context>>,
    pub ahead: Option<Box<crate::guest::dx::Ahead>>,
    pub dx_view_slots: [u64; 512],
    pub residency_active: bool,
    pub cache_define: bool,
    pub cache_stream_define: bool,
    pub cpu_replacing: bool,
    pub residency_epoch: u64,
    pub surfaces: Vec<Slot>,
    pub surface_ids: crate::base::IdMap<u32>,
    pub fifo_poll_timer: Option<crate::TimerHandle>,
    pub fifo_watch_timer: Option<crate::TimerHandle>,
    pub watch: Option<std::sync::Arc<crate::svga::watch::Watch>>,
    /// The extension's interrupt path, which the host answers unlocked.
    pub interrupts: Option<std::sync::Arc<crate::extension::interrupts::Interrupts>>,
    pub gmr_id: u32,
    pub gmrs: [Gmr; 64],
    pub gb: Option<Box<crate::guest::GuestBacked>>,
    pub fifo_storage: Option<Box<[FifoPage]>>,
    /// The FIFO the decoder reads and its bytes: the device's, or the
    /// staging while that is in its place.
    pub fifo_ptr: *mut u8,
    pub fifo_size: u32,
    /// SVGA II's FIFO for command buffers to decode through, apart from the
    /// guest's, and whether it is in place of the guest's now.
    pub staged_fifo: Option<Box<crate::svga::fifo::StagedFifo>>,
    pub staging: bool,
    /// Whether a configuration, the extension, a load or the staging has
    /// set the FIFO's ring up.
    pub fifo_configured: bool,
    pub fifo_min: u32,
    pub fifo_max: u32,
    pub fifo_next: u32,
    pub fifo_stop: u32,
    pub redraw_fifo: [Rect; 512],
    pub redraw_fifo_last: c_int,
    pub _pinned: PhantomPinned,
}
