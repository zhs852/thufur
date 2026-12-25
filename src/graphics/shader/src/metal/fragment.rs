//! The pixel stage: its inputs, its body, and an entry point for each layout
//! of targets a draw may give it.
use super::instructions::{body, subroutines};
use super::textures::{load_only, scalar};
use super::{failure, relative_inputs, scalar_varying, varying};
use crate::bytecode::*;
use crate::program::{Program, Semantic};
use std::fmt::Write;

pub(super) fn translate(p: &Program, text: &mut String) -> Result<(), Error> {
    let early = if p.dx.as_ref().is_some_and(|b| b.early_depth_stencil) {
        "[[early_fragment_tests]] "
    } else {
        ""
    };
    let spill = super::spilled_inputs(p);
    if p.major < 3 && p.color_mask == 0 && !p.depth_written {
        return Err(failure());
    }
    text.push_str(include_str!("../../msl/blend.metal"));
    if p.dx.is_some() {
        text.push_str("#define THUFUR_LINE_CENTER_OFFSET 0.0f\n");
    }
    if p.coverage_written {
        text.push_str("#define THUFUR_SHADER_COVERAGE 1\n");
    }
    text.push_str(include_str!("../../msl/fragment.metal"));
    text.push_str(include_str!("../../msl/targets.metal"));
    if p.inputs
        .values()
        .flatten()
        .any(|d| d.sample || d.semantic == Semantic::Usage(14, 8))
    {
        text.push_str("#define THUFUR_SAMPLE_FREQUENCY 1\n");
    }
    text.push_str(include_str!("../../msl/interpolation.metal"));
    if spill.is_some() {
        text.push_str(include_str!("../../msl/spill.metal"));
    }
    if p.misc_inputs & 4 != 0 {
        let (argument, value) = if spill.is_some() {
            ("", "thufur_spill_primitive")
        } else {
            (
                ", uint thufur_primitive [[primitive_id]]",
                "thufur_primitive",
            )
        };
        writeln!(text, "#if THUFUR_GS_PRIMITIVE\n#define THUFUR_PRIMITIVE_ARGUMENT\n#define THUFUR_PRIMITIVE_VALUE input.thufur_gs_primitive\n#else\n#define THUFUR_PRIMITIVE_ARGUMENT {argument}\n#define THUFUR_PRIMITIVE_VALUE {value}\n#endif").unwrap();
    }
    text.push_str(if spill.is_some() {
        "struct MetalRasterInput {\n"
    } else {
        "struct MetalInput {\n"
    });
    if p.misc_inputs & 4 != 0 {
        text.push_str("#if THUFUR_GS_PRIMITIVE\nuint thufur_gs_primitive [[user(gs_primitive), flat]];\n#endif\n");
    }
    if p.inputs
        .values()
        .flatten()
        .any(|d| d.semantic == Semantic::Usage(14, 9))
    {
        text.push_str("uint thufur_layer [[user(render_target_layer), flat]];\n");
    }
    if p.inputs
        .values()
        .flatten()
        .any(|d| d.semantic == Semantic::Usage(14, 10))
    {
        text.push_str("uint thufur_viewport [[user(viewport_index), flat]];\n");
    }

    if p.dx.is_none() {
        text.push_str("float4 thufur_fog [[user(fog), THUFUR_INTERPOLATION(center_perspective, sample_perspective)]];\n");
    }
    text.push_str(
        "interpolant<float4, interpolation::perspective> thufur_position [[user(position)]];\n",
    );
    for d in p.inputs.values().flatten() {
        if d.semantic == Semantic::Position
            || d.semantic.system() && !d.semantic.distance()
            || spill.is_some_and(|s| s.iter().any(|s| s.register == d.register))
        {
            continue;
        }
        let interpolant = super::evaluation::interpolant(p, d);
        let qualifier = if interpolant {
            ""
        } else if d.sample && d.noperspective {
            ", sample_no_perspective"
        } else if d.sample {
            ", sample_perspective"
        } else if d.flat {
            ", flat"
        } else if d.noperspective && d.centroid {
            ", THUFUR_INTERPOLATION(centroid_no_perspective, sample_no_perspective)"
        } else if d.noperspective {
            ", THUFUR_INTERPOLATION(center_no_perspective, sample_no_perspective)"
        } else if d.centroid {
            ", THUFUR_INTERPOLATION(centroid_perspective, sample_perspective)"
        } else {
            ", THUFUR_INTERPOLATION(center_perspective, sample_perspective)"
        };
        let scalar = if interpolant {
            format!(
                "interpolant<float, interpolation::{}>",
                if d.noperspective {
                    "no_perspective"
                } else {
                    "perspective"
                }
            )
        } else {
            "float".into()
        };
        let vector = if interpolant {
            format!(
                "interpolant<float4, interpolation::{}>",
                if d.noperspective {
                    "no_perspective"
                } else {
                    "perspective"
                }
            )
        } else {
            "float4".into()
        };
        if d.scalar() {
            for lane in super::lanes(d.mask).chars() {
                writeln!(
                    text,
                    "{scalar} v{}_{}_{lane} [[{}{qualifier}]];",
                    d.register,
                    d.mask,
                    scalar_varying(d.semantic, lane)
                )
                .unwrap();
            }
        } else {
            let attribute = if matches!(d.semantic, Semantic::Position | Semantic::PointSize) {
                format!("user({})", varying(d.semantic))
            } else {
                varying(d.semantic)
            };
            writeln!(
                text,
                "{vector} v{}_{} [[{}{qualifier}]];",
                d.register, d.mask, attribute
            )
            .unwrap();
        }
    }
    text.push_str("};\n");
    if spill.is_some() {
        text.push_str("struct MetalInput { MetalRasterInput raster; float4 spilled[2];");
        if super::evaluation::spill(p) {
            text.push_str(
                "device const float *vertices; uint primitive; ThufurSpillWeights weights; uint coverage;",
            );
        }
        text.push_str("};\n");
    }
    relative_inputs(p, text);
    super::gradients::declarations(p, text);
    text.push_str(include_str!("../../msl/statistics.metal"));
    text.push_str("constant bool thufur_statistics_enabled = THUFUR_CONSTANT_8;\n");
    let mut plain = "constant MetalFragmentParams &thufur_params, float4 thufur_coord, device ThufurStatistics *thufur_statistics, ushort thufur_statistics_lane".to_owned();
    let mut bound = "constant MetalFragmentParams &thufur_params [[buffer(1)]], float4 thufur_coord [[position]], device ThufurStatistics *thufur_statistics [[buffer(7), function_constant(thufur_statistics_enabled)]], ushort thufur_statistics_lane [[thread_index_in_quadgroup]]".to_owned();
    let mut arguments = "thufur_params, thufur_coord, thufur_statistics_enabled ? thufur_statistics : nullptr, thufur_statistics_lane".to_owned();
    if spill.is_some() {
        bound.push_str(", device const float *thufur_spill_vertices [[buffer(5)]], uint thufur_spill_primitive [[primitive_id]], float3 thufur_barycentric [[barycentric_coord]], uint thufur_coverage [[sample_mask]]");
    }
    if p.misc_inputs & 8 != 0 {
        plain.push_str(", uint thufur_coverage");
        if spill.is_none() {
            bound.push_str(", uint thufur_coverage [[sample_mask]]");
        }
        arguments.push_str(", thufur_coverage");
    }
    if p.misc_inputs & 2 != 0 {
        plain.push_str(", bool thufur_front");
        bound.push_str(", bool thufur_front [[front_facing]]");
        arguments.push_str(", thufur_front");
    }
    if p.misc_inputs & 4 != 0 {
        plain.push_str(", uint thufur_primitive");
        bound.push_str(" THUFUR_PRIMITIVE_ARGUMENT");
        arguments.push_str(", THUFUR_PRIMITIVE_VALUE");
    }
    super::uniform_arguments(p, &mut plain, &mut bound, &mut arguments);
    if p.boolean_uniforms != 0 {
        plain.push_str(", constant uint &booleans");
        bound.push_str(", constant uint &booleans [[buffer(4)]]");
        arguments.push_str(", booleans");
    }
    if p.integer_uniforms != 0 {
        plain.push_str(", constant MetalIntegers &integers");
        bound.push_str(", constant MetalIntegers &integers [[buffer(6)]]");
        arguments.push_str(", integers");
    }
    plain.push_str(", MetalInput input");
    bound.push_str(if spill.is_some() {
        ", MetalRasterInput input [[stage_in]]"
    } else {
        ", MetalInput input [[stage_in]]"
    });
    let logical_input = spill.map_or_else(|| "input".to_owned(), |inputs| {
        let values = inputs.iter().enumerate().map(|(slot, d)| format!("thufur_spill(thufur_spill_vertices, thufur_params, thufur_spill_primitive, thufur_barycentric, THUFUR_SAMPLE_INDEX, thufur_coverage, {slot}u, {}, {}, {}, {})", d.flat, !d.noperspective, d.centroid, d.sample)).collect::<Vec<_>>().join(", ");
        let evaluation = if super::evaluation::spill(p) { ", thufur_spill_vertices, thufur_spill_primitive, thufur_spill_weights(thufur_spill_vertices, thufur_params, thufur_spill_primitive, thufur_barycentric), thufur_coverage" } else { "" };
        format!("MetalInput{{input, {{{values}}}{evaluation}}}")
    });
    write!(arguments, ", {logical_input}").unwrap();
    super::bindings::arguments(p, &mut plain, &mut bound, &mut arguments);
    for sampler in p.samplers.iter().filter(|_| p.dx.is_none()) {
        let mask = sampler + 16;
        let kind = match p.sampler_types[*sampler as usize] {
            3 | 5 => "2d_array",
            4 => "3d",
            _ => "2d",
        };
        if load_only(p, *sampler) {
            let scalar = scalar(p, *sampler);
            write!(plain, ", texture{kind}<{scalar}> t{sampler}").unwrap();
            write!(
                bound,
                ", texture{kind}<{scalar}> t{sampler} [[texture({sampler})]]"
            )
            .unwrap();
            write!(arguments, ", t{sampler}").unwrap();
            continue;
        }
        write!(
            plain,
            ", texture{kind}<float> t{sampler}, sampler s{sampler}, texture{kind}<float> coverage{sampler}"
        )
        .unwrap();
        write!(bound,", texture{kind}<float> t{sampler} [[texture({sampler})]], sampler s{sampler} [[sampler({sampler})]], texture{kind}<float> coverage{sampler} [[texture({mask})]]").unwrap();
        write!(arguments, ", t{sampler}, s{sampler}, coverage{sampler}").unwrap();
    }
    super::memory::arguments(p, &mut plain, &mut bound, &mut arguments);
    super::linkage::arguments(p, &mut plain, &mut bound, &mut arguments);
    // Metal numbers samples from zero in each pass over a set of them.
    plain.push_str(", uint thufur_sample, uint thufur_sample_offset");
    bound.push_str(" THUFUR_SAMPLE_ID");
    arguments.push_str(", THUFUR_SAMPLE_INDEX, 0u");
    if p.misc_inputs & 4 != 0 {
        plain.push_str(", device const uint4 &fetch_meta");
        bound.push_str(", device const uint4 &fetch_meta [[buffer(2)]]");
        arguments.push_str(", fetch_meta");
    }
    let fragment_arguments = arguments.clone();
    let masked = super::memory::fragment_mask(p);
    if masked {
        plain.push_str(", bool thufur_inactive");
        arguments.push_str(", false");
    }
    let call_arguments = subroutines(
        p,
        text,
        &plain,
        &arguments
            .replace(&logical_input, "input")
            .replace("THUFUR_PRIMITIVE_VALUE", "thufur_primitive"),
    )?;
    let depth = if p.depth_written {
        "thufur_coord.z"
    } else {
        "thufur_bias_depth(thufur_coord.z, thufur_params)"
    };
    writeln!(
        text,
        "MetalOutput thufur_fragment_body({plain}) {{\nMetalOutput output = {{}};\noutput.oC0 = output.oC1 = output.oC2 = output.oC3 = output.oC4 = output.oC5 = output.oC6 = output.oC7 = float4(0.0f, 0.0f, 0.0f, 1.0f);\noutput.oDepth = float4({depth});"
    )
    .unwrap();
    text.push_str("output.oCoverage = as_type<float4>(uint4(0xffffffffu));\n");
    let active = if masked { "!thufur_inactive" } else { "true" };
    writeln!(text, "if (thufur_statistics_enabled && thufur_params.alphaBlend.w != 2u) thufur_statistics_pixel(*thufur_statistics, thufur_statistics_lane, {active});").unwrap();
    text.push_str("if (thufur_masked && thufur_params.lineState.x > 0.0f) { float major = floor(thufur_params.line.x == 0.0f ? thufur_coord.x : thufur_coord.y); uint step = uint(max((major - thufur_params.line.y) * thufur_params.line.z + thufur_params.line.w, 0.0f)); uint bit = (step / uint(thufur_params.lineState.x)) & 15u; if (((uint(thufur_params.lineState.y) >> bit) & 1u) == 0u) discard_fragment(); }\n");
    if p.misc_inputs & 2 != 0 {
        text.push_str("if (thufur_params.lineState.z != 0.0f) thufur_front = thufur_params.lineState.z > 0.0f;\n");
    }
    for d in p.inputs.values().flatten() {
        if p.dx.is_none() && matches!(d.semantic, Semantic::TexCoord(_)) {
            for lane in ['x', 'y'] {
                if super::lanes(d.mask).contains(lane) {
                    let input = if spill.is_some() {
                        "input.raster"
                    } else {
                        "input"
                    };
                    let target = if let Some(slot) =
                        spill.and_then(|s| s.iter().position(|s| s.register == d.register))
                    {
                        format!("input.spilled[{slot}].{lane}")
                    } else if d.scalar() {
                        format!("{input}.v{}_{}_{lane}", d.register, d.mask)
                    } else {
                        format!("{input}.v{}_{}.{lane}", d.register, d.mask)
                    };
                    writeln!(text, "if (thufur_params.point.w != 0.0f) {target} = (thufur_coord.{lane} - thufur_params.point.{lane}) / thufur_params.point.z;").unwrap();
                }
            }
        }
    }
    text.push_str(&body(
        p,
        &p.code[p.routines.main.clone()],
        true,
        &call_arguments,
    )?);
    if p.code.iter().any(|i| i.op == Opcode::TexKill) {
        // Commit TEXKILL after texture/derivative helper work has completed.
        text.push_str("if (thufur_killed) discard_fragment();\n");
    }
    if p.conditional_color {
        text.push_str("if (thufur_params.alphaBlend.w != 0u && output.colorWritten != (thufur_params.alphaBlend.w == 1u)) discard_fragment();\n");
    }
    if p.dx.is_none() {
        let position = p
            .inputs
            .values()
            .flatten()
            .find(|d| d.semantic == Semantic::Position)
            .map_or("THUFUR_POSITION(center)", |d| {
                if d.centroid {
                    "THUFUR_POSITION(centroid)"
                } else {
                    "THUFUR_POSITION(center)"
                }
            });
        writeln!(text, "output.oC0 = thufur_apply_fog(output.oC0, input.thufur_fog, {position}, thufur_coord, thufur_params);").unwrap();
    }
    text.push_str("return thufur_finish(output, thufur_params, thufur_coord);\n}\n");
    if p.dx.is_some() {
        // The draw's constants select each attachment's type.
        for i in 0..8 {
            for (kind, scalar) in ["float", "uint", "int"].into_iter().enumerate() {
                writeln!(
                    text,
                    "constant bool thufur_target_{i}_{scalar} = THUFUR_CONSTANT_{};",
                    9 + i * 3 + kind
                )
                .unwrap();
            }
        }
        for (suffix, depth) in [("", ""), ("_depth", "clamp(color.oDepth.x, 0.0f, 1.0f)")] {
            let name = format!("MetalTypedTargets{suffix}");
            writeln!(text, "struct {name} {{").unwrap();
            for i in 0..8 {
                for scalar in ["float", "uint", "int"] {
                    writeln!(text, "{scalar}4 color_{i}_{scalar} [[color({i}), function_constant(thufur_target_{i}_{scalar})]];").unwrap();
                }
            }
            if !depth.is_empty() {
                text.push_str("float depth [[depth(any)]];\n");
            }
            text.push_str("uint samples THUFUR_SAMPLE_MASK;\n};\n");
            let early = if depth.is_empty() { early } else { "" };
            writeln!(text, "{early}fragment {name} thufur_ps_typed{suffix}({bound}) {{\nMetalOutput color = thufur_fragment_body({arguments});\n{name} result = {{}};").unwrap();
            for i in 0..8 {
                for scalar in ["float", "uint", "int"] {
                    writeln!(text, "if (thufur_target_{i}_{scalar}) result.color_{i}_{scalar} = as_type<{scalar}4>(color.oC{i});").unwrap();
                }
            }
            if !depth.is_empty() {
                writeln!(text, "result.depth = {depth};").unwrap();
            }
            text.push_str("result.samples = color.samples;\nreturn result;\n}\n");
        }
        for scalar in ["uint", "int"] {
            for (suffix, has_depth, depth) in [
                ("", false, ""),
                ("_depth", true, ", clamp(color.oDepth.x, 0.0f, 1.0f)"),
            ] {
                let name = format!("Metal_{scalar}{suffix}");
                writeln!(text, "struct {name} {{").unwrap();
                for i in 0..8 {
                    writeln!(text, "{scalar}4 color{i} [[color({i})]];").unwrap();
                }
                if has_depth {
                    text.push_str("float depth [[depth(any)]];\n");
                }
                text.push_str("uint samples THUFUR_SAMPLE_MASK;\n};\n");
                let colors = (0..8)
                    .map(|i| format!("as_type<{scalar}4>(color.oC{i})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let early = if has_depth { "" } else { early };
                writeln!(text, "{early}fragment {name} thufur_ps_{scalar}{suffix}({bound}) {{\nMetalOutput color = thufur_fragment_body({arguments});\nreturn {{{colors}{depth}, color.samples}};\n}}").unwrap();
            }
        }
    }
    writeln!(text, "{early}fragment MetalColorOutput thufur_ps({bound}) {{\nMetalOutput color = thufur_quantize(thufur_fragment_body({arguments}), thufur_params, thufur_coord);\nreturn {{color.oC0, color.samples}};\n}}").unwrap();
    // Without targets Metal runs a pixel shader once per covered sample, so
    // forced samples take the split passes below and this entry runs at one.
    let mut uav_bound = bound.clone();
    let coverage = if spill.is_some() || p.misc_inputs & 8 != 0 {
        "thufur_coverage"
    } else {
        uav_bound.push_str(", uint thufur_uav_coverage [[sample_mask]]");
        "thufur_uav_coverage"
    };
    let uav_arguments = if masked {
        format!(
            "{}, THUFUR_UAV_INACTIVE({coverage})",
            arguments.strip_suffix(", false").unwrap()
        )
    } else {
        arguments.clone()
    };
    writeln!(text, "{early}fragment void thufur_ps_uav_only({uav_bound}) {{\nthufur_fragment_body({uav_arguments});\n}}\n").unwrap();
    // Passes record each set's coverage per pixel, then the call of the pixel's
    // first covered sample shades it and every other call leaves at once. Calls
    // of one pixel share a SIMD group, so none waits on another's order or runs
    // the body demoted beside it: either hung wave operations there.
    let split_bound = uav_bound.replace(
        &format!("uint {coverage} [[sample_mask]]"),
        "uint thufur_split_covered [[sample_mask]]",
    );
    // A sample-frequency shader runs in the sets' own passes instead, each
    // sample once.
    let split_arguments = uav_arguments
        .replace(
            "THUFUR_SAMPLE_INDEX, 0u",
            "THUFUR_SAMPLE_INDEX, thufur_split_pass.y",
        )
        .replace(
            "THUFUR_SAMPLE_INDEX, thufur_coverage",
            "THUFUR_SAMPLE_INDEX + thufur_split_pass.y, thufur_coverage",
        );
    writeln!(text, "{early}fragment void thufur_ps_uav_only_split({split_bound} THUFUR_DEPTH_SAMPLE_ID, device atomic_uint *thufur_split [[buffer(28)]], constant uint4 &thufur_split_pass [[buffer(29)]]) {{\n#if THUFUR_SAMPLE_FREQUENCY\nif (thufur_split_pass.z != 0u) return;\nuint {coverage} = thufur_split_covered << thufur_split_pass.y;\nthufur_fragment_body({split_arguments});\n#else\ndevice atomic_uint *thufur_split_pixel = thufur_split + uint(thufur_coord.y) * thufur_split_pass.x + uint(thufur_coord.x);\nif (thufur_split_pass.z == 0u) {{\natomic_fetch_or_explicit(thufur_split_pixel, thufur_split_covered << thufur_split_pass.y, memory_order_relaxed);\nreturn;\n}}\nuint {coverage} = atomic_load_explicit(thufur_split_pixel, memory_order_relaxed) & 0xffffu;\nif (thufur_sample + thufur_split_pass.y != ctz({coverage})) return;\nthufur_fragment_body({uav_arguments});\n#endif\n}}\n").unwrap();
    writeln!(text, "{early}fragment MetalCoverageOutput thufur_ps_depth_only({bound}) {{\nMetalOutput color = thufur_fragment_body({arguments});\nreturn {{color.samples}};\n}}\n").unwrap();
    writeln!(text, "fragment MetalDepthOnlyOutput thufur_ps_depth_only_depth({bound}) {{\nMetalOutput color = thufur_fragment_body({arguments});\nreturn {{clamp(color.oDepth.x, 0.0f, 1.0f), color.samples}};\n}}\n").unwrap();
    writeln!(text, "fragment MetalDepthOutput thufur_ps_depth({bound}) {{\nMetalOutput color = thufur_quantize(thufur_fragment_body({arguments}), thufur_params, thufur_coord);\nreturn {{color.oC0, clamp(color.oDepth.x, 0.0f, 1.0f), color.samples}};\n}}").unwrap();
    // Legacy D32 UNORM keeps its exact word encoding in float storage; DX has
    // no such format, so only SM1-3 programs carry these forms.
    let legacy = p.dx.is_none();
    if legacy {
        writeln!(text, "fragment MetalDepthOnlyOutput thufur_ps_depth_only_depth32({bound}) {{\nMetalOutput color = thufur_fragment_body({arguments});\nreturn {{thufur_depth32(color.oDepth.x, false), color.samples}};\n}}\n").unwrap();
        writeln!(text, "fragment MetalDepthOutput thufur_ps_depth32({bound}) {{\nMetalOutput color = thufur_quantize(thufur_fragment_body({arguments}), thufur_params, thufur_coord);\nreturn {{color.oC0, thufur_depth32(color.oDepth.x, false), color.samples}};\n}}").unwrap();
    }
    if p.color_mask == 3 {
        for (suffix, depth) in [("", ""), ("_depth", ", clamp(color.oDepth.x, 0.0f, 1.0f)")] {
            let name = format!("MetalDualOutput{suffix}");
            writeln!(text, "struct {name} {{\nfloat4 primary [[color(0), index(0)]];\nfloat4 secondary [[color(0), index(1)]];").unwrap();
            if !depth.is_empty() {
                text.push_str("float depth [[depth(any)]];\n");
            }
            text.push_str("uint samples THUFUR_SAMPLE_MASK;\n};\n");
            let early = if depth.is_empty() { early } else { "" };
            writeln!(text, "{early}fragment {name} thufur_ps_dual{suffix}({bound}) {{\nMetalOutput color = thufur_quantize(thufur_fragment_body({arguments}), thufur_params, thufur_coord);\nreturn {{color.oC0, color.oC1{depth}, color.samples}};\n}}").unwrap();
        }
    }
    let capture_bound = format!(
        "{bound}, device float4 *thufur_capture_pixels [[buffer(8)]], constant MetalCaptureLayout &thufur_capture_layout [[buffer(3)]], uint thufur_target_layer [[render_target_array_index]]"
    );
    let capture_pixel = "#if THUFUR_SUPERSAMPLE || THUFUR_SAMPLE_FREQUENCY\nthufur_capture(color, thufur_capture_pixels, thufur_capture_layout, uint2(thufur_coord.xy), thufur_target_layer, THUFUR_SAMPLE_INDEX, 1u);\n#else\nthufur_capture(color, thufur_capture_pixels, thufur_capture_layout, uint2(thufur_coord.xy), thufur_target_layer, 0u, thufur_capture_layout.extent.z);\n#endif\n";
    for (suffix, output, depth) in [
        ("", "MetalCaptureOutput", ""),
        (
            "_depth",
            "MetalCaptureDepthOutput",
            ", clamp(color.oDepth.x, 0.0f, 1.0f)",
        ),
        (
            "_depth32",
            "MetalCaptureDepthOutput",
            ", thufur_depth32(color.oDepth.x, false)",
        ),
    ] {
        if suffix == "_depth32" && !legacy {
            continue;
        }
        let early = if depth.is_empty() { early } else { "" };
        writeln!(text, "{early}fragment {output} thufur_ps_capture{suffix}({capture_bound}) {{\nMetalOutput color = thufur_fragment_body({arguments});\n{capture_pixel}return {{color.colorMask{depth}, color.samples}};\n}}").unwrap();
    }
    // Forced samples beyond what Metal rasterizes in a pass: passes record
    // each set's coverage per pixel, then the first fragment to reach a pixel
    // shades it once with all of it and records its capture and coverage.
    let reads_coverage = capture_bound.contains("uint thufur_coverage [[sample_mask]]");
    let split_bound = if reads_coverage {
        capture_bound.replace(
            "uint thufur_coverage [[sample_mask]]",
            "uint thufur_split_covered [[sample_mask]]",
        )
    } else {
        format!("{capture_bound}, uint thufur_split_covered [[sample_mask]]")
    };
    let merged = if reads_coverage {
        "uint thufur_coverage = thufur_split_pixel & 0xffffu;\n"
    } else {
        ""
    };
    writeln!(text, "fragment void thufur_ps_capture_split({split_bound}, device uint *thufur_split [[buffer(28), raster_order_group(0)]], constant uint4 &thufur_split_pass [[buffer(29)]], texture2d_array<uint, access::write> thufur_split_coverage [[texture(34)]]) {{\nuint2 thufur_split_at = uint2(thufur_coord.xy);\ndevice uint &thufur_split_pixel = thufur_split[(thufur_target_layer * thufur_split_pass.w + thufur_split_at.y) * thufur_split_pass.x + thufur_split_at.x];\nif (thufur_split_pass.z == 0u) {{\nthufur_split_pixel |= thufur_split_covered << thufur_split_pass.y;\ndiscard_fragment();\nreturn;\n}}\nif ((thufur_split_pixel & 0x10000u) != 0u) {{\ndiscard_fragment();\nreturn;\n}}\nthufur_split_pixel |= 0x10000u;\n{merged}MetalOutput color = thufur_fragment_body({arguments});\nthufur_capture(color, thufur_capture_pixels, thufur_capture_layout, thufur_split_at, thufur_target_layer, 0u, thufur_capture_layout.extent.z);\nthufur_split_coverage.write(uint4(color.samples != 0u ? color.colorMask : 0u), thufur_split_at, thufur_target_layer);\n}}\n").unwrap();
    if !early.is_empty() {
        writeln!(text, "fragment MetalCaptureOutput thufur_ps_early({bound}) {{\nreturn {{1u, 0xffffffffu}};\n}}\n").unwrap();
        writeln!(text, "fragment MetalCaptureDepthOutput thufur_ps_early_depth({bound}) {{\nreturn {{1u, thufur_bias_depth(thufur_coord.z, thufur_params), 0xffffffffu}};\n}}\n").unwrap();
        writeln!(text, "fragment MetalCaptureDepthOutput thufur_ps_early_depth_ms({bound} THUFUR_DEPTH_SAMPLE_ID) {{\nfloat4 position = input.thufur_position.interpolate_at_sample(thufur_sample);\nreturn {{1u, thufur_bias_depth(position.z / position.w * thufur_params.sampleDepth.x + thufur_params.sampleDepth.y, thufur_params), 0xffffffffu}};\n}}\n").unwrap();
        for (suffix, texture, mask) in [
            (
                "",
                "texture2d_array<uint>",
                "uint mask = thufur_early.read(uint2(thufur_coord.xy), thufur_target_layer).x != 0u ? 1u : 0u;",
            ),
            (
                "_ms",
                "texture2d_ms_array<uint>",
                "uint mask = 0u;\nfor (uint sample = 0u; sample < thufur_capture_layout.extent.z; ++sample) if (thufur_early.read(uint2(thufur_coord.xy), thufur_target_layer, sample).x != 0u) mask |= 1u << sample;",
            ),
        ] {
            let arguments = format!("{fragment_arguments}, thufur_inactive");
            writeln!(text, "fragment MetalCaptureOutput thufur_ps_capture_early{suffix}({capture_bound}, {texture} thufur_early [[texture(32)]]) {{\n{mask}\n#if THUFUR_SUPERSAMPLE || THUFUR_SAMPLE_FREQUENCY\nbool thufur_inactive = (mask & (1u << THUFUR_SAMPLE_INDEX)) == 0u;\n#else\nbool thufur_inactive = mask == 0u;\n#endif\nif (thufur_inactive) discard_fragment();\nMetalOutput color = thufur_fragment_body({arguments});\ncolor.samples &= mask;\n{capture_pixel}return {{color.colorMask, color.samples}};\n}}\n").unwrap();
        }
    }
    // Raster depth follows the sample; other inputs use the selected shading frequency.
    for (entry, output, values) in [
        ("", "MetalDepthOutput", "color.oC0"),
        ("_depth_only", "MetalDepthOnlyOutput", ""),
        ("_capture", "MetalCaptureDepthOutput", "color.colorMask"),
        ("_dual", "MetalDualOutput_depth", "color.oC0, color.oC1"),
    ] {
        if entry == "_dual" && p.color_mask != 3 {
            continue;
        }
        let color = if matches!(entry, "_capture" | "_depth_only") {
            format!("thufur_fragment_body({arguments})")
        } else {
            format!(
                "thufur_quantize(thufur_fragment_body({arguments}), thufur_params, thufur_coord)"
            )
        };
        for (suffix, depth) in [
            ("depth", "thufur_bias_depth(depth, thufur_params)"),
            (
                "depth32",
                "thufur_depth32(thufur_bias_depth(depth, thufur_params), false)",
            ),
        ] {
            if suffix == "depth32" && !legacy {
                continue;
            }
            let mut invocation = format!("MetalOutput color = {color};");
            let bound = if entry == "_capture" {
                invocation.push_str("\nthufur_capture(color, thufur_capture_pixels, thufur_capture_layout, uint2(thufur_coord.xy), thufur_target_layer, thufur_sample, 1u);");
                &capture_bound
            } else {
                &bound
            };
            let values = if values.is_empty() {
                depth.to_owned()
            } else {
                format!("{values}, {depth}")
            };
            let entry = format!("thufur_ps{entry}_{suffix}_ms");
            writeln!(text, "fragment {output} {entry}({bound} THUFUR_DEPTH_SAMPLE_ID) {{\nfloat4 position = input.thufur_position.interpolate_at_sample(thufur_sample);\nfloat depth = position.z / position.w * thufur_params.sampleDepth.x + thufur_params.sampleDepth.y;\n{invocation}\nreturn {{{values}, color.samples & (1u << thufur_sample)}};\n}}\n").unwrap();
        }
    }
    text.push_str("#if THUFUR_PROGRAMMABLE_BLEND\n");
    // Sixteen forced samples on an integer target whose logic operation
    // ignores order: each group of primitives records every primitive's
    // coverage in that primitive's slot of the pixel, then shades it
    // once with all sixteen into a copy of the target. Metal may invoke a
    // primitive more than once in a pixel and orders none of it, so slots
    // and the copy change atomically. A slot carries its group's
    // generation, so a stale one reads as empty.
    let reads_coverage = bound.contains("uint thufur_coverage [[sample_mask]]");
    let logic_bound = if reads_coverage {
        bound.replace(
            "uint thufur_coverage [[sample_mask]]",
            "uint thufur_split_covered [[sample_mask]]",
        )
    } else {
        format!("{bound}, uint thufur_split_covered [[sample_mask]]")
    };
    let merged = if reads_coverage {
        "uint thufur_coverage = thufur_kept & 0xffffu;\n"
    } else {
        ""
    };
    writeln!(text, "fragment void thufur_ps_logic_split({logic_bound}, device atomic_uint *thufur_slots [[buffer(28)]], constant uint4 *thufur_logic_state [[buffer(29)]], device atomic_uint *thufur_logic_target [[buffer(30)]], uint thufur_primitive [[primitive_id]]) {{\nuint4 thufur_pass = thufur_logic_state[0];\nuint2 thufur_at = uint2(thufur_coord.xy);\ndevice atomic_uint *thufur_slot = thufur_slots + (thufur_at.y * thufur_pass.x + thufur_at.x) * thufur_pass.y + thufur_primitive % thufur_pass.y;\nuint thufur_old = atomic_load_explicit(thufur_slot, memory_order_relaxed), thufur_kept;\nif (thufur_pass.z < 16u) {{\nuint thufur_bits = thufur_split_covered << thufur_pass.z;\ndo thufur_kept = thufur_old >> 17 == thufur_pass.w ? thufur_old : thufur_pass.w << 17;\nwhile (!atomic_compare_exchange_weak_explicit(thufur_slot, &thufur_old, thufur_kept | thufur_bits, memory_order_relaxed, memory_order_relaxed));\ndiscard_fragment();\nreturn;\n}}\ndo {{\nthufur_kept = thufur_old >> 17 == thufur_pass.w ? thufur_old & 0x1ffffu : 0u;\nif ((thufur_kept & 0x10000u) != 0u) {{\ndiscard_fragment();\nreturn;\n}}\n}} while (!atomic_compare_exchange_weak_explicit(thufur_slot, &thufur_old, thufur_pass.w << 17 | thufur_kept | 0x10000u, memory_order_relaxed, memory_order_relaxed));\n{merged}MetalOutput color = thufur_fragment_body({arguments});\nif ((color.colorMask & 1u) == 0u || color.samples == 0u) return;\nuint4 thufur_ops = thufur_logic_state[1];\nuint thufur_channels = thufur_ops.w & 0xffu, thufur_width = thufur_ops.w >> 8;\nuint thufur_byte = thufur_at.y * thufur_ops.z + thufur_at.x * thufur_channels * thufur_width;\nuint4 thufur_source = as_type<uint4>(color.oC0);\nfor (uint c = 0u; c < thufur_channels; ++c) {{\nif ((thufur_ops.y & 1u << c) != 0u) thufur_logic(thufur_logic_target, thufur_byte + c * thufur_width, thufur_ops.x, thufur_source[c], thufur_logic_state[2][c]);\n}}\n}}\n").unwrap();
    writeln!(text, "{early}fragment MetalBlendOutput thufur_ps_blend({bound}, float4 destination [[color(0), raster_order_group(0)]]) {{\nMetalOutput color = thufur_blend(thufur_fragment_body({arguments}), destination, thufur_params, thufur_coord);\nreturn {{color.oC0, color.samples}};\n}}").unwrap();
    writeln!(text, "fragment MetalBlendDepthOutput thufur_ps_depth_blend({bound}, float4 destination [[color(0), raster_order_group(0)]]) {{\nMetalOutput color = thufur_blend(thufur_fragment_body({arguments}), destination, thufur_params, thufur_coord);\nreturn {{color.oC0, clamp(color.oDepth.x, 0.0f, 1.0f), color.samples}};\n}}").unwrap();
    if legacy {
        writeln!(text, "fragment MetalBlendDepthOutput thufur_ps_depth32_blend({bound}, float4 destination [[color(0), raster_order_group(0)]]) {{\nMetalOutput color = thufur_blend(thufur_fragment_body({arguments}), destination, thufur_params, thufur_coord);\nreturn {{color.oC0, thufur_depth32(color.oDepth.x, false), color.samples}};\n}}").unwrap();
    }
    let destinations = (0..8).map(|i| format!(", float4 d{i} [[color({i}), raster_order_group(0), function_constant(thufur_target{i})]]")).collect::<String>();
    let values = (0..8)
        .map(|i| format!("thufur_target{i} ? d{i} : float4(0.0f)"))
        .collect::<Vec<_>>()
        .join(", ");
    let colors = (0..8)
        .map(|i| format!("color.oC{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    for (suffix, output, depth) in [
        ("", "MetalTargetOutput", ""),
        (
            "_depth",
            "MetalTargetDepthOutput",
            ", clamp(color.oDepth.x, 0.0f, 1.0f)",
        ),
    ] {
        let early = if depth.is_empty() { early } else { "" };
        writeln!(text, "{early}fragment {output} thufur_ps_targets{suffix}({bound}{destinations}) {{\nfloat4 destination[8] = {{{values}}};\nMetalOutput color = thufur_targets(thufur_fragment_body({arguments}), destination, thufur_params, thufur_coord);\nreturn {{{colors}{depth}}};\n}}").unwrap();
    }
    text.push_str("#endif\n");
    Ok(())
}
