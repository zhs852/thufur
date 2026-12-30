use std::ffi::{c_int, c_void};
use thufur_driver_protocol::{
    dx12::{ROOT_WORDS, VIEW_WORDS},
    registers as ext,
};
pub use thufur_shader::reflection::StorageBinding as ThufurStorageBinding;
use thufur_shader::{program, reflection};
pub use thufur_svga::targets::ColorTarget as ThufurColorTarget;
use thufur_svga::{draw, fog, guest, mips, queries, screen, stream, transfer};
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes};

pub type ThufurUploadFill = Option<extern "C" fn(*mut c_void, *mut c_void, usize) -> c_int>;

pub const THUFUR_ALPHA_MIP_LEVELS: u32 = mips::LEVELS as u32;
pub const THUFUR_ALPHA_MIP_WORDS: u32 = mips::WORDS as u32;
pub const THUFUR_ALPHA_TEST_COUNT: u32 = 3;
pub const THUFUR_ALPHA_TEST_ENABLE: u32 = 0;
pub const THUFUR_ALPHA_TEST_FUNC: u32 = 1;
pub const THUFUR_ALPHA_TEST_REF: u32 = 2;
pub const THUFUR_ATTRIBUTES: u32 = reflection::ATTRIBUTES as u32;
pub const THUFUR_BLEND_COLOR: u32 = 4;
pub const THUFUR_BLEND_COUNT: u32 = thufur_svga::state::BLEND_STATES as u32;
pub const THUFUR_BLEND_DST: u32 = 2;
pub const THUFUR_BLEND_DST_ALPHA: u32 = 7;
pub const THUFUR_BLEND_ENABLE: u32 = 0;
pub const THUFUR_BLEND_EQUATION: u32 = 3;
pub const THUFUR_BLEND_EQUATION_ALPHA: u32 = 8;
pub const THUFUR_BLEND_SEPARATE: u32 = 5;
pub const THUFUR_BLEND_SRC: u32 = 1;
pub const THUFUR_BLEND_SRC_ALPHA: u32 = 6;
pub const THUFUR_BLEND_WRITE_MASK: u32 = 9;
pub const THUFUR_BUFFER_ELEMENTS: u32 = 134217728;
pub const THUFUR_COLOR_TARGETS: u32 = 8;
pub const THUFUR_COPY_ENGINE: u32 = 1;
pub const THUFUR_DX_CONSTANT_BUFFERS: u32 = 14;
pub const THUFUR_DX_RESOURCES: u32 = thufur_shader::bytecode::DX_SRVS;
pub const THUFUR_DX_RESOURCE_BINDINGS: u32 = thufur_shader::dx::RESOURCE_BINDINGS as u32;
pub const THUFUR_DX_RESOURCE_READ: u32 = 4096;
pub const THUFUR_DX_RESOURCE_WRITE: u32 = 2048;
pub const THUFUR_ENGINE_COUNT: u32 = 2;
pub const THUFUR_EXT_CLEAR_HEADER_WORDS: u32 = ext::CLEAR_HEADER_WORDS as u32;
pub const THUFUR_EXT_CLEAR_RECTS: u32 = ext::CLEAR_RECTS as u32;
pub const THUFUR_EXT_CLEAR_VIEW: u32 = ext::CLEAR_VIEW;
pub const THUFUR_EXT_COMMAND_BASE: u32 = ext::COMMAND_BASE;
pub const THUFUR_EXT_COMMAND_LIMIT: u32 = ext::COMMAND_LIMIT;
pub const THUFUR_EXT_FAULT_COMMAND: u32 = ext::FAULT_COMMAND;
pub const THUFUR_EXT_FAULT_CONTEXT: u32 = ext::FAULT_CONTEXT;
pub const THUFUR_EXT_FAULT_GPU: u32 = ext::FAULT_GPU;
pub const THUFUR_EXT_FAULT_MEMORY: u32 = ext::FAULT_MEMORY;
pub const THUFUR_EXT_OBJECT_MOB: u32 = ext::OBJECT_MOB;
pub const THUFUR_EXT_OBJECT_SURFACE: u32 = ext::OBJECT_SURFACE;
pub const THUFUR_EXT_PIPELINE_DISPATCH: u32 = ext::PIPELINE_DISPATCH;
pub const THUFUR_EXT_PIPELINE_DRAW_AUTO: u32 = ext::PIPELINE_DRAW_AUTO;
pub const THUFUR_LEGACY_COLOR_TARGETS: u32 = 4;
pub const THUFUR_LIGHTS: u32 = 8;
pub const THUFUR_MS: u32 = 1000000;
pub const THUFUR_PIXEL_LEGACY_FOG: u32 = program::PIXEL_LEGACY_FOG;
pub const THUFUR_PIXEL_OUTPUT_DEPTH: u32 = program::PIXEL_OUTPUT_DEPTH;
pub const THUFUR_PIXEL_SAMPLE_FREQUENCY: u32 = program::PIXEL_SAMPLE_FREQUENCY;
pub const THUFUR_PRIMITIVE_LINE: u32 = 2;
pub const THUFUR_PRIMITIVE_LINE_CONTINUE: u32 = 3;
pub const THUFUR_PRIMITIVE_POINT: u32 = 1;
pub const THUFUR_PRIMITIVE_TRIANGLE: u32 = 0;
pub const THUFUR_QUERY_CONTEXTS: u32 = 256;
pub const THUFUR_RENDER_ENGINE: u32 = 0;
pub const THUFUR_SAMPLERS: u32 = 20;
pub const THUFUR_SCREENS: u32 = screen::SCREENS as u32;
pub const THUFUR_SCREEN_DIMENSION: u32 = screen::DIMENSION;
pub const THUFUR_SM5_RESOURCE_INDEXED_SAMPLER: u32 = 32768;
pub const THUFUR_STAT_COUNT: u32 = 11;
pub const THUFUR_STORAGE_BINDINGS: u32 = reflection::STORAGE_BINDINGS as u32;
pub const THUFUR_STORAGE_CONSTANT_BASE: u32 = THUFUR_DX_RESOURCE_BINDINGS;
pub const THUFUR_SURFACE_BIND_UAV: u64 = 8589934592;
pub const THUFUR_TEXTURE_DIMENSION: u32 = mips::DIMENSION;
pub const THUFUR_TIMESTAMP_HZ: u32 = 1000000000;
pub const THUFUR_US: u32 = 1000;
pub const THUFUR_VERTEX_BLEND_TWEENING: u32 = 255;
pub const THUFUR_VERTEX_BLEND_ZERO_WEIGHTS: u32 = 256;
pub const THUFUR_VERTEX_CLIP_DISABLED: u32 = 32768;
pub const THUFUR_VERTEX_COORDINATES: u32 = 2048;
pub const THUFUR_VERTEX_DIVISORS: u32 = 256;
pub const THUFUR_VERTEX_DX_INPUTS: u32 = 131072;
pub const THUFUR_VERTEX_FIXED: u32 = 1;
pub const THUFUR_VERTEX_FOG: u32 = 16;
pub const THUFUR_VERTEX_GENERATED_NORMAL: u32 = 8192;
pub const THUFUR_VERTEX_ID: u32 = 512;
pub const THUFUR_VERTEX_INDEXED_BLEND: u32 = 4096;
pub const THUFUR_VERTEX_LIT: u32 = 8;
pub const THUFUR_VERTEX_LOCAL_VIEWER: u32 = 1024;
pub const THUFUR_VERTEX_POLYGON_POINTS: u32 = 16384;
pub const THUFUR_VERTEX_SAMPLED: u32 = 2;
pub const THUFUR_VERTEX_SAMPLER: u32 = 16;
pub const THUFUR_VERTEX_SPECULAR: u32 = 512;
pub const THUFUR_VERTEX_TEXTURE: u32 = 32;
pub const THUFUR_VERTEX_TRANSFORMED: u32 = 4;
pub const THUFUR_VERTEX_TYPED: u32 = 256;
pub const THUFUR_VERTEX_UNIT_POSITIONT: u32 = 128;
pub const THUFUR_VERTEX_ZERO_INDEX: u32 = 65536;
pub const THUFUR_VIEWPORT_MAX: u32 = 32767;
pub const THUFUR_VIEWPORT_MIN: i64 = -32768;

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurShaderClasses {
    pub count: u32,
    pub instances: *mut [u32; 2],
}

#[repr(C)]
pub struct ThufurStateStream {
    pub opaque: *mut c_void,
    pub read: Option<extern "C" fn(*mut c_void, *mut u8, usize) -> c_int>,
    pub write: Option<extern "C" fn(*mut c_void, *const u8, usize) -> c_int>,
    pub loading: bool,
    pub error: c_int,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DBatch {
    pub size: u32,
    pub begin: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub finish: Option<extern "C" fn(*mut c_void) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DAsyncBatch {
    pub size: u32,
    pub submit: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub poll: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub pause: Option<extern "C" fn(*mut c_void) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DRecovery {
    pub size: u32,
    pub recover: Option<extern "C" fn(*mut c_void) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DCompletion {
    pub size: u32,
    pub node: Option<extern "C" fn(*mut c_void, u32, u64) -> *mut c_void>,
    pub destroy: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub begin: Option<extern "C" fn(*mut c_void, *mut c_void, u64) -> c_int>,
    pub seal: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut *mut c_void,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
    pub poll: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    pub release: Option<extern "C" fn(*mut c_void, *mut c_void)>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DSegment {
    pub size: u32,
    pub limit: Option<extern "C" fn(*mut c_void) -> u64>,
    pub create: Option<extern "C" fn(*mut c_void, u64, *mut *mut c_void) -> *mut c_void>,
    pub destroy: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub buffer: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            u64,
            u32,
            u32,
            *mut *mut c_void,
            *mut *mut c_void,
        ) -> i32,
    >,
    pub store: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            u32,
            *const ThufurBlitRect,
            *const ThufurBlitRect,
            *const ThufurBlitRect,
            u64,
            u32,
        ) -> i32,
    >,
    pub load: Option<
        extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, u32, u32, *const u32) -> i32,
    >,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DCopy {
    pub size: u32,
    pub copy: Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u64, u64, u64) -> c_int>,
    pub fill: Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u64, u64, u32) -> c_int>,
    pub poll: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    pub read_buffer: Option<extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void>,
    pub read_begin: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            u32,
            u32,
            u32,
            *const transfer::Plan,
            u32,
            *mut c_void,
            usize,
        ) -> c_int,
    >,
    pub read_poll: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    pub filled: Option<extern "C" fn(*mut c_void, *mut c_void, *mut u64) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGAMultisample {
    pub size: u32,
    pub counts: Option<extern "C" fn(*mut c_void, u32) -> u32>,
    pub define: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32) -> c_int>,
    pub transfer:
        Option<extern "C" fn(*mut c_void, u32, u32, u32, u32, *mut c_void, usize, u32) -> c_int>,
    pub copy: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32) -> c_int>,
    pub resolve: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DBackend {
    pub size: u32,
    pub create: Option<extern "C" fn(u64, *mut u32) -> *mut c_void>,
    pub reset: Option<extern "C" fn(*mut c_void)>,
    pub destroy: Option<extern "C" fn(*mut c_void)>,
    pub surface_destroy: Option<extern "C" fn(*mut c_void, u32)>,
    pub allocated_bytes: Option<extern "C" fn(*mut c_void) -> u64>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DImageIO {
    pub size: u32,
    pub transfer: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            *const transfer::Plan,
            u32,
            *mut c_void,
            usize,
            u32,
        ) -> c_int,
    >,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DImageWorkspace {
    pub size: u32,
    pub bytes: usize,
    pub acquire: Option<extern "C" fn(*mut c_void) -> *mut c_void>,
    pub release: Option<extern "C" fn(*mut c_void)>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DResidency {
    pub size: u32,
    pub configure: Option<
        extern "C" fn(
            *mut c_void,
            Option<extern "C" fn(*mut c_void, u32) -> c_int>,
            *mut c_void,
        ) -> c_int,
    >,
    pub update: Option<extern "C" fn(*mut c_void, u32, u64) -> c_int>,
    pub remove: Option<extern "C" fn(*mut c_void, u32) -> c_int>,
    pub command: Option<extern "C" fn(*mut c_void, bool) -> c_int>,
    pub touch: Option<extern "C" fn(*mut c_void, u32)>,
    pub buffer: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            *const c_void,
            *mut *mut c_void,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub cpu: Option<extern "C" fn(*mut c_void, u64, u64) -> c_int>,
    pub cpu_finish: Option<extern "C" fn(*mut c_void, bool)>,
    pub pin: Option<extern "C" fn(*mut c_void, u32, bool)>,
    pub scanout_begin: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            *mut c_void,
            bool,
            bool,
            Option<extern "C" fn(*mut c_void, bool)>,
            *mut c_void,
        ) -> c_int,
    >,
    pub scanout_wait: Option<extern "C" fn(*mut c_void)>,
    pub scanout_read: Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u64) -> c_int>,
    pub read: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            *const transfer::Plan,
            u32,
            *mut c_void,
            usize,
        ) -> c_int,
    >,
    pub read_buffer: Option<extern "C" fn(*mut c_void, usize) -> *mut c_void>,
    pub display_prepare: Option<extern "C" fn(*mut c_void) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurBlitRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurBlit {
    pub source: u32,
    pub target: u32,
    pub src: ThufurBlitRect,
    pub dst: ThufurBlitRect,
    pub filter: u32,
    pub source_level: u32,
    pub target_level: u32,
    pub source_face: u32,
    pub target_face: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGABlit {
    pub size: u32,
    pub blit: Option<extern "C" fn(*mut c_void, *const ThufurBlit) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DShaders {
    pub size: u32,
    pub define: Option<extern "C" fn(*mut c_void, u32, u32, *const u8, usize) -> c_int>,
    pub destroy: Option<extern "C" fn(*mut c_void, u32, u32) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DRenderer {
    pub size: u32,
    pub upload: Option<extern "C" fn(*mut c_void, u32, *const c_void, usize) -> c_int>,
    pub readback: Option<extern "C" fn(*mut c_void, u32, *mut c_void, usize) -> c_int>,
    pub draw: Option<extern "C" fn(*mut c_void, *const ThufurDraw) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurRasterState {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub depth_range_set: u32,
    pub depth_range: [f32; 2],
    pub output_srgb: u32,
    pub vertex_booleans: u32,
    pub pixel_booleans: u32,
    pub vertex_integers: *const u32,
    pub pixel_integers: *const u32,
    pub flat: u32,
    pub last_pixel: u32,
    pub lines: *const guest::LineState,
    pub fill_mode: [u32; 2],
    pub cull_face: u32,
    pub front_winding: u32,
    pub primitive_types: *const u8,
    pub point_coordinates: *mut [f32; 4],
    pub points: *const guest::PointState,
    pub polygon_points: *const guest::PointState,
    pub fog: [f32; 4],
    pub fog_formula: fog::Draw,
    pub wrap: *const u32,
    pub clip_planes: [[f32; 4]; 6],
    pub fixed_vertex: u32,
    pub colors: *const ThufurColorTarget,
    pub sample_state_set: u32,
    pub sample_mask: u32,
    pub multisample_antialias: u32,
    pub depth_face: u32,
    pub depth_level: u32,
    pub depth_layers: u32,
    pub clip_disabled: u32,
    pub alpha_to_coverage: u32,
    pub primitive_period: u32,
    pub viewport: *const f32,
    pub blend_color: *const f32,
    pub viewport_count: u32,
    pub viewport_index: u32,
    pub viewports: [[f32; 6]; 16],
    pub scissor_enabled: u32,
    pub scissor: [u32; 4],
    pub scissors: [[i32; 4]; 16],
    pub depth_bias: f32,
    pub depth_bias_slope: f32,
    pub depth_bias_clamp: f32,
    pub forced_samples: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurDraw {
    pub target: u32,
    pub target_face: u32,
    pub target_level: u32,
    pub vertex_shader: u32,
    pub pixel_shader: u32,
    pub vertex_constants: *const f32,
    pub pixel_constants: *const f32,
    pub vertex_constant_count: u32,
    pub pixel_constant_count: u32,
    pub vertex_count: u32,
    pub attribute_count: u32,
    pub attributes: *const f32,
    pub slots: [u32; THUFUR_ATTRIBUTES as usize],
    pub raster: ThufurRasterState,
    pub textures: [u32; THUFUR_SAMPLERS as usize],
    pub samplers: [draw::Sampler; THUFUR_SAMPLERS as usize],
    pub alpha_test: [u32; THUFUR_ALPHA_TEST_COUNT as usize],
    pub blend: [u32; THUFUR_BLEND_COUNT as usize],
    pub dither: u32,
    pub depth_attachment: u32,
    pub depth_stencil: ThufurDepthStencilState,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DFormats {
    pub size: u32,
    pub define: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurClearRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DMipStorage {
    pub size: u32,
    pub define: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32, u32, u32) -> c_int>,
    pub upload: Option<extern "C" fn(*mut c_void, u32, u32, u32, *const c_void, usize) -> c_int>,
    pub upload_regions: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            *const transfer::Plan,
            u32,
            usize,
            ThufurUploadFill,
            *mut c_void,
        ) -> c_int,
    >,
    pub clear: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            u32,
            *const c_void,
            usize,
            *const ThufurClearRect,
            u32,
        ) -> c_int,
    >,
    pub compressed: Option<extern "C" fn(*mut c_void, u32) -> c_int>,
}

#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable)]
#[repr(C)]
pub struct ThufurDepthStencilState {
    pub depth_enable: u32,
    pub depth_write: u32,
    pub depth_func: u32,
    pub stencil_enable: u32,
    pub stencil_func: u32,
    pub reference: u32,
    pub read_mask: u32,
    pub write_mask: u32,
    pub fail: u32,
    pub depth_fail: u32,
    pub pass: u32,
    pub two_sided: u32,
    pub back_func: u32,
    pub back_fail: u32,
    pub back_depth_fail: u32,
    pub back_pass: u32,
    pub depth_bias: [u32; 2],
    pub back_reference: u32,
    pub back_read_mask: u32,
    pub back_write_mask: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurDepthStencilClear {
    pub color: u32,
    pub attachment: u32,
    pub flags: u32,
    pub argb: u32,
    pub stencil: u32,
    pub depth: f32,
    pub rectangle_count: u32,
    pub rectangles: *const ThufurClearRect,
    pub color_face: u32,
    pub color_level: u32,
    pub color_srgb: u32,
    pub depth_face: u32,
    pub depth_level: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DDepthStencil {
    pub size: u32,
    pub define: Option<extern "C" fn(*mut c_void, u32, u32, u32) -> c_int>,
    pub clear: Option<extern "C" fn(*mut c_void, *const ThufurDepthStencilClear) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurStreamTargets {
    pub mask: u32,
    pub lengths: [u32; 4],
    pub offsets: [u32; 4],
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurPipelineLease {
    pub context: u32,
    pub slot: u32,
    pub kind: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DPipelines {
    pub size: u32,
    pub begin: Option<extern "C" fn(*mut c_void, *const ThufurPipelineLease) -> c_int>,
    pub end: Option<extern "C" fn(*mut c_void, u32) -> c_int>,
    pub release: Option<extern "C" fn(*mut c_void, u32, u32)>,
    pub state: Option<extern "C" fn(*mut c_void, u32, *mut ThufurStateStream) -> c_int>,
    pub compute: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
    pub select: Option<extern "C" fn(*mut c_void, u32, u32) -> c_int>,
    pub built: Option<extern "C" fn(*mut c_void) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurDXResourceView {
    pub texture: u32,
    pub format: u32,
    pub elements: u32,
    pub flags: u32,
    pub range: draw::TextureView,
    pub dimension: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurVertexFetch {
    pub index_buffer: *mut c_void,
    pub count: u32,
    pub instances: u32,
    pub first: u32,
    pub index_offset: u32,
    pub index_width: u32,
    pub index_base: u32,
    pub base_vertex: i32,
    pub base_instance: u32,
    pub instance_offset: u32,
    pub primitive_offset: u32,
    pub native_restart: bool,
    pub cut: bool,
    pub rates: [u32; 32],
    pub offsets: [u32; 32],
    pub indirect: *mut c_void,
    pub topology: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurGeometryDraw {
    pub draw: ThufurDraw,
    pub shader: u32,
    pub topology: u32,
    pub constants: [[f32; 4]; 256],
    pub stream: *mut c_void,
    pub stream_buffers: [*mut c_void; 4],
    pub stream_targets: ThufurStreamTargets,
    pub stream_plan: stream::Plan,
    pub capture: u32,
    pub rasterize: u32,
    pub auto_buffer: *mut c_void,
    pub vertex_buffers: [*mut c_void; 32],
    pub vertex_formats: [u32; 32],
    pub vertex_offsets: [u32; 32],
    pub vertex_strides: [u32; 32],
    pub vertex_lengths: [u32; 32],
    pub auto_offset: u32,
    pub auto_stride: u32,
    pub fetch: *const ThufurVertexFetch,
    pub vertex_rates: [u32; 32],
    pub bindings: [*mut c_void; 3],
    pub tessellation: [*mut c_void; 2],
    pub storage: [*mut c_void; 3],
    pub classes: [ThufurShaderClasses; 3],
    pub raster_stream: u32,
    pub additional_streams: [stream::Plan; 3],
    pub pipeline: *const ThufurPipelineLease,
    pub root: *const ThufurRootBlock,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGAGeometry {
    pub size: u32,
    pub draw: Option<extern "C" fn(*mut c_void, *const ThufurGeometryDraw) -> c_int>,
    pub bindings: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            *const ThufurDXResourceView,
            u32,
            *const draw::Sampler,
        ) -> *mut c_void,
    >,
    pub release_bindings: Option<extern "C" fn(*mut c_void)>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DAsyncGeometry {
    pub size: u32,
    pub draw: Option<
        extern "C" fn(
            *mut c_void,
            *const ThufurGeometryDraw,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DStream {
    pub size: u32,
    pub buffer: Option<
        extern "C" fn(*mut c_void, u32, *const c_void, *mut *mut c_void, *mut *mut c_void) -> c_int,
    >,
    pub release_buffer: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub filled: Option<extern "C" fn(*mut c_void, *mut c_void, *mut u64, bool) -> c_int>,
    pub context: Option<extern "C" fn(*mut c_void, *const queries::StreamState) -> *mut c_void>,
    pub release_context: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub state: Option<extern "C" fn(*mut c_void, *mut c_void, *mut queries::StreamState) -> c_int>,
    pub bind: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            *const ThufurStreamTargets,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub sync: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub replace_buffer: Option<
        extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void, *mut *mut c_void) -> c_int,
    >,
    pub copy_view:
        Option<extern "C" fn(*mut c_void, *mut c_void, u64, u32, u32, u32, u32) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DDepthTextures {
    pub size: u32,
    pub prepare: Option<extern "C" fn(*mut c_void, u32, u32) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurTargetClear {
    pub input: ThufurDepthStencilClear,
    pub colors: [ThufurColorTarget; 8],
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGATargets {
    pub size: u32,
    pub maximum: Option<extern "C" fn(*mut c_void) -> u32>,
    pub clear: Option<extern "C" fn(*mut c_void, *const ThufurTargetClear) -> c_int>,
    pub clear_buffer: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            u32,
            u32,
            *const c_void,
            u32,
            *const ThufurClearRect,
            u32,
        ) -> c_int,
    >,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DState {
    pub size: u32,
    pub read: Option<extern "C" fn(*mut c_void, u32, u32, *mut c_void, usize) -> c_int>,
    pub write: Option<extern "C" fn(*mut c_void, u32, u32, *const c_void, usize) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DQuery {
    pub size: u32,
    pub select: Option<extern "C" fn(*mut c_void, u32) -> c_int>,
    pub read: Option<extern "C" fn(*mut c_void, u32, *mut u64) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurPipelineStatistics {
    pub values: [u64; 11],
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DQuerySnapshot {
    pub size: u32,
    pub take: Option<extern "C" fn(*mut c_void, u32, *mut c_void, *mut *mut c_void) -> c_int>,
    pub poll: Option<
        extern "C" fn(*mut c_void, *mut c_void, *mut u64, *mut queries::StreamState) -> c_int,
    >,
    pub release: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub timestamp: Option<extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int>,
    pub select_statistics: Option<extern "C" fn(*mut c_void, u32, u32) -> c_int>,
    pub statistics:
        Option<extern "C" fn(*mut c_void, *mut c_void, *mut ThufurPipelineStatistics) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DMipmaps {
    pub size: u32,
    pub generate: Option<extern "C" fn(*mut c_void, u32, u32) -> c_int>,
    pub read: Option<extern "C" fn(*mut c_void, u32, u32, u32, *mut c_void, usize) -> c_int>,
    pub read_regions: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            *const transfer::Plan,
            u32,
            *mut c_void,
            usize,
        ) -> c_int,
    >,
    pub generate_view: Option<extern "C" fn(*mut c_void, u32, u32, draw::TextureView) -> c_int>,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DAsyncOps {
    pub size: u32,
    pub read_begin: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            *const transfer::Plan,
            u32,
            usize,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
    pub read_poll: Option<extern "C" fn(*mut c_void, *mut *const c_void) -> c_int>,
    pub draw: Option<
        extern "C" fn(
            *mut c_void,
            *const ThufurDraw,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
    pub shader_define: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            *const u8,
            usize,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
    pub poll: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub discard: Option<extern "C" fn(*mut c_void)>,
    pub queued: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub shader_prefetch: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            *const u8,
            usize,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
        ) -> c_int,
    >,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSM5Memory {
    pub buffer: *mut c_void,
    pub offset: u32,
    pub bytes: u32,
    pub elements: u32,
    pub counter: *mut c_void,
    pub stride: u32,
    pub kind: u32,
    pub format: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSM5Sampler {
    pub u: u32,
    pub v: u32,
    pub w: u32,
    pub mip: u32,
    pub min: u32,
    pub mag: u32,
    pub lod_bias: f32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub anisotropy: u32,
    pub compare: u32,
    pub border: [f32; 4],
    pub reduction: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSM5Dispatch {
    pub shader: *mut c_void,
    pub groups: [u32; 3],
    pub memory_count: u32,
    pub memory: *const ThufurSM5Memory,
    pub constants: *const f32,
    pub constant_count: u32,
    pub resource_count: u32,
    pub resources: *const ThufurDXResourceView,
    pub samplers: *const ThufurSM5Sampler,
    pub classes: ThufurShaderClasses,
    pub arguments: *mut c_void,
    pub argument_offset: u32,
    pub root: *const ThufurRootBlock,
    pub count: *mut c_void,
    pub count_offset: u32,
    pub count_index: u32,
}

#[derive(Clone, Copy, FromZeros, IntoBytes, Immutable)]
#[repr(C)]
pub struct ThufurRootBlock {
    pub self_: u64,
    pub windows: u64,
    pub views: u64,
    pub view_params: u64,
    pub samplers: u64,
    pub sampler_params: u64,
    /// The address space's lock table, which 64-bit atomics take.
    pub locks: u64,
    pub heaps: [u64; 2],
    pub window_bits: u32,
    pub window_count: u32,
    pub view_count: u32,
    pub reserved: u32,
    /// The root signature's words, then the view words.
    pub words: [u32; ROOT_WORDS + VIEW_WORDS],
}

// Root constants read their words at this offset.
const _: () =
    assert!(std::mem::offset_of!(ThufurRootBlock, words) == reflection::ROOT_WORDS_OFFSET as usize);

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSpaceView {
    pub slot: u32,
    pub format: u32,
    /// The shape, a protocol `view_class`.
    pub dimension: u32,
    pub first_mip: u32,
    pub mips: u32,
    pub first_layer: u32,
    pub layers: u32,
    pub plane: u32,
    pub mapping: u32,
    pub params: [u32; 4],
}

#[allow(clippy::type_complexity)]
#[derive(Clone, Copy)]
#[repr(C)]
pub struct ThufurSVGA3DSpaces {
    pub size: u32,
    pub window_bits: Option<extern "C" fn(*mut c_void) -> u32>,
    pub binding_tier: Option<extern "C" fn(*mut c_void) -> u32>,
    pub features: Option<extern "C" fn(*mut c_void) -> u64>,
    pub format_features: Option<extern "C" fn(*mut c_void, u32) -> u64>,
    pub create: Option<extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    pub destroy: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub map: Option<extern "C" fn(*mut c_void, *mut c_void, u64, u64, u64) -> i32>,
    pub unmap: Option<extern "C" fn(*mut c_void, *mut c_void, u64, u64, u64) -> i32>,
    pub window: Option<extern "C" fn(*mut c_void, *mut c_void, u64) -> *mut c_void>,
    pub stream_target: Option<extern "C" fn(*mut c_void, *mut c_void, u64, u64) -> *mut c_void>,
    pub view: Option<extern "C" fn(*mut c_void, *mut c_void, u32, *const ThufurSpaceView) -> i32>,
    pub sampler:
        Option<extern "C" fn(*mut c_void, *mut c_void, u32, *const ThufurSM5Sampler) -> i32>,
    pub root: Option<extern "C" fn(*mut c_void, *mut c_void, *mut ThufurRootBlock)>,
    pub place: Option<
        extern "C" fn(*mut c_void, *mut c_void, u32, u64, u32, u32, u32, u32, u32, u32, u32) -> i32,
    >,
    pub settle: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            u32,
            u64,
            u64,
            u32,
            u32,
            u32,
            u32,
            u32,
            u32,
            u32,
            u32,
        ) -> i32,
    >,
    pub placed_size:
        Option<extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32, u32, *mut u32) -> u64>,
    pub forget: Option<extern "C" fn(*mut c_void, u32)>,
    pub barrier: Option<extern "C" fn(*mut c_void) -> i32>,
    pub fill:
        Option<extern "C" fn(*mut c_void, *mut c_void, u64, u64, *const c_void, u32) -> c_int>,
    pub finish: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub copy_buffer: Option<extern "C" fn(*mut c_void, *mut c_void, u64, u64, u64) -> i32>,
    pub copy_image: Option<
        extern "C" fn(
            *mut c_void,
            *mut c_void,
            u32,
            u32,
            u32,
            u32,
            *const u32,
            u64,
            u32,
            u32,
            u32,
        ) -> i32,
    >,
    pub tiling: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32, u32) -> u64>,
    pub place_tiled: Option<
        extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, u32, u32, u32, u32) -> i32,
    >,
    pub tiles:
        Option<extern "C" fn(*mut c_void, *mut c_void, u32, *const ThufurTileOp, u32) -> i32>,
}

pub const THUFUR_TILE_UNMAP: u32 = 0;
pub const THUFUR_TILE_MAP: u32 = 1;
pub const THUFUR_TILE_SPARE: u32 = 2;

#[derive(Clone, Copy)]
#[repr(C)]
pub struct ThufurTileOp {
    pub level: u32,
    pub slice: u32,
    pub x: u32,
    pub y: u32,
    pub mode: u32,
    pub reserved: u32,
    pub offset: u64,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurTessellationBindings {
    pub shader: *mut c_void,
    pub constants: *const f32,
    pub constant_count: u32,
    pub memory: *const ThufurSM5Memory,
    pub memory_count: u32,
    pub resources: *const ThufurDXResourceView,
    pub resource_count: u32,
    pub samplers: *const ThufurSM5Sampler,
    pub classes: ThufurShaderClasses,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSM5GraphicsPlan {
    pub count: u32,
    pub bindings: [ThufurStorageBinding; THUFUR_STORAGE_BINDINGS as usize],
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurIndirectDrawInput {
    pub arguments: *mut c_void,
    pub indices: *mut c_void,
    pub argument_offset: u32,
    pub index_offset: u32,
    pub index_width: u32,
    pub topology: u32,
    pub indexed: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurIndirectDrawPlan {
    pub handle: *mut c_void,
    pub vertices: u32,
    pub topology: u32,
}

#[derive(Clone, Copy, FromZeros)]
#[repr(C)]
pub struct ThufurSVGA3DSM5 {
    pub size: u32,
    pub shader: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            *const u8,
            usize,
            Option<extern "C" fn(*mut c_void)>,
            *mut c_void,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub release_shader: Option<extern "C" fn(*mut c_void)>,
    pub dispatch: Option<extern "C" fn(*mut c_void, *const ThufurSM5Dispatch) -> c_int>,
    pub create_counter: Option<extern "C" fn(*mut c_void, u32, *mut *mut c_void) -> c_int>,
    pub release_counter: Option<extern "C" fn(*mut c_void)>,
    pub reset_counter: Option<extern "C" fn(*mut c_void, *mut c_void, u32) -> c_int>,
    pub read_counter: Option<extern "C" fn(*mut c_void, *mut c_void, *mut u32) -> c_int>,
    pub copy_counter: Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u32) -> c_int>,
    pub device_fences: Option<extern "C" fn(*mut c_void) -> c_int>,
    pub graphics_plan:
        Option<extern "C" fn(*mut c_void, u32, u32, *mut ThufurSM5GraphicsPlan) -> c_int>,
    pub graphics_bindings: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            *const ThufurSM5Memory,
            u32,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub release_graphics: Option<extern "C" fn(*mut c_void)>,
    pub image_bindings: Option<
        extern "C" fn(
            *mut c_void,
            u32,
            u32,
            *const ThufurDXResourceView,
            u32,
            *const ThufurSM5Sampler,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub tessellation_bindings: Option<
        extern "C" fn(*mut c_void, *const ThufurTessellationBindings, *mut *mut c_void) -> c_int,
    >,
    pub indirect_draw: Option<
        extern "C" fn(
            *mut c_void,
            *const ThufurIndirectDrawInput,
            *mut ThufurIndirectDrawPlan,
        ) -> c_int,
    >,
}

/// The records the backend's headers declare, which the Metal build checks
/// against these layouts.
const RECORDS: &[thufur_svga::layout::Record] = thufur_svga::c_records! {
    "shader-info.h" {
        ThufurStorageBinding { index, stride, typed, counter, indexed, typed_read }
    }
    "shader.h" {
        ThufurShaderClasses { count, instances }
    }
    "state-stream.h" {
        ThufurStateStream { opaque, read, write, loading, error }
    }
    "stream.h" {
        ThufurStreamTargets { mask, lengths, offsets }
    }
    "svga3d/async-ops.h" {
        ThufurSVGA3DAsyncOps {
            size, read_begin, read_poll, draw, shader_define, poll, discard, queued,
            shader_prefetch
        }
    }
    "svga3d/backend.h" {
        ThufurSVGA3DBackend { size, create, reset, destroy, surface_destroy, allocated_bytes }
    }
    "svga3d/batch.h" {
        ThufurSVGA3DBatch { size, begin, finish }
        ThufurSVGA3DAsyncBatch { size, submit, poll, pause }
        ThufurSVGA3DRecovery { size, recover }
        ThufurSVGA3DCompletion { size, node, destroy, begin, seal, poll, release }
    }
    "svga3d/blit.h" {
        ThufurBlitRect { x, y, width, height }
        ThufurBlit {
            source, target, src, dst, filter, source_level, target_level, source_face, target_face
        }
        ThufurSVGABlit { size, blit }
    }
    "svga3d/copy.h" {
        ThufurSVGA3DCopy { size, copy, fill, poll, read_buffer, read_begin, read_poll, filled }
    }
    "svga3d/depth-stencil.h" {
        ThufurDepthStencilState {
            depth_enable, depth_write, depth_func, stencil_enable, stencil_func, reference,
            read_mask, write_mask, fail, depth_fail, pass, two_sided, back_func, back_fail,
            back_depth_fail, back_pass, depth_bias, back_reference, back_read_mask,
            back_write_mask
        }
        ThufurDepthStencilClear {
            color, attachment, flags, argb, stencil, depth, rectangle_count, rectangles, color_face,
            color_level, color_srgb, depth_face, depth_level
        }
        ThufurSVGA3DDepthStencil { size, define, clear }
    }
    "svga3d/depth-textures.h" {
        ThufurSVGA3DDepthTextures { size, prepare }
    }
    "svga3d/formats.h" {
        ThufurSVGA3DFormats { size, define }
    }
    "svga3d/geometry.h" {
        ThufurDXResourceView { texture, format, elements, flags, range, dimension }
        ThufurVertexFetch {
            index_buffer, count, instances, first, index_offset, index_width, index_base,
            base_vertex, base_instance, instance_offset, primitive_offset, native_restart, cut, rates,
            offsets, indirect, topology
        }
        ThufurGeometryDraw {
            draw, shader, topology, constants, stream, stream_buffers, stream_targets, stream_plan,
            capture, rasterize, auto_buffer, vertex_buffers, vertex_formats, vertex_offsets,
            vertex_strides, vertex_lengths, auto_offset, auto_stride, fetch, vertex_rates, bindings,
            tessellation, storage, classes, raster_stream, additional_streams, pipeline, root
        }
        ThufurSVGAGeometry { size, draw, bindings, release_bindings }
        ThufurSVGA3DAsyncGeometry { size, draw }
    }
    "svga3d/image-io.h" {
        ThufurSVGA3DImageIO { size, transfer }
        ThufurSVGA3DImageWorkspace { size, bytes, acquire, release }
    }
    "svga3d/mip-storage.h" {
        ThufurClearRect { x, y, width, height }
        ThufurSVGA3DMipStorage { size, define, upload, upload_regions, clear, compressed }
    }
    "svga3d/mipmaps.h" {
        ThufurSVGA3DMipmaps { size, generate, read, read_regions, generate_view }
    }
    "svga3d/multisample.h" {
        ThufurSVGAMultisample { size, counts, define, transfer, copy, resolve }
    }
    "svga3d/pipeline.h" {
        ThufurPipelineLease { context, slot, kind }
        ThufurSVGA3DPipelines { size, begin, end, release, state, compute, select, built }
    }
    "svga3d/query.h" {
        ThufurSVGA3DQuery { size, select, read }
        ThufurPipelineStatistics { values }
        ThufurSVGA3DQuerySnapshot {
            size, take, poll, release, timestamp, select_statistics, statistics
        }
    }
    "svga3d/raster.h" {
        ThufurRasterState {
            x, y, width, height, depth_range_set, depth_range, output_srgb, vertex_booleans,
            pixel_booleans, vertex_integers, pixel_integers, flat, last_pixel, lines, fill_mode,
            cull_face, front_winding, primitive_types, point_coordinates, points, polygon_points,
            fog, fog_formula, wrap, clip_planes, fixed_vertex, colors, sample_state_set,
            sample_mask, multisample_antialias, depth_face, depth_level, depth_layers,
            clip_disabled, alpha_to_coverage, primitive_period, viewport, blend_color,
            viewport_count, viewport_index, viewports, scissor_enabled, scissor, scissors,
            depth_bias, depth_bias_slope, depth_bias_clamp, forced_samples
        }
    }
    "svga3d/renderer.h" {
        ThufurDraw {
            target, target_face, target_level, vertex_shader, pixel_shader, vertex_constants,
            pixel_constants, vertex_constant_count, pixel_constant_count, vertex_count,
            attribute_count, attributes, slots, raster, textures, samplers, alpha_test, blend,
            dither, depth_attachment, depth_stencil
        }
        ThufurSVGA3DRenderer { size, upload, readback, draw }
    }
    "svga3d/residency.h" {
        ThufurSVGA3DResidency {
            size, configure, update, remove, command, touch, buffer, cpu, cpu_finish, pin,
            scanout_begin, scanout_wait, scanout_read, read, read_buffer, display_prepare
        }
    }
    "svga3d/segment.h" {
        ThufurSVGA3DSegment { size, limit, create, destroy, buffer, store, load }
    }
    "svga3d/shaders.h" {
        ThufurSVGA3DShaders { size, define, destroy }
    }
    "svga3d/sm5.h" {
        ThufurSM5Memory { buffer, offset, bytes, elements, counter, stride, kind, format }
        ThufurSM5Sampler {
            u, v, w, mip, min, mag, lod_bias, min_lod, max_lod, anisotropy, compare, border,
            reduction, flags
        }
        ThufurSM5Dispatch {
            shader, groups, memory_count, memory, constants, constant_count, resource_count,
            resources, samplers, classes, arguments, argument_offset, root
        }
        ThufurTessellationBindings {
            shader, constants, constant_count, memory, memory_count, resources, resource_count,
            samplers, classes
        }
        ThufurSM5GraphicsPlan { count, bindings }
        ThufurIndirectDrawInput {
            arguments, indices, argument_offset, index_offset, index_width, topology, indexed
        }
        ThufurIndirectDrawPlan { handle, vertices, topology }
        ThufurSVGA3DSM5 {
            size, shader, release_shader, dispatch, create_counter, release_counter, reset_counter,
            read_counter, copy_counter, device_fences, graphics_plan, graphics_bindings,
            release_graphics, image_bindings, tessellation_bindings, indirect_draw
        }
    }
    "svga3d/spaces.h" {
        ThufurRootBlock {
            self_, windows, views, view_params, samplers, sampler_params, heaps, window_bits,
            window_count, view_count, reserved, words
        }
        ThufurSpaceView {
            slot, format, dimension, first_mip, mips, first_layer, layers, plane, mapping, params
        }
        ThufurTileOp { level, slice, x, y, mode, reserved, offset }
        ThufurSVGA3DSpaces {
            size, window_bits, binding_tier, features, create, destroy, map, unmap, window, stream_target,
            view, sampler, root, place, settle, placed_size, forget, barrier, fill, finish,
            copy_buffer, copy_image, tiling, place_tiled, tiles
        }
    }
    "svga3d/state.h" {
        ThufurSVGA3DState { size, read, write }
    }
    "svga3d/stream.h" {
        ThufurSVGA3DStream {
            size, buffer, release_buffer, filled, context, release_context, state, bind, sync,
            replace_buffer, copy_view
        }
    }
    "svga3d/targets.h" {
        ThufurTargetClear { input, colors }
        ThufurSVGATargets { size, maximum, clear, clear_buffer }
    }
};

pub fn c_layout_checks() -> String {
    thufur_svga::layout::c_checks(&[thufur_svga::layout::RECORDS, RECORDS])
}
