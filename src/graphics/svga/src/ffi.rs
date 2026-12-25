//! The C ABI the Metal backend calls, declared by hand in `include/thufur`.
pub(crate) mod draw;
mod geometry;
mod guest;
mod memory;
mod mips;
mod pixels;
mod shader;
mod sm5;
mod stream;
mod structure;
mod targets;
mod transfer;
mod vertex;

/// The records the headers declare by hand, which the Metal build checks
/// against these layouts.
pub const RECORDS: &[crate::layout::Record] = {
    use crate::{
        draw, fog,
        geometry::{expansion, tessellation},
        guest, mips, queries, stream, targets, transfer, vertex,
    };
    use thufur_shader::{linkage, reflection};
    crate::c_records! {
        "device.h" {
            ThufurMipTile = mips::tile::Tile {
                source_width, source_height, target_width, target_height, source_y, target_y, rows,
                source_rows, source_stride, source_slice_stride, target_stride, output_offset,
                bytes, unit
            }
            ThufurMipImage = mips::Image { offset, pitch, width, height, depth, bytes }
            ThufurMipTransferTile = mips::tile::TransferTile { region, tiles }
            ThufurVertexSliceInput = vertex::slice::Input {
                topology, count, instances, maximum, indexed
            }
            ThufurVertexSlice = vertex::slice::Slice {
                first, count, instance, instances, primitives, vertices
            }
            ThufurVertexPullFormat = vertex::pull::Format { unit, components, bits, kind, flags }
            ThufurLineState = guest::LineState { width, pattern, antialias }
            ThufurPointState = guest::PointState { values }
            ThufurFogDraw = fog::Draw { mode, start, end, density, matrix }
            ThufurPointLayout = vertex::PointLayout {
                count, stride, position, native_position, point_size, viewport, clip, yflip,
                clip_disabled, viewport_index, viewport_count, viewports
            }
            ThufurPolygonLayout = vertex::PolygonLayout { points, flat, winding, colors }
            ThufurPolygonInfo = vertex::PolygonInfo { vertices }
            ThufurLineLayout = vertex::LineLayout { polygon, state, fill, cull, last }
            ThufurLineInfo = vertex::LineInfo { positions, pattern, segment, face, last }
        }
        "draw.h" {
            ThufurDrawRequest = draw::Request {
                count, attribute_count, constant_count, constants_present, dither, scissor, cull,
                winding, depth_range_set, output_srgb, booleans, flat, last_pixel, fill_mode,
                attributes, slots, blend, alpha, depth, samplers, points, markers, coordinates,
                depth_range, fog, fog_formula, clip_planes, fixed_vertex, clip_disabled,
                alpha_to_coverage, gpu_inputs
            }
            ThufurDrawPlan = draw::Plan { samplers, near, far, endpoints }
            ThufurFragmentParams = draw::fragment::Params {
                values, blend, color, lod_bias => lodBias, sampler_state => samplerState,
                address_w => addressW, border_color => borderColor, fog_color => fogColor,
                fog_params => fogParams, fog_matrix => fogMatrix, depth_bias => depthBias, line,
                line_state => lineState, line_segment => lineSegment, bound, shadow,
                lod_clamp => lodClamp, buffer_elements => bufferElements, targets, multisample,
                sample_depth => sampleDepth, depth_clamp => depthClamp, coverage, primitive,
                spill_offsets => spillOffsets, spill_layout => spillLayout,
                target_blend => targetBlend, target_alpha_blend => targetAlphaBlend, logic
            }
            ThufurFragmentImage = draw::fragment::Image { format, levels, depth_compare, bound }
            ThufurFragmentInput = draw::fragment::Input {
                samplers, blend, alpha_test, fog, fog_formula, blend_color, scissor, colors,
                images, views, near, far, depth_bias, bias_clamp, target_format, target_width,
                target_height, samples, sample_mask, alpha_to_coverage, primitive_period,
                dither_scale, normal_mask, biased, clip_disabled, uav_only, sample_state_set,
                antialias, primitive_output, fetch, capture, output_srgb, manual_srgb, dither,
                uncolored_discard, split_samples
            }
        }
        "geometry.h" {
            ThufurExpansionInput = expansion::Input {
                vertices, step, input, output, maximum, attribute_bytes, vertex_bytes, output_bytes,
                source, instances, source_stride, output_stride
            }
            ThufurExpansionPlan = expansion::Plan {
                primitives, width, emitted, vertices, bytes, invocations
            }
            ThufurExpansionResult = geometry::ExpansionResult { reason, plan }
            ThufurLegacyExpansionResult = geometry::LegacyExpansionResult { reason, count, bytes }
        }
        "pixels.h" {
            ThufurClearColor = pixels::ClearColor { rgba }
        }
        "shader-info.h" {
            ThufurStorageBinding = reflection::StorageBinding {
                index, stride, typed, counter, indexed, typed_read
            }
            ThufurTessellationInfo = reflection::TessellationInfo {
                input_points, output_points, domain, partitioning, output, phases, control_phase,
                patch_points, patch_indices
            }
            ThufurShaderInfo = reflection::Info {
                slots, registers, attribute_count, spill_registers, output_bytes, point_position,
                point_size, position_register, distance_registers, cull_distances,
                coordinate_offsets, color_offsets, uniform_source, literal_values, uniform_count,
                sampler_mask, raw_samplers, sampler_types, sampler_returns, boolean_mask,
                integer_mask, interface, geometry, inputs, primitive_output, layer_output,
                viewport_output, root_bound, dx_resource_count, dx_resources, dx_resource_indices,
                compute_group, storage_count, coherent_memory, storage, linkage_slots,
                indexed_shapes, tessellation, geometry_instances, geometry_streams, output_stride
            }
        }
        "shader.h" {
            ThufurShaderInterface = linkage::Interface { major, lanes }
        }
        "stream.h" {
            ThufurStreamComponent = stream::Component { source, slot, offset }
            ThufurStreamPlan = stream::Plan { count, targets, strides, components }
            ThufurStreamCount = queries::StreamCount { written, needed }
            ThufurStreamState = queries::StreamState { cursor, written, needed, additional }
        }
        "svga3d/samplers.h" {
            ThufurTextureView = draw::TextureView { first_level, levels, first_layer, layers }
            ThufurSamplerState = draw::Sampler {
                u, v, mip, min, mag, lod_bias, mip_base, anisotropy, border, gamma, w, view,
                compare, min_lod, max_lod, buffer_elements, view_format
            }
        }
        "svga3d/sm5.h" {
            ThufurSM5Sampler = sm5::Sampler {
                u, v, w, mip, min, mag, lod_bias, min_lod, max_lod, anisotropy, compare, border,
                reduction, flags
            }
        }
        "svga3d/targets.h" {
            ThufurColorTarget = targets::ColorTarget {
                surface, face, level, write_mask, srgb, blend, view_format, buffer, layers
            }
        }
        "tessellation.h" {
            ThufurPatchTopology = tessellation::Patch { points, step }
        }
        "transfer.h" {
            ThufurTransferRect = transfer::Rect {
                surface_offset, peer_offset, row_bytes, rows, depth
            }
            ThufurTransferPlan = transfer::Plan {
                total, surface_stride, peer_stride, surface_slice, peer_slice, rects
            }
        }
    }
};

#[cfg(test)]
mod tests {
    use thufur_shader::bytecode;

    /// The limits the headers define by hand are the ones the rules use.
    #[test]
    fn header_limits_match() {
        let headers = [
            include_str!("../include/thufur/device.h"),
            include_str!("../include/thufur/draw.h"),
            include_str!("../include/thufur/shader.h"),
            include_str!("../include/thufur/transfer.h"),
        ]
        .concat();
        let defined = |name: &str| -> u64 {
            let value = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("#define ")?
                        .strip_prefix(name)?
                        .strip_prefix(' ')
                })
                .unwrap_or_else(|| panic!("{name} is not defined"));
            value
                .trim_matches(['(', ')'])
                .split('*')
                .map(|factor| factor.trim().parse::<u64>().unwrap())
                .product()
        };
        for (name, value) in [
            ("THUFUR_TEXTURE_DIMENSION", crate::mips::DIMENSION as usize),
            ("THUFUR_ALPHA_MIP_LEVELS", crate::mips::LEVELS),
            ("THUFUR_DRAW_VERTICES", crate::draw::VERTICES as usize),
            ("THUFUR_SHADER_INPUT_BYTES", bytecode::INPUT_BYTES),
            ("THUFUR_SHADER_OPCODES", bytecode::OPCODES),
            ("THUFUR_SHADER_CLASS_INSTANCES", bytecode::CLASS_INSTANCES),
            ("THUFUR_TRANSFER_RECTS", crate::transfer::RECTS),
        ] {
            assert_eq!(defined(name), value as u64, "{name}");
        }
    }
}
