use super::{Emitter, Linkage, failure};
use crate::bytecode::{Error, Stage};
use crate::program::{Declaration, Program, Semantic};
use rspirv::spirv::{self, BuiltIn, Decoration, ExecutionMode, ExecutionModel, StorageClass, Word};
use std::collections::BTreeMap;

mod arithmetic;
mod codec;
mod compared;
mod forced;
mod geometry;
mod heap;
mod images;
mod memory;
mod points;
mod resources;
mod tessellation;
mod wave;
mod wide;

pub use forced::{FORCED_VIEWPORT, forced_geometry};
pub use resources::{Access, Resource, Shape, resources};

/// The descriptor set of each stage's resources, by `Stage::from_abi`; a
/// compute shader's is the vertex stage's.
pub const SETS: [u32; 5] = [1, 2, 3, 4, 5];
/// D3D12 views in the first set and samplers in the second. Without
/// mutable descriptors storage views have a separate array in the second.
pub const HEAP_SETS: [u32; 2] = [6, 7];
/// The binding of storage views, last since its count varies.
pub const STORAGE_VIEWS: u32 = 1;
/// A heap view's flags and volume slice range.
pub const VIEW_PARAM_BYTES: u32 = 8;
/// The push constant offset of a D3D12 shader's root block address.
pub const ROOT_ADDRESS: u32 = 32;
/// A stage set's bindings: texture argument `n` at `IMAGES + n` or, as a
/// buffer, `TEXEL_BUFFERS + n`; sampler `s` at `SAMPLERS + s`; the stage's
/// `k`th buffer in key order at element `k` of `STORAGE`.
pub const IMAGES: u32 = 0;
pub const TEXEL_BUFFERS: u32 = crate::dx::RESOURCE_BINDINGS as u32;
pub const SAMPLERS: u32 = 2 * TEXEL_BUFFERS;
pub const SAMPLER_COUNT: u32 = 16;
pub const STORAGE: u32 = SAMPLERS + SAMPLER_COUNT;
/// The counter of the stage's `k`th buffer, if it has one, at
/// `COUNTERS + k`.
pub const COUNTERS: u32 = STORAGE + 1;
/// A typed UAV buffer that the stage only writes, as texels of its view's
/// format, also at `TYPED + k`.
pub const TYPED: u32 = COUNTERS + crate::reflection::STORAGE_BINDINGS as u32;
/// A byte per storage binding: a bound bit and the word offset of the
/// view from the start of the aligned descriptor.
pub const STORAGE_BOUND: u32 = 8;
pub const STORAGE_PRESENT: u32 = 0x80;
pub const STORAGE_WORDS: u32 = (crate::reflection::STORAGE_BINDINGS as u32).div_ceil(4);
/// The integer registers' word whose bit `s` says that sampler slot `s`
/// filters linearly, for comparisons a shader computes.
pub const COMPARE_LINEAR: u32 = STORAGE_BOUND + STORAGE_WORDS;
/// The words from which each sampler slot's comparison takes four bits:
/// slot `s` at word `COMPARE_FUNCTIONS + s / 8`, bit `4 * (s % 8)`. The low
/// three are a `VkCompareOp`; the fourth says the views are `R16_UNORM`, to
/// whose precision the reference rounds, as a depth sampler's does.
pub const COMPARE_FUNCTIONS: u32 = COMPARE_LINEAR + 1;
/// Depth views whose comparison reference must be rounded to D16 precision.
pub const COMPARE_D16: u32 = COMPARE_FUNCTIONS + 2;
/// The equivalent flag in a D3D12 heap view's parameter word.
pub const VIEW_D16: u32 = 1 << 2;
/// Multisample views whose samples all lie at the pixel center.
pub const CENTERED: u32 = COMPARE_D16 + TEXEL_BUFFERS.div_ceil(32);
/// Bound typed buffers with no stored alpha component.
pub const BUFFER_DEFAULT_ALPHA: u32 = CENTERED + TEXEL_BUFFERS.div_ceil(32);
/// A volume UAV addresses a window of the full mip seen by GetDimensions.
const VOLUME_SLICES: u32 = BUFFER_DEFAULT_ALPHA + TEXEL_BUFFERS.div_ceil(32);
/// Indexed stages append one vector per SRV for its matching shapes,
/// view flags, buffer stride and GetDimensions result.
pub const SRVS: u32 = crate::bytecode::DX_SRVS;
pub const INDEXED_BASE: usize = (VOLUME_SLICES + TEXEL_BUFFERS - SRVS).next_multiple_of(4) as usize;
pub const VIEW_CENTERED: u32 = 1 << 3;
pub const VIEW_ALPHA: u32 = 1 << 4;

/// Word holding the first slice and slice count of the UAV.
pub fn volume_slices(p: &Program, argument: usize) -> Option<u32> {
    let index = u32::from(p.dx.as_ref()?.resources.get(argument)?.index);
    let uav = index.checked_sub(SRVS)?;
    (index < TEXEL_BUFFERS).then_some(VOLUME_SLICES + uav)
}

pub fn indexed_views(p: &Program) -> bool {
    p.dx.as_ref().is_some_and(|b| {
        b.root.is_none() && (b.indexed_shapes != 0 || b.buffers.values().any(|b| b.indexed))
    })
}

pub fn indexed_samplers(p: &Program) -> bool {
    p.dx.as_ref().is_some_and(|b| {
        b.root.is_none()
            && b.resources
                .iter()
                .any(|r| r.access & crate::dx::RESOURCE_INDEXED_SAMPLER != 0)
    })
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum Numeric {
    #[default]
    Float,
    Unsigned,
    Signed,
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Interface {
    /// A BGRX input supplies one in the alpha lane.
    pub inputs: [(Numeric, bool); 32],
    pub colors: [Numeric; 8],
    /// The pixel shader's second color is the first target's second blend
    /// source.
    pub dual: bool,
    pub capture: Vec<Capture>,
    /// Each capture buffer's bytes a vertex.
    pub strides: [u32; 4],
    /// The geometry shader's stream the pixel shader receives.
    pub raster: u32,
    /// The control-point registers a hull shader without a control-point
    /// phase passes on, bit by register: those the domain shader reads.
    pub points: u32,
    /// Vertex and instance bases are available as builtins on indirect draws.
    pub draw_parameters: bool,
    /// The same array holds both sampled and storage images.
    pub mutable_views: bool,
    /// Point lists on devices without a default point size.
    pub point_size: bool,
    /// The texture arguments, bit by argument, whose depth comparisons the
    /// shader computes because their views are color.
    pub computed: u128,
    /// The pixel shader's forced sample count past one, whose coverage it
    /// computes behind `forced_geometry`.
    pub forced: u32,
}

/// `source` is `output_register * 4 + lane`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Capture {
    pub stream: u32,
    pub source: u32,
    pub buffer: u32,
    pub offset: u32,
}

/// The Vulkan vertex stream of D3D stream `stream` when `raster` is
/// rasterized: Vulkan rasterizes stream 0 unless the device can select
/// another, so the two trade places.
pub fn vertex_stream(stream: u32, raster: u32) -> u32 {
    match stream {
        0 => raster,
        s if s == raster => 0,
        s => s,
    }
}

#[derive(Default)]
pub(super) struct State {
    /// Interpolation instructions take interface pointers, before the input
    /// registers are populated in the entry point.
    varyings: BTreeMap<(u8, u8), Word>,
    pub(super) immediate: Option<(Word, u32)>,
    images: BTreeMap<(usize, resources::Shape, Numeric), resources::Image>,
    samplers: BTreeMap<u8, Word>,
    sampler_array: Option<Word>,
    memory: memory::Variables,
    heap: Option<heap::Heap>,
    /// The compute stage's builtin inputs, as `COMPUTE_INPUT` numbers them.
    pub(in crate::spirv) compute: [Option<Word>; 4],
    geometry: geometry::State,
    tessellation: tessellation::State,
    /// The primitive's ID and the invocation's, as `PRIMITIVE_ID` numbers
    /// them.
    ids: [Option<Word>; 2],
    computed: u128,
    /// The sample-position table shared by SAMPLE_POS instructions.
    positions: Option<Word>,
    pub(in crate::spirv) forced: Option<Word>,
    lanes: wave::Lanes,
    /// Whether the last sparse fetch found its tiles, for the status its
    /// instruction writes.
    resident: Option<Word>,
}

pub fn translate(p: &Program, linkage: &Linkage, interface: &Interface) -> Result<Vec<u32>, Error> {
    let Some(bindings) = &p.dx else {
        return Err(failure());
    };
    let group = match p.stage {
        Stage::Vertex | Stage::Fragment | Stage::Geometry | Stage::Hull | Stage::Domain => None,
        Stage::Compute => Some(bindings.compute.group.ok_or_else(failure)?),
    };
    // A routine that ends the shader would need its caller to stop.
    let exits = |range: &std::ops::Range<usize>| {
        p.code[range.clone()]
            .iter()
            .any(|i| i.op == crate::bytecode::Opcode::Exit)
    };
    if p.routines.labels.values().any(exits) {
        return Err(failure());
    }
    let uniforms = p.uniforms.iter().copied().collect();
    let mut e = Emitter::new(p, uniforms);
    e.dx.computed = interface.computed;
    if bindings.root.is_some() {
        e.declare_heap(interface.mutable_views);
    }
    declare(&mut e)?;
    if p.stage == Stage::Fragment {
        for d in p.inputs.values().flatten() {
            let Some(location) = linkage.location(d.semantic) else {
                continue;
            };
            let variable = e.interface(e.t.vec4, StorageClass::Input);
            e.decorate(variable, Decoration::Location, &[location]);
            if d.flat || d.semantic == Semantic::Usage(14, 9) {
                e.decorate(variable, Decoration::Flat, &[]);
            }
            if d.noperspective {
                e.decorate(variable, Decoration::NoPerspective, &[]);
            }
            if d.centroid {
                e.decorate(variable, Decoration::Centroid, &[]);
            }
            if d.sample {
                e.b.capability(spirv::Capability::SampleRateShading);
                e.decorate(variable, Decoration::Sample, &[]);
            }
            e.dx.varyings.insert((d.register, d.mask), variable);
        }
    }
    if p.stage == Stage::Fragment && interface.forced > 1 {
        forced::declare(&mut e);
    }
    match p.stage {
        Stage::Geometry => geometry::declare(&mut e, linkage, interface)?,
        Stage::Hull | Stage::Domain => tessellation::declare(&mut e, interface)?,
        _ => {}
    }
    let procedure = e.b.type_function(e.t.void, []);
    let routines = e.routine_ids();
    let (main, body) = (e.b.id(), e.b.id());
    // The shader's own code runs as a function, so that an early return
    // still reaches the outputs.
    e.begin_routine(body, procedure)?;
    e.body(&p.code[p.routines.main.clone()], &routines)?;
    e.end_routine()?;
    e.subroutines(procedure, &routines)?;
    e.begin_routine(main, procedure)?;
    match p.stage {
        Stage::Vertex => vertex_inputs(&mut e, interface)?,
        Stage::Fragment => {
            pixel_inputs(&mut e)?;
            if interface.forced > 1 {
                forced::coverage(&mut e, linkage, interface.forced)?;
            }
        }
        Stage::Geometry => geometry::inputs(&mut e)?,
        Stage::Domain => tessellation::inputs(&mut e)?,
        _ => {}
    }
    if p.stage == Stage::Hull {
        tessellation::hull(&mut e, &routines)?;
    } else {
        e.b.function_call(e.t.void, None, body, [])
            .map_err(|_| failure())?;
    }
    match p.stage {
        Stage::Vertex | Stage::Domain => {
            vertex_outputs(&mut e, linkage, interface.point_size)?;
            let captured = capture_variables(&mut e, linkage, interface)?;
            store_captures(&mut e, &captured, 0)?;
        }
        Stage::Fragment => pixel_outputs(&mut e, interface, linkage.targets)?,
        _ => {}
    }
    e.end_routine()?;
    let captured = &interface.capture;
    let interface = std::mem::take(&mut e.interface);
    if let Some(group) = group {
        e.b.entry_point(ExecutionModel::GLCompute, main, "main", interface);
        e.b.execution_mode(main, ExecutionMode::LocalSize, group);
        if bindings.compute_derivatives() {
            e.b.extension("SPV_KHR_compute_shader_derivatives");
            let (capability, mode) = if bindings.compute.quads {
                (
                    spirv::Capability::ComputeDerivativeGroupQuadsKHR,
                    ExecutionMode::DerivativeGroupQuadsKHR,
                )
            } else {
                (
                    spirv::Capability::ComputeDerivativeGroupLinearKHR,
                    ExecutionMode::DerivativeGroupLinearKHR,
                )
            };
            e.b.capability(capability);
            e.b.execution_mode(main, mode, []);
        }
    } else if p.stage == Stage::Vertex {
        e.b.entry_point(ExecutionModel::Vertex, main, "main", interface);
        if !captured.is_empty() {
            e.b.execution_mode(main, ExecutionMode::Xfb, []);
        }
    } else if p.stage == Stage::Geometry {
        geometry::entry(&mut e, main, interface, !captured.is_empty())?;
    } else if matches!(p.stage, Stage::Hull | Stage::Domain) {
        tessellation::entry(&mut e, main, interface, !captured.is_empty())?;
    } else {
        e.b.entry_point(ExecutionModel::Fragment, main, "main", interface);
        e.b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
        if p.depth_written {
            e.b.execution_mode(main, ExecutionMode::DepthReplacing, []);
        }
        if p.dx.as_ref().is_some_and(|d| d.early_depth_stencil) {
            e.b.execution_mode(main, ExecutionMode::EarlyFragmentTests, []);
        }
    }
    use rspirv::binary::Assemble;
    Ok(e.b.module().assemble())
}

fn extent<T>(registers: &BTreeMap<u8, T>) -> u32 {
    registers
        .keys()
        .next_back()
        .map_or(1, |&r| u32::from(r) + 1)
}

fn declare(e: &mut Emitter) -> Result<(), Error> {
    let p = e.p;
    let zero = e.vec4([0.; 4]);
    e.declare_temporaries();
    let bindings = p.dx.as_ref().ok_or_else(failure)?;
    let table = |e: &mut Emitter, rows: Option<&[[u32; 4]]>, count: usize| {
        let length = e.uint(count as u32);
        let array = e.b.type_array(e.t.vec4, length);
        let elements: Vec<Word> = match rows {
            Some(rows) => rows
                .iter()
                .map(|row| {
                    let lanes = row.map(|bits| e.scalar(e.t.float, bits));
                    e.vector(e.t.vec4, lanes)
                })
                .collect(),
            None => vec![zero; count],
        };
        let initial = e.b.constant_composite(array, elements);
        (e.private(array, initial), count as u32)
    };
    if let Some(rows) = bindings
        .immediate_buffer
        .as_ref()
        .filter(|rows| !rows.is_empty())
    {
        e.dx.immediate = Some(table(e, Some(rows), rows.len()));
    }
    for (first, count) in p.indexables() {
        let array = table(e, bindings.tables.get(&first).map(Vec::as_slice), count);
        e.r.indexables.insert(first, array);
    }
    e.declare_inputs(extent(&p.inputs));
    if matches!(
        p.stage,
        Stage::Vertex | Stage::Geometry | Stage::Hull | Stage::Domain
    ) {
        e.r.output_count = extent(&p.outputs);
        let length = e.uint(e.r.output_count);
        let outputs = e.b.type_array(e.t.vec4, length);
        let initial =
            e.b.constant_composite(outputs, vec![zero; e.r.output_count as usize]);
        e.r.outputs = e.private(outputs, initial);
    } else if p.stage == Stage::Fragment {
        e.r.colors = [0; 8].map(|_| e.private(e.t.vec4, zero));
        e.r.depth = e.private(e.t.vec4, zero);
        e.r.coverage = e.private(e.t.vec4, zero);
    }
    e.declare_block();
    e.declare_resources()
}

fn integer_input(e: &mut Emitter, builtin: BuiltIn) -> Result<Word, Error> {
    let variable = e.builtin(e.t.int, StorageClass::Input, builtin);
    if e.p.stage == Stage::Fragment {
        e.decorate(variable, Decoration::Flat, &[]);
    }
    let value = e.load(e.t.int, variable)?;
    e.b.bitcast(e.t.float, None, value).map_err(|_| failure())
}

fn store_input(e: &mut Emitter, d: &Declaration, value: Word) -> Result<(), Error> {
    let at = e.int(i32::from(d.register));
    let pointer = e.chain(e.t.vec4, StorageClass::Private, e.r.inputs, &[at])?;
    e.masked_store(e.t.vec4, pointer, value, d.mask, None)
}

fn as_float(e: &mut Emitter, numeric: Numeric, class: StorageClass) -> Result<(Word, Word), Error> {
    let ty = match numeric {
        Numeric::Float => e.t.vec4,
        Numeric::Unsigned => e.t.uvec4,
        Numeric::Signed => e.t.ivec4,
    };
    let variable = e.interface(ty, class);
    Ok((variable, ty))
}

fn vertex_inputs(e: &mut Emitter, interface: &Interface) -> Result<(), Error> {
    let p = e.p;
    if interface.draw_parameters {
        e.b.extension("SPV_KHR_shader_draw_parameters");
        e.b.capability(spirv::Capability::DrawParameters);
    }
    for d in p.inputs.values().flatten() {
        let value = match d.semantic {
            // D3D moves the elements it fetches by the base, not the IDs
            // the shader sees. Direct draws already start at instance zero.
            Semantic::Usage(14, kind @ (0 | 1)) => {
                let (index, base) = if kind == 0 {
                    (BuiltIn::VertexIndex, BuiltIn::BaseVertex)
                } else {
                    (BuiltIn::InstanceIndex, BuiltIn::BaseInstance)
                };
                let read = |e: &mut Emitter, builtin| {
                    let variable = e.builtin(e.t.int, StorageClass::Input, builtin);
                    e.load(e.t.int, variable)
                };
                let id = read(e, index)?;
                let base = if interface.draw_parameters {
                    read(e, base)?
                } else if kind == 0 {
                    let first = e.control(super::DX_VERTEX_BASE)?;
                    e.b.bitcast(e.t.int, None, first).map_err(|_| failure())?
                } else {
                    e.int(0)
                };
                let id = e.b.i_sub(e.t.int, None, id, base).map_err(|_| failure())?;
                let id = e.b.bitcast(e.t.float, None, id).map_err(|_| failure())?;
                e.splat(e.t.vec4, id)?
            }
            s if s.system() => return Err(failure()),
            _ => {
                let (numeric, opaque) = *interface
                    .inputs
                    .get(usize::from(d.register))
                    .ok_or_else(failure)?;
                let (variable, ty) = as_float(e, numeric, StorageClass::Input)?;
                e.decorate(variable, Decoration::Location, &[u32::from(d.register)]);
                let value = e.load(ty, variable)?;
                if opaque {
                    let one = e.float(1.);
                    e.b.composite_insert(e.t.vec4, None, one, value, [3])
                        .map_err(|_| failure())?
                } else {
                    e.b.bitcast(e.t.vec4, None, value).map_err(|_| failure())?
                }
            }
        };
        store_input(e, d, value)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Emitted {
    register: u32,
    variable: Word,
    output: Output,
}

#[derive(Clone, Copy)]
enum Output {
    Vector,
    Index(BuiltIn, u8),
    Distance(u32, u8),
}

/// The last rasterizing stage writes linked values and builtins. A pixel
/// shader can also read the original layer and interpolated distances.
fn output_variables(
    e: &mut Emitter,
    linkage: &Linkage,
    outputs: &BTreeMap<u8, Vec<Declaration>>,
) -> Result<Vec<Emitted>, Error> {
    let mut emitted = Vec::new();
    for d in outputs.values().flatten() {
        let register = u32::from(d.register);
        if let Some(location) = linkage.location(d.semantic) {
            let variable = e.interface(e.t.vec4, StorageClass::Output);
            e.decorate(variable, Decoration::Location, &[location]);
            emitted.push(Emitted {
                register,
                variable,
                output: Output::Vector,
            });
        }
        let (ty, builtin, output) = match d.semantic {
            Semantic::Position => (e.t.vec4, BuiltIn::Position, Output::Vector),
            Semantic::Usage(14, kind @ (3 | 9 | 10)) => {
                if e.p.stage != Stage::Geometry {
                    e.b.capability(spirv::Capability::ShaderViewportIndexLayerEXT);
                    e.b.extension("SPV_EXT_shader_viewport_index_layer");
                } else if kind == 10 {
                    e.b.capability(spirv::Capability::MultiViewport);
                }
                let builtin = match kind {
                    3 => BuiltIn::PrimitiveId,
                    9 => BuiltIn::Layer,
                    _ => BuiltIn::ViewportIndex,
                };
                (e.t.int, builtin, Output::Index(builtin, d.mask))
            }
            s if s.system() && !s.distance() => return Err(failure()),
            _ => continue,
        };
        let variable = e.builtin(ty, StorageClass::Output, builtin);
        emitted.push(Emitted {
            register,
            variable,
            output,
        });
    }
    for (builtin, capability) in [
        (BuiltIn::ClipDistance, spirv::Capability::ClipDistance),
        (BuiltIn::CullDistance, spirv::Capability::CullDistance),
    ] {
        let distances = outputs.values().flatten().filter(|d| {
            d.semantic.distance()
                && d.semantic.clip_distance() == (builtin == BuiltIn::ClipDistance)
        });
        let count: u32 = distances.clone().map(|d| d.mask.count_ones()).sum();
        if count == 0 {
            continue;
        }
        e.b.capability(capability);
        let length = e.uint(count);
        let array = e.b.type_array(e.t.float, length);
        let variable = e.builtin(array, StorageClass::Output, builtin);
        let mut first = 0;
        for d in distances {
            emitted.push(Emitted {
                register: d.register.into(),
                variable,
                output: Output::Distance(first, d.mask),
            });
            first += d.mask.count_ones();
        }
    }
    Ok(emitted)
}

fn store_outputs(e: &mut Emitter, outputs: &[Emitted]) -> Result<(), Error> {
    for &Emitted {
        register,
        variable,
        output,
    } in outputs
    {
        let value = output_register(e, register)?;
        let value = match output {
            Output::Vector => value,
            Output::Index(builtin, mask) => index_output(e, value, mask, builtin)?,
            Output::Distance(mut at, mask) => {
                for lane in (0..4).filter(|k| mask & 1 << k != 0) {
                    let index = e.uint(at);
                    let pointer = e.chain(e.t.float, StorageClass::Output, variable, &[index])?;
                    let distance = e.lane(e.t.float, value, lane)?;
                    e.store(pointer, distance)?;
                    at += 1;
                }
                continue;
            }
        };
        e.store(variable, value)?;
    }
    Ok(())
}

fn vertex_outputs(e: &mut Emitter, linkage: &Linkage, point_size: bool) -> Result<(), Error> {
    let p = e.p;
    if linkage.registers {
        for &register in p.outputs.keys() {
            let value = output_register(e, u32::from(register))?;
            let variable = e.interface(e.t.vec4, StorageClass::Output);
            e.decorate(variable, Decoration::Location, &[u32::from(register)]);
            e.store(variable, value)?;
        }
        return Ok(());
    }
    let outputs = output_variables(e, linkage, &p.outputs)?;
    store_outputs(e, &outputs)?;
    // An unnecessary PointSize would put 31 float4s and Position past
    // Vulkan's 128-component vertex output limit.
    if !point_size || p.stage != Stage::Vertex {
        return Ok(());
    }
    let size = e.builtin(e.t.float, StorageClass::Output, BuiltIn::PointSize);
    let one = e.float(1.0);
    e.store(size, one)
}

fn output_register(e: &mut Emitter, register: u32) -> Result<Word, Error> {
    if register >= e.r.output_count {
        return Ok(e.vec4([0.; 4]));
    }
    let at = e.int(register as i32);
    let pointer = e.chain(e.t.vec4, StorageClass::Private, e.r.outputs, &[at])?;
    e.load(e.t.vec4, pointer)
}

fn index_output(e: &mut Emitter, value: Word, mask: u8, builtin: BuiltIn) -> Result<Word, Error> {
    let index = e.lane(e.t.float, value, mask.trailing_zeros().min(3))?;
    let mut index = e.b.bitcast(e.t.uint, None, index).map_err(|_| failure())?;
    if builtin == BuiltIn::Layer {
        // D3D draws a layer past the targets' last into layer 0.
        let layers = e.control(super::DX_LAYERS)?;
        let inside =
            e.b.u_less_than(e.t.boolean, None, index, layers)
                .map_err(|_| failure())?;
        let first = e.uint(0);
        index = e.select(e.t.uint, inside, index, first)?;
    }
    e.b.bitcast(e.t.int, None, index).map_err(|_| failure())
}

#[derive(Clone, Copy)]
struct Captured {
    stream: u32,
    register: u32,
    lane: u32,
    variable: Word,
}

fn capture_variables(
    e: &mut Emitter,
    linkage: &Linkage,
    interface: &Interface,
) -> Result<Vec<Captured>, Error> {
    if interface.capture.is_empty() {
        return Ok(Vec::new());
    }
    e.b.capability(spirv::Capability::TransformFeedback);
    let first = linkage.varyings.len() as u32;
    let mut captured = Vec::new();
    for (k, capture) in interface.capture.iter().enumerate() {
        let stride = *interface
            .strides
            .get(capture.buffer as usize)
            .ok_or_else(failure)?;
        let variable = e.interface(e.t.float, StorageClass::Output);
        e.decorate(variable, Decoration::Location, &[first + k as u32 / 4]);
        e.decorate(variable, Decoration::Component, &[k as u32 % 4]);
        e.decorate(variable, Decoration::XfbBuffer, &[capture.buffer]);
        e.decorate(variable, Decoration::XfbStride, &[stride]);
        e.decorate(variable, Decoration::Offset, &[capture.offset]);
        let stream = vertex_stream(capture.stream, interface.raster);
        if stream != 0 {
            e.b.capability(spirv::Capability::GeometryStreams);
            e.decorate(variable, Decoration::Stream, &[stream]);
        }
        captured.push(Captured {
            stream: capture.stream,
            register: capture.source / 4,
            lane: capture.source % 4,
            variable,
        });
    }
    Ok(captured)
}

fn store_captures(e: &mut Emitter, captured: &[Captured], stream: u32) -> Result<(), Error> {
    for c in captured.iter().filter(|c| c.stream == stream) {
        let value = output_register(e, c.register)?;
        let value = e.lane(e.t.float, value, c.lane)?;
        e.store(c.variable, value)?;
    }
    Ok(())
}

fn pixel_inputs(e: &mut Emitter) -> Result<(), Error> {
    let p = e.p;
    for d in p.inputs.values().flatten() {
        let value = match d.semantic {
            Semantic::Position => {
                // Vulkan gives the reciprocal of W; D3D gives W.
                let coord = e.coord()?;
                let origin = e.clip()?;
                let coord =
                    e.b.f_add(e.t.vec4, None, coord, origin)
                        .map_err(|_| failure())?;
                let w = e.lane(e.t.float, coord, 3)?;
                let one = e.float(1.);
                let w = e.b.f_div(e.t.float, None, one, w).map_err(|_| failure())?;
                e.b.composite_insert(e.t.vec4, None, w, coord, [3])
                    .map_err(|_| failure())?
            }
            Semantic::Usage(14, 2) => {
                let variable = e.builtin(e.t.boolean, StorageClass::Input, BuiltIn::FrontFacing);
                let front = e.load(e.t.boolean, variable)?;
                let (all, none) = (e.uint(u32::MAX), e.uint(0));
                let bits = e.select(e.t.uint, front, all, none)?;
                let bits = e.b.bitcast(e.t.float, None, bits).map_err(|_| failure())?;
                e.splat(e.t.vec4, bits)?
            }
            Semantic::Usage(14, kind @ (3 | 8 | 10)) => {
                use spirv::Capability::*;
                let (capability, builtin) = match kind {
                    3 => (Geometry, BuiltIn::PrimitiveId),
                    8 => (SampleRateShading, BuiltIn::SampleId),
                    _ => (MultiViewport, BuiltIn::ViewportIndex),
                };
                e.b.capability(capability);
                let id = integer_input(e, builtin)?;
                e.splat(e.t.vec4, id)?
            }
            s if s.system() && !s.distance() && s != Semantic::Usage(14, 9) => {
                return Err(failure());
            }
            _ => {
                let Some(&variable) = e.dx.varyings.get(&(d.register, d.mask)) else {
                    continue;
                };
                e.load(e.t.vec4, variable)?
            }
        };
        store_input(e, d, value)?;
    }
    Ok(())
}

fn pixel_outputs(e: &mut Emitter, interface: &Interface, targets: u8) -> Result<(), Error> {
    let p = e.p;
    for k in 0..8 {
        if p.color_mask & targets & (1 << k) == 0 {
            continue;
        }
        let (variable, ty) = as_float(e, interface.colors[k], StorageClass::Output)?;
        if interface.dual && k == 1 {
            e.decorate(variable, Decoration::Location, &[0]);
            e.decorate(variable, Decoration::Index, &[1]);
        } else {
            e.decorate(variable, Decoration::Location, &[k as u32]);
        }
        let value = e.load(e.t.vec4, e.r.colors[k])?;
        let value = e.b.bitcast(ty, None, value).map_err(|_| failure())?;
        e.store(variable, value)?;
    }
    if p.depth_written {
        let variable = e.builtin(e.t.float, StorageClass::Output, BuiltIn::FragDepth);
        let depth = e.load(e.t.vec4, e.r.depth)?;
        let depth = e.lane(e.t.float, depth, 0)?;
        e.store(variable, depth)?;
    }
    if p.coverage_written {
        let one = e.uint(1);
        let array = e.b.type_array(e.t.uint, one);
        let variable = e.builtin(array, StorageClass::Output, BuiltIn::SampleMask);
        let coverage = e.load(e.t.vec4, e.r.coverage)?;
        let coverage = e.lane(e.t.float, coverage, 0)?;
        let coverage =
            e.b.bitcast(e.t.uint, None, coverage)
                .map_err(|_| failure())?;
        let zero = e.int(0);
        let pointer = e.chain(e.t.uint, StorageClass::Output, variable, &[zero])?;
        e.store(pointer, coverage)?;
    }
    Ok(())
}
