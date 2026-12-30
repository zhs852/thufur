use crate::bytecode::*;
use crate::program::{Declaration, Program, Semantic};
use std::fmt::Write;

mod arithmetic;
mod atomics;
mod bindings;
mod compute;
mod entry;
mod evaluation;
mod fragment;
mod gather;
mod geometry;
mod gradients;
mod heap;
mod indexing;
mod instructions;
pub mod library;
mod linkage;
mod lockstep;
mod memory;
mod registers;
mod sampling;
mod tessellation;
mod textures;
mod uav;
mod vertex;
mod wave;
pub use entry::entry;

use crate::reflection::{
    ATTRIBUTES, DX_RESOURCE_COMPARED, DX_RESOURCE_GATHER, Info, STORAGE_BINDINGS, StorageBinding,
    TessellationInfo, storage_bindings,
};

fn auto_kernel(source: &str, name: &str, thread: &str, guard: &str) -> String {
    source.replacen(name, &format!("{name}_auto"), 1).replacen(
        &format!("uint {thread} [[thread_position_in_grid]]) {{"),
        &format!("device const uint *auto_params [[buffer(12)]], uint {thread} [[thread_position_in_grid]]) {{\n{guard}\n"), 1)
}

fn uniform_arguments(p: &Program, plain: &mut String, bound: &mut String, args: &mut String) {
    if !p.uniforms.is_empty() {
        plain.push_str(", constant MetalUniforms &uniforms");
        bound.push_str(", constant MetalUniforms &uniforms [[buffer(0)]]");
        args.push_str(", uniforms");
    }
}

fn table_arguments(p: &Program, plain: &mut String, bound: &mut String, args: &mut String) {
    uniform_arguments(p, plain, bound, args);
    bindings::arguments(p, plain, bound, args);
    memory::arguments(p, plain, bound, args);
    linkage::arguments(p, plain, bound, args);
}

/// An implicit derivative: the fragment stage's own, or in a compute
/// kernel the fine difference across its quad, which is its quadgroup.
fn derivative(p: &Program, value: &str, axis: char) -> String {
    let granularity = if p.stage == Stage::Compute { 2 } else { 0 };
    gradients::derivative(granularity, value, axis)
}

fn lanes(mask: u8) -> String {
    (0..4)
        .filter(|k| mask & (1 << k) != 0)
        .map(|k| b"xyzw"[k] as char)
        .collect()
}

fn failure() -> Error {
    Error {
        offset: 0,
        kind: ErrorKind::Domain,
    }
}

fn spilled_inputs(p: &Program) -> Option<[&Declaration; 2]> {
    // Metal allows 124 components. Two registers leave room for clip position,
    // barycentrics and an optional GS primitive ID.
    let reserved = 4 + u32::from(p.misc_inputs & 4 != 0);
    if p.stage != Stage::Fragment
        || p.dx.is_none()
        || p.inputs
            .values()
            .flatten()
            .filter(|d| {
                d.semantic != Semantic::Position && (!d.semantic.system() || d.semantic.distance())
            })
            .map(|d| d.mask.count_ones())
            .sum::<u32>()
            + reserved
            <= 124
    {
        return None;
    }
    let candidates = p
        .inputs
        .values()
        .flatten()
        .filter(|d| matches!(d.semantic, Semantic::TexCoord(_)) && d.mask == 15);
    let key = |d: &&Declaration| (d.flat, !d.sample && !d.centroid, d.register);
    let first = candidates.clone().max_by_key(key)?;
    let second = candidates
        .filter(|d| d.register != first.register)
        .max_by_key(key)?;
    Some([first, second])
}

fn varying(s: Semantic) -> String {
    match s {
        Semantic::Position => "position".into(),
        Semantic::PointSize => "point_size".into(),
        Semantic::Fog => "user(fog)".into(),
        Semantic::Normal => "user(normal)".into(),
        Semantic::TexCoord(i) => format!("user(texcoord{i})"),
        Semantic::Color(i) => format!("user(color{i})"),
        Semantic::Usage(usage, index) => format!("user(input_{usage}_{index})"),
    }
}

fn scalar_varying(s: Semantic, lane: char) -> String {
    format!("{}_{lane})", varying(s).trim_end_matches(')'))
}

fn fragment_input(text: &mut String, d: &Declaration, target: &str, p: &Program) {
    let lanes = lanes(d.mask);
    let spill = spilled_inputs(p);
    let input = if spill.is_some() {
        "input.raster"
    } else {
        "input"
    };
    if let Some(slot) = spill.and_then(|s| s.iter().position(|s| s.register == d.register)) {
        writeln!(text, "{target}.{lanes} = input.spilled[{slot}].{lanes};").unwrap();
    } else if d.semantic == Semantic::Usage(14, 2) {
        writeln!(
            text,
            "{target}.{lanes} = as_type<float>(thufur_front ? 0xffffffffu : 0u);"
        )
        .unwrap();
    } else if d.semantic == Semantic::Usage(14, 3) {
        // Each Metal call starts at an expanded slot; points take two slots
        // and IDs restart with every instance.
        writeln!(
            text,
            "{target}.{lanes} = as_type<float>(thufur_params.primitive.w == 1u ? thufur_primitive : thufur_params.primitive.w == 2u ? (thufur_primitive + thufur_params.primitive.x) / max(thufur_params.primitive.y, 1u) % max(fetch_meta.z, 1u) + fetch_meta.w : (thufur_primitive + thufur_params.primitive.x) / max(thufur_params.primitive.y, 1u) % max(thufur_params.primitive.z, 1u));"
        )
        .unwrap();
    } else if d.semantic == Semantic::Usage(14, 8) {
        writeln!(
            text,
            "{target}.{lanes} = as_type<float>(thufur_sample + thufur_sample_offset);"
        )
        .unwrap();
    } else if d.semantic == Semantic::Usage(14, 9) {
        writeln!(
            text,
            "{target}.{lanes} = as_type<float>({input}.thufur_layer);"
        )
        .unwrap();
    } else if d.semantic == Semantic::Usage(14, 10) {
        writeln!(
            text,
            "{target}.{lanes} = as_type<float>({input}.thufur_viewport);"
        )
        .unwrap();
    } else if p.dx.is_some() && d.semantic == Semantic::Position {
        writeln!(text, "{target}.{lanes} = thufur_coord.{lanes};").unwrap();
        if d.mask & 8 != 0 {
            // Metal supplies reciprocal clip W; DX pixel shaders consume W.
            writeln!(text, "{target}.w = 1.0f / thufur_coord.w;").unwrap();
        }
    } else if d.semantic == Semantic::Position {
        let location = if d.centroid { "centroid" } else { "center" };
        writeln!(
            text,
            "{target}.{lanes} = THUFUR_POSITION({location}).{lanes};"
        )
        .unwrap();
    } else if evaluation::interpolant(p, d) {
        let method = if d.sample {
            "interpolate_at_sample(thufur_sample)"
        } else if d.centroid {
            "interpolate_at_centroid()"
        } else {
            "interpolate_at_center()"
        };
        if d.scalar() {
            for lane in lanes.chars() {
                writeln!(
                    text,
                    "{target}.{lane} = THUFUR_EVALUATE({input}.v{}_{}_{lane}, {method});",
                    d.register, d.mask
                )
                .unwrap();
            }
        } else {
            writeln!(
                text,
                "{target}.{lanes} = THUFUR_EVALUATE({input}.v{}_{}, {method}).{lanes};",
                d.register, d.mask
            )
            .unwrap();
        }
    } else if d.scalar() {
        for lane in lanes.chars() {
            writeln!(
                text,
                "{target}.{lane} = {input}.v{}_{}_{lane};",
                d.register, d.mask
            )
            .unwrap();
        }
    } else {
        writeln!(
            text,
            "{target}.{lanes} = {input}.v{}_{}.{lanes};",
            d.register, d.mask
        )
        .unwrap();
    }
}

fn relative_inputs(p: &Program, text: &mut String) {
    if !p.relative_inputs {
        return;
    }
    let sample = if p.stage == Stage::Fragment {
        ", uint thufur_sample"
    } else {
        ""
    };
    writeln!(
        text,
        "float4 thufur_input(MetalInput input, int index{sample}) {{"
    )
    .unwrap();
    for (r, declarations) in &p.inputs {
        if p.dx
            .as_ref()
            .is_some_and(|b| !b.input_ranges.iter().any(|range| range.contains(r)))
        {
            continue;
        }
        if p.stage == Stage::Vertex {
            writeln!(text, "if (index == {r}) return input.v{r};").unwrap();
        } else {
            writeln!(text, "if (index == {r}) {{ float4 value = float4(0.0f);").unwrap();
            for d in declarations {
                fragment_input(text, d, "value", p);
            }
            text.push_str("return value; }\n");
        }
    }
    text.push_str("return float4(0.0f);\n}\n");
}

pub fn translate(bytes: &[u8], stage: u32) -> Result<(String, Info), Error> {
    translate_stream(bytes, stage, 0)
}

/// Whether the source uses Metal 3.2's memory model: a fence of a scope, or a
/// texture coherent across the device.
fn fenced(p: &Program) -> bool {
    p.dx.as_ref().is_some_and(|b| {
        b.resources
            .iter()
            .any(|r| r.access & crate::dx::RESOURCE_COHERENT != 0)
    }) || p
        .code
        .iter()
        .any(|i| i.op == Opcode::Barrier && (i.token & 0x800 == 0 || i.token & 0x6000 != 0))
}

pub fn translate_stream(bytes: &[u8], stage: u32, stream: u32) -> Result<(String, Info), Error> {
    if stream >= 4 || stage != 2 && stream != 0 {
        return Err(failure());
    }
    let mut p = Program::parse(bytes, stage)?;
    // Floating DEF variants share code while retaining their own constant bits.
    p.uniforms.extend(p.literals.keys().copied());
    let raster_outputs = if p.stage == Stage::Geometry {
        Some(
            p.dx.as_ref()
                .ok_or_else(failure)?
                .geometry
                .raster_outputs(p.major, stream)?,
        )
    } else {
        None
    };
    let outputs = raster_outputs.as_ref().unwrap_or(&p.outputs);
    let mut info = Info {
        slots: [0; ATTRIBUTES],
        registers: [0; ATTRIBUTES],
        attribute_count: 0,
        spill_registers: spilled_inputs(&p)
            .map_or([u32::MAX; 2], |d| d.map(|d| u32::from(d.register))),
        output_bytes: 0,
        point_position: u32::MAX,
        point_size: u32::MAX,
        position_register: outputs
            .values()
            .flatten()
            .find(|d| d.semantic == Semantic::Position)
            .map_or(u32::MAX, |d| u32::from(d.register)),
        distance_registers: [u32::MAX; 8],
        cull_distances: outputs
            .values()
            .flatten()
            .filter(|d| matches!(d.semantic, Semantic::Usage(14, 6 | 7)))
            .map(|d| d.mask.count_ones())
            .sum(),
        coordinate_offsets: [[u32::MAX; 4]; 32],
        color_offsets: [u32::MAX; 7],
        uniform_source: [0; 256],
        literal_values: [[0; 4]; 256],
        uniform_count: p.uniforms.len() as u32,
        sampler_mask: 0,
        raw_samplers: p.raw_samplers,
        sampler_types: 0,
        sampler_returns: 0,
        boolean_mask: p.boolean_uniforms,
        integer_mask: p.integer_uniforms,
        interface: if p.stage == Stage::Fragment {
            crate::linkage::Interface::new(&p)
        } else {
            crate::linkage::Interface::outputs(&p, outputs)
        },
        inputs: crate::linkage::Interface::inputs(&p),
        primitive_output: u32::from(
            outputs
                .values()
                .flatten()
                .any(|d| d.semantic == Semantic::Usage(14, 3)),
        ),
        layer_output: u32::from(
            outputs
                .values()
                .flatten()
                .any(|d| d.semantic == Semantic::Usage(14, 9)),
        ),
        viewport_output: 0,
        root_bound: 0,
        dx_resource_count: 0,
        dx_resources: [0; crate::dx::RESOURCE_BINDINGS],
        dx_resource_indices: [0; crate::dx::RESOURCE_BINDINGS],
        geometry: p.dx.as_ref().map_or([0; 3], |b| {
            [b.geometry.input, b.geometry.output, b.geometry.vertices]
        }),
        compute_group: p
            .dx
            .as_ref()
            .and_then(|b| b.compute.group)
            .unwrap_or([0; 3]),
        storage_count: p.dx.as_ref().map_or(0, |b| b.buffers.len() as u32),
        coherent_memory: u32::from(
            p.dx.as_ref()
                .is_some_and(|b| b.buffers.values().any(|b| b.coherent))
                || fenced(&p),
        ),
        storage: [StorageBinding::default(); STORAGE_BINDINGS],
        linkage_slots: p.dx.as_ref().map_or(0, |b| b.linkage.slots()),
        indexed_shapes: p.dx.as_ref().map_or(0, |b| b.indexed_shapes),
        tessellation: TessellationInfo::default(),
        geometry_instances: p.dx.as_ref().map_or(1, |b| b.geometry.instances()),
        geometry_streams: if p.stage == Stage::Geometry {
            p.dx.as_ref().unwrap().geometry.streams()
        } else {
            0
        },
        output_stride: vertex::stride(&p),
    };
    let mut distance = 0;
    for d in outputs.values().flatten() {
        if !d.semantic.distance() {
            continue;
        }
        for lane in 0..4 {
            if d.mask & (1 << lane) != 0 {
                let register = info
                    .distance_registers
                    .get_mut(distance)
                    .ok_or_else(failure)?;
                *register = (u32::from(d.register) * 4 + lane)
                    | if d.semantic.clip_distance() {
                        0
                    } else {
                        1 << 31
                    };
                distance += 1;
            }
        }
    }
    for (i, r) in p.uniforms.iter().enumerate() {
        info.uniform_source[i] = *r as u32;
        if let Some(bits) = p.literals.get(r) {
            info.uniform_source[i] |= 1 << 31;
            info.literal_values[i] = *bits;
        }
    }
    for sampler in p.samplers.iter().filter(|_| p.dx.is_none()) {
        info.sampler_mask |= 1 << sampler;
        info.sampler_types |= u32::from(p.sampler_types[*sampler as usize] - 2) << (2 * sampler);
        info.sampler_returns |= u32::from(p.sampler_returns[*sampler as usize]) << (2 * sampler);
    }
    info.raw_samplers &= info.sampler_mask;
    if p.dx.as_ref().is_some_and(|b| b.root.is_some()) {
        // The shader resolves its bindings in place, so a draw prepares none,
        // and no storage buffer asks for coherence; its fences, coherent
        // textures and 64-bit atomics still do.
        info.root_bound = 1;
        info.storage_count = 0;
        info.coherent_memory = u32::from(fenced(&p) || atomics::wide_atomics(&p));
    } else if let Some(bindings) = &p.dx {
        for (out, binding) in info.storage.iter_mut().zip(storage_bindings(bindings)) {
            *out = binding;
        }
        info.dx_resource_count = bindings.resources.len() as u32;
        let mut gather = [0; crate::dx::RESOURCE_BINDINGS];
        for i in p.code.iter().filter(|i| {
            matches!(
                i.op,
                Opcode::Gather4
                    | Opcode::Gather4Compare
                    | Opcode::Gather4Offset
                    | Opcode::Gather4OffsetCompare
            )
        }) {
            gather[i.operands[2].index()] = DX_RESOURCE_GATHER;
        }
        for (at, resource) in bindings.resources.iter().enumerate() {
            info.dx_resource_indices[at] = u32::from(resource.index);
            info.dx_resources[at] = u32::from(p.sampler_types[at])
                | u32::from(p.sampler_returns[at]) << 8
                | gather[at]
                | if bindings::compared(&p, at) {
                    DX_RESOURCE_COMPARED
                } else {
                    0
                }
                | (resource.access & !crate::dx::RESOURCE_SOURCE_ONLY)
                | u32::from(resource.one_dimensional) << 15
                | u32::from(resource.samplers) << 16;
        }
    }
    let mut text = String::from("#include <metal_stdlib>\nusing namespace metal;\n");
    if p.dx.is_some() {
        text.push_str("#pragma clang fp contract(off)\n");
    }
    if let Some(values) =
        p.dx.as_ref()
            .and_then(|b| b.immediate_buffer.as_ref())
            .filter(|v| !v.is_empty())
    {
        writeln!(
            text,
            "constant uint4 thufur_immediate_buffer[{}] = {{",
            values.len()
        )
        .unwrap();
        for row in values {
            writeln!(
                text,
                "uint4({}u, {}u, {}u, {}u),",
                row[0], row[1], row[2], row[3]
            )
            .unwrap();
        }
        text.push_str("};\n");
    }
    if p.integer_uniforms != 0 {
        text.push_str("struct MetalIntegers { int4 values[16]; };\n");
    }
    let has_uniforms = !p.uniforms.is_empty();
    if has_uniforms {
        writeln!(
            text,
            "struct MetalUniforms {{ float4 values[{}]; }};",
            p.uniforms.len()
        )
        .unwrap();
    }
    text.push_str(include_str!("../msl/depth32.metal"));
    text.push_str(include_str!("../msl/helpers.metal"));
    if p.dx.is_some() {
        text.push_str(arithmetic::helpers());
        if p.major == 5 {
            text.push_str(include_str!("../msl/sm5.metal"));
        }
        if atomics::wide_atomics(&p) {
            text.push_str(atomics::OP64);
        }
        if p.code.iter().any(|i| i.op == Opcode::WaveLaneIndex) {
            text.push_str(wave::LANE_HELPER);
        }
    }
    text.push_str(&registers::relative_output_declaration(&p));
    if p.relative_constants {
        text.push_str("float4 thufur_constant(constant MetalUniforms &uniforms, int index) {\nif (index < 0 || index >= 256) return float4(0.0f);\n");
        text.push_str("return uniforms.values[index];\n}\n");
    }
    if !p.samplers.is_empty() || p.stage == Stage::Fragment {
        text.push_str(include_str!("../msl/sampling.metal"));
        if p.code
            .iter()
            .any(|i| i.texel_offset != [0; 3] && i.token & COMPARISON == 0)
        {
            text.push_str(include_str!("../msl/sampling-offset.metal"));
        }
    }
    bindings::declarations(&p, &mut text);
    memory::declarations(&p, &mut text);
    linkage::declarations(&p, &mut text);
    instructions::declarations(&p, &mut text);
    textures::loads(&p, &mut text);
    if matches!(p.stage, Stage::Hull | Stage::Domain) {
        tessellation::translate(&p, &mut text, &mut info)?;
    } else if p.stage == Stage::Compute {
        compute::translate(&p, &mut text)?;
    } else if p.stage == Stage::Geometry {
        geometry::translate(&p, &mut text, &mut info, outputs)?;
    } else if p.stage == Stage::Vertex {
        vertex::translate(&p, &mut text, &mut info)?;
    } else {
        fragment::translate(&p, &mut text)?;
    }
    Ok((text, info))
}
