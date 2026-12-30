//! Guest-written memory records: every bit pattern is valid to deserialize,
//! so commands must still validate fields.
use crate::base::{VMSVGA_OTABLE_CONTEXT, VMSVGA_OTABLE_MOB, VMSVGA_OTABLE_SCREEN};
use crate::base::{VMSVGA_OTABLE_DXCONTEXT, VMSVGA_OTABLE_SHADER, VMSVGA_OTABLE_SURFACE};
use thufur_driver_protocol::registers::D12_DYNAMIC_WORDS;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

pub trait Wire: FromBytes + IntoBytes + Immutable + KnownLayout + Copy + 'static {
    fn read(bytes: &[u8]) -> Self {
        Self::read_from_prefix(bytes)
            .expect("the bytes hold a record")
            .0
    }

    fn bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    fn head<const N: usize>(&self) -> &[u8; N] {
        self.bytes().first_chunk().expect("a record holds its head")
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        self.as_mut_bytes()
    }

    fn empty() -> Self {
        Self::new_zeroed()
    }

    fn is_empty(&self) -> bool {
        self.bytes().iter().all(|&byte| byte == 0)
    }

    #[allow(
        clippy::chunks_exact_to_as_chunks,
        reason = "a record's size is no const argument"
    )]
    fn all(bytes: &[u8]) -> impl Iterator<Item = (u32, Self)> {
        let records = bytes.chunks_exact(size_of::<Self>());
        records
            .enumerate()
            .map(|(id, record)| (id as u32, Self::read(record)))
    }
}

pub trait TableEntry: Wire {
    const TABLE: u32;
}

macro_rules! wire {
    ($($name:ty: $bytes:literal;)*) => {$(
        impl Wire for $name {}
        const _: () = assert!(size_of::<$name>() == $bytes);
    )*};
}

macro_rules! table_entry {
    ($($name:ty: $table:expr;)*) => {$(
        impl TableEntry for $name {
            const TABLE: u32 = $table;
        }
    )*};
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct MobEntry {
    pub format: u32,
    pub bytes: u32,
    pub base: u64,
}

/// `stream_marker` holds the stream-output byte count with its top bit marking it valid.
#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct SurfaceEntry {
    pub format: u32,
    pub flags: u32,
    pub levels: u32,
    pub samples: u32,
    pub autogen_filter: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mob: u32,
    pub array_size: u32,
    pub pitch: u32,
    pub flags_high: u32,
    pub sample_pattern: u8,
    pub sample_quality: u8,
    pub buffer_stride: u16,
    pub min_lod: u32,
    pub stream_marker: u64,
}

impl SurfaceEntry {
    pub fn words(&self) -> [u32; 16] {
        let (words, _) = self.bytes().as_chunks::<4>();
        std::array::from_fn(|i| u32::from_le_bytes(words[i]))
    }
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct ContextEntry {
    pub id: u32,
    pub mob: u32,
}

/// `kind`: 1 is vertex, 2 is pixel.
#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct ShaderEntry {
    pub kind: u32,
    pub bytes: u32,
    pub offset: u32,
    pub mob: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct ScreenEntry {
    pub image: [u32; 3],
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub flags: u32,
    pub dpi: u32,
    pub reserved: [u32; 7],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxContextEntry {
    pub id: u32,
    pub mob: u32,
}

wire! {
    MobEntry: 16;
    SurfaceEntry: 64;
    ContextEntry: 8;
    ShaderEntry: 16;
    ScreenEntry: 64;
    DxContextEntry: 8;
}

table_entry! {
    MobEntry: VMSVGA_OTABLE_MOB;
    SurfaceEntry: VMSVGA_OTABLE_SURFACE;
    ContextEntry: VMSVGA_OTABLE_CONTEXT;
    ShaderEntry: VMSVGA_OTABLE_SHADER;
    ScreenEntry: VMSVGA_OTABLE_SCREEN;
    DxContextEntry: VMSVGA_OTABLE_DXCONTEXT;
}

pub const INVALID: u32 = u32::MAX;

pub const DX_STAGES: usize = 6;
pub const DX_CONSTANT_BUFFERS: usize = 16;
pub const DX_RESOURCES: usize = 128;
pub const DX_SAMPLERS: usize = 16;
pub const DX_TARGETS: usize = 8;
pub const DX_QUERIES: usize = 64;
pub const DX_UAVS: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct VertexBuffer {
    pub buffer: u32,
    pub stride: u32,
    pub offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct ConstantBuffer {
    pub buffer: u32,
    pub offset: u32,
    pub bytes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxStage {
    pub shader: u32,
    pub constant_buffers: [ConstantBuffer; DX_CONSTANT_BUFFERS],
    pub resources: [u32; DX_RESOURCES],
    pub samplers: [u32; DX_SAMPLERS],
}

/// The tail past `cs_uavs` is reserved for device-private state.
#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxState {
    pub input_layout: u32,
    pub vertex_buffers: [VertexBuffer; 32],
    pub index_buffer: u32,
    reserved0: u32,
    pub index_offset: u32,
    pub index_format: u32,
    pub topology: u32,
    pub blend_state: u32,
    pub blend_factor: [u32; 4],
    pub sample_mask: u32,
    pub depth_stencil_state: u32,
    pub stencil_reference: u32,
    pub rasterizer_state: u32,
    pub depth_view: u32,
    pub targets: [u32; DX_TARGETS],
    reserved1: [u32; 8],
    pub stream_targets: [u32; 4],
    pub stream_output: u32,
    reserved2: [u32; 10],
    pub uav_splice: u32,
    pub viewport_count: u8,
    pub scissor_count: u8,
    reserved3: [u8; 14],
    pub viewports: [[u32; 6]; 16],
    reserved4: [u32; 32],
    pub scissors: [[u32; 4]; 16],
    reserved5: [u32; 64],
    pub predicate: u32,
    pub predicate_value: u32,
    pub interface_mob: u32,
    pub interface_offset: u32,
    pub stages: [DxStage; DX_STAGES],
    reserved6: [u32; 26],
    pub active_queries: [u32; DX_QUERIES],
    pub cotables: [u32; 12],
    reserved7: [u32; 4],
    pub stream_cursor: [u8; 136],
    reserved8: [u32; 26],
    pub ps_uavs: [u32; DX_UAVS],
    pub cs_uavs: [u32; DX_UAVS],
    /// D3D12's back-face stencil, float depth bias and strip cut: one when
    /// a D3D12 list set them, then its D12_DYNAMIC words.
    pub d12_dynamic: [u32; 1 + D12_DYNAMIC_WORDS],
    reserved9: [u32; 182],
}

impl DxState {
    pub fn unbound() -> Self {
        let mut state = Self::empty();
        state.input_layout = INVALID;
        state
            .vertex_buffers
            .iter_mut()
            .for_each(|binding| binding.buffer = INVALID);
        state.index_buffer = INVALID;
        state.blend_state = INVALID;
        state.blend_factor = [1f32.to_bits(); 4];
        state.sample_mask = INVALID;
        state.depth_stencil_state = INVALID;
        state.rasterizer_state = INVALID;
        state.depth_view = INVALID;
        state.targets = [INVALID; DX_TARGETS];
        state.stream_targets = [INVALID; 4];
        state.stream_output = INVALID;
        state.predicate = INVALID;
        state.interface_mob = INVALID;
        for stage in &mut state.stages {
            stage.shader = INVALID;
            stage
                .constant_buffers
                .iter_mut()
                .for_each(|binding| binding.buffer = INVALID);
            stage.resources = [INVALID; DX_RESOURCES];
            stage.samplers = [INVALID; DX_SAMPLERS];
        }
        state.active_queries = [INVALID; DX_QUERIES];
        state.cotables = [INVALID; 12];
        state.ps_uavs = [INVALID; DX_UAVS];
        state.cs_uavs = [INVALID; DX_UAVS];
        state
    }
}

wire! {
    VertexBuffer: 12;
    ConstantBuffer: 12;
    DxStage: 772;
    DxState: 8192;
}

const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(DxState, index_buffer) == 388);
    assert!(offset_of!(DxState, topology) == 404);
    assert!(offset_of!(DxState, blend_state) == 408);
    assert!(offset_of!(DxState, depth_stencil_state) == 432);
    assert!(offset_of!(DxState, depth_view) == 444);
    assert!(offset_of!(DxState, stream_targets) == 512);
    assert!(offset_of!(DxState, stream_output) == 528);
    assert!(offset_of!(DxState, uav_splice) == 572);
    assert!(offset_of!(DxState, viewport_count) == 576);
    assert!(offset_of!(DxState, viewports) == 592);
    assert!(offset_of!(DxState, scissors) == 1104);
    assert!(offset_of!(DxState, predicate) == 1616);
    assert!(offset_of!(DxState, interface_mob) == 1624);
    assert!(offset_of!(DxState, stages) == 1632);
    assert!(offset_of!(DxState, active_queries) == 6368);
    assert!(offset_of!(DxState, cotables) == 6624);
    assert!(offset_of!(DxState, stream_cursor) == 6688);
    assert!(offset_of!(DxState, ps_uavs) == 6928);
    assert!(offset_of!(DxState, cs_uavs) == 7184);
};

pub trait DxEntry: Wire {
    const TABLE: u32;
}

pub const VIEW_BUFFER: u32 = 1;
pub const VIEW_1D: u32 = 2;
pub const VIEW_2D: u32 = 3;
pub const VIEW_3D: u32 = 4;

/// `range` holds `(level, slices)` for targets, level and slice ranges for
/// sampled images, or `(first, count)` for buffers.
#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxView {
    pub resource: u32,
    pub format: u32,
    pub dimension: u32,
    pub range: [u32; 5],
}

impl DxView {
    pub fn is_buffer(&self) -> bool {
        self.dimension == VIEW_BUFFER
    }

    pub fn first_element(&self) -> u32 {
        self.range[0]
    }

    pub fn elements(&self) -> u32 {
        self.range[1]
    }

    /// The read-only aspects of a depth/stencil view: 1 depth, 2 stencil.
    pub fn read_only(&self) -> u32 {
        self.range[3] & 3
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxTargetView(pub DxView);

#[repr(transparent)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxDepthView(pub DxView);

#[repr(transparent)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxResourceView(pub DxView);

/// Buffers keep their flags in `view.range[2]`.
#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxUav {
    pub view: DxView,
    /// A structured buffer's hidden counter, as the guest last read it back.
    pub structure_count: u32,
    reserved: [u32; 7],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxElement {
    pub stream: u32,
    pub offset: u32,
    pub format: u32,
    pub classification: u32,
    pub step: u32,
    pub register: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxInputLayout {
    reserved0: u32,
    pub count: u32,
    pub elements: [DxElement; 32],
    reserved1: [u32; 62],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxBlend {
    pub descriptor: [u8; 128],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxStencilFace {
    pub fail: u8,
    pub depth_fail: u8,
    pub pass: u8,
    pub function: u8,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxDepthStencil {
    pub depth_enable: u8,
    pub depth_write: u8,
    pub depth_function: u8,
    pub stencil_enable: u8,
    pub front_enable: u8,
    pub back_enable: u8,
    pub read_mask: u8,
    pub write_mask: u8,
    pub front: DxStencilFace,
    pub back: DxStencilFace,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxRasterizer {
    pub fill: u8,
    pub cull: u8,
    pub front_counter_clockwise: u8,
    pub provoking_last: u8,
    pub depth_bias: i32,
    pub depth_bias_clamp: u32,
    pub slope_scaled_bias: u32,
    pub depth_clip: u8,
    pub scissor: u8,
    pub multisample: u8,
    pub line_antialias: u8,
    pub line_width: u32,
    pub stipple: u8,
    reserved: [u8; 3],
    pub forced_samples: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxSampler {
    pub filter: u32,
    pub address: [u8; 3],
    reserved0: u8,
    pub lod_bias: u32,
    pub anisotropy: u8,
    pub comparison: u8,
    reserved1: [u8; 2],
    pub border: [u32; 4],
    pub min_lod: u32,
    pub max_lod: u32,
    reserved2: [u32; 6],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxStreamOutput {
    pub count: u32,
    pub declarations: [[u32; 4]; 64],
    pub strides: [u32; 4],
    pub rasterized_stream: u32,
    reserved0: u32,
    pub mob: u32,
    reserved1: u32,
    pub native: u8,
    reserved2: [u8; 987],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxQuery {
    pub kind: u8,
    reserved: [u8; 2],
    pub state: u8,
    pub flags: u32,
    pub mob: u32,
    pub offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DxShaderEntry {
    pub stage: u32,
    pub bytes: u32,
    pub offset: u32,
    pub mob: u32,
    reserved: [u32; 4],
}

wire! {
    DxView: 32;
    DxTargetView: 32;
    DxDepthView: 32;
    DxResourceView: 32;
    DxUav: 64;
    DxElement: 24;
    DxInputLayout: 1024;
    DxBlend: 128;
    DxStencilFace: 4;
    DxDepthStencil: 16;
    DxRasterizer: 32;
    DxSampler: 64;
    DxStreamOutput: 2048;
    DxQuery: 16;
    DxShaderEntry: 32;
}

macro_rules! dx_entry {
    ($($name:ty: $table:literal;)*) => {$(
        impl DxEntry for $name {
            const TABLE: u32 = $table;
        }
    )*};
}

dx_entry! {
    DxTargetView: 0;
    DxDepthView: 1;
    DxResourceView: 2;
    DxInputLayout: 3;
    DxBlend: 4;
    DxDepthStencil: 5;
    DxRasterizer: 6;
    DxSampler: 7;
    DxStreamOutput: 8;
    DxQuery: 9;
    DxShaderEntry: 10;
    DxUav: 11;
}

/// Bytes of an entry of each DX table, the UAV table last.
pub const DX_ENTRY_BYTES: [u32; 12] = [32, 32, 32, 1024, 128, 16, 32, 64, 2048, 16, 32, 64];
