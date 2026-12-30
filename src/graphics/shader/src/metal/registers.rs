use crate::bytecode::Operand;
use crate::program::Program;
use std::fmt::Write;

pub(super) fn condition(a: Operand) -> String {
    let value = if a.kind() == 14 {
        format!("b{}", a.index())
    } else {
        let lane = b"xyzw"[(a.swizzle() & 3) as usize] as char;
        format!("p0.{lane}")
    };
    if (a.token >> 24) & 15 == 13 {
        format!("!{value}")
    } else {
        value
    }
}

/// Snapshot only predicate lanes read by the instruction.
pub(super) fn predicate(a: Operand, mask: u8) -> String {
    (0..4)
        .map(|k| {
            if mask & (1 << k) == 0 {
                return "false".into();
            }
            let lane = b"xyzw"[((a.swizzle() >> (2 * k)) & 3) as usize] as char;
            let negate = if (a.token >> 24) & 15 == 13 { "!" } else { "" };
            format!("{negate}p0.{lane}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn relative_address(token: u32) -> String {
    if token == 0xf0e40800 {
        "aL".into()
    } else {
        let lane = b"xyzw"[((token >> 16) & 3) as usize] as char;
        format!("a0.{lane}")
    }
}

pub(super) fn relative_output_declaration(p: &Program) -> String {
    if !p
        .code
        .iter()
        .any(|i| i.writes() && i.operands[0].kind() == 6 && i.operands[0].relative.is_some())
    {
        return String::new();
    }
    let mut text =
        String::from("void thufur_output(int index, float4 value, bool x, bool y, bool z, bool w");
    for r in p.outputs.keys() {
        write!(text, ", thread float4 &o{r}").unwrap();
    }
    text.push_str(") {\n");
    for r in p.outputs.keys() {
        writeln!(text, "if (index == {r}) {{").unwrap();
        for lane in ['x', 'y', 'z', 'w'] {
            writeln!(text, "if ({lane}) o{r}.{lane} = value.{lane};").unwrap();
        }
        text.push_str("}\n");
    }
    text.push_str("}\n");
    text
}

pub(super) fn relative_output(
    p: &Program,
    a: Operand,
    n: usize,
    predicated: bool,
    address: &str,
) -> Option<String> {
    if a.kind() != 6 {
        return None;
    }
    a.relative?;
    let mut text = format!("thufur_output({address}, value{n}");
    for (k, lane) in ['x', 'y', 'z', 'w'].iter().enumerate() {
        if a.mask() & (1 << k) == 0 {
            text.push_str(", false");
        } else if predicated {
            write!(text, ", guard{n}.{lane}").unwrap();
        } else {
            text.push_str(", true");
        }
    }
    for r in p.outputs.keys() {
        write!(text, ", o{r}").unwrap();
    }
    text.push_str(");\n");
    Some(text)
}
