//! Read-only gradients execute before guest flow; temporaries need uniform flow.
use crate::bytecode::*;
use crate::calls::{Routines, Visit};
use crate::program::Program;
use std::collections::BTreeSet;
mod uniform;
pub(crate) use uniform::controls as uniform_controls;

pub(crate) fn divergent_loops(
    code: &[Instruction],
    routines: &Routines,
    uniform: &BTreeSet<usize>,
) -> Result<BTreeSet<usize>, Error> {
    use Opcode::*;
    let mut loops = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut visits = 0u64;
    for (label, range) in std::iter::once((usize::MAX, routines.main.clone())).chain(
        routines
            .labels
            .iter()
            .map(|(&label, range)| (label, range.clone())),
    ) {
        if seen.contains(&label) {
            continue;
        }
        let mut frames = Vec::new();
        for visit in routines.walk(code, range, true) {
            let i = match visit {
                Visit::Instruction(i) => i,
                Visit::Return(_) => {
                    frames.pop();
                    continue;
                }
            };
            visits += 1;
            if visits > VISITS {
                return Err(Error {
                    offset: i.offset,
                    kind: ErrorKind::Budget,
                });
            }
            if matches!(i.op, Call | CallNz) {
                seen.insert(i.operands[0].index());
            }
            match i.op {
                Loop | Rep => frames.push((i.op, i.offset, false)),
                If | IfC | IfZero | IfNonzero => {
                    frames.push((i.op, i.offset, !uniform.contains(&i.offset)))
                }
                Call | CallNz => frames.push((
                    i.op,
                    i.offset,
                    i.op == CallNz && !uniform.contains(&i.offset),
                )),
                EndLoop | EndRep | EndIf => {
                    frames.pop();
                }
                Break | BreakC | BreakP => {
                    let varying = i.op != Break && !uniform.contains(&i.offset);
                    if (varying || frames.iter().any(|f| f.2))
                        && let Some(frame) = frames.iter().rev().find(|f| matches!(f.0, Loop | Rep))
                    {
                        loops.insert(frame.1);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(loops)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Gradient {
    pub(crate) source: Operand,
    pub(crate) lanes: u8,
    axes: u8,
    pub(crate) projected: bool,
    pub(crate) granularity: u8,
}

impl Gradient {
    fn from_instruction(i: Instruction, samplers: &[u8]) -> Option<Self> {
        matches!(
            i.op,
            Opcode::Dsx
                | Opcode::Dsy
                | Opcode::DsxCoarse
                | Opcode::DsxFine
                | Opcode::DsyCoarse
                | Opcode::DsyFine
                | Opcode::TexLd
                | Opcode::TexLod
        )
        .then_some(Self {
            source: i.operands[1],
            axes: match i.op {
                Opcode::Dsx | Opcode::DsxCoarse | Opcode::DsxFine => 1,
                Opcode::Dsy | Opcode::DsyCoarse | Opcode::DsyFine => 2,
                _ => 3,
            },
            lanes: if i.op == Opcode::TexLd && (i.token >> 16) & 255 == 2 {
                i.source_lanes(1, samplers) & !8 // LOD bias is not differentiated.
            } else {
                i.source_lanes(1, samplers)
            },
            projected: i.op == Opcode::TexLd && (i.token >> 16) & 255 == 1,
            granularity: match i.op {
                Opcode::DsxCoarse | Opcode::DsyCoarse => 1,
                Opcode::DsxFine | Opcode::DsyFine => 2,
                _ => 0,
            },
        })
    }
    pub(crate) fn axes(self) -> impl Iterator<Item = char> {
        ['x', 'y']
            .into_iter()
            .enumerate()
            .filter_map(move |(at, axis)| (self.axes & (1 << at) != 0).then_some(axis))
    }
    pub(crate) fn count(self) -> usize {
        if self.source.relative.is_some() {
            10
        } else {
            1
        }
    }
    pub(crate) fn inputs(self, p: &Program) -> Vec<(usize, Operand)> {
        if self.source.relative.is_none() {
            return vec![(0, self.source)];
        }
        p.inputs
            .keys()
            .map(|&r| {
                (
                    r as usize,
                    Operand::from((self.source.token & !0x27ff) | u32::from(r)),
                )
            })
            .collect()
    }
}

pub(crate) fn plan(code: &[Instruction], samplers: &[u8]) -> Vec<Gradient> {
    let mut result: Vec<Gradient> = Vec::new();
    for &i in code {
        if let Some(g) = Gradient::from_instruction(i, samplers) {
            if g.source.kind() == 0 {
                continue;
            }
            if let Some(old) = result.iter_mut().find(|old| {
                old.source == g.source
                    && old.projected == g.projected
                    && old.granularity == g.granularity
            }) {
                old.lanes |= g.lanes;
                old.axes |= g.axes;
            } else {
                result.push(g);
            }
        }
    }
    result
}

pub(crate) fn find(p: &Program, i: Instruction) -> Option<(usize, Gradient)> {
    let g = Gradient::from_instruction(i, &p.sampler_types)?;
    p.gradients
        .iter()
        .position(|old| old.matches(g))
        .map(|index| (index, g))
}

impl Gradient {
    fn matches(self, other: Self) -> bool {
        self.source == other.source
            && self.projected == other.projected
            && self.granularity == other.granularity
            && self.lanes & other.lanes == other.lanes
    }
}

pub(crate) fn cost(code: &[Instruction]) -> u32 {
    let mut samplers = [2; 16];
    for i in code {
        if i.op == Opcode::Dcl
            && i.operands[1].kind() == 10
            && let Some(kind) = samplers.get_mut(i.operands[1].index())
        {
            *kind = sampler_dimension(i.operands[0].token);
        }
    }
    plan(code, &samplers)
        .iter()
        .map(|g| 2 * g.axes.count_ones() * g.count() as u32)
        .sum()
}

#[cfg(test)]
mod tests;
