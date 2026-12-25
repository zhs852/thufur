//! SM5 pull-model interpolation reuses the raster stage's interpolants.
use super::*;

pub(super) fn instruction(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::EvalCentroid | Opcode::EvalSampleIndex | Opcode::EvalSnapped
    )
}

fn evaluated(p: &Program, register: u8) -> bool {
    p.code.iter().any(|i| {
        if !instruction(i.op) {
            return false;
        }
        p.dx.as_ref()
            .unwrap()
            .evaluation_range(i.operands[1])
            .contains(&register)
    })
}

pub(super) fn interpolant(p: &Program, d: &Declaration) -> bool {
    !d.flat && evaluated(p, d.register)
}

pub(super) fn spill(p: &Program) -> bool {
    super::spilled_inputs(p).is_some_and(|s| s.iter().any(|d| evaluated(p, d.register)))
}

pub(super) fn emit(
    p: &Program,
    i: Instruction,
    n: usize,
    text: &mut String,
) -> Result<String, Error> {
    let source = i.operands[1];
    if let Some(token) = source.relative {
        let address = super::instructions::source(p, Operand::from(token), true)?;
        writeln!(
            text,
            "uint ei{n} = {}u + as_type<uint4>({address}).x;",
            source.index()
        )
        .unwrap();
    }
    writeln!(text, "float4 e{n} = float4(0.0f);").unwrap();
    // Mask before sign extension; the upper 28 bits have no effect (spec 22.4.25).
    if i.op == Opcode::EvalSnapped {
        writeln!(text, "float2 eo{n} = float2(as_type<int2>((as_type<uint4>(s{n}_2).xy & 15u) << 28u) >> 28) * (1.0f / 16.0f);").unwrap();
    }
    if i.op == Opcode::EvalSampleIndex {
        writeln!(text, "uint es{n} = min(as_type<uint4>(s{n}_2).x, thufur_params.coverage.x - 1u);\nfloat2 eo{n} = thufur_sample_position(thufur_params.coverage.x, es{n}, false).xy;").unwrap();
    }
    let input = if super::spilled_inputs(p).is_some() {
        "input.raster"
    } else {
        "input"
    };
    for register in p.dx.as_ref().unwrap().evaluation_range(source) {
        if source.relative.is_some() {
            writeln!(text, "if (ei{n} == {register}u) {{").unwrap();
        }
        for d in &p.inputs[&register] {
            if d.mask & i.read_mask(1, &p.sampler_types) == 0 {
                continue;
            }
            let lanes = super::lanes(d.mask);
            if d.flat {
                writeln!(text, "e{n}.{lanes} = v{register}.{lanes};").unwrap();
            } else if let Some(slot) =
                super::spilled_inputs(p).and_then(|s| s.iter().position(|s| s.register == register))
            {
                let value = if i.op == Opcode::EvalSnapped {
                    format!(
                        "thufur_spill_offset(input.vertices, thufur_params, input.primitive, input.weights, {slot}u, false, {}, eo{n})",
                        !d.noperspective
                    )
                } else {
                    let centroid = i.op == Opcode::EvalCentroid;
                    let sample = if centroid {
                        "0u".into()
                    } else {
                        format!("es{n}")
                    };
                    format!(
                        "thufur_spill_offset(input.vertices, thufur_params, input.primitive, input.weights, {slot}u, false, {}, thufur_spill_location(thufur_params, {sample}, input.coverage, {centroid}, {}, true))",
                        !d.noperspective, !centroid
                    )
                };
                writeln!(text, "e{n}.{lanes} = ({value}).{lanes};").unwrap();
            } else {
                let value = |name: String| match i.op {
                    Opcode::EvalCentroid => format!("{name}.interpolate_at_centroid()"),
                    // A pass cannot name samples outside its set.
                    Opcode::EvalSampleIndex => format!(
                        "(thufur_params.coverage.w != 0u ? {name}.interpolate_at_offset(eo{n} + 0.5f) : {name}.interpolate_at_sample(es{n}))"
                    ),
                    _ => format!("{name}.interpolate_at_offset(eo{n} + 0.5f)"),
                };
                if d.scalar() {
                    for lane in lanes.chars() {
                        let value = value(format!("{input}.v{register}_{}_{lane}", d.mask));
                        writeln!(text, "e{n}.{lane} = {value};").unwrap();
                    }
                } else {
                    let value = value(format!("{input}.v{register}_{}", d.mask));
                    writeln!(text, "e{n}.{lanes} = {value}.{lanes};").unwrap();
                }
            }
        }
        if source.relative.is_some() {
            text.push_str("}\n");
        }
    }
    let swizzle: String = (0..4)
        .map(|lane| b"xyzw"[((source.swizzle() >> (lane * 2)) & 3) as usize] as char)
        .collect();
    Ok(format!("e{n}.{swizzle}"))
}
