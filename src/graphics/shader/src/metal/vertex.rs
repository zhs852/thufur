//! The stage that feeds the rasterizer: its output record, its body, and the
//! kernels and vertex entries over it. Geometry and domain stages emit their
//! raw vertices through the same record.
use super::instructions::{body, subroutines};
use super::textures::{load_only, scalar};
use super::{Info, failure, relative_inputs, scalar_varying, varying};
use crate::bytecode::*;
use crate::program::{Declaration, Program, Semantic};
use std::fmt::Write;

/// Registers in one raw output vertex: the highest declared output plus one.
/// Raw vertices stay indexed by register, so consumers need only this stride.
pub(super) fn stride(p: &Program) -> u32 {
    let declared = p
        .outputs
        .keys()
        .next_back()
        .map_or(1, |register| u32::from(*register) + 1);
    let streams = p.dx.as_ref().filter(|_| p.stage == Stage::Geometry);
    let emitted = streams.map_or(0, |dx| {
        (0..4)
            .filter_map(|stream| dx.geometry.masks(stream).iter().rposition(|m| *m != 0))
            .max()
            .map_or(0, |register| register as u32 + 1)
    });
    declared.max(emitted)
}

pub(super) fn translate(p: &Program, text: &mut String, info: &mut Info) -> Result<(), Error> {
    producer(p, text, info, false, &p.outputs)
}

pub(super) fn geometry_outputs(
    p: &Program,
    text: &mut String,
    info: &mut Info,
    outputs: &std::collections::BTreeMap<u8, Vec<Declaration>>,
) -> Result<(), Error> {
    producer(p, text, info, true, outputs)
}

fn producer(
    p: &Program,
    text: &mut String,
    info: &mut Info,
    raw: bool,
    outputs: &std::collections::BTreeMap<u8, Vec<Declaration>>,
) -> Result<(), Error> {
    let has_uniforms = !raw && !p.uniforms.is_empty();
    if !raw && p.major >= 4 {
        text.push_str(include_str!("../../msl/pull-value.metal"));
    }
    text.push_str(
        "struct MetalVertexParams { float4 clip; uint fixed, rasterSamples, rasterAntialias, layers; };\n",
    );
    if outputs.is_empty() || (!raw && outputs.len() > if p.major >= 4 { 32 } else { 16 }) {
        return Err(failure());
    }
    if !raw && p.dx.is_none() && !p.samplers.is_empty() {
        text.push_str("struct MetalVertexSampling { float4 sampling; uint4 samplerState[4]; float4 lodBias[1]; uint4 addressW[1]; float4 borderColor[4]; uint4 bound; uint4 shadow[1]; float2 lodClamp[4]; uint bufferElements[4]; };\n");
    }
    let positions: Vec<_> = outputs
        .values()
        .flatten()
        .filter(|d| d.semantic == Semantic::Position)
        .collect();
    if positions.len() > 1 || (positions.is_empty() && p.major < 4) {
        return Err(failure());
    }
    let position = positions.first().map_or_else(
        || "thufur_missing_position".to_owned(),
        |d| format!("o{}_{}", d.register, d.mask),
    );
    info.attribute_count = if raw { 0 } else { p.inputs.len() as u32 };
    text.push_str("struct MetalInput {\n");
    for (i, d) in p.inputs.values().flatten().filter(|_| !raw).enumerate() {
        info.slots[i] = d.semantic.slot().ok_or_else(failure)?;
        info.registers[i] = d.register as u32;
        if p.major >= 4 {
            writeln!(text, "float4 v{};", d.register).unwrap();
        } else {
            writeln!(
                text,
                "float4 v{} [[attribute({})]];",
                d.register, d.register
            )
            .unwrap();
        }
    }
    text.push_str("};\nstruct MetalOutput {\n");
    let members = text.len();
    let mut output_bytes = 0u32;
    let point_size = outputs
        .values()
        .flatten()
        .find(|d| d.semantic == Semantic::PointSize)
        .map(|d| format!("o{}_{}", d.register, d.mask))
        .unwrap_or_else(|| "thufur_size".to_owned());
    for d in outputs.values().flatten() {
        if d.semantic.system() && !d.semantic.distance() {
            continue;
        }
        if let Semantic::Color(index @ 0..=1) = d.semantic {
            let offset = output_bytes.next_multiple_of(16) / 4;
            for lane in 0..if index == 0 { 4 } else { 3 } {
                if d.mask & (1 << lane) != 0 {
                    info.color_offsets[index as usize * 4 + lane] = offset + lane as u32;
                }
            }
        }
        if d.semantic == Semantic::Position {
            info.point_position = output_bytes.next_multiple_of(16) / 4;
        } else if d.semantic == Semantic::PointSize {
            info.point_size = output_bytes / 4;
        }
        if d.scalar() {
            for lane in super::lanes(d.mask).chars() {
                if let Semantic::TexCoord(index) = d.semantic {
                    let lane_index = "xyzw".find(lane).unwrap();
                    if let Some(offsets) = info.coordinate_offsets.get_mut(index as usize) {
                        offsets[lane_index] = output_bytes / 4;
                    }
                }
                writeln!(
                    text,
                    "float o{}_{}_{lane} [[{}]];",
                    d.register,
                    d.mask,
                    scalar_varying(d.semantic, lane)
                )
                .unwrap();
                output_bytes += 4;
            }
        } else if d.semantic == Semantic::PointSize {
            writeln!(
                text,
                "float o{}_{} [[point_size]];\nfloat4 thufur_point_size [[user(point_size)]];",
                d.register, d.mask
            )
            .unwrap();
            output_bytes = (output_bytes + 4).next_multiple_of(16) + 16;
        } else {
            writeln!(
                text,
                "float4 o{}_{} [[{}]];",
                d.register,
                d.mask,
                if d.semantic == Semantic::Position {
                    "position, invariant".to_owned()
                } else {
                    varying(d.semantic)
                }
            )
            .unwrap();
            output_bytes = output_bytes.next_multiple_of(16) + 16;
        }
    }
    if point_size == "thufur_size" {
        // DX points have a fixed one-pixel size. A layered output must also
        // compile for line/triangle topology, where Metal forbids point_size.
        text.push_str(if info.layer_output != 0 {
            "float thufur_size;\n"
        } else {
            "float thufur_size [[point_size]];\n"
        });
        output_bytes += 4;
    }
    if !outputs
        .values()
        .flatten()
        .any(|d| d.semantic == Semantic::Fog)
    {
        text.push_str("float4 thufur_fog [[user(fog)]];\n");
        output_bytes = output_bytes.next_multiple_of(16) + 16;
    }
    if info.primitive_output != 0 {
        text.push_str("uint thufur_gs_primitive [[user(gs_primitive), flat]];\n");
        output_bytes += 4;
    }
    if info.layer_output != 0 {
        text.push_str("uint thufur_layer [[user(render_target_layer), flat]];\nuint thufur_target_layer [[render_target_array_index]];\n");
        output_bytes += 8;
    }
    if outputs
        .values()
        .flatten()
        .any(|d| d.semantic == Semantic::Usage(14, 10))
    {
        info.viewport_output = output_bytes / 4 + 1;
        text.push_str("uint thufur_viewport [[user(viewport_index), flat]];\n");
        output_bytes += 4;
    }
    // Point expansion reads the original position from the last float4.
    let distances = if p.major >= 4 { 8 } else { 6 };
    writeln!(text, "float thufur_distances [[clip_distance]][{distances}];\nfloat4 thufur_position [[user(position)]];").unwrap();
    // Distances pack after scalar outputs; only the final position aligns to 16.
    info.output_bytes = (output_bytes + distances * 4).next_multiple_of(16) + 16;
    if positions.is_empty() {
        text.push_str("float4 thufur_missing_position [[position, invariant]];\n");
        info.output_bytes += 16;
    }
    // A DX stage without clip or cull distances draws through outputs that
    // leave the eight distances out, which the rasterizer would otherwise
    // clip every primitive against, and the fog only legacy pixels read.
    // Retained and expanded vertices keep the full record.
    let bare = (p.dx.is_some() && !raw && !outputs.values().flatten().any(|d| d.semantic.distance()))
        .then(|| {
            let kept = |line: &&str| {
                !line.starts_with("float thufur_distances") && !line.starts_with("float4 thufur_fog")
            };
            let lines: Vec<&str> = text[members..].lines().filter(kept).collect();
            let mut record = String::from("struct MetalOutputPlain {\n");
            for line in &lines {
                writeln!(record, "{line}").unwrap();
            }
            record.push_str("};\ninline MetalOutputPlain thufur_plain(MetalOutput output) {\nMetalOutputPlain plain;\n");
            for name in lines.iter().filter_map(|line| line.split_whitespace().nth(1)) {
                let name = name.trim_end_matches(';');
                writeln!(record, "plain.{name} = output.{name};").unwrap();
            }
            record.push_str("return plain;\n}\n");
            record
        });
    text.push_str("};\n");
    if let Some(record) = &bare {
        text.push_str(record);
    }
    if !raw {
        relative_inputs(p, text);
    }
    let mut plain = if raw {
        "device const float4 *vertices, uint vertex_index"
    } else if has_uniforms {
        "constant MetalUniforms &uniforms, MetalInput input"
    } else {
        "MetalInput input"
    }
    .to_owned();
    let mut arguments = if has_uniforms {
        "uniforms, input"
    } else {
        "input"
    }
    .to_owned();
    if p.boolean_uniforms != 0 {
        plain.push_str(", constant uint &booleans");
        arguments.push_str(", booleans");
    }
    if p.integer_uniforms != 0 {
        plain.push_str(", constant MetalIntegers &integers");
        arguments.push_str(", integers");
    }
    let mut bound_sampling = String::new();
    let mut call_sampling = String::new();
    if !raw && super::linkage::slots(p) != 0 {
        plain.push_str(", constant MetalLinkage &thufur_linkage");
        arguments.push_str(", thufur_linkage");
        bound_sampling.push_str("constant MetalLinkage &thufur_linkage [[buffer(15)]], ");
        call_sampling.push_str(", thufur_linkage");
    }
    if !raw && p.dx.as_ref().is_some_and(|b| !b.buffers.is_empty()) {
        plain.push_str(", constant MetalMemoryBindings &thufur_memory");
        arguments.push_str(", thufur_memory");
        bound_sampling.push_str("constant MetalMemoryBindings &thufur_memory [[buffer(14)]], ");
        call_sampling.push_str(", thufur_memory");
    }
    if !raw && p.dx.as_ref().is_some_and(|b| !b.resources.is_empty()) {
        plain.push_str(", constant MetalDXBindings &thufur_dx");
        arguments.push_str(", thufur_dx");
        bound_sampling.push_str("constant MetalDXBindings &thufur_dx [[buffer(9)]], ");
        call_sampling.push_str(", thufur_dx");
    }
    if !raw && p.dx.is_none() && !p.samplers.is_empty() {
        plain.push_str(", constant MetalVertexSampling &thufur_params");
        arguments.push_str(", thufur_params");
        bound_sampling.push_str("constant MetalVertexSampling &thufur_params [[buffer(9)]], ");
        call_sampling.push_str(", thufur_params");
        for sampler in &p.samplers {
            let kind = match p.sampler_types[*sampler as usize] {
                3 | 5 => "2d_array",
                4 => "3d",
                _ => "2d",
            };
            let coverage = sampler + 4;
            if load_only(p, *sampler) {
                let scalar = scalar(p, *sampler);
                write!(plain, ", texture{kind}<{scalar}> t{sampler}").unwrap();
                write!(arguments, ", t{sampler}").unwrap();
                write!(call_sampling, ", t{sampler}").unwrap();
                write!(
                    bound_sampling,
                    "texture{kind}<{scalar}> t{sampler} [[texture({sampler})]], "
                )
                .unwrap();
                continue;
            }
            write!(plain, ", texture{kind}<float> t{sampler}, sampler s{sampler}, texture{kind}<float> coverage{sampler}").unwrap();
            write!(arguments, ", t{sampler}, s{sampler}, coverage{sampler}").unwrap();
            write!(call_sampling, ", t{sampler}, s{sampler}, coverage{sampler}").unwrap();
            write!(bound_sampling, "texture{kind}<float> t{sampler} [[texture({sampler})]], sampler s{sampler} [[sampler({sampler})]], texture{kind}<float> coverage{sampler} [[texture({coverage})]], ").unwrap();
        }
    }
    plain.push_str(", uint fixed, uint raster_samples, bool raster_antialias");
    arguments.push_str(", fixed, raster_samples, raster_antialias");
    let arguments = if raw {
        arguments
    } else {
        subroutines(p, text, &plain, &arguments)?
    };
    writeln!(
        text,
        "inline MetalOutput thufur_body({plain}) {{\nMetalOutput output = {{}};\nfor (uint i = 0; i < {distances}; i++) output.thufur_distances[i] = 1.0f;"
    )
    .unwrap();
    if raw {
        for register in outputs.keys() {
            writeln!(
                text,
                "float4 o{register} = vertices[vertex_index * {}u + {register}u];",
                stride(p)
            )
            .unwrap();
        }
    } else {
        text.push_str(&body(
            p,
            &p.code[p.routines.main.clone()],
            true,
            &arguments,
        )?);
    }
    let mut distance = 0;
    for d in outputs.values().flatten() {
        let lanes = super::lanes(d.mask);
        if d.semantic.clip_distance() {
            // Clip distances replace disabled legacy planes in register order.
            for lane in lanes.chars() {
                if distance == distances {
                    return Err(failure());
                }
                writeln!(
                    text,
                    "output.thufur_distances[{distance}] = o{}.{lane};",
                    d.register
                )
                .unwrap();
                distance += 1;
            }
        }
        if d.semantic == Semantic::Usage(14, 3) {
            writeln!(
                text,
                "output.thufur_gs_primitive = as_type<uint>(o{}.{});",
                d.register, lanes
            )
            .unwrap();
            continue;
        }
        if d.semantic == Semantic::Usage(14, 9) {
            writeln!(
                text,
                "output.thufur_layer = as_type<uint>(o{}.{lanes});",
                d.register
            )
            .unwrap();
            continue;
        }
        if d.semantic == Semantic::Usage(14, 10) {
            writeln!(
                text,
                "output.thufur_viewport = as_type<uint>(o{}.{lanes});",
                d.register
            )
            .unwrap();
            continue;
        }
        if d.scalar() {
            for lane in lanes.chars() {
                writeln!(
                    text,
                    "output.o{}_{}_{lane} = o{}.{lane};",
                    d.register, d.mask, d.register
                )
                .unwrap();
            }
            continue;
        }
        if d.semantic == Semantic::PointSize {
            writeln!(
                text,
                "output.o{}_{} = o{}.x;\noutput.thufur_point_size = o{};",
                d.register, d.mask, d.register, d.register
            )
            .unwrap();
            continue;
        }
        if p.major == 2 && matches!(d.semantic, Semantic::Color(_) | Semantic::Fog) {
            writeln!(
                text,
                "output.o{}_{}.{lanes} = fixed != 0u ? o{}.{lanes} : clamp(o{}.{lanes}, 0.0f, 1.0f);",
                d.register, d.mask, d.register, d.register
            )
            .unwrap();
        } else {
            writeln!(
                text,
                "output.o{}_{}.{lanes} = o{}.{lanes};",
                d.register, d.mask, d.register
            )
            .unwrap();
        }
    }
    if !outputs
        .values()
        .flatten()
        .any(|d| d.semantic == Semantic::Fog)
    {
        text.push_str("output.thufur_fog = float4(1.0f);\n");
        for d in outputs
            .values()
            .flatten()
            .filter(|d| d.semantic == Semantic::Usage(11, 0))
        {
            text.push_str("output.thufur_fog = float4(0.0f);\n");
            for lane in super::lanes(d.mask).chars() {
                writeln!(
                    text,
                    "output.thufur_fog.{lane} = output.o{}_{}_{lane};",
                    d.register, d.mask
                )
                .unwrap();
            }
        }
    }
    if positions.is_empty() {
        text.push_str("output.thufur_missing_position = float4(0.0f);\n");
    }
    writeln!(text, "output.thufur_position = output.{position};").unwrap();
    if point_size == "thufur_size" {
        text.push_str("output.thufur_size = 1.0f;\n");
    }
    if p.stage == Stage::Domain {
        text.push_str("output.thufur_gs_primitive = 0u;\n");
    }
    text.push_str("return output;\n}\n");
    writeln!(
        text,
        r#"inline MetalOutput thufur_adapt(MetalOutput output, constant float4 &clip) {{
    output.{position}.xy += clip.xy * output.{position}.w;
    output.{position}.z = output.{position}.z * clip.z + output.{position}.w * clip.w;
    return output;
}}"#
    )
    .unwrap();
    text.push_str("inline MetalOutput thufur_clipping(MetalOutput output, constant float4 *planes) {\nfor (uint i = 0; i < 6; i++) output.thufur_distances[i] = any(planes[i] != 0.0f) ? dot(output.thufur_position, planes[i]) : output.thufur_distances[i];\nreturn output;\n}\n");
    if raw {
        retained(text, &point_size, outputs);
        registers(p, text, outputs);
        return Ok(());
    }
    // D3D draws a layer outside the target's into its first.
    let layered = if info.layer_output != 0 {
        "output.thufur_target_layer = output.thufur_layer < params.layers ? output.thufur_layer : 0u;\n"
    } else {
        ""
    };
    let mut constants = String::new();
    if has_uniforms {
        constants.push_str("constant MetalUniforms &uniforms [[buffer(0)]], ");
    }
    if p.boolean_uniforms != 0 {
        constants.push_str("constant uint &booleans [[buffer(4)]], ");
    }
    if p.integer_uniforms != 0 {
        constants.push_str("constant MetalIntegers &integers [[buffer(6)]], ");
    }
    let transform_start = text.len();
    text.push_str("kernel void thufur_transform(");
    text.push_str(&bound_sampling);
    text.push_str(&constants);
    text.push_str("device const float4 *attributes [[buffer(1)]], device float4 *positions [[buffer(2)]], constant MetalVertexParams &params [[buffer(3)]], ");
    text.push_str("device MetalOutput *outputs [[buffer(5)]], ");
    text.push_str("uint vertex_index [[thread_position_in_grid]]) {\nMetalInput input;\n");
    for (i, d) in p.inputs.values().flatten().enumerate() {
        writeln!(
            text,
            "input.v{} = attributes[vertex_index * {} + {i}];",
            d.register,
            p.inputs.len()
        )
        .unwrap();
    }
    let uniform_arg = if has_uniforms { "uniforms, " } else { "" };
    let boolean_arg = if p.boolean_uniforms != 0 {
        ", booleans"
    } else {
        ""
    };
    let integer_arg = if p.integer_uniforms != 0 {
        ", integers"
    } else {
        ""
    };
    writeln!(text,"MetalOutput output = thufur_adapt(thufur_body({uniform_arg}input{boolean_arg}{integer_arg}{call_sampling}, params.fixed, params.rasterSamples, params.rasterAntialias != 0u), params.clip);\n{layered}positions[vertex_index] = output.{position};").unwrap();
    text.push_str("outputs[vertex_index] = output;\n");
    text.push_str("}\n");
    let automatic = super::auto_kernel(
        &text[transform_start..],
        "thufur_transform",
        "vertex_index",
        "if (vertex_index >= auto_params[0]) return;",
    );
    text.push_str(&automatic);
    registers(p, text, outputs);
    if info.cull_distances != 0 {
        text.push_str("kernel void thufur_cull(device MetalOutput *outputs [[buffer(5)]], uint primitive [[thread_position_in_grid]]) {\nuint first = primitive * 3u;\nbool culled = false;\n");
        for d in outputs
            .values()
            .flatten()
            .filter(|d| matches!(d.semantic, Semantic::Usage(14, 6 | 7)))
        {
            for lane in super::lanes(d.mask).chars() {
                let field = format!("o{}_{}_{lane}", d.register, d.mask);
                writeln!(text, "culled |= outputs[first].{field} < 0.0f && outputs[first + 1u].{field} < 0.0f && outputs[first + 2u].{field} < 0.0f;").unwrap();
            }
        }
        text.push_str("if (culled) for (uint i = 0; i < 3u; i++) outputs[first + i].thufur_distances[0] = -1.0f;\n}\n");
    }
    let direct_start = text.len();
    text.push_str("vertex MetalOutput thufur_direct(");
    text.push_str(&bound_sampling);
    text.push_str(&constants);
    let packed_input =
        "device const float4 *attributes [[buffer(1)]], uint vertex_index [[vertex_id]], ";
    if p.major >= 4 {
        text.push_str(packed_input);
    } else if !p.inputs.is_empty() {
        text.push_str("MetalInput input [[stage_in]], ");
    }
    text.push_str("constant MetalVertexParams &params [[buffer(3)]], constant float4 *planes [[buffer(7)]], constant uint &endpoint [[buffer(8)]]) {\n");
    let mut load = "MetalInput input = {};\n".to_owned();
    if p.major >= 4 {
        for (i, d) in p.inputs.values().flatten().enumerate() {
            writeln!(
                load,
                "input.v{} = attributes[vertex_index * {} + {i}];",
                d.register,
                p.inputs.len()
            )
            .unwrap();
        }
        text.push_str(&load);
    } else if p.inputs.is_empty() {
        text.push_str(&load);
    }
    writeln!(text,"MetalOutput output = thufur_adapt(thufur_body({uniform_arg}input{boolean_arg}{integer_arg}{call_sampling}, params.fixed, params.rasterSamples, params.rasterAntialias != 0u), params.clip);\n{layered}if (endpoint) output.{point_size} = 1.0f;\nreturn thufur_clipping(output, planes);\n}}").unwrap();
    if p.major >= 4 {
        let mut pulled = text[direct_start..].replace("thufur_direct(", "thufur_pulled(");
        pulled = pulled.replace(packed_input, "constant PullLayout &pull [[buffer(2)]], uint vertex_index [[vertex_id]], uint instance_index [[instance_id]], ");
        let mut pull_load = "MetalInput input = {};\n".to_owned();
        for (i, d) in p.inputs.values().flatten().enumerate() {
            writeln!(pull_load, "input.v{} = thufur_pull_value(pull.elements[{i}], vertex_index, instance_index - pull.base_instance);", d.register).unwrap();
        }
        pulled = pulled.replacen(&load, &pull_load, 1);
        text.push_str(&pulled);
    }
    if bare.is_some() {
        let entries = text[direct_start..]
            .replace(
                "vertex MetalOutput thufur_",
                "vertex MetalOutputPlain thufur_",
            )
            .replace(
                "return thufur_clipping(output, planes);",
                "return thufur_plain(output);",
            );
        text.truncate(direct_start);
        text.push_str(&entries);
    }
    retained(text, &point_size, outputs);
    Ok(())
}

fn retained(
    text: &mut String,
    point_size: &str,
    outputs: &std::collections::BTreeMap<u8, Vec<Declaration>>,
) {
    writeln!(text,"vertex MetalOutput thufur_retained(device const MetalOutput *outputs [[buffer(5)]], constant float4 *planes [[buffer(7)]], constant uint &endpoint [[buffer(8)]], uint vertex_index [[vertex_id]]) {{ MetalOutput output = outputs[vertex_index]; if (endpoint) output.{point_size} = 1.0f; return thufur_clipping(output, planes); }}").unwrap();
    writeln!(text,"vertex MetalOutput thufur_retained_flat(device const MetalOutput *outputs [[buffer(5)]], constant float4 *planes [[buffer(7)]], constant uint &endpoint [[buffer(8)]], uint vertex_index [[vertex_id]]) {{\nMetalOutput output = outputs[vertex_index];\nif (endpoint) output.{point_size} = 1.0f;").unwrap();
    if outputs
        .values()
        .flatten()
        .any(|d| matches!(d.semantic, Semantic::Color(_)))
    {
        text.push_str("MetalOutput first = outputs[vertex_index - vertex_index % 3];\n");
    }
    for d in outputs.values().flatten() {
        if let Semantic::Color(i) = d.semantic {
            let mask = d.mask & if i == 0 { 15 } else { 7 };
            let lanes: String = (0..4)
                .filter(|k| mask & (1 << k) != 0)
                .map(|k| b"xyzw"[k] as char)
                .collect();
            if !lanes.is_empty() {
                writeln!(
                    text,
                    "output.o{}_{}.{lanes} = first.o{}_{}.{lanes};",
                    d.register, d.mask, d.register, d.mask
                )
                .unwrap();
            }
        }
    }
    text.push_str("return thufur_clipping(output, planes);\n}\n");
}

fn registers(
    p: &Program,
    text: &mut String,
    outputs: &std::collections::BTreeMap<u8, Vec<Declaration>>,
) {
    if p.stage == Stage::Vertex {
        let position = p
            .outputs
            .values()
            .flatten()
            .find(|d| d.semantic == Semantic::Position)
            .map_or_else(
                || "thufur_missing_position".to_owned(),
                |d| format!("o{}_{}", d.register, d.mask),
            );
        for legacy in [false, true] {
            let name = if legacy {
                "thufur_vertex_list_legacy"
            } else {
                "thufur_vertex_list"
            };
            let extra = if legacy {
                "device const uint *arguments [[buffer(7)]], device float4 *positions [[buffer(10)]], "
            } else {
                ""
            };
            writeln!(text, "kernel void {name}(device const MetalOutput *source [[buffer(1)]], device MetalOutput *outputs [[buffer(2)]], constant uint4 &layout [[buffer(3)]], constant MetalVertexParams &params [[buffer(8)]], {extra}uint vertex_index [[thread_position_in_grid]]) {{").unwrap();
            if legacy {
                text.push_str("uint primitive = vertex_index / layout.w;\nif (primitive >= arguments[0] / layout.x) { MetalOutput output = {}; output.thufur_distances[0] = -1.0f; outputs[vertex_index] = output; positions[vertex_index] = float4(0.0f); return; }\nuint lane = min(vertex_index % layout.w, layout.x - 1u);\n");
            } else {
                text.push_str("uint primitive = vertex_index / layout.x;\nuint lane = vertex_index % layout.x;\n");
            }
            text.push_str("uint at = primitive * layout.y + (layout.z == 1u ? lane + 1u : layout.z == 2u ? lane * 2u : lane);\nMetalOutput output = thufur_adapt(source[at], params.clip);\nbool culled = false;\n");
            for d in p
                .outputs
                .values()
                .flatten()
                .filter(|d| matches!(d.semantic, Semantic::Usage(14, 6 | 7)))
            {
                for lane in super::lanes(d.mask).chars() {
                    writeln!(text, "{{ bool outside = true; for (uint i = 0u; i < layout.x; ++i) {{ uint source_index = primitive * layout.y + (layout.z == 1u ? i + 1u : layout.z == 2u ? i * 2u : i); outside &= source[source_index].o{}_{}_{lane} < 0.0f; }} culled |= outside; }}", d.register, d.mask).unwrap();
                }
            }
            text.push_str("if (culled) output.thufur_distances[0] = -1.0f;\noutputs[vertex_index] = output;\n");
            if legacy {
                writeln!(text, "positions[vertex_index] = output.{position};").unwrap();
            }
            text.push_str("}\n");
        }
    }

    if p.dx.is_some() {
        let count = stride(p);
        if p.stage == Stage::Vertex {
            writeln!(text, "kernel void thufur_geometry_gather(device const float4 *source [[buffer(1)]], device float4 *vertices [[buffer(2)]], constant uint4 &layout [[buffer(3)]], uint vertex_index [[thread_position_in_grid]]) {{\nuint lane = vertex_index % layout.x;\nuint at = vertex_index / layout.x * layout.y + (layout.z == 1u ? lane + 1u : layout.z == 2u ? lane * 2u : lane);\nfor (uint r = 0u; r < {count}u; ++r) vertices[vertex_index * {count}u + r] = source[at * {count}u + r];\n}}").unwrap();
        }
        writeln!(text, "kernel void thufur_registers(device const MetalOutput *outputs [[buffer(5)]], device float4 *registers [[buffer(10)]], uint vertex_index [[thread_position_in_grid]]) {{\nMetalOutput output = outputs[vertex_index];\nfor (uint i = 0u; i < {count}u; ++i) registers[vertex_index * {count}u + i] = float4(0.0f);").unwrap();
        for d in outputs.values().flatten() {
            let register = d.register;
            if d.semantic.system() && !d.semantic.distance() {
                continue;
            }
            if d.scalar() {
                for lane in super::lanes(d.mask).chars() {
                    writeln!(text, "registers[vertex_index * {count}u + {register}u].{lane} = output.o{register}_{}_{lane};", d.mask).unwrap();
                }
            } else if d.semantic == Semantic::Position {
                writeln!(
                    text,
                    "registers[vertex_index * {count}u + {register}u] = output.thufur_position;"
                )
                .unwrap();
            } else {
                writeln!(
                    text,
                    "registers[vertex_index * {count}u + {register}u].{} = output.o{register}_{}.{};",
                    super::lanes(d.mask),
                    d.mask,
                    super::lanes(d.mask)
                )
                .unwrap();
            }
        }
        text.push_str("}\n");
    }
}
