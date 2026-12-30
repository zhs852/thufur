use super::instructions::source;
use super::registers::relative_address;
use crate::bytecode::*;
use crate::gradient::{Gradient, find};
use crate::program::Program;
use std::fmt::Write;

pub(super) fn declarations(p: &Program, text: &mut String) {
    if !p.gradients.is_empty() {
        text.push_str("struct MetalGradients {\n");
    }
    for (index, &g) in p.gradients.iter().enumerate() {
        for axis in g.axes() {
            writeln!(text, "float4 d{axis}{index}[{}];", g.count()).unwrap();
        }
    }
    if !p.gradients.is_empty() {
        text.push_str("};\n");
    }
    if p.gradients.iter().any(|g| g.count() != 1) {
        text.push_str("float4 thufur_gradient(thread const float4 *values, int index) { if (index < 0 || index >= 10) return float4(0.0f); return values[index]; }\n");
    }
}

pub(super) fn capture(p: &Program, text: &mut String) -> Result<(), Error> {
    for (index, &g) in p.gradients.iter().enumerate() {
        for axis in g.axes() {
            for (at, operand) in g.inputs(p) {
                let value = value(g, &source(p, operand, false)?);
                writeln!(
                    text,
                    "gradients.d{axis}{index}[{at}] = {};",
                    derivative(g.granularity, &value, axis)
                )
                .unwrap();
            }
        }
    }
    Ok(())
}

pub(super) fn read(p: &Program, i: Instruction, axis: char) -> Option<String> {
    let (index, g) = find(p, i)?;
    let field = format!("gradients.d{axis}{index}");
    Some(if let Some(relative) = g.source.relative {
        let at = format!("{} + {}", g.source.index(), relative_address(relative));
        format!("thufur_gradient({field}, {at})")
    } else {
        format!("{field}[0]")
    })
}

/// A difference across the quad: the hardware's own derivative, or for a
/// coarse (1) or fine (2) granularity, quad shuffles from the quad's first
/// lane or from this lane's row or column.
pub(super) fn derivative(granularity: u8, value: &str, axis: char) -> String {
    if granularity == 0 {
        return format!("dfd{axis}({value})");
    }
    let (lane, step) = if axis == 'x' { (2, 1) } else { (1, 2) };
    let base = if granularity == 1 {
        "0u".into()
    } else {
        format!("(uint(thufur_statistics_lane) & {lane}u)")
    };
    format!("(quad_shuffle({value}, {base} | {step}u) - quad_shuffle({value}, {base}))")
}

fn value(g: Gradient, source: &str) -> String {
    let source = if g.lanes == 15 {
        source.to_owned()
    } else {
        let components = (0..4)
            .map(|k| {
                if g.lanes & (1 << k) != 0 {
                    format!("({source}).{}", b"xyzw"[k] as char)
                } else {
                    "0.0".into()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("float4({components})")
    };
    if g.projected {
        format!("({source}) / ({source}).w")
    } else {
        source
    }
}
