use super::registers::{condition, predicate, relative_address, relative_output};
use super::{arithmetic, failure, fragment_input, gradients, wave};
use crate::bytecode::*;
use crate::program::{Program, Semantic};
use std::fmt::Write;

fn temporaries(p: &Program) -> impl Iterator<Item = (usize, usize)> {
    p.indexables()
        .filter(|(first, _)| table(p, *first).is_none())
}

/// Whether an array holds one lane, as every array lowered from DXIL does: it
/// keeps a quarter of the private memory a float4 element would.
fn scalar(p: &Program, first: usize) -> bool {
    p.code.iter().any(|i| {
        i.op == Opcode::Dcl
            && i.operands[1].kind() == INDEXABLE
            && i.operands[1].index() == first
            && i.operands[1].mask() == 1
    })
}

fn table(p: &Program, first: usize) -> Option<&Vec<[u32; 4]>> {
    p.dx.as_ref().and_then(|b| b.tables.get(&first))
}

pub(super) fn declarations(p: &Program, text: &mut String) {
    for (first, rows) in p.dx.iter().flat_map(|b| &b.tables) {
        writeln!(
            text,
            "constant uint4 thufur_table{first}[{}] = {{",
            rows.len()
        )
        .unwrap();
        for row in rows {
            let [x, y, z, w] = row;
            writeln!(text, "uint4({x}u, {y}u, {z}u, {w}u),").unwrap();
        }
        text.push_str("};\n");
    }
    if temporaries(p).next().is_none() {
        return;
    }
    if temporaries(p).any(|(first, _)| scalar(p, first)) {
        text.push_str("struct MetalLane { float x; };\n");
    }
    text.push_str("struct MetalTemporaries {\n");
    for (first, count) in temporaries(p) {
        let element = if scalar(p, first) {
            "MetalLane"
        } else {
            "float4"
        };
        writeln!(text, "{element} x{first}[{count}];").unwrap();
    }
    text.push_str("};\n");
}

fn array_index(p: &Program, operand: Operand) -> Result<(usize, usize, String), Error> {
    let (first, count) = p.indexable(operand.index()).ok_or(failure())?;
    let offset = operand.index() - first;
    let at = if let Some(token) = operand.relative {
        let address = Operand::from(token);
        format!(
            "(as_type<uint4>({}).x + {offset}u)",
            source(p, address, true)?
        )
    } else {
        format!("{offset}u")
    };
    Ok((first, count, at))
}

pub(super) fn write_status(status: Operand, resident: Option<String>, text: &mut String) {
    let lane = b"xyzw"[status.mask().trailing_zeros() as usize] as char;
    let resident = resident.unwrap_or_else(|| "true".to_string());
    writeln!(
        text,
        "r{}.{lane} = as_type<float>(uint({resident} ? 1u : 0u));",
        status.index()
    )
    .unwrap();
}

pub(super) fn source(p: &Program, operand: Operand, integer: bool) -> Result<String, Error> {
    let index = operand.index();
    let base = match operand.kind() {
        0 => format!("r{index}"),
        1 if operand.relative.is_some() => {
            let address = if p.dx.is_some() {
                let value = source(p, Operand::from(operand.relative.unwrap()), true)?;
                format!("int({index}u + as_type<uint4>({value}).x)")
            } else {
                format!("{index} + {}", relative_address(operand.relative.unwrap()))
            };
            let sample = if p.stage == Stage::Fragment {
                ", thufur_sample"
            } else {
                ""
            };
            format!("thufur_input(input, {address}{sample})")
        }
        1 if p.stage == Stage::Vertex => format!("input.v{index}"),
        1 => format!("v{index}"),
        THIS | INTERFACE_TABLE => super::linkage::source(p, operand)?,
        GEOMETRY_INPUT => format!("gs_input.v{}[{}]", index % 32, index / 32),
        CONTROL_POINT_INPUT | CONTROL_POINT_OUTPUT | PATCH_CONSTANT | TESS_SYSTEM => {
            super::tessellation::source(p, operand)?
        }
        PRIMITIVE_ID => format!(
            "as_type<float4>(uint4({}))",
            if index == 1 {
                "thufur_instance"
            } else {
                "thufur_primitive"
            }
        ),
        COVERAGE_INPUT => "as_type<float4>(uint4(thufur_coverage))".into(),
        COMPUTE_INPUT => match index {
            0 => "as_type<float4>(uint4(thufur_thread, 0u))".into(),
            1 => "as_type<float4>(uint4(thufur_group, 0u))".into(),
            2 => "as_type<float4>(uint4(thufur_local, 0u))".into(),
            _ => "as_type<float4>(uint4(thufur_flat))".into(),
        },
        2 => {
            if let Some(relative) = operand.relative {
                if p.major >= 4 {
                    let bindings = &p.dx.as_ref().ok_or(failure())?.constants;
                    let binding = bindings.get(index).and_then(|v| *v).ok_or(failure())?;
                    let first = bindings
                        .iter()
                        .position(|v| *v == Some([binding[0], 0]))
                        .ok_or(failure())?;
                    let count = bindings
                        .iter()
                        .filter(|v| v.is_some_and(|v| v[0] == binding[0]))
                        .count();
                    let address = Operand::from(relative);
                    let at = format!(
                        "(as_type<uint4>({}).x + {}u)",
                        source(p, address, true)?,
                        binding[1]
                    );
                    format!("thufur_constant(uniforms, {at} < {count}u ? {first} + int({at}) : -1)")
                } else {
                    format!(
                        "thufur_constant(uniforms, {index} + {})",
                        relative_address(relative)
                    )
                }
            } else {
                let packed = p
                    .uniforms
                    .iter()
                    .position(|i| *i == index as u16)
                    .ok_or(failure())?;
                format!("uniforms.values[{packed}]")
            }
        }
        IMMEDIATE_BUFFER => {
            let count =
                p.dx.as_ref()
                    .and_then(|b| b.immediate_buffer.as_ref())
                    .ok_or_else(failure)?
                    .len();
            let offset = index;
            let at = if let Some(token) = operand.relative {
                let address = source(p, Operand::from(token), true)?;
                format!("({offset}u + as_type<uint4>({address}).x)")
            } else {
                format!("{offset}u")
            };
            format!(
                "({at} < {count}u ? as_type<float4>(thufur_immediate_buffer[{at}]) : float4(0.0f))"
            )
        }
        IMMEDIATE => {
            let bits = p.immediates.get(&index).ok_or(failure())?;
            format!(
                "as_type<float4>(uint4({}u, {}u, {}u, {}u))",
                bits[0], bits[1], bits[2], bits[3]
            )
        }
        INDEXABLE => {
            let (first, count, at) = array_index(p, operand)?;
            if table(p, first).is_some() {
                format!(
                    "({at} < {count}u ? as_type<float4>(thufur_table{first}[{at}]) : float4(0.0f))"
                )
            } else {
                let lane = if scalar(p, first) { ".x" } else { "" };
                format!(
                    "({at} < {count}u ? float4(thufur_temps.x{first}[{at}]{lane}) : float4(0.0f))"
                )
            }
        }
        // D3D9 VPOS uses integer centers, including sample-rate shading.
        17 if index == 0 => "float4(floor(thufur_coord.xy), 0.0f, 0.0f)".into(),
        17 if index == 1 => "float4(thufur_front ? 1.0f : -1.0f)".into(),
        _ => return Err(failure()),
    };
    let mut swizzle = String::new();
    for lane in 0..4 {
        swizzle.push(b"xyzw"[((operand.swizzle() >> (lane * 2)) & 3) as usize] as char);
    }
    let value = format!("({base}).{swizzle}");
    Ok(match (operand.token >> 24) & 15 {
        0 => value,
        1 if p.major >= 4 && integer => {
            format!("as_type<float4>(uint4(0u) - as_type<uint4>({value}))")
        }
        1 => format!("(-{value})"),
        11 => format!("abs({value})"),
        12 => format!("(-abs({value}))"),
        _ => return Err(failure()),
    })
}

fn comparison(control: u32) -> &'static str {
    match control {
        1 => ">",
        2 => "==",
        3 => ">=",
        4 => "<",
        5 => "!=",
        6 => "<=",
        _ => unreachable!(),
    }
}

pub(super) fn registers(p: &Program) -> Vec<(&'static str, String)> {
    let mut registers = Vec::new();
    if p.stage != Stage::Fragment {
        registers.extend(p.outputs.keys().map(|r| ("float4", format!("o{r}"))));
    } else {
        registers.push(("MetalOutput", "output".into()));
        if p.code.iter().any(|i| i.op == Opcode::TexKill) || super::memory::fragment_mask(p) {
            registers.push(("bool", "thufur_killed".into()));
        }
    }
    for r in &p.temporaries {
        registers.push(("float4", format!("r{r}")));
    }
    if temporaries(p).next().is_some() {
        registers.push(("MetalTemporaries", "thufur_temps".into()));
    }
    if p.code.iter().any(|i| i.op == Opcode::MovA) {
        registers.push(("int4", "a0".into()));
    }
    if p.code.iter().any(|i| i.op == Opcode::SetP) {
        registers.push(("bool4", "p0".into()));
    }
    if p.loop_register {
        registers.push(("int", "aL".into()));
    }
    registers
}

pub(super) fn subroutines(
    p: &Program,
    text: &mut String,
    plain: &str,
    arguments: &str,
) -> Result<String, Error> {
    let mut plain = plain.to_owned();
    let mut arguments = arguments.to_owned();
    for (kind, name) in registers(p) {
        write!(plain, ", thread {kind} &{name}").unwrap();
        write!(arguments, ", {name}").unwrap();
    }
    if !p.gradients.is_empty() {
        plain.push_str(", thread const MetalGradients &gradients");
        arguments.push_str(", gradients");
    }
    if p.routines.labels.is_empty() {
        return Ok(arguments);
    }
    // Reuse signatures/setup so routine count does not multiply the source budget.
    writeln!(
        text,
        "#define THUFUR_CALL_PARAMS {plain}\n#define THUFUR_CALL_ARGS {arguments}"
    )
    .unwrap();
    writeln!(
        text,
        "#define THUFUR_CALL_SETUP {}",
        setup(p).replace('\n', " \\\n")
    )
    .unwrap();
    for label in p.routines.labels.keys() {
        writeln!(text, "void thufur_call{label}(THUFUR_CALL_PARAMS);").unwrap();
    }
    for (label, range) in &p.routines.labels {
        writeln!(text, "void thufur_call{label}(THUFUR_CALL_PARAMS) {{").unwrap();
        text.push_str(&body(p, &p.code[range.clone()], false, "THUFUR_CALL_ARGS")?);
        text.push_str("}\n");
    }
    Ok("THUFUR_CALL_ARGS".into())
}

fn setup(p: &Program) -> String {
    let mut text = String::new();
    super::memory::descriptors(p, &mut text);
    for r in 0..16 {
        if p.boolean_uniforms & (1 << r) != 0 {
            writeln!(text, "const bool b{r} = (booleans & {}u) != 0;", 1 << r).unwrap();
        }
        if p.integer_uniforms & (1 << r) != 0 {
            writeln!(text, "const int4 i{r} = integers.values[{r}];").unwrap();
        }
    }
    if p.stage == Stage::Fragment {
        for (r, declarations) in &p.inputs {
            let alpha = u32::from(
                p.major == 2
                    && declarations
                        .iter()
                        .any(|d| matches!(d.semantic, Semantic::Color(_))),
            );
            writeln!(text, "float4 v{r} = float4(0.0f, 0.0f, 0.0f, {alpha}.0f);").unwrap();
            for d in declarations {
                fragment_input(&mut text, d, &format!("v{r}"), p);
            }
        }
    }
    for i in &p.code {
        if i.op == Opcode::DefI {
            let values = i.operands[1..5]
                .iter()
                .map(|a| (a.token as i32).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                text,
                "const int4 i{} = int4({values});",
                i.operands[0].index()
            )
            .unwrap();
        }
        if i.op == Opcode::DefB {
            writeln!(
                text,
                "const bool b{} = {};",
                i.operands[0].index(),
                i.operands[1].token != 0
            )
            .unwrap();
        }
    }
    text
}

pub(super) fn body(
    p: &Program,
    code: &[Instruction],
    initialize: bool,
    arguments: &str,
) -> Result<String, Error> {
    use Opcode::*;
    let masked = super::memory::fragment_mask(p);
    let mut text = if p.routines.labels.is_empty() {
        setup(p)
    } else {
        "THUFUR_CALL_SETUP\n".into()
    };
    if initialize {
        for (kind, name) in registers(p) {
            if name == "output" {
                continue;
            }
            let initial = if name.starts_with('o') {
                if p.major == 2 && matches!(name.as_str(), "o1" | "o2") {
                    " = float4(0.0f, 0.0f, 0.0f, 1.0f)"
                } else {
                    " = float4(0.0f)"
                }
            } else if name == "aL" {
                " = 0"
            } else if name.starts_with('r') && p.dx.is_some() {
                // D3D permits undefined temp reads, but they cannot expose
                // another context's private data.
                " = float4(0.0f)"
            } else if name == "thufur_killed" {
                if masked {
                    " = thufur_inactive || simd_is_helper_thread()"
                } else {
                    " = false"
                }
            } else if name == "thufur_temps" {
                // Undefined reads must not expose another guest context's private data.
                " = {}"
            } else {
                ""
            };
            writeln!(text, "{kind} {name}{initial};").unwrap();
        }
    }
    if initialize && !p.gradients.is_empty() {
        text.push_str("MetalGradients gradients = {};\n");
        gradients::capture(p, &mut text)?;
    }
    let returning = p.code.iter().any(|i| i.op == Exit);
    if returning {
        text.push_str("bool thufur_running = true;\n");
    }
    let mut lockstep = super::lockstep::applies(p, code)
        .then(|| super::lockstep::Lockstep::new(returning, &mut text));
    // An early return clears a flag. Without subroutines, one guard covers
    // what follows each construct that may have returned, to the end of the
    // block around it; a callee can stop its caller, so with subroutines
    // every instruction tests the flag.
    let scoped = returning && p.routines.labels.is_empty() && lockstep.is_none();
    let stepwise = returning && !p.routines.labels.is_empty();
    // The guards open in each block, and whether it has held a return.
    let mut frames: Vec<(u32, bool)> = vec![(0, false)];
    let close = |text: &mut String, frames: &mut Vec<(u32, bool)>| {
        let frame = frames.last_mut().expect("the body's own block");
        text.push_str(&"}\n".repeat(frame.0 as usize));
        frame.0 = 0;
    };
    let guard = |text: &mut String, frames: &mut Vec<(u32, bool)>| {
        text.push_str("if (thufur_running) {\n");
        frames.last_mut().expect("the body's own block").0 += 1;
    };
    let leave = |text: &mut String, frames: &mut Vec<(u32, bool)>| {
        if frames.len() > 1 && frames.pop().is_some_and(|frame| frame.1) {
            guard(text, frames);
        }
    };
    let mut guarded = false;
    // In lockstep one guard covers a run of instructions up to the next
    // control flow or wave operation.
    let mut region = false;
    let mut loops = Vec::new();
    // Each switch tracks whether a braced case block is open.
    let mut switches: Vec<bool> = Vec::new();
    for (n, i) in code.iter().enumerate() {
        if guarded {
            text.push_str("}\n");
            guarded = false;
        }
        let a = i.operands;
        if let Some(p) = i.predicate.filter(|_| i.op != Nop) {
            writeln!(
                text,
                "bool4 guard{n} = bool4({});",
                predicate(p, i.predicate_mask())
            )
            .unwrap();
        }
        let native = lockstep.as_mut().is_some_and(|l| l.native(code, n));
        if native && !std::mem::replace(&mut region, true) {
            text.push_str("if (thufur_on) {\n");
        }
        if let Some(lockstep) = lockstep.as_mut().filter(|_| !native) {
            let condition = match i.op {
                IfZero | IfNonzero | DiscardZero | DiscardNonzero | BreakZero | BreakNonzero
                | ContinueZero | ContinueNonzero => Some(arithmetic::condition(
                    &source(p, a[0], false)?,
                    matches!(
                        i.op,
                        IfNonzero | DiscardNonzero | BreakNonzero | ContinueNonzero
                    ),
                )),
                Switch => Some(source(p, a[0], false)?),
                _ => None,
            };
            let mut flow = String::new();
            if lockstep.control(code, n, condition.as_deref(), masked, &mut flow)? {
                if std::mem::take(&mut region) {
                    text.push_str("}\n");
                }
                text.push_str(&flow);
                continue;
            }
        }
        match i.op {
            IfZero | IfNonzero | DiscardZero | DiscardNonzero | BreakZero | BreakNonzero
            | ContinueZero | ContinueNonzero => {
                let mut condition = arithmetic::condition(
                    &source(p, a[0], false)?,
                    matches!(
                        i.op,
                        IfNonzero | DiscardNonzero | BreakNonzero | ContinueNonzero
                    ),
                );
                if stepwise {
                    condition = format!("thufur_running && {condition}");
                }
                if matches!(i.op, IfZero | IfNonzero) {
                    writeln!(text, "if ({condition}) {{").unwrap();
                    frames.push((0, false));
                } else if matches!(i.op, BreakZero | BreakNonzero) {
                    writeln!(text, "if ({condition}) break;").unwrap();
                } else if matches!(i.op, ContinueZero | ContinueNonzero) {
                    writeln!(text, "if ({condition}) continue;").unwrap();
                } else {
                    let killed = if masked { "thufur_killed = true; " } else { "" };
                    writeln!(text, "if ({condition}) {{ {killed}discard_fragment(); }}").unwrap();
                }
                continue;
            }
            Nop | Dcl | Def | DefI | DefB | Ret => continue,
            Exit => {
                text.push_str("thufur_running = false;\n");
                if scoped {
                    frames.iter_mut().for_each(|frame| frame.1 = true);
                    guard(&mut text, &mut frames);
                }
                continue;
            }
            While => {
                text.push_str(if returning {
                    "while (thufur_running) {\n"
                } else {
                    "while (true) {\n"
                });
                frames.push((0, false));
                continue;
            }
            EndWhile => {
                close(&mut text, &mut frames);
                text.push_str("}\n");
                leave(&mut text, &mut frames);
                continue;
            }
            Switch => {
                let selector = source(p, a[0], false)?;
                writeln!(text, "switch (as_type<uint>(({selector}).x)) {{").unwrap();
                switches.push(false);
                frames.push((0, false));
                continue;
            }
            // Braces keep each case's declarations out of the others' scope.
            Case | Default => {
                close(&mut text, &mut frames);
                let open = switches.last_mut().ok_or_else(failure)?;
                if std::mem::replace(open, true) {
                    text.push_str("}\n");
                }
                if i.op == Case {
                    writeln!(text, "case {}u: {{", a[0].token).unwrap();
                } else {
                    text.push_str("default: {\n");
                }
                // An earlier case that returned may fall through to this one.
                if frames.last().is_some_and(|frame| frame.1) {
                    guard(&mut text, &mut frames);
                }
                continue;
            }
            EndSwitch => {
                close(&mut text, &mut frames);
                if switches.pop().ok_or_else(failure)? {
                    text.push_str("}\n");
                }
                text.push_str("}\n");
                leave(&mut text, &mut frames);
                continue;
            }
            Continue => {
                text.push_str("continue;\n");
                continue;
            }
            Call | CallNz => {
                if stepwise {
                    text.push_str("if (thufur_running) ");
                }
                if i.op == CallNz {
                    write!(text, "if ({}) ", condition(a[1])).unwrap();
                }
                writeln!(text, "thufur_call{}({arguments});", a[0].index()).unwrap();
                continue;
            }
            If | BreakP => {
                let c = condition(a[0]);
                if i.op == If {
                    writeln!(text, "if ({c}) {{").unwrap();
                    frames.push((0, false));
                } else {
                    writeln!(text, "if ({c}) break;").unwrap();
                }
                continue;
            }
            Loop | Rep => {
                let index = a[usize::from(i.op == Loop)].index();
                loops.push((i.op, n));
                if i.op == Loop {
                    writeln!(text, "{{ int savedL{n} = aL;").unwrap();
                }
                writeln!(
                    text,
                    "for (int loop{n}=0; loop{n}<i{index}.x; ++loop{n}) {{"
                )
                .unwrap();
                if i.op == Loop {
                    writeln!(text, "aL = i{index}.y + loop{n} * i{index}.z;").unwrap();
                }
                frames.push((0, false));
                continue;
            }
            Else => {
                close(&mut text, &mut frames);
                text.push_str("} else {\n");
                continue;
            }
            EndLoop | EndRep => {
                close(&mut text, &mut frames);
                text.push_str("}\n");
                let (op, start) = loops.pop().unwrap();
                if op == Loop {
                    writeln!(text, "aL = savedL{start}; }}").unwrap();
                }
                leave(&mut text, &mut frames);
                continue;
            }
            EndIf => {
                close(&mut text, &mut frames);
                text.push_str("}\n");
                leave(&mut text, &mut frames);
                continue;
            }
            Break => {
                text.push_str("break;\n");
                continue;
            }
            TexKill => {
                let value = source(
                    p,
                    Operand {
                        index: None,
                        token: (a[0].token & !0x00ff0000) | 0x00e40000,
                        ..a[0]
                    },
                    false,
                )?;
                for k in 0..3 {
                    let lane = b"xyz"[k] as char;
                    let guard = if i.predicated() {
                        format!("guard{n}.{lane} && ")
                    } else {
                        String::new()
                    };
                    writeln!(
                        text,
                        "thufur_killed = ({guard}({value}).{lane} < 0.0f) || thufur_killed;"
                    )
                    .unwrap();
                }
                continue;
            }
            _ => {}
        }
        // Keep helper evaluation for derivatives, but suppress external PS
        // effects explicitly, including pointers loaded through argument tables.
        let memory_write = masked && super::memory::writes(i.op);
        // In lockstep a wave operation runs in every lane; only its result is
        // guarded.
        let simd = lockstep.is_some() && !native && i.op.wave() && i.op != WaveIsHelper;
        if simd {
            if std::mem::take(&mut region) {
                text.push_str("}\n");
            }
        } else if lockstep.is_some() {
            if !std::mem::replace(&mut region, true) {
                text.push_str("if (thufur_on) {\n");
            }
            if memory_write {
                text.push_str("if (!thufur_killed) {\n");
                guarded = true;
            }
        } else if stepwise {
            text.push_str(if memory_write {
                "if (thufur_running && !thufur_killed) {\n"
            } else {
                "if (thufur_running) {\n"
            });
            guarded = true;
        } else if memory_write {
            text.push_str("if (!thufur_killed) {\n");
            guarded = true;
        } else if i.predicated() && !matches!(i.op, TexLd | TexLod | Dsx | Dsy) {
            // Derivatives keep helper lanes; other inactive instructions must
            // not read conditionally initialized operands.
            writeln!(text, "if (any(guard{n})) {{").unwrap();
            guarded = true;
        }
        if matches!(i.op, Emit | Cut) {
            let stream = i.operands[0].token;
            if i.op == Cut {
                writeln!(text, "++emission.strip[{stream}];").unwrap();
            } else {
                let count = p.dx.as_ref().ok_or_else(failure)?.geometry.vertices;
                writeln!(text, "if (emission.count < {count}u) {{").unwrap();
                let masks = p.dx.as_ref().unwrap().geometry.masks(stream);
                let stride = super::vertex::stride(p) as usize;
                for (r, &mask) in masks.iter().enumerate().take(stride) {
                    let value = if mask == 15 {
                        format!("o{r}")
                    } else {
                        format!(
                            "float4({})",
                            (0..4)
                                .map(|lane| {
                                    if mask & (1 << lane) == 0 {
                                        "0.0f".to_owned()
                                    } else {
                                        format!("o{r}.{}", b"xyzw"[lane] as char)
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    writeln!(
                        text,
                        "emission.values[emission.count * {stride}u + {r}u] = {value};"
                    )
                    .unwrap();
                }
                writeln!(text, "emission.strips[emission.count++] = (emission.strip[{stream}] << 2u) | {stream}u;\n}}").unwrap();
            }
            continue;
        }
        // Snapshot all sources before masked, predicated or address writes.
        for (k, operand) in a[..i.count].iter().enumerate() {
            if i.value_source(k)
                && operand.kind() != 10
                && !(k == 1 && super::evaluation::instruction(i.op))
            {
                let half_negate = i.op == F16ToF32 && (operand.token >> 24) & 15 == 1;
                let mut operand = *operand;
                if half_negate {
                    operand.token &= !0x0f000000;
                }
                let mut value = source(p, operand, i.op.signed_sources())?;
                if half_negate {
                    // The packed half's sign is bit 15, not the register's bit 31.
                    value = format!("as_type<float4>(as_type<uint4>({value}) ^ uint4(0x8000u))");
                }
                writeln!(text, "float4 s{n}_{k} = {};", value).unwrap();
            }
        }
        let s1 = format!("s{n}_1");
        let s2 = format!("s{n}_2");
        let s3 = format!("s{n}_3");
        let s4 = format!("s{n}_4");
        if matches!(i.op, RawStore | StructuredStore | TypedStore) {
            super::memory::store(p, *i, n, &mut text)?;
            continue;
        }
        if i.op == ImageStore {
            super::uav::store(p, *i, n, &mut text)?;
            continue;
        }
        if i.op == Barrier {
            super::memory::barrier(*i, &mut text);
            continue;
        }
        if matches!(i.op, IfC | BreakC) {
            let c = format!("s{n}_0.x {} {s1}.x", comparison((i.token >> 16) & 7));
            if i.op == IfC {
                writeln!(text, "if ({c}) {{").unwrap();
            } else {
                writeln!(text, "if ({c}) break;").unwrap();
            }
            continue;
        }
        if matches!(i.op, SetP | MovA) {
            for k in 0..4 {
                if a[0].mask() & (1 << k) != 0 {
                    let lane = b"xyzw"[k] as char;
                    if i.predicated() {
                        write!(text, "if (guard{n}.{lane}) ").unwrap();
                    }
                    if i.op == SetP {
                        writeln!(
                            text,
                            "p0.{lane} = {s1}.{lane} {} {s2}.{lane};",
                            comparison((i.token >> 16) & 7)
                        )
                        .unwrap();
                    } else {
                        writeln!(text, "a0.{lane} = thufur_address({s1}.{lane});").unwrap();
                    }
                }
            }
            continue;
        }
        let expression = if i.op.atomic() && !matches!(i.op, WideAtomic | WideAtomicCompareExchange)
        {
            super::atomics::operation(p, *i, n, &mut text)?
        } else if let Some(value) = arithmetic::expression(i.op, [&s1, &s2, &s3, &s4]) {
            value
        } else {
            match i.op {
                Mov => s1,
                RawLoad | StructuredLoad | TypedLoad => super::memory::load(p, *i, n, &mut text)?,
                ConstantLoad | ConstantLoadIndexed => super::memory::constant(p, *i, n)?,
                GeometryInputLoad => super::geometry::input(p, *i)?,
                ControlPointLoad => super::tessellation::indexed_input(p, *i)?,
                BufferInfo => super::memory::info(p, a[1], n, &mut text)?,
                CounterAllocate | CounterConsume => super::atomics::counter(p, *i)?,
                Add => format!("{s1} + {s2}"),
                Sub => format!("{s1} - {s2}"),
                Mul => format!("{s1} * {s2}"),
                Mad if p.dx.is_some() => format!("fma({s1}, {s2}, {s3})"),
                Mad => format!("({s1} * {s2}) + {s3}"),
                Rcp => format!("float4(({s1}).x == 0.0f ? INFINITY : 1.0f / ({s1}).x)"),
                Rsq => format!("float4(({s1}).x == 0.0f ? INFINITY : rsqrt(abs(({s1}).x)))"),
                Dp3 => format!("float4(dot(({s1}).xyz, ({s2}).xyz))"),
                Dp4 => format!("float4(dot({s1}, {s2}))"),
                Min => format!("min({s1}, {s2})"),
                Max => format!("max({s1}, {s2})"),
                Slt => format!("select(float4(0.0f), float4(1.0f), {s1} < {s2})"),
                Sge => format!("select(float4(0.0f), float4(1.0f), {s1} >= {s2})"),
                Frc => format!("fract({s1})"),
                SinCos => format!("float4(cos(({s1}).x), sin(({s1}).x), 0.0f, 0.0f)"),
                Abs => format!("abs({s1})"),
                Lrp => format!("mix({s3}, {s2}, {s1})"),
                Exp | ExpP => format!("float4(exp2(({s1}).x))"),
                Log | LogP => format!("float4(thufur_log(({s1}).x))"),
                Lit => format!("thufur_lit({s1})"),
                Dst => format!("float4(1.0f, {s1}.y * {s2}.y, {s1}.z, {s2}.w)"),
                Pow => format!("float4(pow(abs(({s1}).x), ({s2}).x))"),
                Crs => format!("float4(cross({s1}.xyz, {s2}.xyz), 0.0f)"),
                Sgn => format!("sign({s1})"),
                Nrm => format!("thufur_nrm({s1})"),
                Cmp => format!("select({s3}, {s2}, {s1} >= 0.0f)"),
                Dp2Add => format!("float4(dot({s1}.xy, {s2}.xy) + {s3}.x)"),
                Dsx => gradients::read(p, *i, 'x')
                    .unwrap_or_else(|| super::derivative(p, &s1, 'x')),
                Dsy => gradients::read(p, *i, 'y')
                    .unwrap_or_else(|| super::derivative(p, &s1, 'y')),
                DsxCoarse | DsxFine | DsyCoarse | DsyFine => {
                    let axis = if matches!(i.op, DsxCoarse | DsxFine) {
                        'x'
                    } else {
                        'y'
                    };
                    gradients::read(p, *i, axis).unwrap_or_else(|| {
                        gradients::derivative(
                            if matches!(i.op, DsxCoarse | DsyCoarse) {
                                1
                            } else {
                                2
                            },
                            &s1,
                            axis,
                        )
                    })
                }
                EvalCentroid | EvalSampleIndex | EvalSnapped => {
                    super::evaluation::emit(p, *i, n, &mut text)?
                }
                ImageLoad => super::uav::load(p, *i, n, &mut text)?,
                TexLoad | BufferLoad | TexLoadMs => {
                    let selected = super::indexing::resource(p, *i, n, &mut text)?;
                    let sampler = selected.helper;
                    let texture = selected.texture;
                    let bound = selected.bound;
                    let alpha = format!("({}.flags & 2u) != 0u", selected.params);
                    let swizzle: String = (0..4)
                        .map(|k| b"xyzw"[((a[2].swizzle() >> (2 * k)) & 3) as usize] as char)
                        .collect();
                    if let Some(status) = i.status {
                        let at = format!("as_type<uint4>({s1})");
                        let resident = match (selected.one_dimensional, selected.kind, i.op) {
                            (false, 2, TexLoad) => {
                                Some(format!("{texture}.sparse_read({at}.xy, {at}.w).resident()"))
                            }
                            (false, 5, TexLoad) => Some(format!(
                                "{texture}.sparse_read({at}.xy, {at}.z, {at}.w).resident()"
                            )),
                            _ => None,
                        };
                        write_status(status, resident, &mut text);
                    }
                    // 1D addresses carry the mip level in W and any layer in Y.
                    let address = match (selected.one_dimensional, selected.kind) {
                        (true, 5) => format!("as_type<uint4>(({s1}).xxyw) * uint4(1u, 0u, 1u, 1u)"),
                        (true, _) => format!("as_type<uint4>(({s1}).xxxw) * uint4(1u, 0u, 0u, 1u)"),
                        _ if i.count == 4 => format!("as_type<uint4>({s1}) + as_type<uint4>({s3})"),
                        _ => format!("as_type<uint4>({s1})"),
                    };
                    let elements = if i.op == BufferLoad {
                        format!("{}.elements", selected.params)
                    } else {
                        "0u".to_owned()
                    };
                    // A D3D12 typed buffer's descriptor holds its VA and
                    // layout, decoded in place: one an index selects through
                    // its record.
                    if i.op == BufferLoad && super::heap::root(p).is_some() && selected.indexed {
                        format!(
                            "thufur_dx.typed(thufur_dx.indexed_record({}), as_type<uint4>({s1}).x).{swizzle}",
                            selected.index
                        )
                    } else if i.op == BufferLoad && super::heap::root(p).is_some() {
                        format!("thufur_dx.typed{sampler}(as_type<uint4>({s1}).x).{swizzle}")
                    } else if i.op == TexLoadMs {
                        format!(
                            "thufur_load_ms{sampler}({texture}, as_type<uint4>({s1}).xyz, as_type<uint4>({s3}).x, {bound}, {alpha}).{swizzle}"
                        )
                    } else {
                        format!(
                            "thufur_load{sampler}({texture}, {address}, {bound}, {alpha}, {elements}).{swizzle}"
                        )
                    }
                }
                SampleInfo | RasterInfo | SamplePos | RasterPos => {
                    let raster = matches!(i.op, RasterInfo | RasterPos);
                    let resource = if raster {
                        None
                    } else {
                        Some(super::indexing::sample_query(p, *i, n, &mut text)?)
                    };
                    let (count, swizzle) = if raster {
                        let count = if p.stage == Stage::Fragment {
                            "thufur_params.coverage.x"
                        } else {
                            "raster_samples"
                        };
                        (count.to_owned(), i.token >> 24)
                    } else {
                        let resource = resource.as_ref().unwrap();
                        (resource.0.clone(), a[1].swizzle())
                    };
                    let swizzle: String = (0..4)
                        .map(|k| b"xyzw"[((swizzle >> (2 * k)) & 3) as usize] as char)
                        .collect();
                    let value = if matches!(i.op, SamplePos | RasterPos) {
                        let index = if raster { &s1 } else { &s2 };
                        let centered = if !raster {
                            resource.as_ref().unwrap().1.clone()
                        } else if p.stage == Stage::Fragment {
                            "thufur_params.multisample.y == 0u".to_owned()
                        } else {
                            "!raster_antialias".to_owned()
                        };
                        format!(
                            "thufur_sample_position({count}, as_type<uint4>({index}).x, {centered})"
                        )
                    } else {
                        let value = format!("uint4({count}, 0u, 0u, 0u)");
                        if i.token & (1 << 16) != 0 {
                            format!("as_type<float4>({value})")
                        } else {
                            format!("float4({value})")
                        }
                    };
                    format!("({value}).{swizzle}")
                }
                TexInfo => {
                    let selected = super::indexing::resource(p, *i, n, &mut text)?;
                    let sampler = selected.helper;
                    let texture = selected.texture;
                    let bound = selected.bound;
                    let swizzle: String = (0..4)
                        .map(|k| b"xyzw"[((a[2].swizzle() >> (2 * k)) & 3) as usize] as char)
                        .collect();
                    format!(
                        "thufur_info{sampler}({texture}, as_type<uint4>({s1}).x, {bound}, {}u).{swizzle}",
                        (i.token >> 16) & 3
                    )
                }
                Gather4 | Gather4Compare | Gather4Offset | Gather4OffsetCompare => {
                    super::gather::expression(p, *i, [&s1, &s3, &s4], n, &mut text)?
                }
                TexLod => {
                    let selected = super::indexing::resource(p, *i, n, &mut text)?;
                    let unit = super::bindings::sampler(p, *i, n, &mut text, &selected)?.unit;
                    let texture = &selected.texture;
                    let params = super::bindings::sampler_state(p, &unit);
                    let kind = selected.kind;
                    let dx = gradients::read(p, *i, 'x')
                        .unwrap_or_else(|| super::derivative(p, &s1, 'x'));
                    let dy = gradients::read(p, *i, 'y')
                        .unwrap_or_else(|| super::derivative(p, &s1, 'y'));
                    let (dx, dy, scale, anisotropy) = if matches!(kind, 3 | TEXTURE_CUBE_ARRAY) {
                        let prefix = format!("lod{n}");
                        writeln!(text, "float {prefix}_major = max(max(abs({s1}.x), abs({s1}.y)), abs({s1}.z));\nfloat3 {prefix}_uv = {s1}.xyz / {prefix}_major;\nuint {prefix}_face = uint(thufur_cube_face({s1}.xyz).z);").unwrap();
                        (
                            format!(
                                "float3(thufur_cube_gradient({prefix}_uv, ({dx}).xyz, {prefix}_face) * float({texture}.get_width()), 0.0f)"
                            ),
                            format!(
                                "float3(thufur_cube_gradient({prefix}_uv, ({dy}).xyz, {prefix}_face) * float({texture}.get_width()), 0.0f)"
                            ),
                            format!("-log2({prefix}_major)"),
                            "1u".to_owned(),
                        )
                    } else {
                        let axis = |value: &str| {
                            if selected.one_dimensional {
                                format!(
                                    "float3(({value}).x * float({texture}.get_width()), 0.0f, 0.0f)"
                                )
                            } else if kind == 4 {
                                format!(
                                    "({value}).xyz * float3({texture}.get_width(), {texture}.get_height(), {texture}.get_depth())"
                                )
                            } else {
                                format!(
                                    "float3(({value}).xy * float2({texture}.get_width(), {texture}.get_height()), 0.0f)"
                                )
                            }
                        };
                        (
                            axis(&dx),
                            axis(&dy),
                            "0.0f".to_owned(),
                            if kind == 4 || selected.one_dimensional {
                                "1u".to_owned()
                            } else {
                                format!("{params}.anisotropy")
                            },
                        )
                    };
                    let swizzle: String = (0..4)
                        .map(|k| b"xyzw"[((a[2].swizzle() >> (2 * k)) & 3) as usize] as char)
                        .collect();
                    format!(
                        "({} ? thufur_query_lod({dx}, {dy}, {scale}, {texture}.get_num_mip_levels(), {params}.bias, {params}.minLod, {params}.maxLod, {anisotropy}) : float4(0.0f)).{swizzle}",
                        selected.bound
                    )
                }
                TexLd | TexLdl | TexLdd => super::sampling::expression(p, *i, n, &mut text)?,
                // Only a pixel shader has helper lanes.
                WaveIsHelper if p.stage == Stage::Fragment => {
                    "as_type<float4>(select(uint4(0u), uint4(0xffffffffu), bool4(simd_is_helper_thread())))".into()
                }
                WaveIsHelper => "float4(0.0f)".into(),
                WideAtomic | WideAtomicCompareExchange => {
                    super::atomics::wide(p, *i, n, &mut text)?
                }
                _ => return Err(failure()),
            }
        };
        if i.op.wave()
            && !crate::dx::wave::quad(i.op)
            && i.op != WaveIsHelper
            && p.stage == Stage::Fragment
        {
            // Helper lanes and lanes that discarded take no part in a wave.
            let killed = if registers(p).iter().any(|(_, name)| name == "thufur_killed") {
                " && !thufur_killed"
            } else {
                ""
            };
            let sources = [1, 2, 3, 4].map(|k| format!("s{n}_{k}"));
            let [a1, a2, a3, a4] = sources.each_ref().map(String::as_str);
            let alone = wave::alone(i.op, [a1, a2, a3, a4]).ok_or_else(failure)?;
            if lockstep.is_some() {
                let part = format!("thufur_part{n}");
                let masked = wave::masked(i.op, [a1, a2, a3, a4], &part).ok_or_else(failure)?;
                writeln!(
                    text,
                    "bool {part} = thufur_on && !simd_is_helper_thread(){killed};\nfloat4 value{n} = {masked};\nif (!{part}) value{n} = {alone};"
                )
                .unwrap();
            } else {
                writeln!(
                    text,
                    "float4 value{n} = {alone};\nif (!simd_is_helper_thread(){killed}) value{n} = {expression};"
                )
                .unwrap();
            }
        } else {
            writeln!(text, "float4 value{n} = {expression};").unwrap();
        }
        if simd {
            text.push_str("if (thufur_on) {\n");
            region = true;
        }
        if a[0].kind() == PATCH_CONSTANT {
            text.push_str(&super::tessellation::store(p, a[0], n)?);
            continue;
        }
        if a[0].kind() == 6
            && let Some(relative) = a[0].relative
        {
            let address = if p.dx.is_some() {
                let value = source(p, Operand::from(relative), true)?;
                format!("({}u + as_type<uint4>({value}).x)", a[0].index())
            } else {
                format!("({} + {})", a[0].index(), relative_address(relative))
            };
            let writes = relative_output(p, a[0], n, i.predicated(), &address).unwrap();
            if a[0].token & 0x00100000 != 0 {
                writeln!(text, "value{n} = clamp(value{n}, 0.0f, 1.0f);").unwrap();
            }
            if let Some(range) = p.dx.as_ref().and_then(|b| {
                b.output_ranges
                    .iter()
                    .find(|range| range.contains(&(a[0].index() as u8)))
            }) {
                writeln!(
                    text,
                    "if ({address} >= {}u && {address} < {}u) {{",
                    range.start, range.end
                )
                .unwrap();
                text.push_str(&writes);
                text.push_str("}\n");
            } else {
                text.push_str(&writes);
            }
            continue;
        }
        if matches!(a[0].kind(), 9 | COVERAGE_OUTPUT) {
            if a[0].token & 0x00100000 != 0 {
                writeln!(text, "value{n} = clamp(value{n}, 0.0f, 1.0f);").unwrap();
            }
            if i.predicated() {
                write!(text, "if (guard{n}.x) ").unwrap();
            }
            let target = if a[0].kind() == 9 {
                "oDepth"
            } else {
                "oCoverage"
            };
            writeln!(text, "output.{target}.x = value{n}.x;").unwrap();
            continue;
        }
        let destination = match a[0].kind() {
            0 => format!("r{}", a[0].index()),
            INDEXABLE => {
                let (first, count, at) = array_index(p, a[0])?;
                writeln!(
                    text,
                    "uint thufur_index{n} = {at};\nif (thufur_index{n} < {count}u) {{"
                )
                .unwrap();
                format!("thufur_temps.x{first}[thufur_index{n}]")
            }
            6 => format!("o{}", a[0].index()),
            8 => format!("output.oC{}", a[0].index()),
            _ => return Err(failure()),
        };
        let lanes: String = (0..4)
            .filter(|k| a[0].mask() & (1 << k) != 0)
            .map(|k| b"xyzw"[k] as char)
            .collect();
        if i.predicated() {
            if a[0].token & 0x00100000 != 0 {
                writeln!(text, "value{n} = clamp(value{n}, 0.0f, 1.0f);").unwrap();
            }
            for lane in 0..4 {
                if a[0].mask() & (1 << lane) != 0 {
                    let lane = b"xyzw"[lane] as char;
                    let flag = if a[0].kind() == 8 {
                        format!(
                            " output.colorMask |= {}u;{}",
                            1u32 << a[0].index(),
                            if a[0].index() == 0 {
                                " output.colorWritten = true;"
                            } else {
                                ""
                            }
                        )
                    } else {
                        String::new()
                    };
                    writeln!(
                        text,
                        "if (guard{n}.{lane}) {{ {destination}.{lane} = value{n}.{lane};{flag} }}"
                    )
                    .unwrap();
                }
            }
            if a[0].kind() == INDEXABLE {
                text.push_str("}\n");
            }
            continue;
        }
        if a[0].kind() == 8 {
            writeln!(text, "output.colorMask |= {}u;", 1u32 << a[0].index()).unwrap();
            if a[0].index() == 0 {
                text.push_str("output.colorWritten = true;\n");
            }
        }
        if a[0].token & 0x00100000 != 0 {
            writeln!(
                text,
                "{destination}.{lanes} = clamp(value{n}.{lanes}, 0.0f, 1.0f);"
            )
            .unwrap();
        } else {
            writeln!(text, "{destination}.{lanes} = value{n}.{lanes};").unwrap();
        }
        if a[0].kind() == INDEXABLE {
            text.push_str("}\n");
        }
    }
    if guarded {
        text.push_str("}\n");
    }
    if region {
        text.push_str("}\n");
    }
    while !frames.is_empty() {
        close(&mut text, &mut frames);
        frames.pop();
    }
    Ok(text)
}
