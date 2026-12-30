use super::{Effects, boolean};
use crate::bytecode::{Instruction, Opcode};
use crate::calls::Routines;
use std::collections::BTreeMap;

pub(in crate::validate) fn effects(
    code: &[Instruction],
    routines: &Routines,
) -> BTreeMap<usize, Effects> {
    if !code
        .iter()
        .any(|i| matches!(i.op, Opcode::Loop | Opcode::Rep))
        || !code.iter().any(|&i| Effects::instruction(i).is_some())
    {
        return BTreeMap::new();
    }
    let mut counts = [None; 16];
    let mut booleans = [None; 16];
    for i in code {
        if i.op == Opcode::DefI
            && let Some(count) = counts.get_mut(i.operands[0].index())
        {
            *count = Some(i.operands[1].token);
        }
        if i.op == Opcode::DefB
            && let Some(value) = booleans.get_mut(i.operands[0].index())
        {
            *value = Some(i.operands[1].token != 0);
        }
    }
    let mut summaries = BTreeMap::new();
    let mut loops = BTreeMap::new();
    collect(
        code,
        routines,
        &counts,
        &booleans,
        2048,
        &mut summaries,
        &mut loops,
    );
    for &label in routines.labels.keys() {
        collect(
            code,
            routines,
            &counts,
            &booleans,
            label,
            &mut summaries,
            &mut loops,
        );
    }
    loops
}

fn collect(
    code: &[Instruction],
    routines: &Routines,
    counts: &[Option<u32>; 16],
    booleans: &[Option<bool>; 16],
    label: usize,
    summaries: &mut BTreeMap<usize, Option<Effects>>,
    loops: &mut BTreeMap<usize, Effects>,
) -> Option<Effects> {
    if let Some(effects) = summaries.get(&label) {
        return *effects;
    }
    let range = if label == 2048 {
        &routines.main
    } else {
        &routines.labels[&label]
    };
    let mut summary: Option<Effects> = None;
    let mut frames = Vec::new();
    for &i in &code[range.clone()] {
        match i.op {
            Opcode::Loop | Opcode::Rep => {
                let register = i.operands[usize::from(i.op == Opcode::Loop)].index();
                frames.push(Frame::Loop(
                    i.offset,
                    counts.get(register) == Some(&Some(0)),
                ));
            }
            Opcode::If | Opcode::IfC => {
                frames.push(Frame::Branch(
                    if i.op == Opcode::If {
                        boolean(i.operands[0], booleans)
                    } else {
                        None
                    },
                    false,
                ));
            }
            Opcode::Else => {
                if let Some(Frame::Branch(_, arm)) = frames.last_mut() {
                    *arm = true;
                }
            }
            Opcode::EndLoop | Opcode::EndRep | Opcode::EndIf => {
                frames.pop();
            }
            _ if frames.iter().any(|frame| match frame {
                Frame::Loop(_, zero) => *zero,
                Frame::Branch(value, arm) => *value == Some(*arm),
            }) => {}
            _ => {
                let effects =
                    if i.op == Opcode::CallNz && boolean(i.operands[1], booleans) == Some(false) {
                        None
                    } else if matches!(i.op, Opcode::Call | Opcode::CallNz) {
                        collect(
                            code,
                            routines,
                            counts,
                            booleans,
                            i.operands[0].index(),
                            summaries,
                            loops,
                        )
                    } else {
                        Effects::instruction(i)
                    };
                if let Some(effects) = effects {
                    summary.get_or_insert_default().include(&effects);
                    for frame in &frames {
                        if let Frame::Loop(offset, _) = frame {
                            loops.entry(*offset).or_default().include(&effects);
                        }
                    }
                }
            }
        }
    }
    summaries.insert(label, summary);
    summary
}

enum Frame {
    Loop(usize, bool),
    Branch(Option<bool>, bool),
}
