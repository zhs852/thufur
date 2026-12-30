use super::{Info, failure, instructions, vertex};
use crate::bytecode::*;
use crate::program::{Declaration, Program, Semantic};
use std::fmt::Write;

pub(super) fn input(p: &Program, i: Instruction) -> Result<String, Error> {
    let vertex = instructions::source(p, i.operands[1], true)?;
    let register = instructions::source(p, i.operands[2], true)?;
    let bases = instructions::source(p, i.operands[3], true)?;
    let vertex = format!("(as_type<uint4>({vertex}).x + as_type<uint4>({bases}).x)");
    let register = format!("(as_type<uint4>({register}).x + as_type<uint4>({bases}).y)");
    Ok(format!(
        "({register} >= as_type<uint4>({bases}).z && {register} < as_type<uint4>({bases}).w ? thufur_geometry_input(gs_input, {vertex}, {register}) : float4(0.0f))"
    ))
}

pub(super) fn translate(
    p: &Program,
    text: &mut String,
    info: &mut Info,
    outputs: &std::collections::BTreeMap<u8, Vec<Declaration>>,
) -> Result<(), Error> {
    let g = &p.dx.as_ref().ok_or_else(failure)?.geometry;
    let instances = g.instances();
    let stride = vertex::stride(p);
    let raster = outputs
        .values()
        .flatten()
        .any(|d| d.semantic == Semantic::Position);
    if raster {
        vertex::geometry_outputs(p, text, info, outputs)?;
    }
    let mut sampling = String::new();
    text.push_str("struct GeometryEmission { device float4 *values; device uint *strips; uint count; uint4 strip; };\nstruct GeometryInput {\n");
    for r in p.inputs.keys() {
        writeln!(text, "float4 v{r}[{}];", g.input_vertices()).unwrap();
    }
    text.push_str("};\n");
    if p.code.iter().any(|i| i.op == Opcode::GeometryInputLoad) {
        writeln!(text, "float4 thufur_geometry_input(thread const GeometryInput &input, uint source_vertex, uint reg) {{\nif (source_vertex >= {}u) return float4(0.0f);", g.input_vertices()).unwrap();
        for r in p.inputs.keys() {
            writeln!(text, "if (reg == {r}u) return input.v{r}[source_vertex];").unwrap();
        }
        text.push_str("return float4(0.0f);\n}\n");
    }
    let mut plain =
        "GeometryInput gs_input, uint thufur_primitive, uint thufur_instance, thread GeometryEmission &emission, uint raster_samples, bool raster_antialias"
            .to_owned();
    let mut arguments =
        "gs_input, thufur_primitive, thufur_instance, emission, raster_samples, raster_antialias"
            .to_owned();
    if super::linkage::slots(p) != 0 {
        plain.push_str(", constant MetalLinkage &thufur_linkage");
        arguments.push_str(", thufur_linkage");
        sampling.push_str("constant MetalLinkage &thufur_linkage [[buffer(15)]], ");
    }
    if p.dx.as_ref().is_some_and(|b| !b.buffers.is_empty()) {
        plain.push_str(", constant MetalMemoryBindings &thufur_memory");
        arguments.push_str(", thufur_memory");
        sampling.push_str("constant MetalMemoryBindings &thufur_memory [[buffer(14)]], ");
    }
    if p.dx.as_ref().is_some_and(|b| !b.resources.is_empty()) {
        plain.push_str(", constant MetalDXBindings &thufur_dx");
        arguments.push_str(", thufur_dx");
        sampling.push_str("constant MetalDXBindings &thufur_dx [[buffer(9)]], ");
    }
    if !p.uniforms.is_empty() {
        plain.push_str(", constant MetalUniforms &uniforms");
        arguments.push_str(", uniforms");
    }
    let calls = instructions::subroutines(p, text, &plain, &arguments)?;
    writeln!(text, "void thufur_geometry_body({plain}) {{").unwrap();
    text.push_str(&instructions::body(
        p,
        &p.code[p.routines.main.clone()],
        true,
        &calls,
    )?);
    text.push_str("}\n");
    let uniforms = if p.uniforms.is_empty() {
        ""
    } else {
        "constant MetalUniforms &uniforms [[buffer(0)]], "
    };
    let geometry_start = text.len();
    writeln!(text, "kernel void thufur_geometry({sampling}{uniforms}device const float4 *vertices [[buffer(1)]], device float4 *emitted [[buffer(2)]], device uint *strips [[buffer(3)]], device uint *counts [[buffer(4)]], constant uint4 &raster [[buffer(8)]], uint thufur_invocation [[thread_position_in_grid]]) {{\nGeometryInput gs_input;\nuint raster_samples = raster.y;\nbool raster_antialias = raster.z != 0u;\nuint thufur_primitive_index = thufur_invocation / {instances}u;\nuint thufur_instance = thufur_invocation % {instances}u;\nuint thufur_primitive = thufur_primitive_index % raster.x;\nuint base = thufur_primitive_index * {}u * raster.w;", g.input_vertices()).unwrap();
    for r in p.inputs.keys() {
        for v in 0..g.input_vertices() {
            writeln!(
                text,
                "gs_input.v{r}[{v}] = {r}u < raster.w ? vertices[base + {v}u * raster.w + {r}u] : float4(0.0f);"
            )
            .unwrap();
        }
    }
    writeln!(text, "GeometryEmission emission = {{emitted + thufur_invocation * {}u, strips + thufur_invocation * {}u, 0u, uint4(0u)}};\nthufur_geometry_body({arguments});\ncounts[thufur_invocation] = emission.count;\n}}", g.vertices * stride, g.vertices).unwrap();
    let tessellation = text[geometry_start..].replacen("thufur_geometry(","thufur_geometry_tessellation(",1)
        .replacen("constant uint4 &raster [[buffer(8)]], uint thufur_invocation [[thread_position_in_grid]]) {", &format!("constant uint4 &raster [[buffer(8)]], device const uint *primitive_ids [[buffer(13)]], device const uint *source_arguments [[buffer(16)]], uint thufur_invocation [[thread_position_in_grid]]) {{\nif (thufur_invocation / {instances}u >= source_arguments[0] / {}u) {{ counts[thufur_invocation] = 0u; return; }}",g.input_vertices()),1)
        .replacen("thufur_primitive_index % raster.x",&format!("primitive_ids[thufur_primitive_index * {}u]",g.input_vertices()),1);
    let automatic = super::auto_kernel(
        &text[geometry_start..],
        "thufur_geometry",
        "thufur_invocation",
        &format!("if (thufur_invocation / {instances}u >= auto_params[1]) {{ counts[thufur_invocation] = 0u; return; }}"),
    )
    .replace(
        "thufur_primitive_index % raster.x",
        "thufur_primitive_index % max(auto_params[1], 1u)",
    );
    let fetched = automatic
        .replace("thufur_geometry_auto", "thufur_geometry_fetch")
        .replace(
            "thufur_primitive_index % max(auto_params[1], 1u)",
            "thufur_primitive_index % max(auto_params[2], 1u) + auto_params[3]",
        );
    text.push_str(&fetched);
    text.push_str(&tessellation);
    let width = match g.output {
        1 => 1,
        3 => 2,
        5 => 3,
        _ => return Err(failure()),
    };
    writeln!(text, "kernel void thufur_geometry_count(device const uint *strips [[buffer(3)]], device const uint *counts [[buffer(4)]], device uint4 *sizes [[buffer(5)]], uint primitive [[thread_position_in_grid]]) {{\nuint4 strip = uint4(~0u), length = uint4(0u), size = uint4(0u);\nfor (uint i = 0u; i < counts[primitive]; ++i) {{\nuint current = strips[primitive * {}u + i], stream = current & 3u;\nlength[stream] = current == strip[stream] ? length[stream] + 1u : 1u;\nstrip[stream] = current;\nif (length[stream] >= {width}u) size[stream] += {width}u;\n}}\nsizes[primitive] = size;\n}}", g.vertices).unwrap();
    // Scan only per-invocation counts. Stream partitions and draw arguments
    // stay on the GPU, sharing the original worst-case vertex allocation.
    text.push_str(
        r#"
kernel void thufur_geometry_prefix(device const uint4 *sizes [[buffer(5)]],
                                   device uint4 *offsets [[buffer(6)]],
                                   device uint4 *arguments [[buffer(7)]],
                                   constant uint &count [[buffer(8)]],
                                   uint lane [[thread_position_in_threadgroup]],
                                   uint threads [[threads_per_threadgroup]]) {
    // Each lane sums a contiguous run; lane zero then scans the lane totals.
    threadgroup uint4 partial[1024];
    uint per = (count + threads - 1u) / threads;
    uint begin = min(count, lane * per), end = min(count, begin + per);
    uint4 sum = uint4(0u);
    for (uint i = begin; i < end; ++i) sum += sizes[i];
    partial[lane] = sum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (lane == 0u) {
        uint4 total = uint4(0u);
        for (uint i = 0u; i < threads; ++i) {
            uint4 value = partial[i];
            partial[i] = total;
            total += value;
        }
        uint base = 0u;
        for (uint stream = 0u; stream < 4u; ++stream) {
            arguments[stream] = uint4(total[stream], 1u, base, 0u);
            base += total[stream];
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint4 running = partial[lane];
    for (uint i = begin; i < end; ++i) {
        offsets[i] = running;
        running += sizes[i];
    }
}
"#,
    );
    writeln!(text, "kernel void thufur_geometry_compact(device const float4 *emitted [[buffer(2)]], device const uint *strips [[buffer(3)]], device const uint *counts [[buffer(4)]], device float4 *vertices [[buffer(5)]], device const uint4 *offsets [[buffer(6)]], device const uint4 *arguments [[buffer(7)]], uint primitive [[thread_position_in_grid]]) {{\nuint4 strip = uint4(~0u), length = uint4(0u), next = offsets[primitive];\nfor (uint stream = 0u; stream < 4u; ++stream) next[stream] += arguments[stream].z;\nfor (uint i = 0u; i < counts[primitive]; ++i) {{\nuint current = strips[primitive * {}u + i], stream = current & 3u;\nlength[stream] = current == strip[stream] ? length[stream] + 1u : 1u;\nstrip[stream] = current;\nif (length[stream] < {width}u) continue;\nfor (uint lane = 0u; lane < {width}u; ++lane) {{\nuint source = i + 1u - {width}u + lane;", g.vertices).unwrap();
    if width == 3 {
        text.push_str("if ((length[stream] & 1u) == 0u && lane > 0u) source = i + 1u - lane;\n");
    }
    writeln!(text, "for (uint r = 0u; r < {stride}u; ++r) vertices[next[stream] * {stride}u + r] = emitted[(primitive * {}u + source) * {stride}u + r];\n++next[stream];\n}}\n}}\n}}", g.vertices).unwrap();
    if raster {
        rasterize(p, text, info, width, "thufur_geometry", outputs)?;
    }
    Ok(())
}

pub(super) fn rasterize(
    p: &Program,
    text: &mut String,
    info: &mut Info,
    width: u32,
    prefix: &str,
    outputs: &std::collections::BTreeMap<u8, Vec<Declaration>>,
) -> Result<(), Error> {
    let position = outputs
        .values()
        .flatten()
        .find(|d| d.semantic == Semantic::Position)
        .ok_or_else(failure)?;
    let position = format!("o{}_{}", position.register, position.mask);
    let stride = vertex::stride(p);
    for legacy in [false, true] {
        let name = format!("{prefix}_{}", if legacy { "legacy" } else { "raster" });
        let tessellation = if p.stage == Stage::Domain {
            "device const uint *primitive_ids [[buffer(13)]], "
        } else {
            ""
        };
        let extra = if legacy {
            "device float4 *positions [[buffer(10)]], constant uint &step [[buffer(11)]], "
        } else {
            ""
        };
        writeln!(text, "kernel void {name}(device const float4 *vertices [[buffer(2)]], device MetalOutput *outputs [[buffer(5)]], device const uint *arguments [[buffer(7)]], constant MetalVertexParams &params [[buffer(8)]], {extra}{tessellation}uint vertex_index [[thread_position_in_grid]]) {{").unwrap();
        if legacy {
            writeln!(text, "if (vertex_index / step >= arguments[0] / {width}u) {{ MetalOutput output = {{}}; output.thufur_distances[0] = -1.0f; outputs[vertex_index] = output; positions[vertex_index] = float4(0.0f); return; }}\nuint source_index = arguments[2] + vertex_index / step * {width}u + min(vertex_index % step, {width}u - 1u);").unwrap();
        } else {
            text.push_str(
                "if (vertex_index >= arguments[0]) return;\nuint source_index = arguments[2] + vertex_index;\n",
            );
        }
        text.push_str("MetalOutput output = thufur_adapt(thufur_body(vertices, source_index, params.fixed, params.rasterSamples, params.rasterAntialias != 0u), params.clip);\n");
        if p.stage == Stage::Domain {
            text.push_str("output.thufur_gs_primitive = primitive_ids[source_index];\n");
        }
        if let Some(layer) = outputs
            .values()
            .flatten()
            .find(|d| d.semantic == Semantic::Usage(14, 9))
        {
            // Strip compaction preserves the leading vertex before swapping
            // the other two vertices to retain triangle winding.
            writeln!(text, "uint leading = arguments[2] + (source_index - arguments[2]) / {width}u * {width}u;\noutput.thufur_layer = as_type<uint>(vertices[leading * {stride}u + {}u].{});\noutput.thufur_target_layer = output.thufur_layer < params.layers ? output.thufur_layer : 0u;", layer.register, super::lanes(layer.mask)).unwrap();
        }
        if let Some(viewport) = outputs
            .values()
            .flatten()
            .find(|d| d.semantic == Semantic::Usage(14, 10))
        {
            writeln!(text, "output.thufur_viewport = as_type<uint>(vertices[(arguments[2] + (source_index - arguments[2]) / {width}u * {width}u) * {stride}u + {}u].{});", viewport.register, super::lanes(viewport.mask)).unwrap();
        }
        if info.cull_distances != 0 {
            writeln!(
                text,
                "uint first = source_index - source_index % {width}u;\nbool culled = false;"
            )
            .unwrap();
            for d in outputs
                .values()
                .flatten()
                .filter(|d| matches!(d.semantic, Semantic::Usage(14, 6 | 7)))
            {
                for lane in super::lanes(d.mask).chars() {
                    writeln!(text, "{{ bool outside = true;\nfor (uint i = 0u; i < {width}u; ++i) outside &= vertices[(first + i) * {stride}u + {}u].{lane} < 0.0f;\nculled |= outside; }}", d.register).unwrap();
                }
            }
            text.push_str("if (culled) output.thufur_distances[0] = -1.0f;\n");
        }
        text.push_str(if legacy {
            "outputs[vertex_index] = output;\n"
        } else {
            "outputs[source_index] = output;\n"
        });
        if legacy {
            writeln!(text, "positions[vertex_index] = output.{position};").unwrap();
        }
        text.push_str("}\n");
    }
    Ok(())
}
