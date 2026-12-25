//! The DX path the Windows UMD takes: SM4 draws with textures and constant
//! buffers, occlusion queries and predication, stream output, the native
//! extension's gate on SM5, the images an SM5 stage keeps between draws, a
//! depth comparison, early returns, vertex buffer formats, triangle fans,
//! compute with UAV atomics, wave operations, and Metal-to-Metal restore with
//! a query still counting.
use thufur_device_host::{
    Extension, FETCHED, Guest, H, Options, PASSED, Pipeline, W, bytes, command3d, floats,
    fullscreen, sm4, words,
};

const INVALID: u32 = u32::MAX;
const RGBA8_UINT: u32 = 70;
const R16_UINT: u32 = 89;
/// SVGA blend factors.
const ZERO: u8 = 1;
const ONE: u8 = 2;
const BLEND_FACTOR: u8 = 12;
const SRC1_COLOR: u8 = 14;
const ADD: u8 = 1;
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const OCCLUSION: u32 = 0;
const TIMESTAMP: u32 = 1;
const PIPELINE_STATISTICS: u32 = 3;
const PREDICATE: u32 = 4;
const STREAM_STATISTICS: u32 = 5;
/// A query result that the GPU completed.
const SUCCEEDED: u32 = 1;
const TEXELS: [[u8; 4]; 4] = [
    [0, 0, 255, 255],
    [0, 255, 0, 255],
    [255, 0, 0, 255],
    [255, 255, 255, 255],
];
const LOAD: &str = "
    ps_4_0
    dcl_resource_texture2d (float,float,float,float) t0
    dcl_input_ps_siv linear noperspective v0.xy, position
    dcl_output o0.xyzw
    dcl_temps 1
    ftou r0.xy, v0.xyxx
    mov r0.zw, l(0, 0, 0, 0)
    ld o0.xyzw, r0.xyzw, t0.xyzw
    ret
";
/// Each pixel samples the texel one to its right, which clamps at the edge,
/// with implicit gradients and an immediate offset.
const OFFSET: &str = "
    ps_4_0
    dcl_sampler s0, mode_default
    dcl_resource_texture2d (float,float,float,float) t0
    dcl_input_ps_siv linear noperspective v0.xy, position
    dcl_output o0.xyzw
    dcl_temps 1
    mul r0.xy, v0.xyxx, l(0.125, 0.125, 0, 0)
    sample_aoffimmi(1,0,0) o0.xyzw, r0.xyxx, t0.xyzw, s0
    ret
";
const CONSTANT: &str = "
    ps_4_0
    dcl_constantbuffer cb0[1], immediateIndexed
    dcl_output o0.xyzw
    mov o0.xyzw, cb0[0].xyzw
    ret
";
/// Indexes a constant buffer dynamically that it declares immediately
/// indexed, as Mesa declares every buffer.
const INDEXED: &str = "
    ps_4_0
    dcl_constantbuffer cb0[2], immediateIndexed
    dcl_output o0.xyzw
    dcl_temps 1
    mov r0.x, l(1)
    mov o0.xyzw, cb0[r0.x + 0].xyzw
    ret
";
/// Vertex output streams without a GS or a position.
const STREAMED: &str = "
    vs_4_0
    dcl_input_sgv v0.x, vertex_id
    dcl_output o1.xyzw
    mov o1.xyzw, l(1.0, 2.0, 3.0, 4.0)
    ret
";
/// An SM5 instruction, which needs the native extension.
const COUNTBITS: &str = "
    ps_5_0
    dcl_output o0.xyzw
    dcl_temps 1
    countbits r0.xyzw, l(0, -1, 2147483648, 15790320)
    ieq r0.xyzw, r0.xyzw, l(0, 32, 1, 12)
    and r0.x, r0.x, r0.y
    and r0.x, r0.x, r0.z
    and r0.x, r0.x, r0.w
    movc o0.xyzw, r0.xxxx, l(0, 1.0, 0, 1.0), l(1.0, 0, 0, 1.0)
    ret
";
/// Each thread stores its ID after the counter it increments.
const COUNTED: &str = "
    cs_5_0
    dcl_globalflags refactoringAllowed
    dcl_uav_structured u0, 4
    dcl_input vThreadID.x
    dcl_temps 1
    dcl_thread_group 8, 1, 1
    iadd r0.x, vThreadID.x, l(1)
    store_structured u0.x, r0.x, l(0), vThreadID.x
    atomic_iadd u0, l(0, 0, 0, 0), l(1)
    ret
";
/// One 32-lane SIMD group: each lane stores its index, the group's sum, the
/// value lane `31 - t` holds and its exclusive prefix count, then a ballot,
/// its quad neighbour and, in the odd lanes alone, its index and their count.
const WAVES: &str = "
    cs_5_0
    dcl_globalflags refactoringAllowed
    dcl_uav_structured u0, 32
    dcl_input vThreadID.x
    dcl_temps 3
    dcl_thread_group 32, 1, 1
    wave_lane_index r0.x
    wave_sum r0.y, vThreadID.x
    xor r2.x, vThreadID.x, l(31)
    wave_read_lane r0.z, vThreadID.x, r2.x
    wave_prefix_sum r0.w, l(1)
    store_structured u0.xyzw, vThreadID.x, l(0), r0.xyzw
    ilt r2.x, vThreadID.x, l(5)
    wave_ballot r1.xyzw, r2.xxxx
    quad_swap_x r1.y, vThreadID.x
    mov r1.zw, l(0, 0, 0, 0)
    and r2.y, vThreadID.x, l(1)
    if_nz r2.y
    wave_lane_index r1.z
    wave_sum r1.w, l(1)
    endif
    store_structured u0.xyzw, vThreadID.x, l(16), r1.xyzw
    ret
";
/// Green where the wave agrees on a uniform value, quad neighbours trade what
/// they hold and no covered lane is a helper, red otherwise.
const WAVE_PIXEL: &str = "
    ps_5_0
    dcl_output o0.xyzw
    dcl_temps 1
    wave_read_first r0.x, l(7)
    quad_swap_x r0.y, l(7)
    wave_all_equal r0.z, l(7)
    wave_is_helper r0.w
    ieq r0.xyw, r0.xyxw, l(7, 7, 0, 0)
    and r0.x, r0.x, r0.y
    and r0.x, r0.x, r0.z
    and r0.x, r0.x, r0.w
    movc o0.xyzw, r0.xxxx, l(0, 1.0, 0, 1.0), l(1.0, 0, 0, 1.0)
    ret
";
/// The upper-left half of the target, whose diagonal leaves quads partly
/// covered and so lanes that are helpers.
const HALF_VERTEX: &str = "
    vs_4_0
    dcl_input_sgv v0.x, vertex_id
    dcl_output_siv o0.xyzw, position
    dcl_temps 1
    ieq r0.xy, v0.xxxx, l(1, 2, 0, 0)
    movc r0.x, r0.x, l(1.0), l(-1.0)
    movc r0.y, r0.y, l(-1.0), l(1.0)
    mov o0.xy, r0.xyxx
    mov o0.zw, l(0, 0, 0.5, 1.0)
    ret
";
/// A loop each lane leaves once the wave's first value is its own, x + 1,
/// which helper lanes must leave too.
const FIRST_LOOP_PIXEL: &str = "
    ps_5_0
    dcl_input_ps_siv linear noperspective v0.xy, position
    dcl_output o0.xyzw
    dcl_temps 1
    ftou r0.x, v0.x
    iadd r0.x, r0.x, l(1)
    loop
      wave_read_first r0.y, r0.x
      ieq r0.z, r0.y, r0.x
      breakc_nz r0.z
    endloop
    mov o0.xyzw, l(0, 1.0, 0, 1.0)
    ret
";
/// A full-screen triangle with one additional system value.
const VIEWPORT_VERTEX: &str = fullscreen!(
    "v0",
    "dcl_output_siv o1.x, viewport_array_index",
    "mov o1.x, l(1)"
);
/// A quad operation in a vertex shader, which HLSL has only in pixel and
/// compute shaders.
const QUAD_VERTEX: &str = "
    vs_5_0
    dcl_output_siv o0.xyzw, position
    dcl_temps 1
    quad_swap_x r0.x, l(1)
    mov o0.xyzw, r0.xxxx
    ret
";
/// A 64-bit atomic operation past the last one.
const WAVE_UNKNOWN: &str = "
    cs_5_0
    dcl_uav_raw u0
    dcl_temps 1
    dcl_thread_group 32, 1, 1
    atomic64_unknown r0.xy, u0, l(0), l(1, 0, 0, 0)
    ret
";
/// Derivatives in compute, as shader model 6.6 has them: a group 4 threads
/// wide and 4 high takes 2x2 quads, and each thread stores the X and Y
/// derivatives of `2x + 10y`, its flat index and its position.
const SQUARE_QUADS: &str = "
    cs_5_0
    dcl_uav_structured u0, 32
    dcl_input vThreadIDInGroupFlattened
    dcl_input vThreadIDInGroup.xy
    dcl_temps 2
    dcl_thread_group 4, 4, 1
    imad r0.x, vThreadIDInGroup.y, l(10), vThreadIDInGroup.x
    iadd r0.x, r0.x, vThreadIDInGroup.x
    utof r0.x, r0.x
    deriv_rtx r1.x, r0.x
    deriv_rty r1.y, r0.x
    mov r1.z, vThreadIDInGroupFlattened.x
    ishl r0.y, vThreadIDInGroup.y, l(8)
    or r1.w, r0.y, vThreadIDInGroup.x
    store_structured u0.xyzw, vThreadIDInGroupFlattened.x, l(0), r1.xyzw
    ret
";
/// Four threads in a row make a quad where the group is one thread high:
/// the derivatives of `3x` are 3 across and 6 down.
const ROW_QUADS: &str = "
    cs_5_0
    dcl_uav_structured u0, 32
    dcl_input vThreadIDInGroupFlattened
    dcl_temps 2
    dcl_thread_group 8, 1, 1
    imad r0.x, vThreadIDInGroupFlattened.x, l(3), l(0)
    utof r0.x, r0.x
    deriv_rtx r1.x, r0.x
    deriv_rty r1.y, r0.x
    store_structured u0.xy, vThreadIDInGroupFlattened.x, l(16), r1.xyxx
    ret
";
/// Sampling in compute, as shader model 6.6 has it: threads a quarter of the
/// texture apart give a level of detail of 1 on an 8x8 texture, and the
/// implicit and biased samples compile without a fragment's derivatives.
const COMPUTE_SAMPLING: &str = "
    cs_5_0
    dcl_sampler s0, mode_default
    dcl_resource_texture2d (float,float,float,float) t0
    dcl_uav_structured u0, 32
    dcl_input vThreadIDInGroupFlattened
    dcl_input vThreadIDInGroup.xy
    dcl_temps 3
    dcl_thread_group 4, 4, 1
    utof r0.xy, vThreadIDInGroup.xyxx
    add r0.xy, r0.xyxx, l(0.5, 0.5, 0, 0)
    mul r0.xy, r0.xyxx, l(0.25, 0.25, 0, 0)
    lod r1.xy, r0.xyxx, t0.xyzw, s0
    sample r2.xyzw, r0.xyxx, t0.xyzw, s0
    sample_b r2.xyzw, r0.xyxx, t0.xyzw, s0, l(1.0)
    mov r1.zw, r2.xxxy
    store_structured u0.xyzw, vThreadIDInGroupFlattened.x, l(0), r1.xyzw
    ret
";
/// A table of literals, its second row written twice as Mesa's DXIL writes
/// constant arrays in loops, read at each thread's row.
const LOOKUP: &str = "
    cs_5_0
    dcl_uav_structured u0, 32
    dcl_input vThreadIDInGroupFlattened
    dcl_temps 1
    dcl_indexableTemp x0[4], 2
    dcl_thread_group 4, 1, 1
    mov x0[0].xy, l(10, 11, 0, 0)
    mov x0[1].xy, l(20, 21, 0, 0)
    mov x0[2].xy, l(30, 31, 0, 0)
    mov x0[3].xy, l(40, 41, 0, 0)
    mov x0[1].xy, l(20, 21, 0, 0)
    mov r0.x, vThreadIDInGroupFlattened.x
    mov r0.xy, x0[r0.x + 0].xyxx
    store_structured u0.xy, vThreadIDInGroupFlattened.x, l(24), r0.xyxx
    ret
";
/// A group 6 threads wide and 1 high fits neither quad layout.
const NO_QUADS: &str = "
    cs_5_0
    dcl_temps 1
    dcl_thread_group 6, 1, 1
    deriv_rtx r0.x, l(1.0)
    ret
";

/// The ID of `COUNTED` padded with `NOP`s to `PADDED_BYTES`, more than the
/// 256 KiB of traditional bytecode.
const PADDED: u32 = 12;
const PADDED_BYTES: u32 = 68 * 4096;
const NOP: u32 = 0x0100_003a;
/// A color and a different second source for dual-source blending.
const DUAL: &str = "
    ps_4_0
    dcl_output o0.xyzw
    dcl_output o1.xyzw
    mov o0.xyzw, l(0, 1.0, 0, 1.0)
    mov o1.xyzw, l(0.5, 0.25, 0.5, 1.0)
    ret
";
/// Compares cb0[0].x with each texel's depth through a comparison sampler.
const COMPARE: &str = "
    ps_5_0
    dcl_constantbuffer cb0[1], immediateIndexed
    dcl_sampler s0, mode_comparison
    dcl_resource_texture2d (float,float,float,float) t0
    dcl_input_ps_siv linear noperspective v0.xy, position
    dcl_output o0.xyzw
    dcl_temps 2
    mul r0.xy, v0.xyxx, l(0.125, 0.125, 0, 0)
    sample_c_lz r1.x, r0.xyxx, t0.xxxx, s0, cb0[0].x
    gather4_c_aoffimmi(-1,0,0) r0.xyzw, r0.xyxx, t0.xyzw, s0.x, cb0[0].x
    mov o0.xy, r1.xxxx
    mov o0.zw, r0.zzzz
    ret
";
/// Returns red from a branch, green from inside a loop, and otherwise runs
/// to the end; what follows a return in the loop or after it would recolor.
const RETURNS: &str = "
    ps_4_0
    dcl_input_ps_siv linear noperspective v0.xy, position
    dcl_output o0.xyzw
    dcl_temps 1
    lt r0.x, v0.x, l(2.0)
    if_nz r0.x
      mov o0.xyzw, l(1.0, 0, 0, 1.0)
      ret
    endif
    loop
      lt r0.x, v0.x, l(4.0)
      if_nz r0.x
        mov o0.xyzw, l(0, 1.0, 0, 1.0)
        ret
      endif
      mov o0.xyzw, l(1.0, 1.0, 0, 1.0)
      break
    endloop
    mov o0.xyzw, l(1.0, 1.0, 1.0, 1.0)
    ret
";
const SENTINEL: u32 = 0xdead_beef;
/// The full-screen triangle, carrying half of green in register 1.
const CARRIED: &str = fullscreen!("v0", "dcl_output o1.xyzw", "mov o1.xyzw, l(0, 0.5, 0, 0.5)");
/// A triangle over the target, green for instance 0 and red for any other.
const IDENTIFIED: &str = fullscreen!(
    "v0",
    "dcl_input_sgv v1.x, instance_id
    dcl_output o1.xyzw",
    "movc o1.xyzw, v1.xxxx, l(1.0, 0, 0, 1.0), l(0, 1.0, 0, 1.0)"
);

/// Two instances re-emit the triangle, reading its vertices through a
/// relative index: the first in red, the second, drawn over it, in twice
/// the colour the vertex shader carried.
const INSTANCED: &str = "
    gs_5_0
    dcl_input_siv v[3][0].xyzw, position
    dcl_input v[3][1].xyzw
    dcl_input vPrim
    dcl_input vGSInstanceID
    dcl_temps 3
    dcl_inputprimitive triangle
    dcl_outputtopology trianglestrip
    dcl_output_siv o0.xyzw, position
    dcl_output o1.xyzw
    dcl_output o2.xyzw
    dcl_maxout 3
    dcl_gsinstances 2
    iadd r0.x, vPrim, vGSInstanceID
    mov r1.x, l(0)
    loop
      ige r0.y, r1.x, l(3)
      breakc_nz r0.y
      mov o0.xyzw, v[r1.x + 0][0].xyzw
      mov o2.xyzw, v[r1.x + 0][0].xyzw
      add r2.xyzw, v[r1.x + 0][1].xyzw, v[r1.x + 0][1].xyzw
      movc o1.xyzw, r0.xxxx, r2.xyzw, l(1.0, 0, 0, 1.0)
      emit
      iadd r1.x, r1.x, l(1)
    endloop
    cut
    ret
";

/// The corners of the target, by vertex ID, as one quad patch.
const CORNERS: &str = "
    vs_4_0
    dcl_input_sgv v0.x, vertex_id
    dcl_output_siv o0.xyzw, position
    dcl_output o1.xyzw
    dcl_temps 1
    and r0.x, v0.x, l(1)
    and r0.y, v0.x, l(2)
    utof r0.xy, r0.xyxx
    mad o0.xy, r0.xyxx, l(2.0, -1.0, 0, 0), l(-1.0, 1.0, 0, 0)
    mov o0.zw, l(0, 0, 0.5, 1.0)
    mov o1.xyzw, l(0, 0.5, 0, 0.5)
    ret
";
/// Four fork instances write the edge factors through a relative register,
/// and the join phase writes the inside ones.
const HULL: &str = "
    hs_5_0
    hs_decls
    dcl_input_control_point_count 4
    dcl_output_control_point_count 4
    dcl_tessellator_domain domain_quad
    dcl_tessellator_partitioning partitioning_integer
    dcl_tessellator_output_primitive output_triangle_cw
    dcl_hs_max_tessfactor l(64.0)
    {control}
    hs_fork_phase
    dcl_hs_fork_phase_instance_count 4
    dcl_input vForkInstanceID
    dcl_output_siv o0.x, finalQuadUeq0EdgeTessFactor
    dcl_output_siv o1.x, finalQuadVeq0EdgeTessFactor
    dcl_output_siv o2.x, finalQuadUeq1EdgeTessFactor
    dcl_output_siv o3.x, finalQuadVeq1EdgeTessFactor
    dcl_temps 1
    dcl_indexrange o0.x, 4
    mov r0.x, vForkInstanceID
    mov o[r0.x + 0].x, l(3.0)
    ret
    hs_join_phase
    dcl_output_siv o4.x, finalQuadUInsideTessFactor
    dcl_output_siv o5.x, finalQuadVInsideTessFactor
    mov o4.x, l(3.0)
    mov o5.x, l(3.0)
    ret
";
/// Each control point doubles its colour, read through a relative point.
const CONTROL: &str = "
    hs_control_point_phase
    dcl_input vOutputControlPointID
    dcl_input v[4][0].xyzw
    dcl_input v[4][1].xyzw
    dcl_output o0.xyzw
    dcl_output o1.xyzw
    dcl_temps 1
    mov r0.x, vOutputControlPointID
    mov o0.xyzw, v[r0.x + 0][0].xyzw
    add o1.xyzw, v[r0.x + 0][1].xyzw, v[r0.x + 0][1].xyzw
    ret
";
/// Places each domain point bilinearly between the corners, in the first
/// point's colour scaled by an edge factor over three.
const DOMAIN: &str = "
    ds_5_0
    dcl_input_control_point_count 4
    dcl_tessellator_domain domain_quad
    dcl_input vDomain.xy
    dcl_input vicp[4][0].xyzw
    dcl_input vicp[4][1].xyzw
    dcl_input_siv vpc0.x, finalQuadUeq0EdgeTessFactor
    dcl_output_siv o0.xyzw, position
    dcl_output o1.xyzw
    dcl_temps 2
    add r0.xyzw, -vicp[0][0].xyzw, vicp[1][0].xyzw
    mad r0.xyzw, vDomain.xxxx, r0.xyzw, vicp[0][0].xyzw
    add r1.xyzw, -vicp[2][0].xyzw, vicp[3][0].xyzw
    mad r1.xyzw, vDomain.xxxx, r1.xyzw, vicp[2][0].xyzw
    add r1.xyzw, -r0.xyzw, r1.xyzw
    mad o0.xyzw, vDomain.yyyy, r1.xyzw, r0.xyzw
    div r0.x, vpc0.x, l(3.0)
    mul o1.xyzw, vicp[0][1].xyzw, r0.xxxx
    ret
";

/// Two triangles splitting the target along a diagonal, A B C then A C D,
/// repeating every six vertices.
const QUAD: &str = "
    vs_4_0
    dcl_input_sgv v0.x, vertex_id
    dcl_output_siv o0.xyzw, position
    dcl_temps 3
    udiv null, r0.x, v0.x, l(6)
    ieq r1.xyzw, r0.xxxx, l(2, 4, 5, 1)
    or r2.x, r1.x, r1.y
    or r2.y, r2.x, r1.w
    or r2.x, r2.x, r1.z
    movc o0.xy, r2.xyxx, l(1.0, 1.0, 0, 0), l(-1.0, -1.0, 0, 0)
    mov o0.zw, l(0, 0, 0.5, 1.0)
    ret
";
/// Direct2D's coverage pixel shader.
const COVERAGE: &str = "
    ps_5_0
    dcl_input vCoverage
    dcl_output o0.x
    mov o0.x, vCoverage
    ret
";
const UINT_PIXEL: &str = "
    ps_4_0
    dcl_output o0.xyzw
    mov o0.xyzw, l(240, 51, 170, 15)
    ret
";

fn options() -> Options {
    Options {
        image_capacity: 256,
        buffer_capacity: 256,
        ..Options::default()
    }
}

/// Defines query `qid` of `kind` with its result at `offset`.
fn query(p: &Pipeline, qid: u32, kind: u32, offset: u32) {
    p.send(1165, &[qid, kind, 0]);
    p.send(1167, &[qid, p.results()]);
    p.send(1168, &[qid, offset]);
}

/// A 32-bit query's state and value.
fn result(p: &Pipeline, offset: u64) -> [u32; 2] {
    words(&p.result(offset, 8)).try_into().unwrap()
}

/// The corners of the target counterclockwise from its lower left.
const SQUARE: &str = "
    vs_4_0
    dcl_input_sgv v0.x, vertex_id
    dcl_output_siv o0.xyzw, position
    dcl_temps 1
    iadd r0.x, v0.x, l(1)
    and r0.x, r0.x, l(2)
    and r0.y, v0.x, l(2)
    utof r0.xy, r0.xyxx
    add o0.xy, r0.xyxx, l(-1.0, -1.0, 0, 0)
    mov o0.zw, l(0, 0, 0.5, 1.0)
    ret
";

/// A triangle fan, which Mesa sends to a DX context: over the square's
/// corners it covers the whole target, where a list or a strip of the same
/// four vertices leaves its left edge.
fn fan(p: &Pipeline) {
    p.shader(7, 1, SQUARE, 7);
    p.clear(RED);
    p.send(1160, &[6]);
    p.send(1152, &[4, 0]);
    p.filled(GREEN);
    p.send(1160, &[1]);
    p.send(1150, &[0, 1]);
    p.send(1202, &[7]);
}

fn corner(p: &Pipeline) {
    p.viewport(0, 0, 4, 4);
    p.draw();
}

/// A texture of four quadrants, `turn` places along in `TEXELS`.
fn quadrants(turn: usize) -> Vec<u8> {
    (0..W * H)
        .flat_map(|i| {
            let quadrant = usize::from(i / W >= H / 2) * 2 + usize::from(i % W >= W / 2);
            TEXELS[(quadrant + turn) % 4]
        })
        .collect()
}

/// Draws, and expects the target to show `texels`.
fn shows(p: &Pipeline, texels: &[u8]) {
    p.draw();
    for (i, pixel) in p.read().into_iter().enumerate() {
        let texel = &texels[i * 4..i * 4 + 4];
        let expected = [texel[2], texel[1], texel[0], texel[3]].map(|c| f32::from(c) / 255.0);
        assert_eq!(pixel, expected, "pixel {i}");
    }
}

/// A texture loaded texel by texel, then a constant buffer's colour, also
/// when only the buffer's contents change between draws.
fn resources(p: &Pipeline) {
    let g = p.guest;
    let texels = quadrants(0);
    g.define(81, 2, W, H, 64);
    g.dma(81, W, H, 4, Some(&texels));
    p.send(1185, &[2, 81, 2, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 2, 2]);
    p.shader(2, 2, LOAD, 2);
    shows(p, &texels);
    // A point sampler that clamps.
    let clamp = 3 | 3 << 8 | 3 << 16;
    p.send(
        1199,
        &[
            1,
            0,
            clamp,
            0,
            1 | 4 << 8,
            0,
            0,
            0,
            0,
            0,
            f32::MAX.to_bits(),
        ],
    );
    p.send(1151, &[0, 2, 1]);
    p.shader(9, 2, OFFSET, 3);
    let shifted: Vec<u8> = (0..W * H)
        .flat_map(|i| {
            let source = (i / W * W + (i % W + 1).min(W - 1)) as usize * 4;
            texels[source..source + 4].to_vec()
        })
        .collect();
    shows(p, &shifted);
    // Mesa's vertex shaders sample without a level, which takes the base one.
    p.send(1149, &[0, 1, 2]);
    p.send(1151, &[0, 1, 1]);
    let sampled = CARRIED
        .replace(
            "vs_4_0",
            "vs_4_0
            dcl_sampler s0, mode_default
            dcl_resource_texture2d (float,float,float,float) t0",
        )
        .replace(
            "mov o1.xyzw, l(0, 0.5, 0, 0.5)",
            "sample o1.xyzw, l(0.0625, 0.0625, 0, 0), t0.xyzw, s0",
        );
    p.shader(10, 1, &sampled, 4);
    p.shader(11, 2, PASSED, 5);
    shows(p, &texels[..4].repeat((W * H) as usize));
    p.send(1150, &[0, 1]);
    p.send(1150, &[9, 2]);
    p.send(1202, &[10]);
    p.send(1202, &[11]);
    // An A8 glyph mask supplies coverage in alpha and no color.
    g.define(79, 32, W, H, 64);
    g.dma(79, W, H, 1, Some(&[128; (W * H) as usize]));
    p.send(1185, &[3, 79, 32, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 2, 3]);
    p.draw();
    p.filled([0.0, 0.0, 0.0, 128.0 / 255.0]);
    p.send(1202, &[9]);
    g.define(82, 37, 16, 1, 24);
    g.dma(82, 16, 1, 1, Some(&bytes(&floats(&[0.25, 0.5, 0.75, 1.0]))));
    p.send(1148, &[0, 2, 82, 0, 16]);
    p.shader(3, 2, CONSTANT, 3);
    p.draw();
    p.filled([0.25, 0.5, 0.75, 1.0]);
    g.dma(82, 16, 1, 1, Some(&bytes(&floats(&[1.0, 0.75, 0.5, 0.25]))));
    p.draw();
    p.filled([1.0, 0.75, 0.5, 0.25]);
    let colors = floats(&[0.25, 0.5, 0.75, 1.0, 0.5, 0.25, 1.0, 1.0]);
    g.define(83, 37, 32, 1, 24);
    g.dma(83, 32, 1, 1, Some(&bytes(&colors)));
    p.send(1148, &[0, 2, 83, 0, 32]);
    p.shader(4, 2, INDEXED, 4);
    p.draw();
    p.filled([0.5, 0.25, 1.0, 1.0]);
    p.send(1202, &[4]);
    p.send(1150, &[1, 2]);
}

/// A stage that only reads keeps its images between draws. A second draw,
/// after a state command that leaves them bound, shows them again; one after
/// the texture changes shows its new texels, and one after another view
/// takes the slot shows that view.
fn kept(p: &Pipeline) {
    let g = p.guest;
    p.send(1149, &[0, 2, 2]);
    p.send(1150, &[2, 2]);
    shows(p, &quadrants(0));
    p.clear(RED);
    p.viewport(0, 0, W, H);
    shows(p, &quadrants(0));
    g.dma(81, W, H, 4, Some(&quadrants(1)));
    shows(p, &quadrants(1));
    g.define(83, 2, W, H, 64);
    g.dma(83, W, H, 4, Some(&quadrants(2)));
    p.send(1185, &[4, 83, 2, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 2, 4]);
    shows(p, &quadrants(2));
    // Two draws encoded into one open pass, each through its own view, each
    // show theirs.
    p.clear(RED);
    p.viewport(0, 0, W / 2, H);
    p.draw();
    p.send(1149, &[0, 2, 2]);
    p.viewport(W / 2, 0, W / 2, H);
    let (left, right) = (quadrants(2), quadrants(1));
    let halves: Vec<u8> = (0..W * H)
        .flat_map(|i| {
            let texels = if i % W < W / 2 { &left } else { &right };
            texels[i as usize * 4..i as usize * 4 + 4].to_vec()
        })
        .collect();
    shows(p, &halves);
    p.viewport(0, 0, W, H);
    p.send(1150, &[1, 2]);
    p.draw();
    p.filled(GREEN);
}

/// The draws of one batch blend in order, one sampling what an earlier one
/// drew sees it, and a query counts those it spans.
fn batched(p: &Pipeline) {
    const TEXTURE: u32 = 99;
    p.guest.define(TEXTURE, 2, W, H, 64);
    p.send(1187, &[7, TEXTURE, 2, 3, 0, 0, 1]);
    p.send(1185, &[7, TEXTURE, 2, 3, 0, 0, 1, 1]);
    let mut descriptor = [0u8; 100];
    descriptor[4..12].copy_from_slice(&[1, ONE, ONE, ADD, ONE, ONE, ADD, 15]);
    let mut state = vec![7];
    state.extend(words(&descriptor));
    p.send(1193, &state);
    p.clear([0.0; 4]);
    let blend = |id| (1162, vec![id, 0, 0, 0, 0, INVALID]);
    let draw = || (1152, vec![3, 0]);
    query(p, 0, OCCLUSION, 0);
    let batch: Vec<u32> = [
        blend(7),
        (1169, vec![0]),
        draw(),
        draw(),
        (1170, vec![0]),
        draw(),
        (1161, vec![INVALID, 7]),
        blend(INVALID),
        draw(),
        (1161, vec![INVALID, 0]),
        blend(7),
        (1149, vec![0, 2, 7]),
        (1150, vec![2, 2]),
        draw(),
        draw(),
        blend(INVALID),
        (1149, vec![0, 2, 2]),
        (1150, vec![1, 2]),
    ]
    .iter()
    .flat_map(|(command, words)| command3d(*command, words))
    .collect();
    (p.guest.submit(&batch, 0, Some(p.cid))).expect("a batch of draws");
    p.filled(GREEN.map(|c| 5.0 * c));
    assert_eq!(result(p, 0), [SUCCEEDED, 2 * W * H]);
    p.send(1166, &[0]);
    p.send(1194, &[7]);
    p.send(1186, &[7]);
    p.send(1188, &[7]);
}

/// A D16 texture compared through a linear LESS_EQUAL sampler at texel
/// centers passes where the reference, rounded to 16 bits, is no deeper
/// than the texel: a reference a third of a step past texel 20 still
/// passes there. A colour format holding the same words agrees.
fn compared(p: &Pipeline) {
    let g = p.guest;
    let depths: Vec<u8> = (0..W * H)
        .flat_map(|i| (i as u16 * 1024).to_le_bytes())
        .collect();
    g.define(86, 8, W, H, 128);
    g.dma(86, W, H, 2, Some(&depths));
    p.send(1185, &[5, 86, 88, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 2, 5]);
    let (clamp, less_equal) = (3 | 3 << 8 | 3 << 16, 1 | 4 << 8);
    let [far, zero] = [f32::MAX.to_bits(), 0];
    let state = [0, 0x94, clamp, 0, less_equal, 0, 0, 0, 0, zero, far];
    p.send(1199, &state);
    p.send(1151, &[0, 2, 0]);
    let reference = 20480.3 / 65535.0;
    g.dma(
        82,
        16,
        1,
        1,
        Some(&bytes(&floats(&[reference, 0.0, 0.0, 0.0]))),
    );
    p.send(1148, &[0, 2, 82, 0, 16]);
    p.shader(7, 2, COMPARE, 7);
    // The depth format compares in hardware; the same words in a colour
    // format take the computed comparison and must agree.
    g.define(89, 88, W, H, 64);
    g.dma(89, W, H, 2, Some(&depths));
    p.send(1185, &[6, 89, 88, 3, 0, 0, 1, 1]);
    for view in [5, 6] {
        p.send(1149, &[0, 2, view]);
        p.clear(RED);
        p.draw();
        for (i, pixel) in p.read().into_iter().enumerate() {
            let passed = if i >= 20 { 1.0 } else { 0.0 };
            assert_eq!(pixel, [passed; 4], "view {view} pixel {i}");
        }
    }
    // X24_TYPELESS_G8_UINT reads stencil as an integer in the green channel.
    g.define(71, 80, 1, 1, 128);
    g.dma(71, 1, 1, 4, Some(&[1, 2, 3, 0xc3]));
    p.send(1185, &[7, 71, 82, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 2, 7]);
    let stencil = "
        ps_4_0
        dcl_resource_texture2d (uint,uint,uint,uint) t0
        dcl_output o0.xyzw
        dcl_temps 1
        ld r0.xyzw, l(0, 0, 0, 0), t0.xyzw
        utof o0.xyzw, r0.xyzw
        ret
    ";
    p.shader(17, 2, stencil, 7);
    p.draw();
    p.filled([0.0, 195.0, 0.0, 1.0]);
    p.send(1150, &[1, 2]);
    p.draw();
    p.filled(GREEN);
    // D3D12's ClearDepthStencilView on a D16 view asks for both aspects, as
    // Godot's do; the format has no stencil, which the clear leaves alone.
    p.send(1189, &[1, 86, 8, 3, 0, 0, 1, 0]);
    p.send(98304, &[5, 1, 0.5f32.to_bits(), 0, 6, 0, 0]);
    let cleared = g.dma(86, W, H, 2, None);
    let first = [cleared[0], cleared[1]];
    assert!(
        matches!(u16::from_le_bytes(first), 32767 | 32768),
        "{first:?}"
    );
    assert!(cleared.chunks(2).all(|texel| texel == first));
}

/// The vertices it takes, in viewport 1.
const VIEWPORTED: &str = "
    gs_4_0
    dcl_input_siv v[3][0].xyzw, position
    dcl_inputprimitive triangle
    dcl_outputtopology trianglestrip
    dcl_output_siv o0.xyzw, position
    dcl_output_siv o1.x, viewport_array_index
    dcl_maxout 3
    mov o0.xyzw, v[0][0].xyzw
    mov o1.x, l(1)
    emit
    mov o0.xyzw, v[1][0].xyzw
    mov o1.x, l(1)
    emit
    mov o0.xyzw, v[2][0].xyzw
    mov o1.x, l(1)
    emit
    ret
";

/// A geometry shader's viewport index picks the right half of two.
fn viewports(p: &Pipeline) {
    let half = (W / 2) as f32;
    let mut words = vec![0];
    words.extend(floats(&[0.0, 0.0, half, H as f32, 0.0, 1.0]));
    words.extend(floats(&[half, 0.0, half, H as f32, 0.0, 1.0]));
    p.send(1174, &words);
    p.shader(26, 3, VIEWPORTED, 3);
    p.clear(RED);
    p.draw();
    for (i, pixel) in p.read().into_iter().enumerate() {
        let expected = if i as u32 % W >= W / 2 { GREEN } else { RED };
        assert_eq!(pixel, expected, "pixel {i}");
    }
    p.send(1150, &[INVALID, 3]);
    p.send(1202, &[26]);
    p.viewport(0, 0, W, H);
}

/// A layer index draws into a view of more than one layer: an array's layer,
/// or a volume's slice, leaving the other cleared.
fn layered(p: &Pipeline) {
    let g = p.guest;
    g.send(1267, &[90, 0, 0, 25, 1, 1, 0, 0, 0, W, H, 1, 2, 0]);
    g.send(1267, &[91, 0, 0, 25, 1, 1, 0, 0, 0, W, H, 2, 0, 0]);
    p.send(1187, &[5, 90, 25, 3, 0, 0, 2]);
    p.send(1187, &[6, 91, 25, 4, 0, 0, 2]);
    let source = VIEWPORT_VERTEX.replace("viewport_array_index", "rendertarget_array_index");
    p.shader(16, 1, &source, 7);
    for (view, sid, image) in [(5, 90, [1, 0, 0]), (6, 91, [0, 0, 1])] {
        let mut clear = vec![view];
        clear.extend(floats(&RED));
        p.send(1176, &clear);
        p.send(1161, &[INVALID, view]);
        p.draw();
        for (image, color) in [(image, GREEN), ([0, 0, 0], RED)] {
            let pixels = g.dma_image(sid, image, W, H, 16, None);
            assert!(
                pixels == bytes(&floats(&color)).repeat((W * H) as usize),
                "surface {sid} image {image:?}"
            );
        }
    }
    p.send(1161, &[INVALID, 0]);
    p.send(1150, &[0, 1]);
    p.send(1202, &[16]);
    p.send(1188, &[5]);
    p.send(1188, &[6]);
    g.send(1098, &[90]);
    g.send(1098, &[91]);
}

/// A view of a buffer's elements 2 to 5 as a render target, cleared and
/// then drawn into, leaving the elements around it.
fn buffer_target(p: &Pipeline) {
    let g = p.guest;
    // BUFFER with SVGA3D_SURFACE_BIND_RENDER_TARGET.
    g.send(1267, &[92, 1 << 24, 0, 37, 1, 1, 0, 0, 0, 128, 1, 1, 0, 0]);
    g.dma(92, 128, 1, 1, Some(&[0x11; 128]));
    p.send(1187, &[7, 92, 25, 1, 2, 4, 0]);
    let shows = |color: [f32; 4]| {
        let mut expected = vec![0x11; 128];
        expected[32..96].copy_from_slice(&bytes(&floats(&color)).repeat(4));
        assert!(g.dma(92, 128, 1, 1, None) == expected, "buffer target");
    };
    let mut clear = vec![7];
    clear.extend(floats(&BLUE));
    p.send(1176, &clear);
    shows(BLUE);
    p.send(1161, &[INVALID, 7]);
    p.draw();
    shows(GREEN);
    p.send(1161, &[INVALID, 0]);
    p.send(1188, &[7]);
    g.send(1098, &[92]);
}

/// A geometry shader between the vertex and pixel shaders.
fn geometry(p: &Pipeline) {
    // At 8x8, a snapped offset of (-8, 7) moves clip coordinates by
    // (-1/8, -7/64). Read the position through an indexed varying.
    const EVALUATED: &str = "
        ps_5_0
        dcl_input_ps linear noperspective v1.xyzw
        dcl_input_ps linear noperspective v2.xyzw
        dcl_indexrange v1.xyzw, 2
        dcl_output o0.xyzw
        dcl_temps 2
        mov r0.x, l(1)
        eval_snapped r0.xy, v[r0.x + 1].xyxx, l(-8, 7, 0, 0)
        eval_sample_index r1.xy, v2.xyxx, l(0)
        add r0.xy, r0.xyxx, -r1.xyxx
        add o0.xz, r0.xxyy, l(0.125, 0, 0.109375, 0)
        eval_centroid o0.yw, v1.xyzw
        ret
    ";
    p.shader(20, 1, CARRIED, 2);
    p.shader(21, 3, INSTANCED, 3);
    p.shader(22, 2, EVALUATED, 4);
    p.clear(RED);
    p.draw();
    p.filled(GREEN);
    p.send(1150, &[INVALID, 3]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[1, 2]);
    for sid in 20..23 {
        p.send(1202, &[sid]);
    }
}

/// Without a control-point phase the domain shader still gets the vertex
/// positions and colours, including under forced samples as Direct2D uses.
fn tessellation(p: &Pipeline) {
    p.shader(23, 1, CORNERS, 2);
    p.shader(24, 4, &HULL.replace("{control}", CONTROL), 3);
    p.shader(25, 5, DOMAIN, 4);
    p.shader(26, 2, PASSED, 5);
    p.send(1160, &[14]);
    p.clear(RED);
    p.send(1152, &[4, 0]);
    p.filled(GREEN);
    p.shader(27, 4, &HULL.replace("{control}", ""), 6);
    p.send(1164, &[1]);
    p.clear(RED);
    p.send(1152, &[4, 0]);
    p.filled([0., 0.5, 0., 0.5]);
    p.send(1164, &[0]);
    p.send(1160, &[1]);
    p.send(1150, &[INVALID, 4]);
    p.send(1150, &[INVALID, 5]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[1, 2]);
    for sid in 23..28 {
        p.send(1202, &[sid]);
    }
}

/// A shader that returns early stops there: the two left columns return
/// from a branch, the next two from inside a loop, and the rest run on.
fn returns(p: &Pipeline) {
    p.shader(8, 2, RETURNS, 3);
    p.draw();
    for (i, pixel) in p.read().into_iter().enumerate() {
        let expected = match i as u32 % W {
            0 | 1 => RED,
            2 | 3 => GREEN,
            _ => [1.0; 4],
        };
        assert_eq!(pixel, expected, "pixel {i}");
    }
    p.send(1150, &[1, 2]);
    p.draw();
    p.filled(GREEN);
}

/// A draw from a vertex buffer decodes each element format: floats of one
/// and four components, the missing ones at their defaults, halves,
/// normalized bytes and words of both signs, BGRA, the packed 10-10-10-2 and
/// 11-11-10 formats, and integers. The element sits past the start of a
/// vertex wider than itself. An indexed draw and an instanced one then pick
/// their elements through the index buffer and by instance.
fn vertices(p: &Pipeline) {
    let g = p.guest;
    let floats32 = |values: &[f32]| bytes(&floats(values));
    let words16 =
        |values: &[u16]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
    let (third, half) = (341.0 / 1023.0, 16384.0 / 32767.0);
    #[rustfmt::skip]
    let cases: [(u32, Vec<u8>, [f32; 4]); 12] = [
        (122, floats32(&[0.25, 0.5, 0.75, 2.0]), [0.25, 0.5, 0.75, 2.0]),
        (131, floats32(&[0.25]), [0.25, 0.0, 0.0, 1.0]),
        (123, words16(&[0x3800, 0xc000, 0x3000, 0x3c00]), [0.5, -2.0, 0.125, 1.0]),
        (68, vec![51, 102, 153, 255], [0.2, 0.4, 0.6, 1.0]),
        (141, vec![153, 102, 51, 255], [0.2, 0.4, 0.6, 1.0]),
        (127, vec![0x80, 0x81, 64, 127], [-1.0, -1.0, 64.0 / 127.0, 1.0]),
        (130, words16(&[0x8000, 16384]), [-1.0, half, 0.0, 1.0]),
        (124, words16(&[0, 13107, 39321, 65535]), [0.0, 0.2, 0.6, 1.0]),
        (93, vec![51], [0.2, 0.0, 0.0, 1.0]),
        (126, bytes(&[1023 | 341 << 20 | 3 << 30]), [1.0, 0.0, third, 1.0]),
        (66, bytes(&[15 << 6 | 14 << 17 | 16 << 27]), [1.0, 0.5, 2.0, 1.0]),
        (RGBA8_UINT, vec![1, 20, 0, 255], [1.0, 20.0, 0.0, 255.0]),
    ];
    g.define(87, 37, 64, 1, 24);
    p.shader(9, 1, FETCHED, 3);
    p.shader(10, 2, PASSED, 2);
    for (format, element, expected) in cases {
        let mut data = vec![0xee; 64];
        for vertex in 0..3 {
            data[vertex * 20 + 4..][..element.len()].copy_from_slice(&element);
        }
        g.dma(87, 64, 1, 1, Some(&data));
        if format == RGBA8_UINT {
            let converted = FETCHED.replace("mov o1.xyzw, v0.xyzw", "utof o1.xyzw, v0.xyzw");
            p.shader(11, 1, &converted, 4);
        }
        p.send(1191, &[0, 0, 4, format, 0, 0, 0]);
        p.send(1157, &[0]);
        p.send(1158, &[0, 87, 20, 0]);
        p.clear(RED);
        p.draw();
        for (i, pixel) in p.read().into_iter().enumerate() {
            // Fixed-function normalization may multiply by a rounded reciprocal.
            let ulps = u32::from(matches!(format, 68 | 141 | 127 | 130 | 124 | 93 | 126));
            assert!(
                pixel
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| a.to_bits().abs_diff(b.to_bits()) <= ulps),
                "format {format} pixel {i}: {pixel:?}, expected {expected:?}"
            );
        }
        p.send(1157, &[INVALID]);
        p.send(1192, &[0]);
    }
    // Three vertices of different colours: the first one drawn decides a
    // flat-shaded triangle, so an index buffer that starts at the last vertex
    // shows its colour, and of two instances the later one covers the
    // earlier, with its own element or, stepping every two, the first.
    let colours = [
        [0.25, 0.5, 0.75, 2.0],
        [0.5, 0.25, 1.0, 0.125],
        [1.0, 2.0, 4.0, 8.0],
    ];
    let mut data = vec![0xee; 64];
    for (vertex, colour) in colours.iter().enumerate() {
        data[vertex * 20 + 4..][..16].copy_from_slice(&floats32(colour));
    }
    g.dma(87, 64, 1, 1, Some(&data));
    g.define(88, 37, 16, 1, 24);
    let mut indices = words16(&[2, 0, 1]);
    indices.resize(16, 0);
    g.dma(88, 16, 1, 1, Some(&indices));
    p.send(1150, &[9, 1]);
    p.send(1158, &[0, 87, 20, 0]);
    p.send(1159, &[88, 89, 0]);
    for (class, rate, draw, expected) in [
        (0, 0, &[1153, 3, 0, 0][..], colours[2]),
        (1, 1, &[1154, 3, 2, 0, 0], colours[1]),
        (1, 2, &[1154, 3, 2, 0, 0], colours[0]),
    ] {
        p.send(1191, &[0, 0, 4, 122, class, rate, 0]);
        p.send(1157, &[0]);
        p.clear(RED);
        p.send(draw[0], &draw[1..]);
        for (i, pixel) in p.read().into_iter().enumerate() {
            assert_eq!(pixel, expected, "command {} pixel {i}", draw[0]);
        }
        p.send(1157, &[INVALID]);
        p.send(1192, &[0]);
    }
    p.send(1159, &[INVALID, 0, 0]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[1, 2]);
    p.draw();
    p.filled(GREEN);
}

/// CAP2's commands: a zeroed surface's update, staging copies that write their
/// destination back to its memory object, and frame-typed screen updates.
fn cap2(p: &Pipeline) {
    let g = p.guest;
    assert_eq!(g.get(17) >> 31, 1, "CAP2 is not advertised");
    // Intra-surface copies, DX2, DX3, frame types, the cursor memory object
    // and the CURSOR4 registers.
    assert_eq!(
        g.get(59),
        1 << 1 | 1 << 2 | 1 << 10 | 1 << 11 | 1 << 7 | 1 << 14
    );
    let (mob, page) = (p.mob + 20, p.page + 40);
    g.send(1093, &[mob, 3, page as u32, 4096]);
    g.send(1097, &[84, 64, 25, 1, 0, 0, W, H, 1]);
    g.send(1099, &[84, mob]);
    g.write(page * 4096, &[0xff; 16]);
    g.send(1256, &[84]);
    let updated = g.dma(84, W, H, 16, None);
    assert_eq!(updated[..16], [0xff; 16], "an update reads the backing");
    g.write(page * 4096, &[0; 16]);

    p.clear(GREEN);
    p.send(1282, &[84, p.target, 1]);
    let green = bytes(&floats(&GREEN));
    let written = g.read(page * 4096, (W * H * 16) as usize);
    assert!(written.chunks(16).all(|pixel| pixel == green));
    p.clear(RED);
    // A box of one pixel at (1, 1) from (0, 0), read back; other pixels stay.
    p.send(1283, &[84, 0, p.target, 0, 1, 1, 0, 1, 1, 1, 0, 0, 0, 1]);
    let row = u64::from(W) * 16;
    assert_eq!(g.read(page * 4096 + row + 16, 16), bytes(&floats(&RED)));
    assert_eq!(g.read(page * 4096, 16), green);
    // No write-back, and an unknown flag.
    g.write(page * 4096, &[0; 16]);
    p.send(
        1283,
        &[84, 0, p.target, 0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 1 << 8],
    );
    assert_eq!(g.read(page * 4096, 16), [0; 16]);
    assert_eq!(g.dma(84, W, H, 16, None)[..16], bytes(&floats(&RED))[..]);
    p.rejects(1282, &[84, p.target, 2]);

    let (table, screen) = (page + 1, 85);
    g.send(1091, &[4, table as u32, 4096, 0, 0]);
    g.send(1124, &[0, W, H, 0, 0, 1, 0]);
    g.send(1097, &[screen, 1 << 16 | 64, 2, 1, 0, 0, W, H, 1]);
    let pixels: Vec<u8> = [0x10, 0x20, 0x30, 0xff].repeat((W * H) as usize);
    g.dma(screen, W, H, 4, Some(&pixels));
    g.send(1126, &[0, screen, 0, 0]);
    g.send(1266, &[0, 0, 0, W, H, 1]);
    assert_eq!(g.screen(0).2[..3], [0x30, 0x20, 0x10]);
    // Without an image, an update blackens its rectangle on top of what the
    // GPU showed.
    g.send(1126, &[0, u32::MAX, 0, 0]);
    g.send(1266, &[0, 0, 0, 1, 1, 1]);
    assert_eq!(g.screen(0).2[..6], [0, 0, 0, 0x30, 0x20, 0x10]);
    // vmwgfx rounds a fractional plane source outward: its update may pass
    // the screen by a pixel, and the part on the screen shows.
    g.send(1266, &[0, 0, 0, W + 1, H + 1, 1]);
    assert!(g.screen(0).2.iter().all(|&byte| byte == 0));
    g.send(1278, &[0, 0, 0, W, H, 2, 0, 0]);
    g.send(1125, &[0]);
}

/// Binds blend state `id`, which replaces the target with the source scaled
/// by `factor`, and `color` as the blend color.
fn scaling(p: &Pipeline, id: u32, factor: u8, color: [f32; 4]) {
    let mut descriptor = [0u8; 100];
    descriptor[4..12].copy_from_slice(&[1, factor, ZERO, ADD, factor, ZERO, ADD, 15]);
    let mut state = vec![id];
    state.extend(
        descriptor
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w)),
    );
    p.send(1193, &state);
    let mut binding = vec![id];
    binding.extend(floats(&color));
    binding.push(INVALID);
    p.send(1162, &binding);
}

/// The blend color by its own wire number, also changed alone and with the
/// state redefined under its ID; a real second source by its own wire
/// number, and that factor refused for a shader with no second output.
fn blending(p: &Pipeline) {
    let color = [0.25, 0.5, 0.75, 1.0];
    p.clear(RED);
    scaling(p, 0, BLEND_FACTOR, color);
    p.draw();
    p.filled([0.0, 0.5, 0.0, 1.0]);
    let quarter = [0.25, 0.25, 0.25, 1.0];
    let mut binding = vec![0];
    binding.extend(floats(&quarter));
    binding.push(INVALID);
    p.send(1162, &binding);
    p.clear(RED);
    p.draw();
    p.filled([0.0, 0.25, 0.0, 1.0]);
    p.send(1194, &[0]);
    scaling(p, 0, ONE, quarter);
    p.clear(RED);
    p.draw();
    p.filled(GREEN);

    scaling(p, 1, SRC1_COLOR, color);
    p.clear(RED);
    p.rejects(1152, &[3, 0]);
    p.filled(RED);

    p.shader(4, 2, DUAL, 4);
    p.draw();
    p.filled([0.0, 0.25, 0.0, 1.0]);

    p.send(1162, &[INVALID, 0, 0, 0, 0, INVALID]);
    p.send(1150, &[1, 2]);
    p.send(1202, &[4]);
}

/// Occlusion counts, and an empty predicate skipping predicated work.
/// Logic operations combine an integer target with what is written to it,
/// within the channels' bits.
fn logic(p: &Pipeline) {
    const TARGET: u32 = 95;
    p.guest.define(TARGET, RGBA8_UINT, W, H, 64);
    p.send(1187, &[1, TARGET, RGBA8_UINT, 3, 0, 0, 1]);
    p.send(1161, &[INVALID, 1]);
    p.shader(5, 2, UINT_PIXEL, 5);
    // XOR and OR run again in the coverage check.
    for (id, op, expected) in [
        (21, 3, [0x0f, 0xcc, 0x55, 0xf0]),
        (22, 7, [0x3f, 0xee, 0x55, 0xfe]),
    ] {
        let mut descriptor = [0u8; 100];
        descriptor[4 + 7..4 + 10].copy_from_slice(&[15, 1, op]);
        let mut state = vec![id];
        state.extend(
            descriptor
                .as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w)),
        );
        p.send(1193, &state);
        p.send(1162, &[id, 0, 0, 0, 0, INVALID]);
        let mut clear = vec![1];
        clear.extend(floats(&[204.0, 85.0, 255.0, 1.0]));
        p.send(1176, &clear);
        p.draw();
        let pixels = p.guest.dma(TARGET, W, H, 4, None);
        assert_eq!(pixels[..4], expected, "logic operation {op}");
    }
    // Line antialiasing shapes lines only: D3D12 keeps it in every
    // rasterizer state, Godot's included, and its triangles still draw to an
    // integer target, which antialiased lines cannot.
    p.send(
        1197,
        &[2, 3 | 1 << 8, 0, 0, 0, 1 | 1 << 24, 1f32.to_bits(), 0],
    );
    p.send(1164, &[2]);
    let mut clear = vec![1];
    clear.extend(floats(&[204.0, 85.0, 255.0, 1.0]));
    p.send(1176, &clear);
    p.draw();
    let pixels = p.guest.dma(TARGET, W, H, 4, None);
    assert_eq!(pixels[..4], [0x3f, 0xee, 0x55, 0xfe], "antialiased lines");
    p.send(1164, &[0]);
    p.send(1162, &[INVALID, 0, 0, 0, 0, INVALID]);
    p.send(1161, &[INVALID, 0]);
    p.send(1150, &[1, 2]);
    p.send(1202, &[5]);
}

/// Direct2D's antialiasing: sixteen forced samples into a 16-bit integer
/// target, each primitive's coverage combined by XOR or OR. The diagonal's
/// two triangles split every pixel's samples between them, and a draw of
/// more primitives than one group of slots holds shades each primitive once
/// per pixel.
fn coverage(p: &Pipeline) {
    const TARGET: u32 = 97;
    const OR: u8 = 8;
    const XOR: u8 = 10;
    p.guest.define(TARGET, R16_UINT, W, H, 64);
    p.send(1187, &[2, TARGET, R16_UINT, 3, 0, 0, 1]);
    p.send(1161, &[INVALID, 2]);
    // Solid without culling, depth clipping, and sixteen forced samples.
    p.send(1288, &[1, 3 | 1 << 8, 0, 0, 0, 1, 1f32.to_bits(), 0, 16]);
    p.send(1164, &[1]);
    p.shader(12, 1, QUAD, 6);
    p.shader(13, 2, COVERAGE, 7);
    let blend = |op: u8| if op == OR { 23 } else { 24 };
    for op in [OR, XOR] {
        let mut descriptor = [0u8; 100];
        descriptor[4 + 7..4 + 10].copy_from_slice(&[15, 1, op]);
        let mut state = vec![blend(op)];
        state.extend(
            descriptor
                .as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w)),
        );
        p.send(1193, &state);
    }
    let masks = |op: u8, count: u32| {
        p.send(1162, &[blend(op), 0, 0, 0, 0, INVALID]);
        p.send(1176, &[2, 0, 0, 0, 0]);
        p.send(1152, &[count, 0]);
        p.guest
            .dma(TARGET, W, H, 2, None)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pixel| u16::from_le_bytes(*pixel))
            .collect::<Vec<_>>()
    };
    // Each sample of every pixel falls in exactly one of the two triangles.
    assert!(masks(XOR, 6).iter().all(|&mask| mask == 0xffff));
    let upper = masks(XOR, 3);
    assert_eq!((upper[0], upper[63]), (0xffff, 0), "{upper:x?}");
    assert!(
        upper.iter().any(|&mask| mask != 0 && mask != 0xffff),
        "no pixel is partly covered: {upper:x?}"
    );
    assert!(masks(XOR, 6 * 65).iter().all(|&mask| mask == 0xffff));
    assert!(masks(XOR, 6 * 64).iter().all(|&mask| mask == 0));
    assert!(masks(OR, 6 * 65).iter().all(|&mask| mask == 0xffff));
    p.send(1161, &[INVALID, 0]);
    p.send(1164, &[0]);
    p.send(1162, &[INVALID, 0, 0, 0, 0, INVALID]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[6, 2]);
    p.send(1202, &[12]);
    p.send(1202, &[13]);
}

/// Target-independent rasterization under additive blending: 8 and 16 forced
/// samples into a single-sample float target. Each primitive
/// shades a pixel once where it covers any sample, so the diagonal's pixels,
/// which both triangles cover in part, take both and every other pixel one.
/// The value is the sample count and the last sample's offset in the pixel, as
/// both an input and the rasterizer give it.
fn forced_blend(p: &Pipeline) {
    const TARGET: u32 = 98;
    /// The single-channel float surface, and the view's DX format.
    const R_S23E8: u32 = 34;
    const R32_FLOAT: u32 = 131;
    p.guest.define(TARGET, R_S23E8, W, H, 64);
    p.send(1187, &[3, TARGET, R32_FLOAT, 3, 0, 0, 1]);
    p.send(1161, &[INVALID, 3]);
    let vertex = QUAD
        .replace("dcl_temps", "dcl_output o1.x\n    dcl_temps")
        .replace("ret", "movc o1.x, r2.x, l(4.0), l(-4.0)\n    ret");
    p.shader(14, 1, &vertex, 6);
    let mut descriptor = [0u8; 100];
    descriptor[4..12].copy_from_slice(&[1, ONE, ONE, ADD, ONE, ONE, ADD, 15]);
    let mut state = vec![25];
    state.extend(
        descriptor
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w)),
    );
    p.send(1193, &state);
    p.send(1162, &[25, 0, 0, 0, 0, INVALID]);
    for (samples, offset) in [(8, 7.0), (16, -7.0)] {
        let pixel = format!(
            "
            ps_5_0
            dcl_input_ps linear noperspective v1.x
            dcl_output o0.xyzw
            dcl_temps 1
            sample_info r0.x, rasterizer.xxxx
            eval_sample_index r0.y, v1.xxxx, l({})
            mad r0.y, v1.x, l(-1.0), r0.y
            mad r0.y, r0.x, l(0.0625), r0.y
            sample_pos r0.x, rasterizer.xxxx, l({})
            add o0.xyzw, r0.xxxx, r0.yyyy
            ret
            ",
            samples - 1,
            samples - 1
        );
        p.shader(15, 2, &pixel, 7);
        p.send(
            1288,
            &[samples, 3 | 1 << 8, 0, 0, 0, 1, 1f32.to_bits(), 0, samples],
        );
        p.send(1164, &[samples]);
        p.send(1176, &[3, 0, 0, 0, 0]);
        p.send(1152, &[6, 0]);
        let pixels = p.guest.dma(TARGET, W, H, 4, None);
        let values = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| f32::from_le_bytes(*v));
        let once = (samples as f32 + 2.0 * offset) / 16.0;
        for (at, value) in values.enumerate() {
            let (x, y) = (at as u32 % W, at as u32 / W);
            let expected = if x + y == W - 1 { 2.0 * once } else { once };
            assert!(
                (value - expected).abs() < 1e-4,
                "{samples} samples at {x},{y}: {value}, expected {expected}"
            );
        }
        p.send(1164, &[0]);
        p.send(1198, &[samples]);
        p.send(1202, &[15]);
    }
    p.send(1161, &[INVALID, 0]);
    p.send(1162, &[INVALID, 0, 0, 0, 0, INVALID]);
    p.send(1194, &[25]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[6, 2]);
    p.send(1202, &[14]);
}

/// Occlusion counts, pipeline statistics and timestamps around a draw, and
/// an empty predicate skipping predicated work.
fn queries(p: &Pipeline) {
    query(p, 0, OCCLUSION, 0);
    p.send(1169, &[0]);
    corner(p);
    p.send(1170, &[0]);
    assert_eq!(result(p, 0), [SUCCEEDED, 16]);
    query(p, 1, PREDICATE, 16);
    p.send(1169, &[1]);
    p.send(1170, &[1]);
    assert_eq!(result(p, 16), [SUCCEEDED, 0]);
    p.viewport(0, 0, W, H);
    query(p, 2, PIPELINE_STATISTICS, 32);
    query(p, 3, TIMESTAMP, 128);
    query(p, 4, TIMESTAMP, 144);
    p.send(1170, &[3]);
    p.send(1169, &[2]);
    p.draw();
    p.send(1170, &[2]);
    p.send(1170, &[4]);
    let counted = p.result(32, 92);
    assert_eq!(words(&counted[..4]), [SUCCEEDED]);
    let counts: Vec<u64> = (counted[4..].chunks(8))
        .map(|count| u64::from_le_bytes(count.try_into().unwrap()))
        .collect();
    let [
        vertices,
        primitives,
        shaded,
        ..,
        pixels,
        hull,
        domain,
        compute,
    ] = counts[..]
    else {
        unreachable!()
    };
    assert_eq!(
        [vertices, primitives, hull, domain, compute],
        [3, 1, 0, 0, 0],
        "{counts:?}"
    );
    assert!(
        (1..=3).contains(&shaded) && pixels >= u64::from(W * H),
        "{counts:?}"
    );
    let stamp = |offset| {
        let result = p.result(offset, 12);
        assert_eq!(words(&result[..4]), [SUCCEEDED]);
        u64::from_le_bytes(result[4..].try_into().unwrap())
    };
    let (before, after) = (stamp(128), stamp(144));
    assert!(0 < before && before <= after, "{before} {after}");
    for qid in 2..5 {
        p.send(1166, &[qid]);
    }
    p.clear(BLUE);
    p.send(1172, &[1, 0]);
    p.clear(RED);
    p.draw();
    p.filled(BLUE);
    p.send(1172, &[INVALID, 0]);
    p.draw();
    p.filled(GREEN);
    // Double begins and idle ends reject.
    p.send(1169, &[0]);
    p.rejects(1169, &[0]);
    p.send(1170, &[0]);
    p.rejects(1170, &[0]);
    p.send(1166, &[0]);
    p.send(1166, &[1]);
}

/// A point on each of two streams: stream 0's captured into one buffer,
/// stream 1's captured into another and rasterized.
const STREAMS: &str = "
    gs_5_0
    dcl_input_siv v[3][0].xyzw, position
    dcl_inputprimitive triangle
    dcl_stream m0
    dcl_outputtopology pointlist
    dcl_output o1.xyzw
    dcl_stream m1
    dcl_outputtopology pointlist
    dcl_output_siv o0.xyzw, position
    dcl_output o1.xyzw
    dcl_output o2.xyzw
    dcl_maxout 2
    mov o1.xyzw, l(1.0, 2.0, 3.0, 4.0)
    emit_stream m0
    mov o0.xyzw, l(0, 0, 0.5, 1.0)
    mov o1.xyzw, l(0, 1.0, 0, 1.0)
    mov o2.xyzw, l(5.0, 6.0, 7.0, 8.0)
    emit_stream m1
    ret
";

/// A geometry shader captures two streams and rasterizes the second.
fn streams(p: &Pipeline) {
    let g = p.guest;
    let sids = [67, 68];
    for sid in sids {
        g.send(1097, &[sid, 0x2412_0010, 37, 1, 0, 0, 64, 1, 1]);
        g.dma(sid, 64, 1, 1, Some(&[0xcc; 64]));
    }
    let mut declaration = vec![2, 2, 0, 1, 15, 0, 1, 2, 15, 1];
    declaration.resize(2 + 64 * 4, 0);
    declaration.extend([16, 16, 0, 0, 1]);
    p.send(1204, &declaration);
    p.send(1206, &[2]);
    p.send(1173, &[0, sids[0], 0, 64, sids[1], 0, 64]);
    p.shader(27, 1, CARRIED, 2);
    p.shader(28, 3, STREAMS, 3);
    p.shader(29, 2, PASSED, 4);
    query(p, 2, 8, 32);
    query(p, 3, 9, 64);
    p.clear(RED);
    p.send(1169, &[2]);
    p.send(1169, &[3]);
    p.draw();
    p.send(1170, &[2]);
    p.send(1170, &[3]);
    for (offset, stream) in [(32, 0), (64, 1)] {
        let statistics = words(&p.result(offset, 20));
        assert_eq!(statistics, [SUCCEEDED, 1, 0, 1, 0], "stream {stream}");
    }
    for (sid, values) in sids
        .into_iter()
        .zip([[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]])
    {
        let mut expected = bytes(&floats(&values));
        expected.resize(64, 0xcc);
        assert_eq!(g.dma(sid, 64, 1, 1, None), expected, "surface {sid}");
    }
    let green = p.read().into_iter().filter(|&pixel| pixel == GREEN).count();
    assert_eq!(green, 1, "the rasterized point");
    p.send(1206, &[INVALID]);
    p.send(1173, &[0]);
    p.send(1205, &[2]);
    for qid in [2, 3] {
        p.send(1166, &[qid]);
    }
    p.send(1150, &[INVALID, 3]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[1, 2]);
    for sid in 27..30 {
        p.send(1202, &[sid]);
    }
    for sid in sids {
        g.send(1098, &[sid]);
    }
}

/// Three points of a VS output captured with rasterization off.
fn stream_output(p: &Pipeline) {
    let (g, sid) = (p.guest, 31);
    let table = p.mob + 13;
    g.send(1093, &[table, 3, p.page as u32 + 16, 8192]);
    g.send(1207, &[p.cid, table, 8, 0]);
    g.send(1097, &[sid, 0x2412_0010, 37, 1, 0, 0, 256, 1, 1]);
    g.dma(sid, 256, 1, 1, Some(&[0xcc; 256]));
    let mut declaration = vec![2, 1, 0, 1, 15, 0];
    declaration.resize(2 + 64 * 4, 0);
    declaration.extend([16, 0, 0, 0, INVALID]);
    p.send(1204, &declaration);
    p.send(1206, &[2]);
    p.send(1173, &[0, sid, 0, 256]);
    p.shader(4, 1, STREAMED, 4);
    p.send(1150, &[INVALID, 2]);
    p.send(1160, &[2]);
    query(p, 2, STREAM_STATISTICS, 32);
    p.send(1169, &[2]);
    p.draw();
    p.send(1170, &[2]);
    let statistics = words(&p.result(32, 20));
    assert_eq!(statistics, [SUCCEEDED, 3, 0, 3, 0], "written and needed");
    let mut expected = bytes(&floats(&[1.0, 2.0, 3.0, 4.0])).repeat(3);
    expected.resize(256, 0xcc);
    assert_eq!(g.dma(sid, 256, 1, 1, None), expected);
    // Offsets must keep vertices aligned.
    p.rejects(1173, &[0, sid, 2, 254]);
    p.send(1206, &[INVALID]);
    p.send(1173, &[0]);
    p.send(1205, &[2]);
    p.send(1166, &[2]);
    p.send(1160, &[1]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[1, 2]);
    p.draw();
    p.filled(GREEN);
}

/// A compute dispatch of two groups storing thread IDs and counting them.
fn compute(p: &Pipeline) {
    let g = p.guest;
    let mut initial = [SENTINEL; 18];
    initial[0] = 0;
    let table = p.mob + 14;
    g.send(1093, &[table, 3, p.page as u32 + 18, 4096]);
    g.send(1207, &[p.cid, table, 11, 0]);
    g.send(1267, &[32, 1 << 12, 34, 37, 1, 1, 0, 0, 0, 72, 1, 1, 0, 4]);
    g.dma(32, 72, 1, 1, Some(&bytes(&initial)));
    p.send(1245, &[0, 32, 0, 1, 0, 18, 0, 0, 0]);
    p.shader(5, 6, COUNTED, 6);
    p.send(1268, &[0, 0]);
    p.send(1253, &[2, 1, 1]);
    let mut expected = vec![16];
    expected.extend(0..16);
    expected.push(SENTINEL);
    assert_eq!(words(&g.dma(32, 72, 1, 1, None)), expected);
    // The same shader padded past the traditional bytecode limit, which a
    // bind takes from its own memory object and a restore must take back.
    let mut padded = sm4::assemble(COUNTED);
    let ret = padded.pop().unwrap();
    padded.resize(PADDED_BYTES as usize / 4 - 1, NOP);
    padded.push(ret);
    padded[1] = padded.len() as u32;
    let (mob, page) = (p.mob + 15, p.page + 64);
    g.send(1093, &[mob, 3, page as u32, PADDED_BYTES]);
    g.write(page * 4096, &bytes(&padded));
    p.send(1201, &[PADDED, 6, PADDED_BYTES]);
    g.send(1203, &[p.cid, PADDED, mob, 0]);
}

/// Indirect draws read their counts from a buffer, plain and indexed, and
/// count instance IDs from zero whatever instance they start at; an
/// indirect dispatch runs the groups its buffer names, and none where a
/// count is past D3D's limit.
fn indirect(p: &Pipeline) {
    let g = p.guest;
    g.send(1267, &[40, 0, 64, 37, 1, 1, 0, 0, 0, 64, 1, 1, 0, 0]);
    let arguments = [3, 1, 0, 5, 3, 1, 0, 0, 5, 2, 1, 1, 70000, 1, 1, 0];
    g.dma(40, 64, 1, 1, Some(&bytes(&arguments)));
    p.shader(27, 1, IDENTIFIED, 2);
    p.shader(28, 2, PASSED, 3);
    p.clear(RED);
    p.send(1252, &[40, 0]);
    p.filled(GREEN);
    g.define(41, 37, 16, 1, 24);
    let mut indices: Vec<u8> = [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
    indices.resize(16, 0);
    g.dma(41, 16, 1, 1, Some(&indices));
    p.send(1159, &[41, 89, 0]);
    p.clear(RED);
    p.send(1251, &[40, 16]);
    p.filled(GREEN);
    p.send(1159, &[INVALID, 0, 0]);
    p.send(1150, &[0, 1]);
    p.send(1150, &[1, 2]);
    for sid in 27..29 {
        p.send(1202, &[sid]);
    }
    let mut initial = [SENTINEL; 18];
    initial[0] = 0;
    let mut expected = vec![16];
    expected.extend(0..16);
    expected.push(SENTINEL);
    // The buffer keeps the last result across the save.
    for (offset, ran) in [(48, false), (36, true)] {
        g.dma(32, 72, 1, 1, Some(&bytes(&initial)));
        p.send(1254, &[40, offset]);
        let stored = words(&g.dma(32, 72, 1, 1, None));
        if ran {
            assert_eq!(stored, expected);
        } else {
            assert_eq!(stored, initial);
        }
    }
}

/// Typed UAVs in a compute shader: an RGBA8 texture and an RGBA8 buffer
/// store through their views' format, the buffer's last thread past its
/// view and dropped, and the last face of an R32_UINT cube sums a texel it
/// loads into another with atomics.
const TYPED: &str = "
    cs_5_0
    dcl_globalflags refactoringAllowed
    dcl_uav_typed_texture2d (float,float,float,float) u0
    dcl_uav_typed_texture2d (uint,uint,uint,uint) u1
    dcl_uav_typed_buffer (float,float,float,float) u2
    dcl_input vThreadID.xy
    dcl_temps 2
    dcl_thread_group 4, 4, 1
    utof r0.xy, vThreadID.xyxx
    mul r0.xy, r0.xyxx, l(0.2, 0.4, 0, 0)
    mov r0.zw, l(0, 0, 0.6, 1.0)
    store_uav_typed u0.xyzw, vThreadID.xyyy, r0.xyzw
    ld_uav_typed r1.x, l(1, 0, 0, 0), u1.xxxx
    atomic_iadd u1, l(0, 0, 0, 0), r1.x
    imad r1.x, vThreadID.y, l(4), vThreadID.x
    store_uav_typed u2.xyzw, r1.xxxx, l(0.2, 0.4, 0.6, 1.0)
    ret
";

fn typed_uavs(p: &Pipeline) {
    let g = p.guest;
    // Bound as UAVs: RGBA8 4x4, an R32_UINT cube of 2x2 and a 64-byte buffer.
    for (sid, cube, format, width, height) in
        [(60, 0, 68, 4, 4), (61, 1, 77, 2, 2), (62, 0, 37, 64, 1)]
    {
        g.send(
            1267,
            &[
                sid,
                cube,
                2,
                format,
                1,
                1,
                0,
                0,
                0,
                width,
                height,
                1,
                6 * cube,
                0,
            ],
        );
    }
    g.dma_image(61, [5, 0, 0], 2, 2, 4, Some(&bytes(&[0, 5, 6, 7])));
    g.dma(62, 64, 1, 1, Some(&[0xa5; 64]));
    p.send(1245, &[1, 60, 68, 3, 0, 0, 1, 0, 0]);
    p.send(1245, &[2, 61, 77, 3, 0, 5, 1, 0, 0]);
    p.send(1245, &[3, 62, 68, 1, 0, 15, 0, 0, 0]);
    p.send(1268, &[0, 1, 2, 3]);
    p.shader(29, 6, TYPED, 2);
    p.send(1253, &[1, 1, 1]);
    let texels = g.dma(60, 4, 4, 4, None);
    for (i, texel) in texels.chunks(4).enumerate() {
        let (x, y) = (i as u8 % 4, i as u8 / 4);
        let green = [0, 102, 204, 255][usize::from(y)];
        assert_eq!(texel, [51 * x, green, 153, 255], "texel {i}");
    }
    let face = g.dma_image(61, [5, 0, 0], 2, 2, 4, None);
    assert_eq!(words(&face), [80, 5, 6, 7], "atomics");
    let mut expected = [51, 102, 153, 255].repeat(15);
    expected.extend([0xa5; 4]);
    assert_eq!(g.dma(62, 64, 1, 1, None), expected, "buffer");
    p.send(1202, &[29]);
    p.send(1150, &[5, 6]);
    p.send(1268, &[0, 0]);
}

/// A compute shader stores each thread's number plus one at its slice of
/// a UAV of a volume's slices 1 and 2, which the volume's slices 0 and 3
/// lie outside of.
const SLICES: &str = "
    cs_5_0
    dcl_globalflags refactoringAllowed
    dcl_uav_typed_texture3d (uint,uint,uint,uint) u0
    dcl_input vThreadID.xyz
    dcl_temps 1
    dcl_thread_group 1, 1, 2
    iadd r0.x, vThreadID.z, l(1)
    store_uav_typed u0.xyzw, vThreadID.xyzz, r0.xxxx
    ret
";

fn volume_uav(p: &Pipeline) {
    let g = p.guest;
    g.send(1267, &[93, 0, 2, 77, 1, 1, 0, 0, 0, 1, 1, 4, 0, 0]);
    for z in 0..4 {
        g.dma_image(93, [0, 0, z], 1, 1, 4, Some(&[0xa5; 4]));
    }
    p.send(1245, &[4, 93, 77, 4, 0, 1, 2, 0, 0]);
    p.send(1268, &[0, 4]);
    p.shader(30, 6, SLICES, 2);
    p.send(1253, &[1, 1, 1]);
    let slices: Vec<_> = (0..4)
        .map(|z| g.dma_image(93, [0, 0, z], 1, 1, 4, None))
        .collect();
    let expected = [vec![0xa5; 4], bytes(&[1]), bytes(&[2]), vec![0xa5; 4]];
    assert_eq!(slices, expected, "volume slices");
    p.send(1202, &[30]);
    p.send(1150, &[5, 6]);
    p.send(1268, &[0, 0]);
    p.send(1246, &[4]);
    g.send(1098, &[93]);
}

/// GenerateMips through an sRGB view of an RGBA8 texture averages linear
/// values: black and white make 188, not 128, in colour, and alpha 128.
fn generated(p: &Pipeline) {
    let g = p.guest;
    g.send(1267, &[63, 0, 0, 68, 2, 1, 0, 0, 0, 2, 2, 1, 0, 0]);
    let texels = [[0; 4], [255; 4], [0; 4], [255; 4]].concat();
    g.dma(63, 2, 2, 4, Some(&texels));
    p.send(1185, &[8, 63, 69, 3, 0, 0, 2, 1]);
    p.send(1181, &[8]);
    let level = g.dma_level(63, 1, 1, 1, 4, None);
    assert!(level[..3].iter().all(|c| c.abs_diff(188) <= 1), "{level:?}");
    assert!(level[3].abs_diff(128) <= 1, "{level:?}");
    p.send(1186, &[8]);
}

/// A copy between four-sample surfaces keeps their samples, whose resolve
/// finds the clear.
fn multisample_copy(p: &Pipeline) {
    let g = p.guest;
    for (sid, samples) in [(64, 4), (65, 4), (66, 1)] {
        g.send(1267, &[sid, 0, 0, 68, 1, samples, 0, 0, 0, 2, 2, 1, 0, 0]);
    }
    p.send(1187, &[4, 64, 68, 3, 0, 0, 1]);
    let mut clear = vec![4];
    clear.extend(floats(&[0.2, 0.4, 0.6, 1.0]));
    p.send(1176, &clear);
    p.send(1179, &[65, 64]);
    p.send(1240, &[66, 0, 65, 0, 68]);
    assert_eq!(g.dma(66, 2, 2, 4, None), [51, 102, 153, 255].repeat(4));
    p.send(1188, &[4]);
    // The shader sees four samples in the copy and one in its target.
    let query = "ps_4_1
        dcl_resource_texture2dms (float,float,float,float) t0
        dcl_output o0.xyzw
        sample_pos o0.xy, t0.xyzw, l(1)
        sample_info o0.z, t0.xxxx
        sample_info o0.w, rasterizer.xxxx
        ret";
    p.send(1185, &[8, 65, 68, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 2, 8]);
    p.shader(31, 2, query, 7);
    p.draw();
    p.filled([6. / 16., -2. / 16., 4., 1.]);
    p.send(1150, &[1, 2]);
    p.send(1202, &[31]);
    p.send(1149, &[0, 2, INVALID]);
    p.send(1186, &[8]);
    for sid in 64..67 {
        g.send(1098, &[sid]);
    }
}

/// Multisample surfaces' samples, uploaded and read back bit for bit, which
/// the save then carries: a color surface's texels, and a depth surface's
/// words with distinct depths and stencils.
fn multisample_state(g: &Guest) -> [(u32, Vec<u8>); 2] {
    let color: Vec<u8> = (0..64).collect();
    // A shader writes a multisample depth as a float, which reaches the same
    // 24-bit depth whether an implementation scales by 2^24 or 2^24 - 1
    // only below a quarter.
    let words: Vec<u32> = (0..16).map(|i| i << 18 | (0x5a ^ (i * 13)) << 24).collect();
    let held = [(69, 68, color), (70, 80, bytes(&words))];
    for (sid, format, data) in &held {
        g.send(1267, &[*sid, 0, 0, *format, 1, 4, 0, 0, 0, 2, 2, 1, 0, 0]);
        g.dma(*sid, 2, 2, 16, Some(data));
        assert_eq!(
            &g.dma(*sid, 2, 2, 16, None),
            data,
            "surface {sid}'s samples"
        );
    }
    held.map(|(sid, _, data)| (sid, data))
}

fn green_pipeline(guest: &Guest) -> Pipeline<'_> {
    for kind in [0, 2, 3, 5] {
        guest.send(1091, &[kind, 0x140 + kind, 4096, 0, 0]);
    }
    guest.send(1091, &[1, 0x150, 65536, 0, 3]);
    let p = Pipeline::new(guest, 0, 40, 0x500, 80);
    p.setup(GREEN);
    p
}

/// VMware SVGA II with guest-backed objects, as a PC board gives Linux: it
/// offers them and DX, draws through command buffers its ports submit, and
/// shows a cursor a memory object holds.
#[test]
#[ignore = "needs a backend: make check"]
fn svga2_objects() {
    let guest = Guest::new(Options {
        svga3: false,
        objects: true,
        ..options()
    });
    guest.configure();
    let capabilities = guest.get(17);
    assert_ne!(capabilities & 1 << 27, 0, "guest-backed objects");
    assert_ne!(capabilities & 1 << 28, 0, "DX");
    let p = green_pipeline(&guest);
    p.draw();
    p.filled(GREEN);
    // A cursor in a memory object, an alpha header and its pixels, placed
    // by the CURSOR4 registers on SUBMIT.
    let pixels = [0xff00_00ff, 0x8000_ff00, 0x40ff_0000, 0];
    let mut cursor = vec![1, 1, 0, 2, 2, 0, 0, 16];
    cursor.extend(pixels);
    guest.write(0x510 * 4096, &bytes(&cursor));
    guest.send(1093, &[53, 3, 0x510, 4096]);
    guest.reg(65, 53);
    for (register, value) in [(70, 1), (71, 5), (72, 6), (73, u32::MAX), (74, 1)] {
        guest.reg(register, value);
    }
    assert_eq!(
        guest.cursor(),
        (Some(([2, 2, 1, 0], pixels.to_vec())), Some((5, 6, true)))
    );
}

#[test]
#[ignore = "needs a backend: make check"]
fn pipeline() {
    let guest = Guest::new(options());
    guest.configure();
    assert_ne!(guest.cap(95), 0, "DX is not advertised");
    let p = green_pipeline(&guest);
    p.draw();
    p.filled(GREEN);
    // Drawn straight, with no geometry shader to pass it on, a vertex
    // shader's viewport index is refused, and the pipeline keeps drawing; a
    // layer index reaches the rasterizer, layer 1 of a single layer drawing
    // layer 0 as D3D does with an index out of range. Negative distances
    // at all three vertices leave the clear color untouched.
    for (semantic, value, drawn) in [
        ("viewport_array_index", "1", RED),
        ("rendertarget_array_index", "1", GREEN),
        ("clip_distance", "-1.0", RED),
        ("cull_distance", "-1.0", RED),
    ] {
        let source = VIEWPORT_VERTEX
            .replace("viewport_array_index", semantic)
            .replace("mov o1.x, l(1)", &format!("mov o1.x, l({value})"));
        p.shader(16, 1, &source, 7);
        p.clear(RED);
        if semantic == "viewport_array_index" {
            guest.rejects(1152, &[3, 0], Some(p.cid));
        } else {
            p.draw();
        }
        p.filled(drawn);
        p.send(1150, &[0, 1]);
        p.draw();
        p.filled(GREEN);
        p.send(1202, &[16]);
    }
    layered(&p);
    buffer_target(&p);
    fan(&p);
    blending(&p);
    logic(&p);
    resources(&p);
    cap2(&p);
    queries(&p);
    stream_output(&p);
    // SM5 waits for the native extension; the rejection leaves the
    // pipeline drawing.
    let offset = p.define_shader(6, 2, &sm4::assemble(COUNTBITS), 5);
    guest.rejects(1203, &[p.cid, 6, p.shaders(), offset], None);
    p.draw();
    p.filled(GREEN);
    p.send(1202, &[6]);

    let extension = Extension::negotiate(&guest);
    p.shader(6, 2, COUNTBITS, 5);
    p.clear(RED);
    p.draw();
    p.filled(GREEN);
    coverage(&p);
    forced_blend(&p);
    p.draw();
    p.filled(GREEN);
    kept(&p);
    batched(&p);
    compared(&p);
    returns(&p);
    geometry(&p);
    viewports(&p);
    streams(&p);
    tessellation(&p);
    vertices(&p);
    compute(&p);
    multisample_copy(&p);
    indirect(&p);
    typed_uavs(&p);
    volume_uav(&p);
    generated(&p);
    let samples = multisample_state(&guest);
    // Leave an occlusion query counting across the save.
    p.send(1150, &[1, 2]);
    query(&p, 3, OCCLUSION, 64);
    p.send(1169, &[3]);
    corner(&p);
    drop(extension);
    let state = guest.save();

    let guest = Guest::restore(&state, options());
    let _extension = Extension::resume(&guest);
    let p = Pipeline::new(&guest, 0, 40, 0x500, 80);
    p.filled(GREEN);
    for (sid, data) in samples {
        assert_eq!(
            guest.dma(sid, 2, 2, 16, None),
            data,
            "surface {sid} after restore"
        );
    }
    p.draw();
    p.send(1170, &[3]);
    assert_eq!(
        result(&p, 64),
        [SUCCEEDED, 32],
        "the active query lost its count"
    );
    let mut expected = vec![16];
    expected.extend(0..16);
    expected.push(SENTINEL);
    assert_eq!(words(&guest.dma(32, 72, 1, 1, None)), expected);
    p.send(1253, &[2, 1, 1]);
    assert_eq!(
        words(&guest.dma(32, 72, 1, 1, None))[0],
        32,
        "compute stopped after restore"
    );
    p.send(1150, &[PADDED, 6]);
    p.send(1253, &[2, 1, 1]);
    assert_eq!(
        words(&guest.dma(32, 72, 1, 1, None))[0],
        48,
        "the padded shader did not come back"
    );
}

fn compute_pipeline(guest: &Guest) -> (Pipeline<'_>, Extension<'_>) {
    guest.configure();
    let p = green_pipeline(guest);
    let extension = Extension::negotiate(guest);

    let table = p.mob + 14;
    guest.send(1093, &[table, 3, p.page as u32 + 18, 4096]);
    guest.send(1207, &[p.cid, table, 11, 0]);
    guest.send(
        1267,
        &[33, 1 << 12, 34, 37, 1, 1, 0, 0, 0, 1024, 1, 1, 0, 32],
    );
    guest.dma(33, 1024, 1, 1, Some(&bytes(&[SENTINEL; 256])));
    p.send(1245, &[0, 33, 0, 1, 0, 32, 0, 0, 0]);
    p.send(1268, &[0, 0]);
    (p, extension)
}

/// Wave operations in a compute and a pixel shader against one 32-lane group.
#[test]
#[ignore = "needs a backend: make check"]
fn waves() {
    let guest = Guest::new(options());
    let (p, _extension) = compute_pipeline(&guest);
    p.shader(5, 6, WAVES, 6);
    p.send(1253, &[1, 1, 1]);
    let stored = words(&guest.dma(33, 1024, 1, 1, None));
    for (t, lane) in stored.chunks(8).enumerate() {
        let t = t as u32;
        let odd = t & 1 == 1;
        assert_eq!(
            lane,
            [
                t,
                496,
                31 - t,
                t,
                0x1f,
                t ^ 1,
                if odd { t } else { 0 },
                if odd { 16 } else { 0 },
            ],
            "lane {t}"
        );
    }

    p.shader(6, 2, WAVE_PIXEL, 5);
    p.clear(RED);
    p.draw();
    p.filled(GREEN);
    p.shader(14, 1, HALF_VERTEX, 2);
    p.shader(15, 2, FIRST_LOOP_PIXEL, 3);
    p.clear(RED);
    p.draw();
    for (n, pixel) in p.read().into_iter().enumerate() {
        let (x, y) = (n as u32 % W, n as u32 / W);
        if x + y < W - 1 {
            assert_eq!(pixel, GREEN, "pixel {x}, {y}");
        } else if x + y > W - 1 {
            assert_eq!(pixel, RED, "pixel {x}, {y}");
        }
    }
    for (sid, stage, source) in [(7, 1, QUAD_VERTEX), (8, 6, WAVE_UNKNOWN)] {
        let offset = p.define_shader(sid, stage, &sm4::assemble(source), 7);
        guest.rejects(1203, &[p.cid, sid, p.shaders(), offset], None);
    }
}

/// Derivatives use four lanes regardless of the size of a wave.
#[test]
#[ignore = "needs a backend: make check"]
fn compute_derivatives() {
    let guest = Guest::new(options());
    let (p, _extension) = compute_pipeline(&guest);
    p.shader(9, 6, SQUARE_QUADS, 6);
    p.send(1253, &[1, 1, 1]);
    p.shader(10, 6, ROW_QUADS, 6);
    p.send(1253, &[1, 1, 1]);
    let stored = words(&guest.dma(33, 1024, 1, 1, None));
    for (t, lane) in stored.chunks(8).enumerate().take(16) {
        let t = t as u32;
        let (x, y) = (t % 4, t / 4);
        assert_eq!(
            lane[..4],
            [2.0f32.to_bits(), 10.0f32.to_bits(), t, y << 8 | x],
            "square quad thread {t}"
        );
        if t < 8 {
            assert_eq!(
                lane[4..6],
                [3.0f32.to_bits(), 6.0f32.to_bits()],
                "row quad thread {t}"
            );
        }
    }

    // Sampling in compute: the unclamped level of detail is 1.
    guest.define(86, 88, W, H, 64);
    guest.dma(86, W, H, 2, Some(&[0x40; (W * H * 2) as usize]));
    p.send(1185, &[5, 86, 88, 3, 0, 0, 1, 1]);
    p.send(1149, &[0, 6, 5]);
    let clamp = 3 | 3 << 8 | 3 << 16;
    let state = [
        0,
        0x15,
        clamp,
        0,
        1 | 4 << 8,
        0,
        0,
        0,
        0,
        0,
        f32::MAX.to_bits(),
    ];
    p.send(1199, &state);
    p.send(1151, &[0, 6, 0]);
    p.shader(12, 6, COMPUTE_SAMPLING, 6);
    p.send(1253, &[1, 1, 1]);
    let stored = words(&guest.dma(33, 1024, 1, 1, None));
    for (t, lane) in stored.chunks(8).enumerate().take(16) {
        assert_eq!(lane[1], 1.0f32.to_bits(), "compute sampling thread {t}");
    }

    // A literal table reads by row.
    p.shader(13, 6, LOOKUP, 6);
    p.send(1253, &[1, 1, 1]);
    let stored = words(&guest.dma(33, 1024, 1, 1, None));
    let rows = [[10, 11], [20, 21], [30, 31], [40, 41]];
    for (t, lane) in stored.chunks(8).enumerate().take(4) {
        assert_eq!(lane[6..], rows[t], "table row {t}");
    }

    let offset = p.define_shader(11, 6, &sm4::assemble(NO_QUADS), 7);
    guest.rejects(1203, &[p.cid, 11, p.shaders(), offset], None);
}
