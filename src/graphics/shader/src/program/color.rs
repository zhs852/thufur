use crate::bytecode::{DX_FLOW_DEPTH, Instruction, Opcode};

#[derive(Clone, Copy)]
enum Flow {
    Empty,
    Branch {
        entry: u8,
        first: Option<u8>,
    },
    Loop {
        entry: u8,
        breaks: u8,
    },
    Switch {
        entry: u8,
        breaks: u8,
        default: bool,
    },
}

pub(super) fn conditional_color(code: &[Instruction]) -> bool {
    use Opcode::*;
    if !code.iter().any(|i| {
        i.predicated()
            || matches!(
                i.op,
                If | IfC
                    | IfZero
                    | IfNonzero
                    | Loop
                    | While
                    | Exit
                    | Rep
                    | Call
                    | CallNz
                    | Label
                    | Switch
            )
    }) {
        return false;
    }
    if code.iter().any(|i| matches!(i.op, Call | CallNz | Label)) {
        return true;
    }
    // Track possible unwritten/written paths. A predicated write cannot remove
    // an unwritten path. Discarded fragments have no color/depth side effects.
    const UNWRITTEN: u8 = 1;
    const WRITTEN: u8 = 2;
    let mut paths = UNWRITTEN;
    let mut exits = 0;
    let mut flow = [Flow::Empty; DX_FLOW_DEPTH];
    let mut depth = 0;
    for &i in code {
        if paths != 0
            && i.writes()
            && i.operands[0].kind() == 8
            && i.operands[0].index() == 0
            && i.operands[0].mask() != 0
        {
            paths = if i.predicated() {
                paths | WRITTEN
            } else {
                WRITTEN
            };
        }
        let pushed = match i.op {
            If | IfC | IfZero | IfNonzero => Some(Flow::Branch {
                entry: paths,
                first: None,
            }),
            Loop | While | Rep => Some(Flow::Loop {
                entry: paths,
                breaks: 0,
            }),
            Switch => {
                let entry = paths;
                paths = 0;
                Some(Flow::Switch {
                    entry,
                    breaks: 0,
                    default: false,
                })
            }
            _ => None,
        };
        if let Some(frame) = pushed {
            let Some(slot) = flow.get_mut(depth) else {
                return true;
            };
            *slot = frame;
            depth += 1;
            continue;
        }
        match i.op {
            Ret | Exit => {
                exits |= paths;
                paths = 0;
            }
            Else => {
                let Some(Flow::Branch { entry, first }) = flow[..depth].last_mut() else {
                    return true;
                };
                *first = Some(paths);
                paths = *entry;
            }
            Case | Default => {
                let Some(Flow::Switch { entry, default, .. }) = flow[..depth].last_mut() else {
                    return true;
                };
                *default |= i.op == Default;
                paths |= *entry;
            }
            Break | BreakC | BreakP | BreakZero | BreakNonzero => {
                let Some(frame) = flow[..depth]
                    .iter_mut()
                    .rev()
                    .find(|f| matches!(f, Flow::Loop { .. } | Flow::Switch { .. }))
                else {
                    return true;
                };
                match frame {
                    Flow::Loop { breaks, .. } | Flow::Switch { breaks, .. } => *breaks |= paths,
                    _ => unreachable!(),
                }
                if i.op == Break {
                    paths = 0;
                }
            }
            Continue => paths = 0,
            EndIf | EndLoop | EndWhile | EndRep | EndSwitch => {
                let Some(last) = depth.checked_sub(1) else {
                    return true;
                };
                depth = last;
                match (i.op, flow[last]) {
                    (EndIf, Flow::Branch { entry, first }) => paths |= first.unwrap_or(entry),
                    // A DX loop repeats until a break, so only its breaks
                    // leave it: the end of its body goes round again.
                    (EndWhile, Flow::Loop { breaks, .. }) => paths = breaks,
                    (EndLoop | EndRep, Flow::Loop { entry, breaks }) => {
                        // Conservatively include zero iterations; a later
                        // unconditional write can still establish all exits.
                        paths |= entry | breaks;
                    }
                    (
                        EndSwitch,
                        Flow::Switch {
                            entry,
                            breaks,
                            default,
                        },
                    ) => paths |= breaks | if default { 0 } else { entry },
                    _ => return true,
                }
            }
            _ => {}
        }
    }
    exits |= paths;
    depth != 0 || exits == 0 || exits & UNWRITTEN != 0
}

#[cfg(test)]
mod tests {
    use crate::program::{PIXEL_CONDITIONAL_COLOR, pixel_profile};

    fn operand(kind: u32, dimensions: u32, components: u32) -> u32 {
        components | kind << 12 | dimensions << 20
    }

    fn instruction(opcode: u32, rest: &[u32]) -> Vec<u32> {
        let mut words = vec![opcode | (rest.len() as u32 + 1) << 24];
        words.extend_from_slice(rest);
        words
    }

    /// `loop; if_nz r0.x; [mov o0]; ret|break; else; continue; endif;
    /// endloop; [mov o0]; ret`: the shape a lowered DXIL region takes.
    fn looped(write_inside: bool) -> Vec<u8> {
        const MASK: u32 = 2 | 15 << 4;
        const X: u32 = 2 | 2 << 2;
        let zeros = [2 | 4 << 12, 0, 0, 0, 0];
        let mut write = vec![operand(2, 1, MASK), 0];
        write.extend(zeros);
        let mut code = vec![0x50, 0];
        code.extend(instruction(101, &[operand(2, 1, MASK), 0]));
        code.extend(instruction(104, &[1]));
        code.extend(instruction(48, &[]));
        code.extend(instruction(31 | 1 << 18, &[operand(0, 1, X), 0]));
        if write_inside {
            code.extend(instruction(54, &write));
            code.extend(instruction(62, &[]));
        } else {
            code.extend(instruction(2, &[]));
        }
        code.extend(instruction(18, &[]));
        code.extend(instruction(7, &[]));
        code.extend(instruction(21, &[]));
        code.extend(instruction(22, &[]));
        if !write_inside {
            code.extend(instruction(54, &write));
        }
        code.extend(instruction(62, &[]));
        code[1] = code.len() as u32;
        code.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn a_dx_loop_leaves_only_through_its_breaks() {
        // Its only exit follows the write, or its only break precedes one.
        for write_inside in [true, false] {
            let profile = pixel_profile(&looped(write_inside)).unwrap();
            assert_eq!(profile & PIXEL_CONDITIONAL_COLOR, 0, "{write_inside}");
        }
    }
}
