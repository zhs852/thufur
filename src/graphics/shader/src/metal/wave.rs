use crate::bytecode::Opcode;

pub(super) fn expression(op: Opcode, a: [&str; 4]) -> Option<String> {
    over(op, a, None)
}

/// A wave operation over the lanes where `part` holds, every lane of the SIMD
/// group running it: the others give each operation's identity.
pub(super) fn masked(op: Opcode, a: [&str; 4], part: &str) -> Option<String> {
    over(op, a, Some(part))
}

fn over(op: Opcode, a: [&str; 4], part: Option<&str>) -> Option<String> {
    use Opcode::*;
    let [x, y, ..] = a;
    let u = format!("as_type<uint4>({x})");
    let i = format!("as_type<int4>({x})");
    let bits = |v: String| format!("as_type<float4>({v})");
    let truth = |v: String| bits(format!("select(uint4(0u), uint4(0xffffffffu), {v})"));
    let each = |all: bool, b: String| {
        let vote = |c: char| match (part, all) {
            (None, false) => format!("simd_any(({b}).{c})"),
            (None, true) => format!("simd_all(({b}).{c})"),
            (Some(part), false) => format!("simd_any({part} && ({b}).{c})"),
            (Some(part), true) => format!("simd_all(!{part} || ({b}).{c})"),
        };
        truth(format!(
            "bool4({}, {}, {}, {})",
            vote('x'),
            vote('y'),
            vote('z'),
            vote('w')
        ))
    };
    let keep = |value: &str, identity: &str| match part {
        None => value.to_owned(),
        Some(part) => format!("select({identity}, {value}, bool4({part}))"),
    };
    let first = |value: &str| match part {
        None => format!("simd_broadcast_first({value})"),
        Some(part) => format!(
            "simd_shuffle({value}, ushort(ctz(uint(uint64_t(simd_vote::vote_t(simd_ballot({part}))))) & 31u))"
        ),
    };
    let held = |condition: String| match part {
        None => condition,
        Some(part) => format!("{part} && {condition}"),
    };
    let lane = format!("ushort(as_type<uint4>({y}).x & 31u)");
    Some(match op {
        WaveIsFirst => match part {
            None => truth("bool4(simd_is_first())".into()),
            Some(part) => truth(format!(
                "bool4({part} && simd_prefix_exclusive_sum({part} ? 1u : 0u) == 0u)"
            )),
        },
        WaveLaneIndex => bits("uint4(thufur_wave_lane())".into()),
        WaveAnyTrue => each(false, format!("{u} != uint4(0u)")),
        WaveAllTrue => each(true, format!("{u} != uint4(0u)")),
        WaveAllEqual => each(true, format!("{u} == {}", first(&u))),
        WaveAllEqualFloat => each(true, format!("{x} == {}", first(x))),
        WaveBallot => bits(format!(
            "uint4(uint(uint64_t(simd_vote::vote_t(simd_ballot({})))), 0u, 0u, 0u)",
            held(format!("{u}.x != 0u"))
        )),
        WaveReadFirst => first(x),
        WaveReadLane => format!("simd_shuffle({x}, {lane})"),
        WaveSumFloat => format!("simd_sum({})", keep(x, "float4(0.0f)")),
        WaveSum => bits(format!("simd_sum({})", keep(&u, "uint4(0u)"))),
        WaveProductFloat => format!("simd_product({})", keep(x, "float4(1.0f)")),
        WaveProduct => bits(format!("simd_product({})", keep(&u, "uint4(1u)"))),
        WaveMinFloat => format!("simd_min({})", keep(x, "float4(INFINITY)")),
        WaveIMin => bits(format!("simd_min({})", keep(&i, "int4(0x7fffffff)"))),
        WaveUMin => bits(format!("simd_min({})", keep(&u, "uint4(0xffffffffu)"))),
        WaveMaxFloat => format!("simd_max({})", keep(x, "float4(-INFINITY)")),
        WaveIMax => bits(format!("simd_max({})", keep(&i, "int4(-2147483647 - 1)"))),
        WaveUMax => bits(format!("simd_max({})", keep(&u, "uint4(0u)"))),
        WaveAnd => bits(format!("simd_and({})", keep(&u, "uint4(0xffffffffu)"))),
        WaveOr => bits(format!("simd_or({})", keep(&u, "uint4(0u)"))),
        WaveXor => bits(format!("simd_xor({})", keep(&u, "uint4(0u)"))),
        WavePrefixSumFloat => {
            format!("simd_prefix_exclusive_sum({})", keep(x, "float4(0.0f)"))
        }
        WavePrefixSum => bits(format!(
            "simd_prefix_exclusive_sum({})",
            keep(&u, "uint4(0u)")
        )),
        WavePrefixProductFloat => {
            format!("simd_prefix_exclusive_product({})", keep(x, "float4(1.0f)"))
        }
        WavePrefixProduct => bits(format!(
            "simd_prefix_exclusive_product({})",
            keep(&u, "uint4(1u)")
        )),
        WavePrefixCount => bits(format!(
            "simd_prefix_exclusive_sum({})",
            keep(
                &format!("select(uint4(0u), uint4(1u), {u} != uint4(0u))"),
                "uint4(0u)"
            )
        )),
        QuadReadLane => format!("quad_shuffle({x}, ushort(as_type<uint4>({y}).x & 3u))"),
        QuadSwapX => format!("quad_shuffle_xor({x}, ushort(1))"),
        QuadSwapY => format!("quad_shuffle_xor({x}, ushort(2))"),
        QuadSwapDiagonal => format!("quad_shuffle_xor({x}, ushort(3))"),
        _ => return None,
    })
}

/// What a wave operation gives a lane that takes no part in its wave, a
/// helper or one that discarded: the lane alone, at index 0. D3D leaves such
/// results undefined; alone, a loop that waits until the lane reads its own
/// value first ends at once, with no SIMD operation among such lanes.
pub(super) fn alone(op: Opcode, a: [&str; 4]) -> Option<String> {
    use Opcode::*;
    let x = a[0];
    let u = format!("as_type<uint4>({x})");
    let bits = |v: &str| format!("as_type<float4>({v})");
    let truth = |v: String| bits(&format!("select(uint4(0u), uint4(0xffffffffu), {v})"));
    Some(match op {
        WaveIsFirst | WaveAllEqual | WaveAllEqualFloat => bits("uint4(0xffffffffu)"),
        WaveLaneIndex | WavePrefixSum | WavePrefixCount => bits("uint4(0u)"),
        WaveAnyTrue | WaveAllTrue => truth(format!("{u} != uint4(0u)")),
        WaveBallot => bits(&format!("uint4({u}.x != 0u ? 1u : 0u, 0u, 0u, 0u)")),
        WaveReadFirst | WaveReadLane | WaveSumFloat | WaveSum | WaveProductFloat | WaveProduct
        | WaveMinFloat | WaveIMin | WaveUMin | WaveMaxFloat | WaveIMax | WaveUMax | WaveAnd
        | WaveOr | WaveXor => x.to_string(),
        WavePrefixSumFloat => "float4(0.0f)".into(),
        WavePrefixProductFloat => "float4(1.0f)".into(),
        WavePrefixProduct => bits("uint4(1u)"),
        _ => return None,
    })
}

/// A lane's index in its SIMD group: its place among the active lanes. Vertex
/// functions have no `thread_index_in_simdgroup`, so every stage counts.
pub(super) const LANE_HELPER: &str = "uint thufur_wave_lane() {\nuint active = uint(uint64_t(simd_vote::vote_t(simd_ballot(true))));\nfor (uint n = simd_prefix_exclusive_sum(1u); n > 0u; n--) active &= active - 1u;\nreturn ctz(active);\n}\n";
