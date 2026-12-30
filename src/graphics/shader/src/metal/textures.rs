use crate::bytecode::*;
use crate::program::Program;
use std::fmt::Write;

pub(super) fn load_only(p: &Program, sampler: u8) -> bool {
    p.dx.as_ref()
        .and_then(|bindings| bindings.resources.get(sampler as usize))
        .is_some_and(|resource| resource.samplers == 0)
}

pub(super) fn scalar(p: &Program, sampler: u8) -> &'static str {
    if p.dx
        .as_ref()
        .and_then(|b| b.resources.get(sampler as usize))
        .is_some_and(|r| r.access & crate::dx::RESOURCE_ATOMIC != 0)
    {
        "uint"
    } else {
        ["float", "uint", "int"][p.sampler_returns[sampler as usize] as usize]
    }
}

pub(super) fn texture_type(p: &Program, sampler: u8) -> String {
    typed_texture(p, sampler, scalar(p, sampler))
}

pub(super) fn integer_type(p: &Program, sampler: u8) -> String {
    typed_texture(p, sampler, "uint")
}

fn typed_texture(p: &Program, sampler: u8, scalar: &str) -> String {
    let (kind, access) = match p.sampler_types[sampler as usize] {
        3 | 5 | TEXTURE_CUBE_ARRAY => ("2d_array", ""),
        4 => ("3d", ""),
        TEXTURE_2D_MS => ("2d_ms", ", access::read"),
        TEXTURE_2D_MS_ARRAY => ("2d_ms_array", ", access::read"),
        _ => ("2d", ""),
    };
    let access = if let Some(resource) =
        p.dx.as_ref()
            .and_then(|b| b.resources.get(sampler as usize))
        && resource.access & crate::dx::RESOURCE_WRITE != 0
    {
        if resource.access & crate::dx::RESOURCE_READ != 0 {
            ", access::read_write"
        } else {
            ", access::write"
        }
    } else {
        access
    };
    let coherence = if p
        .dx
        .as_ref()
        .and_then(|b| b.resources.get(sampler as usize))
        .is_some_and(|r| r.access & crate::dx::RESOURCE_COHERENT != 0)
    {
        ", memory_coherence_device"
    } else {
        ""
    };
    format!("texture{kind}<{scalar}{access}{coherence}>")
}

pub(super) fn loads(p: &Program, text: &mut String) {
    for prototype in super::indexing::prototypes(p) {
        if p.dx.is_none() {
            continue;
        }
        let sampler = prototype.id;
        let scalar = prototype.scalar;
        let texture = &prototype.texture;
        let kind = prototype.kind;
        let multisampled = matches!(kind, TEXTURE_2D_MS | TEXTURE_2D_MS_ARRAY);
        let (bounds, read) = match kind {
            4 => (" && q.z < t.get_depth(q.w)", "t.read(q.xyz, q.w)"),
            3 | 5 => (" && q.z < t.get_array_size()", "t.read(q.xy, q.z, q.w)"),
            _ => ("", "t.read(q.xy, q.w)"),
        };
        let result = if scalar == "float" {
            "value"
        } else {
            "as_type<float4>(value)"
        };
        // Bound OOB loads keep missing-channel defaults, including integer bits.
        let coordinate = if prototype.buffer {
            format!(
                "if (q.x >= elements || q.x >= t.get_width() * t.get_height()) return {result};\nq = uint4(q.x % t.get_width(), q.x / t.get_width(), 0u, 0u);\n"
            )
        } else {
            String::new()
        };
        if p.code
            .iter()
            .any(|i| matches!(i.op, Opcode::TexLoad | Opcode::BufferLoad) && prototype.uses(p, *i))
        {
            writeln!(text, "float4 thufur_load{sampler}({texture} t, uint4 q, bool bound, bool alphaOne, uint elements) {{\nif (!bound) return float4(0.0f);\n{scalar}4 value = {scalar}4(0, 0, 0, alphaOne ? 1 : 0);\n{coordinate}if (q.w < t.get_num_mip_levels() && q.x < t.get_width(q.w) && q.y < t.get_height(q.w){bounds}) value = {read};\nreturn {result};\n}}").unwrap();
        }
        if p.code
            .iter()
            .any(|i| i.op == Opcode::TexLoadMs && prototype.uses(p, *i))
        {
            let (bounds, read) = if kind == TEXTURE_2D_MS_ARRAY {
                (" && q.z < t.get_array_size()", "t.read(q.xy, q.z, sample)")
            } else {
                ("", "t.read(q.xy, sample)")
            };
            writeln!(text, "float4 thufur_load_ms{sampler}({texture} t, uint3 q, uint sample, bool bound, bool alphaOne) {{\nif (!bound) return float4(0.0f);\n{scalar}4 value = {scalar}4(0, 0, 0, alphaOne ? 1 : 0);\nif (q.x < t.get_width() && q.y < t.get_height() && sample < t.get_num_samples(){bounds}) value = {read};\nreturn {result};\n}}").unwrap();
        }
        if !p
            .code
            .iter()
            .any(|i| i.op == Opcode::TexInfo && prototype.uses(p, *i))
        {
            continue;
        }
        // RESINFO: sizes at a level, zero when unbound or out of range;
        // mode 1 returns reciprocal sizes (INF for zero), mode 2 integers.
        let one_dimensional = prototype.one_dimensional;
        let (size, reciprocal) = match (kind, one_dimensional) {
            (TEXTURE_2D_MS, _) => ("t.get_width(), t.get_height(), 0u", "xy"),
            (TEXTURE_2D_MS_ARRAY, _) => ("t.get_width(), t.get_height(), t.get_array_size()", "xy"),
            (2, true) => ("t.get_width(level), 0u, 0u", "x"),
            (5, true) => ("t.get_width(level), t.get_array_size(), 0u", "x"),
            (5, false) => (
                "t.get_width(level), t.get_height(level), t.get_array_size()",
                "xy",
            ),
            (TEXTURE_CUBE_ARRAY, _) => (
                "t.get_width(level), t.get_height(level), t.get_array_size() / 6u",
                "xy",
            ),
            (4, _) => (
                "t.get_width(level), t.get_height(level), t.get_depth(level)",
                "xyz",
            ),
            _ => ("t.get_width(level), t.get_height(level), 0u", "xy"),
        };
        let reciprocal: String = reciprocal
            .chars()
            .map(|c| format!("value.{c} = value.{c} == 0.0f ? as_type<float>(0x7f800000u) : 1.0f / value.{c};\n"))
            .collect();
        let writable = prototype.writable;
        let size = if writable {
            size.replace("(level)", "()")
        } else {
            size.to_owned()
        };
        let levels = if multisampled || writable {
            "1u"
        } else {
            "t.get_num_mip_levels()"
        };
        writeln!(text, "float4 thufur_info{sampler}({texture} t, uint level, bool bound, uint mode) {{\nuint levels = bound ? {levels} : 0u;\nuint4 size = uint4(0u, 0u, 0u, levels);\nif (level < levels) size.xyz = uint3({size});\nfloat4 value = float4(size);\nif (mode == 1u) {{\n{reciprocal}}}\nreturn mode == 2u ? as_type<float4>(size) : value;\n}}").unwrap();
    }
}
