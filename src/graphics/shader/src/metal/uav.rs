use super::textures::scalar;
use crate::{bytecode::*, program::Program};
use std::fmt::Write;

fn indexed(p: &Program, slot: usize) -> bool {
    p.dx.as_ref()
        .is_some_and(|b| b.resources[slot].access & crate::dx::RESOURCE_INDEXED != 0)
}

pub(super) fn element(
    p: &Program,
    operand: Operand,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    if !indexed(p, operand.index()) {
        return Ok(String::new());
    }
    let Some(token) = operand.relative else {
        return Ok("0u".to_owned());
    };
    let value = super::instructions::source(
        p,
        Operand {
            index: None,
            token,
            relative: None,
        },
        true,
    )?;
    writeln!(text, "uint element{at} = as_type<uint4>({value}).x;").unwrap();
    Ok(format!("element{at}"))
}

pub(super) fn member(p: &Program, name: &str, element: &str) -> String {
    if element.is_empty() {
        super::bindings::member(p, name)
    } else {
        format!("thufur_dx.{name}({element})")
    }
}

pub(super) fn params(p: &Program, slot: usize, element: &str) -> String {
    if element.is_empty() {
        super::bindings::resource_params(p, &slot.to_string())
    } else {
        format!("thufur_dx.resource{slot}({element})")
    }
}

pub(super) fn address(
    p: &Program,
    resource: usize,
    at: usize,
    source: usize,
    element: &str,
) -> (String, String) {
    let texture = member(p, &format!("t{resource}"), element);
    let q = format!("as_type<uint4>(s{at}_{source})");
    let params = params(p, resource, element);
    let one = p.dx.as_ref().unwrap().resources[resource].one_dimensional;
    let xy = if one {
        format!("uint2({q}.x, 0u)")
    } else {
        format!("{q}.xy")
    };
    let mut guard = format!("({params}.flags & 1u) != 0u && {q}.x < {texture}.get_width()");
    if !one {
        write!(guard, " && {q}.y < {texture}.get_height()").unwrap();
    }
    let coordinates = match p.sampler_types[resource] {
        4 => {
            write!(guard, " && {q}.z < {params}.elements").unwrap();
            format!("uint3({q}.xy, {q}.z + {params}.reserved)")
        }
        5 => {
            let layer = if one { "y" } else { "z" };
            write!(guard, " && {q}.{layer} < {texture}.get_array_size()").unwrap();
            format!("{xy}, {q}.{layer}")
        }
        _ => xy,
    };
    (guard, coordinates)
}

pub(super) fn load(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    let resource = i.operands[2];
    let index = resource.index();
    let element = element(p, resource, at, text)?;
    let (guard, coordinates) = address(p, index, at, 1, &element);
    let scalar = scalar(p, index as u8);
    let float_bits = scalar == "uint" && p.sampler_returns[index] == 0;
    let texture = member(p, &format!("t{index}"), &element);
    let value = if float_bits {
        format!("uint4({guard} ? {texture}.read({coordinates}).x : 0u, 0u, 0u, 0x3f800000u)")
    } else {
        format!("({guard} ? {texture}.read({coordinates}) : {scalar}4(0))")
    };
    let value = if scalar == "float" {
        value
    } else {
        format!("as_type<float4>({value})")
    };
    // A packed UAV's descriptor names an integer view; its layout decodes it.
    let value = if super::heap::packed(p, index) {
        let integer = member(p, &format!("integer{index}"), &element);
        let layout = member(p, &format!("layout{index}"), &element);
        format!(
            "({layout} != 0u ? ({guard} ? thufur_unpack({layout}, thufur_texel_words({layout}, {integer}.read({coordinates}))) : float4(0.0f)) : {value})"
        )
    } else {
        value
    };
    let swizzle: String = (0..4)
        .map(|n| b"xyzw"[((resource.swizzle() >> (2 * n)) & 3) as usize] as char)
        .collect();
    Ok(format!(
        "(({}.flags & 1u) != 0u ? {value} : float4(0.0f)).{swizzle}",
        params(p, index, &element)
    ))
}

pub(super) fn store(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<(), Error> {
    let index = i.operands[0].index();
    let element = element(p, i.operands[0], at, text)?;
    let (guard, coordinates) = address(p, index, at, 1, &element);
    let scalar = scalar(p, index as u8);
    let value = if scalar == "float" {
        format!("s{at}_2")
    } else {
        format!("as_type<{scalar}4>(s{at}_2)")
    };
    let texture = member(p, &format!("t{index}"), &element);
    // A read in the same thread sees this write only past a fence.
    let read = p.dx.as_ref().unwrap().resources[index].access & crate::dx::RESOURCE_READ != 0;
    let fence = if read {
        format!(" {texture}.fence();")
    } else {
        String::new()
    };
    if super::heap::packed(p, index) {
        let integer = member(p, &format!("integer{index}"), &element);
        let layout = member(p, &format!("layout{index}"), &element);
        writeln!(
            text,
            "if ({guard}) {{ if ({layout} != 0u) {{ {integer}.write(thufur_words_texel({layout}, thufur_pack({layout}, s{at}_2)), {coordinates}); {integer}.fence(); }} else {{ {texture}.write({value}, {coordinates});{fence} }} }}"
        )
        .unwrap();
        return Ok(());
    }
    writeln!(
        text,
        "if ({guard}) {{ {texture}.write({value}, {coordinates});{fence} }}"
    )
    .unwrap();
    Ok(())
}

pub(super) fn atomic(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    use Opcode::*;
    let index = i.operands[1].index();
    let element = element(p, i.operands[1], at, text)?;
    let (guard, coordinates) = address(p, index, at, 2, &element);
    let texture = member(p, &format!("t{index}"), &element);
    let value = format!("as_type<uint4>(s{at}_3).x");
    let result = format!("thufur_atomic{at}");
    writeln!(text, "uint4 {result} = uint4(0u);\nif ({guard}) {{").unwrap();
    if i.op == AtomicCompareExchange {
        writeln!(text, "{result}.x = {value};\nwhile (!{texture}.atomic_compare_exchange_weak({coordinates}, &{result}, uint4(as_type<uint4>(s{at}_4).x, 0u, 0u, 0u)) && {result}.x == {value}) {{}}").unwrap();
    } else if matches!(i.op, AtomicIMin | AtomicIMax) {
        // One uint view supports both required signed and unsigned min/max.
        let compare = if i.op == AtomicIMin { "<" } else { ">" };
        writeln!(text, "{result} = {texture}.atomic_load({coordinates});\nwhile (as_type<int>({value}) {compare} as_type<int>({result}.x) && !{texture}.atomic_compare_exchange_weak({coordinates}, &{result}, uint4({value}, 0u, 0u, 0u))) {{}}").unwrap();
    } else {
        let operation = match i.op {
            AtomicAdd => "fetch_add",
            AtomicAnd => "fetch_and",
            AtomicOr => "fetch_or",
            AtomicXor => "fetch_xor",
            AtomicExchange => "exchange",
            AtomicUMin => "fetch_min",
            AtomicUMax => "fetch_max",
            _ => unreachable!(),
        };
        writeln!(
            text,
            "{result} = {texture}.atomic_{operation}({coordinates}, uint4({value}, 0u, 0u, 0u));"
        )
        .unwrap();
    }
    text.push_str("}\n");
    Ok(format!("as_type<float4>(uint4({result}.x))"))
}
