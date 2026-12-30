use crate::bytecode::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

mod simplify;

pub(crate) struct Routines {
    pub main: Range<usize>,
    pub labels: BTreeMap<usize, Range<usize>>,
}

impl Routines {
    pub fn new(code: &[Instruction], major: u8) -> Result<Self, Error> {
        use Opcode::*;
        let mut result = Self {
            main: 0..code.len(),
            labels: BTreeMap::new(),
        };
        let mut start = 0;
        let mut label = None;
        let mut terminated = false;
        let mut executed = false;
        let mut flow = Vec::new();
        for (at, i) in code.iter().enumerate() {
            let fail = |kind| Error {
                offset: i.offset,
                kind,
            };
            if terminated && i.op != Label {
                return Err(fail(ErrorKind::Flow));
            }
            if !i.op.executable() && i.op != Label && executed {
                return Err(fail(ErrorKind::Domain));
            }
            executed |= i.op.executable();
            let label_mask = if major >= 4 { 0xc7ff } else { 2047 };
            if matches!(i.op, Call | CallNz | Label)
                && (i.predicated() || i.operands[0].token & !label_mask != 0xa0e41000)
            {
                return Err(fail(ErrorKind::Domain));
            }
            match i.op {
                Label => {
                    if !terminated || i.token != 0x0100001e {
                        return Err(fail(ErrorKind::Flow));
                    }
                    if let Some(label) = label {
                        result.labels.insert(label, start..at);
                    } else {
                        result.main = start..at;
                    }
                    let next = i.operands[0].index();
                    if result.labels.contains_key(&next) || label == Some(next) {
                        return Err(fail(ErrorKind::Flow));
                    }
                    label = Some(next);
                    start = at + 1;
                    terminated = false;
                }
                Ret => {
                    if i.token != 28 || !flow.is_empty() {
                        return Err(fail(ErrorKind::Flow));
                    }
                    terminated = true;
                }
                Loop => flow.push(EndLoop),
                While => flow.push(EndWhile),
                Rep => flow.push(EndRep),
                If | IfC | IfZero | IfNonzero => flow.push(EndIf),
                Switch => flow.push(EndSwitch),
                EndLoop | EndRep | EndIf | EndWhile | EndSwitch if flow.pop() != Some(i.op) => {
                    return Err(fail(ErrorKind::Flow));
                }
                Else if flow.last() != Some(&EndIf) => return Err(fail(ErrorKind::Flow)),
                Case | Default if flow.last() != Some(&EndSwitch) => {
                    return Err(fail(ErrorKind::Flow));
                }
                Break | BreakC | BreakP | BreakZero | BreakNonzero
                    if !flow
                        .iter()
                        .any(|op| matches!(op, EndLoop | EndRep | EndWhile | EndSwitch)) =>
                {
                    return Err(fail(ErrorKind::Flow));
                }
                Continue | ContinueZero | ContinueNonzero
                    if !flow.iter().any(|op| matches!(op, EndWhile)) =>
                {
                    return Err(fail(ErrorKind::Flow));
                }
                _ => {}
            }
            if flow.len()
                > if major >= 4 {
                    DX_FLOW_DEPTH
                } else {
                    BRANCH_DEPTH
                }
            {
                return Err(fail(ErrorKind::Flow));
            }
        }
        if let Some(label) = label {
            if !terminated {
                return Err(Error {
                    offset: code.last().unwrap().offset,
                    kind: ErrorKind::Flow,
                });
            }
            result.labels.insert(label, start..code.len());
        }
        if !flow.is_empty() {
            return Err(Error {
                offset: code.last().unwrap().offset,
                kind: ErrorKind::Flow,
            });
        }
        let mut visiting = BTreeSet::new();
        let mut heights = BTreeMap::new();
        let limit = if major >= 4 {
            DX_CALL_DEPTH
        } else {
            CALL_DEPTH
        };
        result.height(code, usize::MAX, 0, limit, &mut visiting, &mut heights)?;
        for &label in result.labels.keys() {
            result.height(code, label, 0, limit, &mut visiting, &mut heights)?;
        }
        Ok(result)
    }

    fn height(
        &self,
        code: &[Instruction],
        label: usize,
        depth: usize,
        limit: usize,
        visiting: &mut BTreeSet<usize>,
        heights: &mut BTreeMap<usize, usize>,
    ) -> Result<usize, Error> {
        let range = if label == usize::MAX {
            Some(&self.main)
        } else {
            self.labels.get(&label)
        }
        .ok_or(Error {
            offset: 0,
            kind: ErrorKind::Flow,
        })?;
        let fail = || Error {
            offset: code.get(range.start).map_or(0, |i| i.offset),
            kind: ErrorKind::Flow,
        };
        if depth > limit || visiting.contains(&label) {
            return Err(fail());
        }
        if let Some(&height) = heights.get(&label) {
            return Ok(height);
        }
        visiting.insert(label);
        let mut height = 0;
        for i in &code[range.clone()] {
            if matches!(i.op, Opcode::Call | Opcode::CallNz) {
                height = height.max(
                    1 + self.height(
                        code,
                        i.operands[0].index(),
                        depth + 1,
                        limit,
                        visiting,
                        heights,
                    )?,
                );
            }
        }
        if height > limit {
            return Err(fail());
        }
        visiting.remove(&label);
        heights.insert(label, height);
        Ok(height)
    }

    pub fn walk<'a>(
        &'a self,
        code: &'a [Instruction],
        range: Range<usize>,
        expand: bool,
    ) -> Walk<'a> {
        Walk {
            routines: self,
            code,
            expand,
            stack: vec![(range, None)],
        }
    }
}

pub(crate) enum Visit {
    Instruction(Instruction),
    Return(Instruction),
}

pub(crate) struct Walk<'a> {
    routines: &'a Routines,
    code: &'a [Instruction],
    expand: bool,
    stack: Vec<(Range<usize>, Option<Instruction>)>,
}

impl Iterator for Walk<'_> {
    type Item = Visit;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (range, caller) = self.stack.last_mut()?;
            if range.start == range.end {
                let caller = *caller;
                self.stack.pop();
                if let Some(caller) = caller {
                    return Some(Visit::Return(caller));
                }
                continue;
            }
            let i = self.code[range.start];
            range.start += 1;
            if matches!(i.op, Opcode::Call | Opcode::CallNz) {
                let range = if self.expand {
                    self.routines.labels[&i.operands[0].index()].clone()
                } else {
                    0..0
                };
                self.stack.push((range, Some(i)));
            }
            return Some(Visit::Instruction(i));
        }
    }
}
