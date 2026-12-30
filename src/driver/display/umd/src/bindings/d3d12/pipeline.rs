//! A shader carries its root layout behind its tokens.
use super::super::{raw::*, resource, state, stream, vertex};
use super::descriptors;
use super::device::{BLEND, DEPTH, Device, LAYOUT, QUERY, RASTER, SHADER, STREAM, device};
use crate::protocol::dx12::{
    HEAP_SPACE, LayoutEntry, ROOT_LAYOUT_MAGIC, ROOT_WORDS, VIEW_SPACE, source,
};
use core::ptr;

#[derive(Clone, Copy)]
pub(super) struct State {
    pub id: u32,
    pub back_masks: u32,
    pub bias: [f32; 3],
    pub raster: [u32; 9],
}

impl State {
    const NONE: Self = Self {
        id: u32::MAX,
        back_masks: 0,
        bias: [0.0; 3],
        raster: [0; 9],
    };
}

fn state_of(handle: *mut core::ffi::c_void) -> State {
    // SAFETY: The runtime retains the state objects a pipeline names.
    unsafe {
        handle
            .cast::<State>()
            .as_ref()
            .copied()
            .unwrap_or(State::NONE)
    }
}

fn state_id(handle: *mut core::ffi::c_void) -> u32 {
    state_of(handle).id
}

fn define(d: &Device, kind: usize, opcode: u32, words: &mut [u32]) -> u32 {
    let Ok(mut definitions) = d.definitions.lock() else {
        return u32::MAX;
    };
    let id = definitions.object(kind);
    words[0] = id;
    definitions.define(kind, id, opcode, words, &[]);
    id
}

unsafe fn define_state(
    d: &Device,
    kind: usize,
    opcode: u32,
    words: &mut [u32],
    output: *mut core::ffi::c_void,
    state: State,
) {
    let id = define(d, kind, opcode, words);
    if id != u32::MAX {
        // SAFETY: The runtime owns the private storage it sized for this state.
        unsafe { output.cast::<State>().write(State { id, ..state }) };
    }
}

fn destroy_state(d: &Device, kind: usize, opcode: u32, handle: *mut core::ffi::c_void) {
    let id = state_id(handle);
    if id != u32::MAX
        && let Ok(mut definitions) = d.definitions.lock()
    {
        definitions.destroy(kind, id, opcode);
    }
}

macro_rules! sized {
    ($name:ident, $args:ty, $type:ty) => {
        pub(super) unsafe extern "system" fn $name(_d: D3D12DDI_HDEVICE, _a: *const $args) -> u64 {
            size_of::<$type>() as u64
        }
    };
}
sized!(blend_size, D3D12DDI_BLEND_DESC_0010, State);
sized!(depth_size, D3D12DDI_DEPTH_STENCIL_DESC_0025, State);
sized!(depth_size_0095, D3D12DDI_DEPTH_STENCIL_DESC_0095, State);
sized!(raster_size, D3D12DDI_RASTERIZER_DESC_0010, State);
sized!(raster_size_0102, D3D12DDI_RASTERIZER_DESC_0102, State);
sized!(layout_size, D3D12DDIARG_CREATEELEMENTLAYOUT_0010, State);
sized!(shader_size, D3D12DDIARG_CREATE_SHADER_0026, Shader);
sized!(
    root_size,
    D3D12DDIARG_CREATE_ROOT_SIGNATURE_0013,
    RootSignature
);
sized!(
    root_size_0100,
    D3D12DDIARG_CREATE_ROOT_SIGNATURE_0100,
    RootSignature
);
sized!(
    pipeline_size,
    D3D12DDIARG_CREATE_PIPELINE_STATE_0075,
    Pipeline
);
sized!(
    pipeline_size_0099,
    D3D12DDIARG_CREATE_PIPELINE_STATE_0099,
    Pipeline
);

pub(super) unsafe extern "system" fn create_blend(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDI_BLEND_DESC_0010,
    output: D3D12DDI_HBLENDSTATE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the private storage.
    unsafe {
        let a = &*args;
        let words = state::blend_words(
            a.AlphaToCoverageEnable != 0,
            a.IndependentBlendEnable != 0,
            a.RenderTarget.iter().map(|t| state::BlendTarget {
                enable: t.BlendEnable != 0,
                logic: (t.LogicOpEnable != 0).then_some(t.LogicOp as u8),
                factors: [
                    t.SrcBlend,
                    t.DestBlend,
                    t.BlendOp,
                    t.SrcBlendAlpha,
                    t.DestBlendAlpha,
                    t.BlendOpAlpha,
                ],
                mask: t.RenderTargetWriteMask,
            }),
        );
        match words {
            Ok(mut words) => {
                define_state(d, BLEND, 1193, &mut words, output.pDrvPrivate, State::NONE)
            }
            Err(error) => d.fail(error),
        }
    }
}

/// Defines a depth state from either form: the front face's masks go to the
/// definition and the back face's to D3D12's dynamic state.
macro_rules! create_depth {
    ($name:ident, $args:ty, $masks:ident) => {
        pub(super) unsafe extern "system" fn $name(
            hdevice: D3D12DDI_HDEVICE,
            args: *const $args,
            output: D3D12DDI_HDEPTHSTENCILSTATE,
        ) {
            // SAFETY: The runtime passes a live device.
            let d = unsafe { device(hdevice) };
            // SAFETY: The runtime owns the description and the private storage.
            unsafe {
                let a = &*args;
                let face = |f: &D3D12DDI_DEPTH_STENCILOP_DESC| {
                    [
                        f.StencilFailOp,
                        f.StencilDepthFailOp,
                        f.StencilPassOp,
                        f.StencilFunc,
                    ]
                };
                let (front, back) = $masks!(a);
                let words = state::depth_words(&state::Depth {
                    enable: a.DepthEnable != 0,
                    write: a.DepthWriteMask,
                    function: a.DepthFunc,
                    stencil: a.StencilEnable != 0,
                    front: a.FrontEnable != 0,
                    back: a.BackEnable != 0,
                    read_mask: front[0],
                    write_mask: front[1],
                    faces: [face(&a.FrontFace), face(&a.BackFace)],
                });
                let state = State {
                    back_masks: u32::from(back[0]) | u32::from(back[1]) << 8,
                    ..State::NONE
                };
                match words {
                    Ok(mut words) => {
                        define_state(d, DEPTH, 1195, &mut words, output.pDrvPrivate, state)
                    }
                    Err(error) => d.fail(error),
                }
            }
        }
    };
}
macro_rules! shared_masks {
    ($a:expr) => {{
        let masks = [$a.StencilReadMask, $a.StencilWriteMask];
        (masks, masks)
    }};
}
macro_rules! face_masks {
    ($a:expr) => {
        (
            [$a.FrontFaceStencilReadMask, $a.FrontFaceStencilWriteMask],
            [$a.BackFaceStencilReadMask, $a.BackFaceStencilWriteMask],
        )
    };
}
create_depth!(create_depth, D3D12DDI_DEPTH_STENCIL_DESC_0025, shared_masks);
create_depth!(
    create_depth_0095,
    D3D12DDI_DEPTH_STENCIL_DESC_0095,
    face_masks
);

/// Defines a rasterizer from either form. The definition's integer bias is
/// what a list of DDI 0094 draws with; one of 0102 sends the float one.
macro_rules! create_raster {
    ($name:ident, $args:ty, $bias:expr, $lines:expr) => {
        pub(super) unsafe extern "system" fn $name(
            hdevice: D3D12DDI_HDEVICE,
            args: *const $args,
            output: D3D12DDI_HRASTERIZERSTATE,
        ) {
            // SAFETY: The runtime passes a live device.
            let d = unsafe { device(hdevice) };
            // SAFETY: The runtime owns the description and the private storage.
            unsafe {
                let a = &*args;
                let bias: f32 = $bias(a);
                let (multisample, antialiased): (bool, bool) = $lines(a);
                // D3D12 always scissors.
                let mut words = [
                    0,
                    (a.FillMode as u32)
                        | (a.CullMode as u32) << 8
                        | u32::from(a.FrontCounterClockwise != 0) << 16,
                    bias as i32 as u32,
                    a.DepthBiasClamp.to_bits(),
                    a.SlopeScaledDepthBias.to_bits(),
                    u32::from(a.DepthClipEnable != 0)
                        | 1 << 8
                        | u32::from(multisample) << 16
                        | u32::from(antialiased) << 24,
                    1.0f32.to_bits(),
                    0,
                    a.ForcedSampleCount,
                ];
                let state = State {
                    bias: [bias, a.DepthBiasClamp, a.SlopeScaledDepthBias],
                    raster: words,
                    ..State::NONE
                };
                define_state(d, RASTER, 1288, &mut words, output.pDrvPrivate, state);
            }
        }
    };
}
create_raster!(
    create_raster,
    D3D12DDI_RASTERIZER_DESC_0010,
    |a: &D3D12DDI_RASTERIZER_DESC_0010| a.DepthBias as f32,
    |a: &D3D12DDI_RASTERIZER_DESC_0010| (a.MultisampleEnable != 0, a.AntialiasedLineEnable != 0)
);
// The line mode replaces the multisample and antialiased-line switches as
// the runtime decomposes it for earlier drivers. Quadrilateral lines are the
// device's multisampled ones, whose width is one, as narrow lines take and
// wide ones may.
create_raster!(
    create_raster_0102,
    D3D12DDI_RASTERIZER_DESC_0102,
    |a: &D3D12DDI_RASTERIZER_DESC_0102| a.DepthBias,
    |a: &D3D12DDI_RASTERIZER_DESC_0102| match a.LineRasterizationMode {
        D3D12DDI_LINE_RASTERIZATION_MODE_D3D12DDI_LINE_RASTERIZATION_MODE_ALIASED => (false, false),
        D3D12DDI_LINE_RASTERIZATION_MODE_D3D12DDI_LINE_RASTERIZATION_MODE_ALPHA_ANTIALIASED => {
            (false, true)
        }
        _ => (true, false),
    }
);

pub(super) unsafe extern "system" fn create_layout(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATEELEMENTLAYOUT_0010,
    output: D3D12DDI_HELEMENTLAYOUT,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the private storage.
    unsafe {
        let a = &*args;
        if a.NumElements == 0 {
            output.pDrvPrivate.cast::<State>().write(State::NONE);
            return;
        }
        let elements = core::slice::from_raw_parts(a.pVertexElements, a.NumElements as usize);
        let mut words = vec![0];
        for e in elements {
            let Ok(format) = vertex::format(e.Format) else {
                d.fail(THUFUR_NOTIMPL);
                return;
            };
            words.extend([
                e.InputSlot,
                e.AlignedByteOffset,
                format,
                e.InputSlotClass as u32,
                e.InstanceDataStepRate,
                e.InputRegister,
            ]);
        }
        define_state(d, LAYOUT, 1191, &mut words, output.pDrvPrivate, State::NONE);
    }
}

pub(super) unsafe extern "system" fn destroy_blend(h: D3D12DDI_HDEVICE, s: D3D12DDI_HBLENDSTATE) {
    // SAFETY: The runtime passes a live device.
    destroy_state(unsafe { device(h) }, BLEND, 1194, s.pDrvPrivate);
}
pub(super) unsafe extern "system" fn destroy_depth(
    h: D3D12DDI_HDEVICE,
    s: D3D12DDI_HDEPTHSTENCILSTATE,
) {
    // SAFETY: The runtime passes a live device.
    destroy_state(unsafe { device(h) }, DEPTH, 1196, s.pDrvPrivate);
}
pub(super) unsafe extern "system" fn destroy_raster(
    h: D3D12DDI_HDEVICE,
    s: D3D12DDI_HRASTERIZERSTATE,
) {
    // SAFETY: The runtime passes a live device.
    destroy_state(unsafe { device(h) }, RASTER, 1198, s.pDrvPrivate);
}
pub(super) unsafe extern "system" fn destroy_layout(
    h: D3D12DDI_HDEVICE,
    s: D3D12DDI_HELEMENTLAYOUT,
) {
    // SAFETY: The runtime passes a live device.
    destroy_state(unsafe { device(h) }, LAYOUT, 1192, s.pDrvPrivate);
}

#[derive(Clone, Copy)]
pub(super) struct Parameter {
    pub word: u32,
    pub samplers: bool,
}

pub(super) struct RootSignature {
    pub parameters: Vec<Parameter>,
    entries: Vec<(u32, LayoutEntry)>,
}

const ALL_STAGES: u32 = D3D12DDI_SHADER_VISIBILITY_D3D12DDI_SHADER_VISIBILITY_ALL as u32;

// Version 1.2 adds static sampler flags. The two sampler conversions
// preserve that distinction while the runtime entry points share the rest.
macro_rules! create_root {
    ($name:ident, $args:ty, $version:ident) => {
        pub(super) unsafe extern "system" fn $name(
            hdevice: D3D12DDI_HDEVICE,
            args: *const $args,
            output: D3D12DDI_HROOTSIGNATURE,
        ) -> HRESULT {
            // SAFETY: The runtime passes a live device.
            let d = unsafe { device(hdevice) };
            // SAFETY: The runtime owns the description and the private storage.
            unsafe {
                let s = &*(*args).__bindgen_anon_1.$version;
                let statics = array(s.pStaticSamplers, s.NumStaticSamplers)
                    .iter()
                    .map(Into::into);
                match lower_root(
                    d,
                    array(s.pRootParameters, s.NumParameters),
                    s.Flags,
                    statics,
                ) {
                    Ok(root) => {
                        output.pDrvPrivate.cast::<RootSignature>().write(root);
                        THUFUR_OK
                    }
                    Err(error) => error,
                }
            }
        }
    };
}
create_root!(
    create_root,
    D3D12DDIARG_CREATE_ROOT_SIGNATURE_0013,
    pRootSignature_1_1
);
create_root!(
    create_root_0100,
    D3D12DDIARG_CREATE_ROOT_SIGNATURE_0100,
    pRootSignature_1_2
);

/// # Safety
/// The runtime validated the array and its count.
unsafe fn array<'a, T>(pointer: *const T, count: u32) -> &'a [T] {
    if count == 0 {
        &[]
    } else {
        // SAFETY: As the caller guarantees.
        unsafe { core::slice::from_raw_parts(pointer, count as usize) }
    }
}

unsafe fn lower_root(
    d: &Device,
    roots: &[D3D12DDI_ROOT_PARAMETER_0013],
    flags: D3D12DDI_ROOT_SIGNATURE_FLAGS,
    statics: impl Iterator<Item = descriptors::StaticSampler>,
) -> Result<RootSignature, HRESULT> {
    let mut parameters = Vec::with_capacity(roots.len());
    let mut entries = Vec::new();
    let mut word = 0u32;
    // SAFETY: The runtime validated the parameter unions by their types.
    unsafe {
        for p in roots {
            let visibility = p.ShaderVisibility as u32;
            let u = &p.__bindgen_anon_1;
            let mut samplers = false;
            let used = match p.ParameterType {
                D3D12DDI_ROOT_PARAMETER_TYPE_D3D12DDI_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                    let table = &u.DescriptorTable;
                    let mut next = 0;
                    for r in array(table.pDescriptorRanges, table.NumDescriptorRanges) {
                        let kind = match r.RangeType {
                            D3D12DDI_DESCRIPTOR_RANGE_TYPE_D3D12DDI_DESCRIPTOR_RANGE_TYPE_CBV => 0,
                            D3D12DDI_DESCRIPTOR_RANGE_TYPE_D3D12DDI_DESCRIPTOR_RANGE_TYPE_SRV => 1,
                            D3D12DDI_DESCRIPTOR_RANGE_TYPE_D3D12DDI_DESCRIPTOR_RANGE_TYPE_UAV => 2,
                            _ => {
                                samplers = true;
                                3
                            }
                        };
                        let offset = if r.OffsetInDescriptorsFromTableStart == u32::MAX {
                            next
                        } else {
                            r.OffsetInDescriptorsFromTableStart
                        };
                        next = offset.saturating_add(r.NumDescriptors);
                        entries.push((
                            visibility,
                            LayoutEntry {
                                kind,
                                space: r.RegisterSpace,
                                lower: r.BaseShaderRegister,
                                upper: if r.NumDescriptors == u32::MAX {
                                    u32::MAX
                                } else {
                                    r.BaseShaderRegister + r.NumDescriptors - 1
                                },
                                source: source::TABLE,
                                word,
                                offset,
                            },
                        ));
                    }
                    1
                }
                D3D12DDI_ROOT_PARAMETER_TYPE_D3D12DDI_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                    let c = &u.Constants;
                    entries.push((
                        visibility,
                        LayoutEntry {
                            kind: 0,
                            space: c.RegisterSpace,
                            lower: c.ShaderRegister,
                            upper: c.ShaderRegister,
                            source: source::CONSTANTS,
                            word,
                            offset: 0,
                        },
                    ));
                    c.Num32BitValues
                }
                kind => {
                    let r = &u.Descriptor;
                    entries.push((
                        visibility,
                        LayoutEntry {
                            kind: match kind {
                                D3D12DDI_ROOT_PARAMETER_TYPE_D3D12DDI_ROOT_PARAMETER_TYPE_CBV => 0,
                                D3D12DDI_ROOT_PARAMETER_TYPE_D3D12DDI_ROOT_PARAMETER_TYPE_SRV => 1,
                                _ => 2,
                            },
                            space: r.RegisterSpace,
                            lower: r.ShaderRegister,
                            upper: r.ShaderRegister,
                            source: source::DESCRIPTOR,
                            word,
                            offset: 0,
                        },
                    ));
                    2
                }
            };
            parameters.push(Parameter { word, samplers });
            word += used;
        }
        if word as usize > ROOT_WORDS {
            return Err(THUFUR_INVALIDARG);
        }
        // Every stage reads the view words a view-instanced draw sets, as a
        // constant buffer of the system's register space.
        entries.push((
            0,
            LayoutEntry {
                kind: 0,
                space: VIEW_SPACE,
                lower: 0,
                upper: 0,
                source: source::CONSTANTS,
                word: ROOT_WORDS as u32,
                offset: 0,
            },
        ));
        // Shader model 6.6 indexes the heaps themselves, as ranges of the
        // system's register space, where the root signature allows it.
        use D3D12DDI_ROOT_SIGNATURE_FLAGS_D3D12DDI_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED as VIEWS;
        use D3D12DDI_ROOT_SIGNATURE_FLAGS_D3D12DDI_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED as SAMPLERS;
        let heaps = [(VIEWS, &[0, 1, 2][..], 0), (SAMPLERS, &[3][..], 1)];
        for (flag, kinds, heap) in heaps {
            if flags & flag == 0 {
                continue;
            }
            for &kind in kinds {
                entries.push((
                    0,
                    LayoutEntry {
                        kind,
                        space: HEAP_SPACE,
                        lower: 0,
                        upper: u32::MAX,
                        source: source::HEAP,
                        word: heap,
                        offset: 0,
                    },
                ));
            }
        }
        for sampler in statics {
            entries.push((
                sampler.visibility,
                LayoutEntry {
                    kind: 3,
                    space: sampler.space,
                    lower: sampler.register,
                    upper: sampler.register,
                    source: source::STATIC,
                    word: descriptors::static_sampler(d, &sampler)?,
                    offset: 0,
                },
            ));
        }
    }
    Ok(RootSignature {
        parameters,
        entries,
    })
}

pub(super) unsafe extern "system" fn destroy_root(
    _d: D3D12DDI_HDEVICE,
    root: D3D12DDI_HROOTSIGNATURE,
) {
    // SAFETY: The runtime destroys each root signature once.
    unsafe { ptr::drop_in_place(root.pDrvPrivate.cast::<RootSignature>()) };
}

pub(super) struct Shader {
    pub id: u32,
    allocation: D3DKMT_HANDLE,
    stream: u32,
}

fn create_shader(
    d: &Device,
    args: &D3D12DDIARG_CREATE_SHADER_0026,
    stage: u32,
    visibility: u32,
    stream: Option<stream::Descriptor>,
) -> Result<Shader, HRESULT> {
    // SAFETY: The runtime owns the tokens, and retains the root signature.
    unsafe {
        // Stream output without a geometry shader declares only the stream.
        let code = args.pShaderCode;
        // Tokens need no alignment, so they are read as bytes.
        let bytes: &[u8] = if code.is_null() {
            &[]
        } else {
            let words = code.add(1).read_unaligned() as usize;
            core::slice::from_raw_parts(code.cast(), words * 4)
        };
        // Shader model 6 arrives as DXIL, which goes to the device as SM5.1:
        // the runtime's own, and the one it converts DXBC into.
        let lowered;
        let mut tokens = bytes;
        if bytes.get(8..12) == Some(b"DXIL") {
            let words = thufur_dxil::lower(bytes).map_err(|error| match error {
                thufur_dxil::Error::Unsupported(_) => THUFUR_NOTIMPL,
                thufur_dxil::Error::Malformed(_) => THUFUR_INVALIDARG,
            })?;
            lowered = words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>();
            tokens = &lowered;
        }
        let words = tokens.len() / 4;
        let root = args
            .hRootSignature
            .pDrvPrivate
            .cast::<RootSignature>()
            .as_ref();
        let mut trailer = Vec::new();
        if let Some(root) = root.filter(|_| words != 0) {
            let seen: Vec<_> = root
                .entries
                .iter()
                .filter(|(v, _)| *v == ALL_STAGES || *v == visibility)
                .map(|&(_, e)| e)
                .collect();
            trailer.extend([ROOT_LAYOUT_MAGIC, seen.len() as u32]);
            for e in seen {
                trailer.extend([
                    e.kind, e.space, e.lower, e.upper, e.source, e.word, e.offset,
                ]);
            }
        }
        let bytes = ((words + trailer.len()) * 4) as u32;
        let mut definitions = d.definitions.lock().map_err(|_| THUFUR_FAIL)?;
        let handle = d.legacy_handle();
        let declared = stream.as_ref().map_or(0, |s| s.declarations.len() * 4);
        let (allocation, mob) = resource::internal_buffer(handle, bytes + declared as u32)?;
        let kernel = d.services();
        let data = kernel.lock(allocation)?;
        ptr::copy_nonoverlapping(tokens.as_ptr(), data, tokens.len());
        ptr::copy_nonoverlapping(
            trailer.as_ptr().cast::<u8>(),
            data.add(words * 4),
            trailer.len() * 4,
        );
        if let Some(stream) = &stream {
            ptr::copy_nonoverlapping(
                stream.declarations.as_ptr().cast::<u8>(),
                data.add(bytes as usize),
                declared,
            );
        }
        kernel.unlock(allocation)?;
        let mut id = u32::MAX;
        if words != 0 {
            id = definitions.object(SHADER);
            definitions.define(SHADER, id, 1201, &[id, stage, bytes], &[allocation]);
            // The first word becomes the context that runs it.
            definitions.define(SHADER, id, 1203, &[0, id, mob, 0], &[allocation]);
        }
        let mut stream_id = u32::MAX;
        if let Some(mut stream) = stream {
            stream_id = definitions.object(STREAM);
            stream.definition[0] = stream_id;
            definitions.define(STREAM, stream_id, 1273, &stream.definition, &[]);
            definitions.define(
                STREAM,
                stream_id,
                1275,
                &[stream_id, mob, bytes, declared as u32],
                &[allocation],
            );
        }
        Ok(Shader {
            id,
            allocation,
            stream: stream_id,
        })
    }
}

macro_rules! shader {
    ($name:ident, $stage:literal, $visibility:literal) => {
        pub(super) unsafe extern "system" fn $name(
            hdevice: D3D12DDI_HDEVICE,
            args: *const D3D12DDIARG_CREATE_SHADER_0026,
            output: D3D12DDI_HSHADER,
        ) {
            // SAFETY: The runtime passes a live device.
            let d = unsafe { device(hdevice) };
            // SAFETY: The runtime owns the description and the private storage.
            unsafe {
                match create_shader(d, &*args, $stage, $visibility, None) {
                    Ok(shader) => output.pDrvPrivate.cast::<Shader>().write(shader),
                    Err(error) => d.fail(error),
                }
            }
        }
    };
}
shader!(create_vertex, 1, 1);
shader!(create_pixel, 2, 5);
shader!(create_geometry, 3, 4);
shader!(create_hull, 4, 2);
shader!(create_domain, 5, 3);
// A compute shader sees all of the root signature.
shader!(create_compute, 6, 0);

sized!(
    stream_shader_size,
    D3D12DDIARG_CREATE_GEOMETRY_SHADER_WITH_STREAM_OUTPUT_0026,
    Shader
);

pub(super) unsafe extern "system" fn create_stream_shader(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_GEOMETRY_SHADER_WITH_STREAM_OUTPUT_0026,
    output: D3D12DDI_HSHADER,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the description and the private storage.
    unsafe {
        let a = &*args;
        let shader = stream::describe(
            a.pOutputStreamDecl.cast(),
            a.NumEntries,
            a.BufferStridesInBytes,
            a.NumStrides,
            a.RasterizedStream,
            !a.CreateShader.pShaderCode.is_null(),
        )
        .and_then(|descriptor| create_shader(d, &a.CreateShader, 3, 4, Some(descriptor)));
        match shader {
            Ok(shader) => output.pDrvPrivate.cast::<Shader>().write(shader),
            Err(error) => d.fail(error),
        }
    }
}

pub(super) unsafe extern "system" fn destroy_shader(
    hdevice: D3D12DDI_HDEVICE,
    shader: D3D12DDI_HSHADER,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime destroys each shader once, after its GPU work.
    unsafe {
        let shader = shader.pDrvPrivate.cast::<Shader>().read();
        // A queue may hold the definition in a batch it has yet to submit, so
        // the allocation waits for that.
        let free = d.definitions.lock().ok().and_then(|mut definitions| {
            let defined = definitions.destroy(SHADER, shader.id, 1202);
            definitions.destroy(STREAM, shader.stream, 1205);
            definitions.release(defined, shader.allocation)
        });
        if let Some(allocation) = free {
            let _ = d.services().free_allocation(allocation, false);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Pipeline {
    pub compute: u32,
    /// Vertex, pixel, geometry, hull and domain.
    pub shaders: [u32; 5],
    pub blend: u32,
    pub sample_mask: u32,
    pub depth: u32,
    pub back_masks: u32,
    pub raster: u32,
    /// Whether `raster` is the pipeline's own, defined for its sample count.
    pub own_raster: bool,
    pub bias: [f32; 3],
    pub strip_cut: u32,
    pub layout: u32,
    pub stream: u32,
    pub views: Views,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Views {
    pub locations: [[u32; 2]; 4],
    pub count: u32,
    pub masked: bool,
}

fn shader_id(shader: D3D12DDI_HSHADER) -> u32 {
    // SAFETY: The runtime retains the shaders a pipeline names.
    unsafe {
        shader
            .pDrvPrivate
            .cast::<Shader>()
            .as_ref()
            .map_or(u32::MAX, |s| s.id)
    }
}

/// A pipeline that draws without targets at more than one sample rasterizes
/// through its own rasterizer, whose forced count the device draws UAV-only
/// work at.
macro_rules! create_pipeline {
    ($name:ident, $args:ty) => {
        pub(super) unsafe extern "system" fn $name(
            hdevice: D3D12DDI_HDEVICE,
            args: *const $args,
            output: D3D12DDI_HPIPELINESTATE,
            _runtime: D3D12DDI_HRTPIPELINESTATE,
        ) -> HRESULT {
            // SAFETY: The runtime passes a live device.
            let d = unsafe { device(hdevice) };
            // SAFETY: The runtime owns the description and the private storage.
            unsafe {
                let a = &*args;
                let raster = state_of(a.hRasterizerState.pDrvPrivate);
                let samples = a.SampleDesc.Count;
                let own_raster = a.NumRenderTargets == 0
                    && a.DSVFormat == DXGI_FORMAT_DXGI_FORMAT_UNKNOWN
                    && samples > 1
                    && raster.id != u32::MAX;
                let raster_id = if own_raster {
                    let mut words = raster.raster;
                    // Multisampled lines are refused with a forced count.
                    words[5] &= !(1 << 16);
                    words[8] = samples;
                    define(d, RASTER, 1288, &mut words)
                } else {
                    raster.id
                };
                output.pDrvPrivate.cast::<Pipeline>().write(Pipeline {
                    compute: shader_id(a.hComputeShader),
                    shaders: [
                        shader_id(a.hVertexShader),
                        shader_id(a.hPixelShader),
                        shader_id(a.hGeometryShader),
                        shader_id(a.hHullShader),
                        shader_id(a.hDomainShader),
                    ],
                    blend: state_id(a.hBlendState.pDrvPrivate),
                    sample_mask: a.SampleMask,
                    depth: state_id(a.hDepthStencilState.pDrvPrivate),
                    back_masks: state_of(a.hDepthStencilState.pDrvPrivate).back_masks,
                    raster: raster_id,
                    own_raster,
                    bias: raster.bias,
                    strip_cut: u32::from(
                        a.IBStripCutValue
                            != D3D12DDI_INDEX_BUFFER_STRIP_CUT_VALUE_D3D12DDI_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
                    ),
                    layout: state_id(a.hElementLayout.pDrvPrivate),
                    stream: a
                        .hGeometryShader
                        .pDrvPrivate
                        .cast::<Shader>()
                        .as_ref()
                        .map_or(u32::MAX, |s| s.stream),
                    views: views(&a.ViewInstancingDesc),
                });
            }
            THUFUR_OK
        }
    };
}
create_pipeline!(create_pipeline, D3D12DDIARG_CREATE_PIPELINE_STATE_0075);
create_pipeline!(create_pipeline_0099, D3D12DDIARG_CREATE_PIPELINE_STATE_0099);

unsafe fn views(d: &D3D12DDI_VIEW_INSTANCING_DESC) -> Views {
    let mut views = Views {
        count: d.ViewInstanceCount.min(4),
        masked: d.Flags & D3D12DDI_VIEW_INSTANCING_FLAGS_D3D12DDI_VIEW_INSTANCING_FLAG_ENABLE_VIEW_INSTANCE_MASKING != 0,
        ..Views::default()
    };
    // SAFETY: The runtime passes `ViewInstanceCount` locations.
    let locations = unsafe { array(d.pViewInstanceLocations, views.count) };
    for (location, l) in views.locations.iter_mut().zip(locations) {
        *location = [l.RenderTargetArrayIndex, l.ViewportArrayIndex];
    }
    views
}

pub(super) unsafe extern "system" fn destroy_pipeline(
    hdevice: D3D12DDI_HDEVICE,
    pipeline: D3D12DDI_HPIPELINESTATE,
) {
    // SAFETY: The runtime destroys a pipeline it created, once.
    let p = unsafe { pipeline.pDrvPrivate.cast::<Pipeline>().read() };
    if p.own_raster && p.raster != u32::MAX {
        // SAFETY: The runtime passes a live device.
        let d = unsafe { device(hdevice) };
        if let Ok(mut definitions) = d.definitions.lock() {
            definitions.destroy(RASTER, p.raster, 1198);
        }
    }
}

pub(super) struct Signature {
    pub stride: u32,
    pub arguments: Vec<[u32; 4]>,
    pub draws: bool,
}

sized!(
    signature_size,
    D3D12DDIARG_CREATE_COMMAND_SIGNATURE_0001,
    Signature
);

pub(super) unsafe extern "system" fn create_signature(
    _device: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_COMMAND_SIGNATURE_0001,
    output: D3D12DDI_HCOMMANDSIGNATURE,
) -> HRESULT {
    use crate::protocol::dx12::indirect;
    // SAFETY: The runtime owns the description, its root signature and storage.
    unsafe {
        let a = &*args;
        let descs = array(a.pArgumentDescs, a.NumArgumentDescs);
        let root = a
            .hRootSignature
            .pDrvPrivate
            .cast::<RootSignature>()
            .as_ref();
        let compute = u32::from(descs.iter().any(|d| {
            d.Type == D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_DISPATCH
        }));
        let word = |parameter: u32| root.map_or(0, |r| r.parameters[parameter as usize].word);
        let mut arguments = Vec::with_capacity(descs.len());
        for d in descs {
            let u = &d.__bindgen_anon_1;
            arguments.push(match d.Type {
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_DRAW => {
                    [indirect::DRAW, 0, 0, 0]
                }
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED => {
                    [indirect::DRAW_INDEXED, 0, 0, 0]
                }
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_DISPATCH => {
                    [indirect::DISPATCH, 0, 0, 0]
                }
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW => {
                    [indirect::VERTEX_BUFFER, u.VertexBuffer.Slot, 0, 0]
                }
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_INDEX_BUFFER_VIEW => {
                    [indirect::INDEX_BUFFER, 0, 0, 0]
                }
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_CONSTANT => [
                    indirect::CONSTANTS,
                    compute,
                    word(u.Constant.RootParameterIndex) + u.Constant.DestOffsetIn32BitValues,
                    u.Constant.Num32BitValuesToSet,
                ],
                D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW
                | D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW
                | D3D12DDI_INDIRECT_ARGUMENT_TYPE_D3D12DDI_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW => [
                    indirect::DESCRIPTOR,
                    compute,
                    word(u.ConstantBufferView.RootParameterIndex),
                    0,
                ],
                _ => return THUFUR_NOTIMPL,
            });
        }
        output.pDrvPrivate.cast::<Signature>().write(Signature {
            stride: a.ByteStride,
            arguments,
            draws: compute == 0,
        });
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy_signature(
    _d: D3D12DDI_HDEVICE,
    s: D3D12DDI_HCOMMANDSIGNATURE,
) {
    // SAFETY: The runtime destroys each signature once.
    unsafe { ptr::drop_in_place(s.pDrvPrivate.cast::<Signature>()) };
}

/// A query heap: DX queries of one kind, each defined when first used.
pub(super) struct QueryHeap {
    owner: *const Device,
    kind: u32,
    /// Guarded by the device's definitions, as defining them is.
    ids: core::cell::UnsafeCell<Vec<u32>>,
}

sized!(
    query_heap_size,
    D3D12DDIARG_CREATE_QUERY_HEAP_0001,
    QueryHeap
);

pub(super) unsafe extern "system" fn create_query_heap(
    hdevice: D3D12DDI_HDEVICE,
    args: *const D3D12DDIARG_CREATE_QUERY_HEAP_0001,
    output: D3D12DDI_HQUERYHEAP,
) -> HRESULT {
    // SAFETY: The runtime passes a live device and owns the description and
    // the private storage.
    unsafe {
        let a = &*args;
        // The wire's occlusion, timestamp, statistics and stream 0 statistics.
        let kind = match a.Type {
            D3D12DDI_QUERY_HEAP_TYPE_D3D12DDI_QUERY_HEAP_TYPE_OCCLUSION => 7,
            D3D12DDI_QUERY_HEAP_TYPE_D3D12DDI_QUERY_HEAP_TYPE_TIMESTAMP
            | D3D12DDI_QUERY_HEAP_TYPE_D3D12DDI_QUERY_HEAP_TYPE_0032_COPY_QUEUE_TIMESTAMP => 1,
            D3D12DDI_QUERY_HEAP_TYPE_D3D12DDI_QUERY_HEAP_TYPE_PIPELINE_STATISTICS => 3,
            D3D12DDI_QUERY_HEAP_TYPE_D3D12DDI_QUERY_HEAP_TYPE_SO_STATISTICS => 8,
            _ => return THUFUR_NOTIMPL,
        };
        output.pDrvPrivate.cast::<QueryHeap>().write(QueryHeap {
            owner: device(hdevice),
            kind,
            ids: core::cell::UnsafeCell::new(vec![u32::MAX; a.Count as usize]),
        });
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy_query_heap(
    _d: D3D12DDI_HDEVICE,
    heap: D3D12DDI_HQUERYHEAP,
) {
    // SAFETY: The runtime destroys each heap once, after its GPU work.
    unsafe {
        let heap = heap.pDrvPrivate.cast::<QueryHeap>();
        if let Ok(mut definitions) = (*(*heap).owner).definitions.lock() {
            for &id in &*(*heap).ids.get() {
                if id != u32::MAX {
                    definitions.destroy(QUERY, id, 1166);
                }
            }
        }
        ptr::drop_in_place(heap);
    }
}

impl QueryHeap {
    pub fn id(&self, element: u32, kind_offset: u32) -> Option<u32> {
        // SAFETY: The runtime retains the device through its heaps.
        let mut definitions = unsafe { (*self.owner).definitions.lock().ok()? };
        // SAFETY: Held definitions exclude every other user of these IDs.
        let ids = unsafe { &mut *self.ids.get() };
        let slot = ids.get_mut(element as usize)?;
        if *slot == u32::MAX {
            let id = definitions.object(QUERY);
            definitions.define(QUERY, id, 1165, &[id, self.kind + kind_offset, 0], &[]);
            *slot = id;
        }
        Some(*slot)
    }

    /// The IDs of a run of elements, with `u32::MAX` for any never used.
    pub fn ids(&self, first: u32, count: u32) -> Vec<u32> {
        // SAFETY: The runtime retains the device through its heaps.
        let Ok(_held) = (unsafe { (*self.owner).definitions.lock() }) else {
            return Vec::new();
        };
        // SAFETY: Held definitions exclude every other user of these IDs.
        let ids = unsafe { &*self.ids.get() };
        ids.iter()
            .skip(first as usize)
            .take(count as usize)
            .copied()
            .collect()
    }
}
