//! Graphics pipelines for a pair of programs, and DX geometry and
//! tessellation stages between them, under a draw's fixed state, and the
//! descriptor layouts
//! they take: one shared by legacy programs, and for DX stages that one and
//! a set of each stage's resources. Everything Vulkan 1.3 can set while
//! recording is left dynamic.
//!
//! A guest's pipeline slots name the state it bound when it prepared them,
//! and it selects one only while that state is bound again; draws here find
//! their pipelines by the bound state, so preparing a slot starts its build
//! and selecting one leaves nothing to do.
use super::{
    INVALID, Vulkan,
    builds::{Build, Layout, Source},
    capture,
    context::Features,
    error, formats,
    shaders::Compiled,
    unsupported,
};
use crate::backend::{Handle, Pipelines as Leases, ThufurPipelineLease, ThufurStateStream, Wake};
use ash::vk;
use std::{collections::HashMap, sync::Arc};
use thufur_shader::spirv::{self, dx};
use zerocopy::IntoBytes;

/// The state a pipeline is made for.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key {
    /// Each stage's definition and the sampler types it was made for; a DX
    /// draw may have no pixel stage.
    pub vertex: (u64, u32),
    pub pixel: Option<(u64, u32)>,
    pub between: Between<u64>,
    /// A patch list's control points; zero for other topologies.
    pub points: u32,
    pub flat: bool,
    pub inputs: Inputs,
    /// Each color location's attachment, if any.
    pub colors: Vec<Option<Color>>,
    pub depth: vk::Format,
    pub stencil: bool,
    pub samples: vk::SampleCountFlags,
    pub alpha_to_coverage: bool,
    pub sample_mask: u32,
    pub depth_clamp: bool,
    /// The vertex and pixel samplers that compare depth.
    pub compared: [u16; 2],
    /// The DX pixel shader's texture arguments whose comparisons it
    /// computes, as their views are color.
    pub computed: u128,
    pub topology: vk::PrimitiveTopology,
    pub polygon: vk::PolygonMode,
    /// The width of the lines drawn, as the bits of an `f32`.
    pub line_width: u32,
    /// Lines are antialiased.
    pub smooth: bool,
    /// Combines integer targets with what is written to them, in place of
    /// blending.
    pub logic: Option<vk::LogicOp>,
    /// What stream output captures.
    pub captured: Option<capture::Captured>,
    /// A forced sample count past one over color targets, whose coverage
    /// the pixel shader computes behind `dx::forced_geometry`.
    pub forced: u32,
}

/// Where a pipeline's vertex inputs come from.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Inputs {
    /// Legacy records of `stride` bytes: each input's location and its
    /// attribute's byte offset in a record, or none for the default
    /// (0, 0, 0, 1).
    Packed {
        attributes: Vec<(u32, Option<u32>)>,
        stride: u32,
    },
    /// DX elements, each in a binding of its own in this order.
    Fetched(Vec<Fetch>),
}

/// A DX vertex input: its location, format and buffer stride, and its step
/// rate: zero per vertex, otherwise the instances that share an element,
/// all of them at `u32::MAX`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fetch {
    pub location: u32,
    pub format: vk::Format,
    pub opaque: bool,
    pub stride: u32,
    pub rate: u32,
}

/// A color attachment's format and output state.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    pub format: vk::Format,
    /// SVGA's blend state without its constant; all zero when disabled.
    pub blend: [u32; 9],
    /// RGBA bits.
    pub write_mask: u32,
}

/// The DX stages between the vertex and pixel shaders, in the order of
/// their sets from `dx::SETS[2]`.
pub const BETWEEN: [vk::ShaderStageFlags; 3] = [
    vk::ShaderStageFlags::GEOMETRY,
    vk::ShaderStageFlags::TESSELLATION_CONTROL,
    vk::ShaderStageFlags::TESSELLATION_EVALUATION,
];

/// What a DX draw has of each stage in `BETWEEN`.
pub type Between<T> = [Option<T>; 3];

/// A DX pipeline's programs, by definition.
type Programs = (u64, Option<u64>, Between<u64>);

pub struct Pipelines {
    pub set_layout: vk::DescriptorSetLayout,
    pub layout: vk::PipelineLayout,
    /// What takes the place of a missing stage's set before a later
    /// one's.
    pub(super) empty: vk::DescriptorSetLayout,
    built: HashMap<Key, Arc<Build>>,
    /// Each DX program's resource set layout, and each DX pipeline's
    /// layout.
    stages: HashMap<u64, vk::DescriptorSetLayout>,
    layouts: HashMap<Programs, Arc<Layout>>,
}

const DYNAMIC: [vk::DynamicState; 17] = [
    vk::DynamicState::VIEWPORT_WITH_COUNT,
    vk::DynamicState::SCISSOR_WITH_COUNT,
    vk::DynamicState::CULL_MODE,
    vk::DynamicState::FRONT_FACE,
    vk::DynamicState::DEPTH_TEST_ENABLE,
    vk::DynamicState::DEPTH_WRITE_ENABLE,
    vk::DynamicState::DEPTH_COMPARE_OP,
    vk::DynamicState::STENCIL_TEST_ENABLE,
    vk::DynamicState::STENCIL_OP,
    vk::DynamicState::STENCIL_COMPARE_MASK,
    vk::DynamicState::STENCIL_WRITE_MASK,
    vk::DynamicState::STENCIL_REFERENCE,
    vk::DynamicState::DEPTH_BIAS_ENABLE,
    vk::DynamicState::DEPTH_BIAS,
    vk::DynamicState::BLEND_CONSTANTS,
    vk::DynamicState::RASTERIZER_DISCARD_ENABLE,
    vk::DynamicState::PRIMITIVE_RESTART_ENABLE,
];

/// Whether a pipeline rasterizes lines, of its own topology or as polygon
/// edges.
pub fn lined(topology: vk::PrimitiveTopology, polygon: vk::PolygonMode) -> bool {
    matches!(
        topology,
        vk::PrimitiveTopology::LINE_LIST
            | vk::PrimitiveTopology::LINE_STRIP
            | vk::PrimitiveTopology::LINE_LIST_WITH_ADJACENCY
            | vk::PrimitiveTopology::LINE_STRIP_WITH_ADJACENCY
    ) || polygon == vk::PolygonMode::LINE
}

impl Pipelines {
    pub fn new(device: &ash::Device, features: &Features) -> Result<Self, vk::Result> {
        let block = |binding, stage| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(stage)
        };
        let sampler = |binding, stage| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(stage)
        };
        let mut bindings = vec![
            block(spirv::VERTEX_BLOCK, vk::ShaderStageFlags::VERTEX),
            block(spirv::PIXEL_BLOCK, vk::ShaderStageFlags::FRAGMENT),
        ];
        bindings.extend(
            (0..4).map(|s| sampler(spirv::VERTEX_SAMPLERS + s, vk::ShaderStageFlags::VERTEX)),
        );
        bindings.extend(
            (0..16).map(|s| sampler(spirv::PIXEL_SAMPLERS + s, vk::ShaderStageFlags::FRAGMENT)),
        );
        if features.geometry {
            bindings.push(block(spirv::GEOMETRY_BLOCK, vk::ShaderStageFlags::GEOMETRY));
        }
        if features.tessellation {
            bindings.push(block(spirv::HULL_BLOCK, BETWEEN[1]));
            bindings.push(block(spirv::DOMAIN_BLOCK, BETWEEN[2]));
        }
        let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: The device and the create infos are live.
        unsafe {
            let empty = vk::DescriptorSetLayoutCreateInfo::default();
            let empty = device.create_descriptor_set_layout(&empty, None)?;
            let set_layout = device
                .create_descriptor_set_layout(&info, None)
                .inspect_err(|_| device.destroy_descriptor_set_layout(empty, None))?;
            let layouts = [set_layout];
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::VERTEX)
                .size(spirv::PUSH_BYTES)];
            let info = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&layouts)
                .push_constant_ranges(&push);
            let layout = device
                .create_pipeline_layout(&info, None)
                .inspect_err(|_| {
                    device.destroy_descriptor_set_layout(set_layout, None);
                    device.destroy_descriptor_set_layout(empty, None);
                })?;
            Ok(Self {
                set_layout,
                layout,
                empty,
                built: HashMap::new(),
                stages: HashMap::new(),
                layouts: HashMap::new(),
            })
        }
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        self.built.clear();
        self.layouts.clear();
        // SAFETY: The GPU is idle and nothing else holds these objects.
        unsafe {
            for (_, layout) in self.stages.drain() {
                device.destroy_descriptor_set_layout(layout, None);
            }
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_descriptor_set_layout(self.empty, None);
        }
    }
}

fn factor(value: u32, alpha: bool) -> vk::BlendFactor {
    use vk::BlendFactor as F;
    match value {
        1 => F::ZERO,
        2 => F::ONE,
        3 => F::SRC_COLOR,
        4 => F::ONE_MINUS_SRC_COLOR,
        5 => F::SRC_ALPHA,
        6 => F::ONE_MINUS_SRC_ALPHA,
        7 => F::DST_ALPHA,
        8 => F::ONE_MINUS_DST_ALPHA,
        9 => F::DST_COLOR,
        10 => F::ONE_MINUS_DST_COLOR,
        11 if alpha => F::ONE,
        11 => F::SRC_ALPHA_SATURATE,
        12 => F::CONSTANT_COLOR,
        13 => F::ONE_MINUS_CONSTANT_COLOR,
        14 => F::SRC1_COLOR,
        15 => F::ONE_MINUS_SRC1_COLOR,
        16 => F::SRC1_ALPHA,
        17 => F::ONE_MINUS_SRC1_ALPHA,
        18 => F::CONSTANT_ALPHA,
        _ => F::ONE_MINUS_CONSTANT_ALPHA,
    }
}

/// Whether enabled blending reads a pixel shader's second color.
pub fn dual_source(blend: &[u32; 9]) -> bool {
    let factors = if blend[5] != 0 {
        [blend[1], blend[2], blend[6], blend[7]]
    } else {
        [blend[1], blend[2], blend[1], blend[2]]
    };
    blend[0] != 0 && factors.into_iter().any(|f| (14..=17).contains(&f))
}

/// The operation of one past D3D's logic operation `value`.
pub fn logic_op(value: u32) -> Option<vk::LogicOp> {
    use vk::LogicOp as L;
    const D3D: [vk::LogicOp; 16] = [
        L::CLEAR,
        L::SET,
        L::COPY,
        L::COPY_INVERTED,
        L::NO_OP,
        L::INVERT,
        L::AND,
        L::NAND,
        L::OR,
        L::NOR,
        L::XOR,
        L::EQUIVALENT,
        L::AND_REVERSE,
        L::AND_INVERTED,
        L::OR_REVERSE,
        L::OR_INVERTED,
    ];
    D3D.get(value.checked_sub(1)? as usize).copied()
}

fn equation(value: u32) -> vk::BlendOp {
    match value {
        2 => vk::BlendOp::SUBTRACT,
        3 => vk::BlendOp::REVERSE_SUBTRACT,
        4 => vk::BlendOp::MIN,
        5 => vk::BlendOp::MAX,
        _ => vk::BlendOp::ADD,
    }
}

/// A DX stage's resource bindings: each texture argument's image or texel
/// buffer, then each sampler slot's sampler.
pub(super) fn stage_bindings(
    program: &Compiled,
    stage: vk::ShaderStageFlags,
) -> Vec<vk::DescriptorSetLayoutBinding<'static>> {
    // A D3D12 program reads its views, samplers and memory through the
    // heap's sets and its root block.
    if rooted(program) {
        return Vec::new();
    }
    let binding = |binding, ty| {
        vk::DescriptorSetLayoutBinding::default()
            .binding(binding)
            .descriptor_type(ty)
            .descriptor_count(1)
            .stage_flags(stage)
    };
    let mut bindings: Vec<_> = program
        .resources
        .iter()
        .map(|r| {
            let ty = match (r.shape, r.access) {
                (dx::Shape::Buffer, _) => vk::DescriptorType::UNIFORM_TEXEL_BUFFER,
                (_, dx::Access::View) => vk::DescriptorType::SAMPLED_IMAGE,
                _ => vk::DescriptorType::STORAGE_IMAGE,
            };
            binding(r.binding(), ty).descriptor_count(r.count())
        })
        .collect();
    if dx::indexed_samplers(&program.program) {
        bindings.push(
            binding(dx::SAMPLERS, vk::DescriptorType::SAMPLER).descriptor_count(dx::SAMPLER_COUNT),
        );
    } else {
        bindings.extend(
            (0..dx::SAMPLER_COUNT)
                .filter(|s| program.samplers & 1 << s != 0)
                .map(|s| binding(dx::SAMPLERS + s, vk::DescriptorType::SAMPLER)),
        );
    }
    if !program.storage.is_empty() {
        bindings.push(
            binding(dx::STORAGE, vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(program.storage.len() as u32),
        );
    }
    let counted = program.storage.iter().enumerate();
    bindings.extend(
        counted
            .filter(|(_, b)| b.counter != 0)
            .map(|(k, _)| binding(dx::COUNTERS + k as u32, vk::DescriptorType::STORAGE_BUFFER)),
    );
    let typed = program.storage.iter().enumerate();
    bindings.extend(typed.filter(|(_, b)| b.written_typed()).map(|(k, _)| {
        binding(
            dx::TYPED + k as u32,
            vk::DescriptorType::STORAGE_TEXEL_BUFFER,
        )
    }));
    bindings
}

/// The numeric types a DX pair's interface takes from its formats.
fn interface(key: &Key) -> dx::Interface {
    let mut interface = dx::Interface::default();
    if let Inputs::Fetched(inputs) = &key.inputs {
        for input in inputs {
            interface.inputs[input.location as usize] =
                (formats::numeric(input.format), input.opaque);
        }
    }
    for (numeric, color) in interface.colors.iter_mut().zip(&key.colors) {
        if let Some(color) = color {
            *numeric = formats::numeric(color.format);
        }
    }
    interface.dual = key
        .colors
        .first()
        .copied()
        .flatten()
        .is_some_and(|c| dual_source(&c.blend));
    if let Some(captured) = &key.captured {
        interface.capture = captured.components.clone();
        interface.strides = captured.strides;
        interface.raster = captured.streams.raster;
    }
    interface
}

/// Whether a DX program reads its bindings through a D3D12 root block.
pub fn rooted(program: &Compiled) -> bool {
    (program.program.dx.as_ref()).is_some_and(|bindings| bindings.root.is_some())
}

impl Vulkan {
    /// The stages a D3D12 layout's root address range takes, which a push
    /// of it names.
    pub(super) fn root_stages(&self) -> vk::ShaderStageFlags {
        let features = &self.context.features;
        let mut stages = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
        if features.geometry {
            stages |= vk::ShaderStageFlags::GEOMETRY;
        }
        if features.tessellation {
            stages |= vk::ShaderStageFlags::TESSELLATION_CONTROL
                | vk::ShaderStageFlags::TESSELLATION_EVALUATION;
        }
        stages
    }

    /// A DX program's resource set layout.
    pub(super) fn stage_layout(
        &self,
        program: &Compiled,
        stage: vk::ShaderStageFlags,
    ) -> Result<vk::DescriptorSetLayout, i32> {
        if let Some(&layout) = self.pipelines.borrow().stages.get(&program.id) {
            return Ok(layout);
        }
        let bindings = stage_bindings(program, stage);
        let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: The device and the create info are live.
        let layout =
            unsafe { self.device().create_descriptor_set_layout(&info, None) }.map_err(error)?;
        self.pipelines
            .borrow_mut()
            .stages
            .insert(program.id, layout);
        Ok(layout)
    }

    /// The pipeline layout of DX stages: the shared set, then each stage's
    /// resources at `dx::SETS`.
    pub(super) fn dx_layout(
        &self,
        vertex: &Compiled,
        pixel: Option<&Compiled>,
        between: Between<&Compiled>,
    ) -> Result<Arc<Layout>, i32> {
        let key = (
            vertex.id,
            pixel.map(|p| p.id),
            between.map(|s| s.map(|s| s.id)),
        );
        if let Some(layout) = self.pipelines.borrow().layouts.get(&key) {
            return Ok(layout.clone());
        }
        let (shared, empty) = {
            let pipelines = self.pipelines.borrow();
            (pipelines.set_layout, pipelines.empty)
        };
        let mut sets = vec![
            shared,
            self.stage_layout(vertex, vk::ShaderStageFlags::VERTEX)?,
        ];
        sets.push(match pixel {
            Some(pixel) => self.stage_layout(pixel, vk::ShaderStageFlags::FRAGMENT)?,
            None => empty,
        });
        let used = between
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |k| k + 1);
        for (program, stage) in between.into_iter().zip(BETWEEN).take(used) {
            sets.push(match program {
                Some(program) => self.stage_layout(program, stage)?,
                None => empty,
            });
        }
        let rooted = [Some(vertex), pixel]
            .into_iter()
            .chain(between)
            .flatten()
            .any(rooted);
        // A D3D12 stage reads its root block's address past the others'
        // constants; each stage takes one range.
        let end = if rooted {
            dx::ROOT_ADDRESS + 8
        } else {
            spirv::PUSH_BYTES
        };
        let mut push = vec![
            vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::VERTEX)
                .size(end),
        ];
        if self.context.features.geometry {
            push.push(
                vk::PushConstantRange::default()
                    .stage_flags(vk::ShaderStageFlags::GEOMETRY)
                    .offset(dx::FORCED_VIEWPORT)
                    .size(end.max(dx::FORCED_VIEWPORT + 16) - dx::FORCED_VIEWPORT),
            );
        }
        if rooted {
            let heap = self.heap_layouts().map_err(error)?;
            sets.resize(dx::HEAP_SETS[0] as usize, empty);
            sets.extend(heap);
            let stages = self.root_stages()
                & !vk::ShaderStageFlags::VERTEX
                & !vk::ShaderStageFlags::GEOMETRY;
            push.push(
                vk::PushConstantRange::default()
                    .stage_flags(stages)
                    .offset(dx::ROOT_ADDRESS)
                    .size(8),
            );
        }
        let info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&sets)
            .push_constant_ranges(&push);
        // SAFETY: The device, the set layouts and the create info are live.
        let layout = unsafe { self.device().create_pipeline_layout(&info, None) }.map_err(error)?;
        let layout = self.builds.layout(layout);
        self.pipelines
            .borrow_mut()
            .layouts
            .insert(key, layout.clone());
        Ok(layout)
    }

    /// The pipeline for `key`, built from its programs once, or null while
    /// it builds: `admit` then says how the draw goes on.
    pub(super) fn pipeline(
        &self,
        key: &Key,
        vertex: &Compiled,
        pixel: Option<&Compiled>,
        between: Between<&Compiled>,
    ) -> Result<vk::Pipeline, i32> {
        let found = self.pipelines.borrow().built.get(key).cloned();
        if let Some(build) = found {
            return self.builds.need(&build).inspect_err(|_| {
                self.pipelines.borrow_mut().built.remove(key);
            });
        }
        let sources = self.sources(key, vertex, pixel, between)?;
        // The backend keeps the legacy layout past every build.
        let (layout, held) = if vertex.program.dx.is_some() {
            let layout = self.dx_layout(vertex, pixel, between)?;
            (layout.handle, Some(layout))
        } else {
            (self.pipelines.borrow().layout, None)
        };
        let [geometry, hull, domain] = between;
        let waves = [
            (vk::ShaderStageFlags::VERTEX, Some(vertex)),
            (vk::ShaderStageFlags::TESSELLATION_CONTROL, hull),
            (vk::ShaderStageFlags::TESSELLATION_EVALUATION, domain),
            (vk::ShaderStageFlags::GEOMETRY, geometry),
            (vk::ShaderStageFlags::FRAGMENT, pixel),
        ]
        .into_iter()
        .filter(|(_, program)| program.is_some_and(waves))
        .fold(vk::ShaderStageFlags::empty(), |all, (stage, _)| all | stage)
            & self.context.features.wave_stages;
        let bresenham = self.context.features.bresenham;
        let prepared = self.preparing.get();
        let programs = [Some(vertex), pixel].into_iter().chain(between).flatten();
        let code = programs.map(|program| program.bytes).sum();
        let own = key.clone();
        let build = self
            .builds
            .start(code, sources, false, prepared, move |device, modules| {
                let _held = held;
                build(device, &own, &modules.stages, layout, waves, bresenham)
            });
        self.pipelines
            .borrow_mut()
            .built
            .insert(key.clone(), build.clone());
        self.builds.need(&build)
    }

    /// What translates a pipeline's stages for `key`.
    fn sources(
        &self,
        key: &Key,
        vertex: &Compiled,
        pixel: Option<&Compiled>,
        between: Between<&Compiled>,
    ) -> Result<Vec<Source>, i32> {
        let dx = vertex.program.dx.is_some();
        let [geometry, hull, domain] = between;
        if hull.is_some() != domain.is_some() {
            return Err(INVALID);
        }
        let last = geometry.or(domain).unwrap_or(vertex);
        let interface = dx::Interface {
            draw_parameters: self.context.features.indirect,
            mutable_views: self.mutable_views(),
            point_size: key.topology == vk::PrimitiveTopology::POINT_LIST
                && geometry.is_none()
                && !self.context.features.maintenance5,
            ..interface(key)
        };
        // Coverage consumes output zero and dual-source blending consumes
        // output one even without a corresponding color attachment.
        let mut targets = u8::from(key.alpha_to_coverage) | (u8::from(interface.dual) << 1);
        for (slot, color) in key.colors.iter().enumerate() {
            targets |= u8::from(color.is_some()) << slot;
        }
        let linkage = match pixel {
            Some(pixel) => spirv::Linkage::new(
                &last.program,
                &pixel.program,
                key.captured.as_ref().map_or(0, |c| c.streams.raster),
                key.flat,
                self.context.features.clip_distance && !dx,
                targets,
            ),
            None => spirv::Linkage::default(),
        };
        let limits = &self.context.limits;
        // Captured components take locations of their own past the varyings.
        let locations = linkage.varyings.len() + interface.capture.len().div_ceil(4);
        if key.forced > 1 {
            let [clip, cull] = linkage.distances;
            // Two vectors of corners follow the varyings. Clipping to W
            // can split the primitive into two triangles.
            let inputs = locations as u32 * 4 + 4 + clip + cull;
            let outputs = (locations as u32 + 2 + clip.div_ceil(4)) * 4;
            if inputs > limits.max_geometry_input_components
                || outputs > limits.max_fragment_input_components
                || outputs + 5 > limits.max_geometry_output_components
                || (outputs + 5) * 6 > limits.max_geometry_total_output_components
                || (clip != 0 && !self.context.features.sample_shading)
            {
                return Err(unsupported(
                    "forced sample counts past the device's limits",
                    INVALID,
                ));
            }
        }
        let outputs = if geometry.is_some() {
            limits.max_geometry_output_components
        } else if domain.is_some() {
            limits.max_tessellation_evaluation_output_components
        } else {
            limits.max_vertex_output_components
        };
        if locations * 4 > outputs as usize {
            return Err(unsupported(
                "stream output past the vertex outputs",
                INVALID,
            ));
        }
        // A stage passes the next one other than the pixel shader its
        // registers, and the last before rasterization captures stream
        // output.
        let passed = spirv::Linkage {
            registers: true,
            ..Default::default()
        };
        let uncaptured = dx::Interface {
            capture: Vec::new(),
            ..interface.clone()
        };
        let control = dx::Interface {
            points: domain.map_or(0, |d| {
                d.program.inputs.keys().fold(0, |mask, &r| mask | 1 << r)
            }),
            ..uncaptured.clone()
        };
        let mut stages = vec![(
            vk::ShaderStageFlags::VERTEX,
            vertex,
            key.compared[0],
            &linkage,
            &interface,
        )];
        if let (Some(hull), Some(domain)) = (hull, domain) {
            stages.push((BETWEEN[1], hull, 0, &passed, &control));
            stages.push((BETWEEN[2], domain, 0, &linkage, &interface));
        }
        if let Some(geometry) = geometry {
            stages.push((BETWEEN[0], geometry, 0, &linkage, &interface));
        }
        let raster = stages.len() - 1;
        for stage in &mut stages[..raster] {
            stage.3 = &passed;
            if stage.0 != BETWEEN[1] {
                stage.4 = &uncaptured;
            }
        }
        let computing = dx::Interface {
            computed: key.computed,
            forced: key.forced,
            ..interface.clone()
        };
        if let Some(pixel) = pixel {
            stages.push((
                vk::ShaderStageFlags::FRAGMENT,
                pixel,
                key.compared[1],
                &linkage,
                &computing,
            ));
        }
        let mut sources: Vec<Source> = Vec::new();
        for (stage, program, compared, linkage, interface) in stages {
            let program = program.program.clone();
            let (linkage, interface) = (linkage.clone(), interface.clone());
            let translate = move || {
                if dx {
                    dx::translate(&program, &linkage, &interface)
                } else {
                    spirv::translate(&program, &linkage, compared)
                }
                .map_err(|_| INVALID)
            };
            sources.push((stage, Box::new(translate)));
        }
        if let Some(pixel) = pixel.filter(|_| key.forced > 1) {
            let program = pixel.program.clone();
            let translate = move || dx::forced_geometry(&linkage, &program).map_err(|_| INVALID);
            sources.push((BETWEEN[0], Box::new(translate)));
        }
        Ok(sources)
    }

    /// Drops the pipelines and layouts made from a definition, once the
    /// GPU is done.
    pub(super) fn evict_pipelines(&self, id: u64) {
        let mut pipelines = self.pipelines.borrow_mut();
        let mut commands = self.commands.borrow_mut();
        pipelines.built.retain(|key, build| {
            let used = key.vertex.0 == id
                || key.pixel.is_some_and(|p| p.0 == id)
                || key.between.contains(&Some(id));
            if used {
                commands.retire(build.clone());
            }
            !used
        });
        pipelines
            .layouts
            .retain(|&(vertex, pixel, between), layout| {
                let used = vertex == id || pixel == Some(id) || between.contains(&Some(id));
                if used {
                    commands.retire(layout.clone());
                }
                !used
            });
        if let Some(layout) = pipelines.stages.remove(&id) {
            commands.retire(layout);
        }
    }
}

/// Builds a pipeline; `waves` are the stages whose subgroups need a size.
fn build(
    device: &ash::Device,
    key: &Key,
    modules: &[(vk::ShaderStageFlags, vk::ShaderModule)],
    layout: vk::PipelineLayout,
    waves: vk::ShaderStageFlags,
    bresenham: bool,
) -> Result<vk::Pipeline, vk::Result> {
    let mut sizes = vec![wave_size(); modules.len()];
    let stages: Vec<_> = modules
        .iter()
        .zip(&mut sizes)
        .map(|(&(stage, module), size)| {
            let info = vk::PipelineShaderStageCreateInfo::default()
                .stage(stage)
                .module(module)
                .name(c"main");
            if waves.contains(stage) {
                info.push_next(size)
            } else {
                info
            }
        })
        .collect();
    let (bindings, attributes) = vertex_input(&key.inputs);
    let divisors = divisors(&key.inputs);
    let mut stepping = vk::PipelineVertexInputDivisorStateCreateInfoKHR::default()
        .vertex_binding_divisors(&divisors);
    let mut input = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bindings)
        .vertex_attribute_descriptions(&attributes);
    if !divisors.is_empty() {
        input = input.push_next(&mut stepping);
    }
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(key.topology);
    let tessellation =
        vk::PipelineTessellationStateCreateInfo::default().patch_control_points(key.points);
    let viewport = vk::PipelineViewportStateCreateInfo::default();
    let mut lines = vk::PipelineRasterizationLineStateCreateInfoEXT::default()
        .line_rasterization_mode(if key.smooth {
            vk::LineRasterizationModeEXT::RECTANGULAR_SMOOTH
        } else {
            vk::LineRasterizationModeEXT::BRESENHAM
        });
    let mut raster = vk::PipelineRasterizationStateCreateInfo::default()
        .depth_clamp_enable(key.depth_clamp)
        .polygon_mode(key.polygon)
        .line_width(f32::from_bits(key.line_width));
    // Vulkan takes neither mode with alpha to coverage, whose
    // multisampled lines are rectangles.
    if lined(key.topology, key.polygon) && !key.alpha_to_coverage && (key.smooth || bresenham) {
        raster = raster.push_next(&mut lines);
    }
    let sample_mask = [key.sample_mask];
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(key.samples)
        .sample_mask(&sample_mask)
        .alpha_to_coverage_enable(key.alpha_to_coverage);
    let depth = vk::PipelineDepthStencilStateCreateInfo::default();
    let attachments: Vec<_> = key
        .colors
        .iter()
        .map(|color| {
            let Some(Color {
                blend: b,
                write_mask,
                ..
            }) = *color
            else {
                return vk::PipelineColorBlendAttachmentState::default();
            };
            let (src_alpha, dst_alpha, alpha_equation) = if b[5] != 0 {
                (b[6], b[7], b[8])
            } else {
                (b[1], b[2], b[3])
            };
            let attachment = vk::PipelineColorBlendAttachmentState::default()
                .color_write_mask(vk::ColorComponentFlags::from_raw(write_mask));
            if b[0] == 0 {
                return attachment;
            }
            attachment
                .blend_enable(true)
                .src_color_blend_factor(factor(b[1], false))
                .dst_color_blend_factor(factor(b[2], false))
                .color_blend_op(equation(b[3]))
                .src_alpha_blend_factor(factor(src_alpha, true))
                .dst_alpha_blend_factor(factor(dst_alpha, true))
                .alpha_blend_op(equation(alpha_equation))
        })
        .collect();
    let blend = vk::PipelineColorBlendStateCreateInfo::default()
        .attachments(&attachments)
        .logic_op_enable(key.logic.is_some())
        .logic_op(key.logic.unwrap_or(vk::LogicOp::COPY));
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&DYNAMIC);
    let formats: Vec<_> = key
        .colors
        .iter()
        .map(|color| color.map_or(vk::Format::UNDEFINED, |c| c.format))
        .collect();
    let mut rendering = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&formats)
        .depth_attachment_format(key.depth);
    if key.stencil {
        rendering = rendering.stencil_attachment_format(key.depth);
    }
    let mut info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .depth_stencil_state(&depth)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .push_next(&mut rendering);
    if key.points != 0 {
        info = info.tessellation_state(&tessellation);
    }
    // SAFETY: The device, the modules and the create info are live.
    unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map(|pipelines| pipelines[0])
        .map_err(|(_, failure)| failure)
}

/// The vertex bindings and attributes of a pipeline's inputs.
fn vertex_input(
    inputs: &Inputs,
) -> (
    Vec<vk::VertexInputBindingDescription>,
    Vec<vk::VertexInputAttributeDescription>,
) {
    let binding = |binding, stride, rate| {
        vk::VertexInputBindingDescription::default()
            .binding(binding)
            .stride(stride)
            .input_rate(rate)
    };
    let attribute = |location, binding, format, offset| {
        vk::VertexInputAttributeDescription::default()
            .location(location)
            .binding(binding)
            .format(format)
            .offset(offset)
    };
    match inputs {
        Inputs::Packed { attributes, stride } => {
            let mut bindings = vec![binding(0, *stride, vk::VertexInputRate::VERTEX)];
            if attributes.iter().any(|(_, offset)| offset.is_none()) {
                // Stride zero repeats the one default for every vertex.
                bindings.push(binding(1, 0, vk::VertexInputRate::VERTEX));
            }
            let attributes = attributes
                .iter()
                .map(|&(location, offset)| {
                    attribute(
                        location,
                        u32::from(offset.is_none()),
                        vk::Format::R32G32B32A32_SFLOAT,
                        offset.unwrap_or(0),
                    )
                })
                .collect();
            (bindings, attributes)
        }
        Inputs::Fetched(inputs) => inputs
            .iter()
            .zip(0..)
            .map(|(input, i)| {
                let rate = if input.rate != 0 {
                    vk::VertexInputRate::INSTANCE
                } else {
                    vk::VertexInputRate::VERTEX
                };
                (
                    binding(i, input.stride, rate),
                    attribute(input.location, i, input.format, 0),
                )
            })
            .unzip(),
    }
}

/// The bindings that step other than once an instance, by their divisors.
fn divisors(inputs: &Inputs) -> Vec<vk::VertexInputBindingDivisorDescriptionKHR> {
    let Inputs::Fetched(inputs) = inputs else {
        return Vec::new();
    };
    (0..)
        .zip(inputs)
        .filter(|(_, input)| input.rate > 1)
        .map(
            |(binding, input)| vk::VertexInputBindingDivisorDescriptionKHR {
                binding,
                divisor: if input.rate == u32::MAX {
                    0
                } else {
                    input.rate
                },
            },
        )
        .collect()
}

impl Leases for Vulkan {
    fn begin(&self, _lease: &ThufurPipelineLease) -> i32 {
        self.preparing.set(true);
        0
    }

    fn end(&self, _succeeded: u32) -> i32 {
        self.preparing.set(false);
        0
    }

    fn release(&self, _context: u32, _slot: u32) {}

    /// A context's slots name no prepared pipelines here, so its record
    /// is what a backend that prepares them writes for none: no shaders
    /// and no leases.
    fn state(&self, _context: u32, f: &mut ThufurStateStream) -> i32 {
        let mut counts = [0u32; 2];
        let bytes = counts.as_mut_bytes();
        let moved = if f.loading {
            f.read
                .map(|read| read(f.opaque, bytes.as_mut_ptr(), bytes.len()))
        } else {
            f.write
                .map(|write| write(f.opaque, bytes.as_ptr(), bytes.len()))
        };
        match moved {
            Some(0) if counts == [0; 2] => 0,
            Some(0) => unsupported("another backend's prepared pipelines", INVALID),
            Some(error) => error,
            None => INVALID,
        }
    }

    fn compute(&self, shader: Handle, _wake: Option<Wake>, _data: Handle) -> i32 {
        self.prepare_compute(shader)
    }

    fn select(&self, _context: u32, _slot: u32) -> i32 {
        0
    }

    fn built(&self) -> i32 {
        self.builds.preparing() as i32
    }
}

/// Whether a program runs wave or quad operations, whose subgroups must
/// have the guest driver's 32 lanes.
pub(super) fn waves(program: &Compiled) -> bool {
    program.program.code.iter().any(|i| i.op.wave())
}

pub(super) fn wave_size() -> vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo<'static> {
    vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default().required_subgroup_size(32)
}

/// A single set of images or buffers and the constants for one internal pass.
pub(super) struct PassLayout {
    pub set: vk::DescriptorSetLayout,
    pub pipeline: vk::PipelineLayout,
}

impl PassLayout {
    pub(super) fn new<const N: usize>(
        device: &ash::Device,
        slots: [u32; N],
        kind: vk::DescriptorType,
        stage: vk::ShaderStageFlags,
        bytes: u32,
    ) -> Result<Self, vk::Result> {
        let bindings = slots.map(|slot| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(slot)
                .descriptor_type(kind)
                .descriptor_count(1)
                .stage_flags(stage)
        });
        let constants = [vk::PushConstantRange::default()
            .stage_flags(stage)
            .size(bytes)];
        // SAFETY: The bindings and constants live through creation. No pipeline
        // refers to the set layout if creating the pipeline layout fails.
        unsafe {
            let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            let set = device.create_descriptor_set_layout(&info, None)?;
            let layouts = [set];
            let info = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&layouts)
                .push_constant_ranges(&constants);
            let pipeline = device
                .create_pipeline_layout(&info, None)
                .inspect_err(|_| device.destroy_descriptor_set_layout(set, None))?;
            Ok(Self { set, pipeline })
        }
    }

    pub(super) fn destroy(&self, device: &ash::Device) {
        // SAFETY: The pass no longer uses these layouts.
        unsafe {
            device.destroy_pipeline_layout(self.pipeline, None);
            device.destroy_descriptor_set_layout(self.set, None);
        }
    }
}

pub(super) fn module(device: &ash::Device, words: &[u32]) -> Result<vk::ShaderModule, vk::Result> {
    let info = vk::ShaderModuleCreateInfo::default().code(words);
    // SAFETY: The device and the words are live.
    unsafe { device.create_shader_module(&info, None) }
}

pub(super) fn compute_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    module: vk::ShaderModule,
    require_wave_size: bool,
) -> Result<vk::Pipeline, vk::Result> {
    let mut size = wave_size();
    let mut stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    if require_wave_size {
        stage = stage.push_next(&mut size);
    }
    let info = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(layout);
    // SAFETY: The module and layout are live.
    unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map(|pipelines| pipelines[0])
        .map_err(|(_, failure)| failure)
}
