use crate::bytecode::*;
use crate::calls::{Routines, Visit};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Values([u8; 33]);

impl Default for Values {
    fn default() -> Self {
        Self([0; 33])
    }
}

fn register(a: Operand) -> Option<usize> {
    match (a.kind(), a.index()) {
        (0, n @ 0..32) => Some(n),
        (19, 0) => Some(32),
        _ => None,
    }
}

impl Values {
    fn source(&self, a: Operand, lanes: u8) -> bool {
        let mask = a.read_mask(lanes);
        mask == 0
            || a.relative.is_none()
                && (matches!(a.kind(), 2 | 14)
                    || register(a).is_some_and(|r| self.0[r] & mask == mask))
    }

    fn intersect(&mut self, other: Self) {
        for (value, other) in self.0.iter_mut().zip(other.0) {
            *value &= other;
        }
    }

    fn invalidate(&mut self, writes: Self) {
        for (value, writes) in self.0.iter_mut().zip(writes.0) {
            *value &= !writes;
        }
    }

    fn include(&mut self, writes: Self) {
        for (value, writes) in self.0.iter_mut().zip(writes.0) {
            *value |= writes;
        }
    }

    fn writes(i: Instruction) -> Self {
        let mut writes = Self::default();
        if i.writes()
            && let Some(r) = register(i.operands[0])
        {
            writes.0[r] = i.operands[0].mask();
        }
        if i.op == Opcode::Sgn && i.count == 4 {
            for a in &i.operands[2..4] {
                if let Some(r) = register(*a) {
                    writes.0[r] = 15;
                }
            }
        }
        if i.op == Opcode::SinCos
            && i.count == 4
            && let Some(r) = register(i.operands[0])
        {
            writes.0[r] |= 7;
        }
        writes
    }

    fn record(&mut self, i: Instruction, varying: bool, samplers: &[u8]) {
        let mut result = 0;
        let destination = register(i.operands[0]);
        if i.writes() && destination.is_some() && !varying {
            for lane in 0..4 {
                if i.operands[0].mask() & (1 << lane) == 0 {
                    continue;
                }
                let mut component = i;
                component.operands[0].token = (i.operands[0].token & !0xf0000) | (1 << (16 + lane));
                if i.op.matrix().is_some() {
                    let Some(token) = component.operands[2].token.checked_add(lane) else {
                        continue;
                    };
                    component.operands[2].token = token;
                }
                if (0..i.count).all(|at| {
                    let a = component.operands[at];
                    let lanes = component.source_lanes(at, samplers);
                    !i.value_source(at) || a.kind() == 10 || self.source(a, lanes)
                }) && i.predicate.is_none_or(|p| {
                    self.source(p, 1 << lane) && self.0[destination.unwrap()] & (1 << lane) != 0
                }) {
                    result |= 1 << lane;
                }
            }
        }
        self.invalidate(Self::writes(i));
        if let Some(r) = destination {
            self.0[r] |= result;
        }
    }
}

#[derive(Clone, Copy)]
struct Frame {
    entry: Values,
    other: Option<Values>,
    varying: bool,
    loop_offset: Option<usize>,
    exits: Option<Values>,
}

/// A routine's controls must be uniform at every call site. Loop backedges
/// monotonically remove component proofs until every iteration agrees.
pub(crate) fn controls(
    code: &[Instruction],
    routines: &Routines,
) -> Result<BTreeSet<usize>, Error> {
    use Opcode::*;
    if !code.iter().any(|i| {
        matches!(
            i.op,
            Dsx | Dsy | DsxCoarse | DsxFine | DsyCoarse | DsyFine | TexLd | TexLod
        ) && i.operands[1].kind() == 0
    }) || !code
        .iter()
        .any(|i| matches!(i.op, If | IfC | BreakC | BreakP | CallNz) || i.predicated())
    {
        return Ok(BTreeSet::new());
    }
    let mut samplers = [2; 16];
    for i in code {
        if i.op == Dcl
            && i.operands[1].kind() == 10
            && let Some(kind) = samplers.get_mut(i.operands[1].index())
        {
            *kind = sampler_dimension(i.operands[0].token);
        }
    }
    let roots = || {
        std::iter::once((2048, routines.main.clone())).chain(
            routines
                .labels
                .iter()
                .map(|(&label, range)| (label, range.clone())),
        )
    };
    let mut loops: BTreeMap<usize, Values> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut visits = 0;
    for (label, range) in roots() {
        if seen.contains(&label) {
            continue;
        }
        let mut stack = Vec::new();
        for visit in routines.walk(code, range, true) {
            let Visit::Instruction(i) = visit else {
                continue;
            };
            visits += 1;
            if visits > VISITS {
                return Err(Error {
                    offset: i.offset,
                    kind: ErrorKind::Budget,
                });
            }
            match i.op {
                Call | CallNz => {
                    seen.insert(i.operands[0].index());
                }
                Loop | Rep => stack.push(i.offset),
                EndLoop | EndRep => {
                    stack.pop();
                }
                _ => {
                    let writes = Values::writes(i);
                    for &offset in &stack {
                        loops.entry(offset).or_default().include(writes);
                    }
                }
            }
        }
    }
    let mut invalid: BTreeMap<usize, Values> = BTreeMap::new();
    let mut analysis_visits = 0;
    loop {
        let mut changed = false;
        let mut controls = BTreeMap::new();
        seen.clear();
        for (label, range) in roots() {
            if seen.contains(&label) {
                continue;
            }
            let mut values = Values::default();
            let mut frames: Vec<Frame> = Vec::new();
            for visit in routines.walk(code, range, true) {
                let i = match visit {
                    Visit::Instruction(i) => i,
                    Visit::Return(call) => {
                        if call.op == CallNz {
                            values.intersect(frames.pop().unwrap().entry);
                        }
                        continue;
                    }
                };
                analysis_visits += 1;
                if analysis_visits > VISITS {
                    return Err(Error {
                        offset: i.offset,
                        kind: ErrorKind::Budget,
                    });
                }
                let uniform = match i.op {
                    IfC | BreakC => {
                        Some(values.source(i.operands[0], 1) && values.source(i.operands[1], 1))
                    }
                    If | BreakP => Some(values.source(i.operands[0], 1)),
                    CallNz => Some(values.source(i.operands[1], 1)),
                    _ => i.predicate.map(|p| values.source(p, i.predicate_mask())),
                };
                if let Some(uniform) = uniform {
                    controls
                        .entry(i.offset)
                        .and_modify(|old| *old &= uniform)
                        .or_insert(uniform);
                }
                match i.op {
                    Call => {
                        seen.insert(i.operands[0].index());
                    }
                    If | IfC | CallNz | Loop | Rep => {
                        let loop_offset = matches!(i.op, Loop | Rep).then_some(i.offset);
                        if i.op == CallNz {
                            seen.insert(i.operands[0].index());
                        }
                        frames.push(Frame {
                            entry: values,
                            other: None,
                            varying: loop_offset.is_none() && uniform != Some(true),
                            loop_offset,
                            exits: None,
                        });
                        if let Some(lost) = loop_offset.and_then(|offset| invalid.get(&offset)) {
                            values.invalidate(*lost);
                        }
                    }
                    Else => {
                        let frame = frames.last_mut().unwrap();
                        frame.other = Some(values);
                        values = frame.entry;
                    }
                    EndIf => {
                        let frame = frames.pop().unwrap();
                        values.intersect(frame.other.unwrap_or(frame.entry));
                    }
                    EndLoop | EndRep => {
                        let frame = frames.pop().unwrap();
                        if let Some(writes) =
                            frame.loop_offset.and_then(|offset| loops.get(&offset))
                        {
                            let mut lost = frame.entry;
                            lost.invalidate(values);
                            lost.intersect(*writes);
                            let entry = invalid.entry(frame.loop_offset.unwrap()).or_default();
                            let before = *entry;
                            entry.include(lost);
                            changed |= before != *entry;
                            if frame.varying {
                                // Exits at different iterations leave different values.
                                values.invalidate(*writes);
                            }
                        }
                        values.intersect(frame.entry);
                        if let Some(exits) = frame.exits {
                            values.intersect(exits);
                        }
                    }
                    Break | BreakC | BreakP => {
                        let varying = (i.op != Break && uniform != Some(true))
                            || frames.iter().any(|f| f.varying);
                        let frame = frames
                            .iter_mut()
                            .rev()
                            .find(|f| f.loop_offset.is_some())
                            .unwrap();
                        frame.varying |= varying;
                        if let Some(exits) = frame.exits.as_mut() {
                            exits.intersect(values);
                        } else {
                            frame.exits = Some(values);
                        }
                    }
                    _ => values.record(i, frames.iter().any(|f| f.varying), &samplers),
                }
            }
        }
        if !changed {
            return Ok(controls
                .into_iter()
                .filter_map(|(at, uniform)| uniform.then_some(at))
                .collect());
        }
    }
}
