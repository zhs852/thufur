use super::{Emitter, failure};
use crate::bytecode::{Error, Instruction, Opcode};
use rspirv::dr::Operand;
use rspirv::spirv::{self, Word};

pub(super) enum Frame {
    If {
        otherwise: Word,
        merge: Word,
        split: bool,
    },
    Loop {
        header: Word,
        next: Word,
        merge: Word,
        counter: Option<Word>,
        saved: Option<Word>,
    },
    Switch {
        merge: Word,
        cases: Vec<Word>,
        began: usize,
    },
}

impl Emitter<'_> {
    fn open(&mut self, condition: Word, frames: &mut Vec<Frame>) -> Result<(), Error> {
        let (then, otherwise, merge) = (self.b.id(), self.b.id(), self.b.id());
        self.b
            .selection_merge(merge, spirv::SelectionControl::NONE)
            .map_err(|_| failure())?;
        self.b
            .branch_conditional(condition, then, otherwise, [])
            .map_err(|_| failure())?;
        self.block(then)?;
        frames.push(Frame::If {
            otherwise,
            merge,
            split: false,
        });
        Ok(())
    }

    fn break_target(frames: &[Frame]) -> Result<Word, Error> {
        frames
            .iter()
            .rev()
            .find_map(|frame| match frame {
                Frame::Loop { merge, .. } | Frame::Switch { merge, .. } => Some(*merge),
                Frame::If { .. } => None,
            })
            .ok_or_else(failure)
    }

    fn continue_target(frames: &[Frame]) -> Result<Word, Error> {
        frames
            .iter()
            .rev()
            .find_map(|frame| match frame {
                Frame::Loop { next, .. } => Some(*next),
                _ => None,
            })
            .ok_or_else(failure)
    }

    fn branch_when(&mut self, condition: Word, target: Word) -> Result<(), Error> {
        let (leave, merge) = (self.b.id(), self.b.id());
        self.b
            .selection_merge(merge, spirv::SelectionControl::NONE)
            .map_err(|_| failure())?;
        self.b
            .branch_conditional(condition, leave, merge, [])
            .map_err(|_| failure())?;
        self.block(leave)?;
        self.branch(target)?;
        self.block(merge)
    }

    fn leave(&mut self, target: Word) -> Result<(), Error> {
        self.branch(target)?;
        let unreachable = self.b.id();
        self.block(unreachable)
    }

    fn test(&mut self, value: Option<Word>, nonzero: bool) -> Result<Word, Error> {
        let x = self.lane(self.t.float, value.ok_or_else(failure)?, 0)?;
        let bits = self
            .b
            .bitcast(self.t.uint, None, x)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        if nonzero {
            self.b.i_not_equal(self.t.boolean, None, bits, zero)
        } else {
            self.b.i_equal(self.t.boolean, None, bits, zero)
        }
        .map_err(|_| failure())
    }

    fn open_loop(&mut self, counter: Option<(Word, Word)>) -> Result<(Word, Word, Word), Error> {
        let (header, body, next, merge) = (self.b.id(), self.b.id(), self.b.id(), self.b.id());
        self.branch(header)?;
        self.block(header)?;
        // The merge must be the block's second-to-last instruction.
        let running = match counter {
            Some((counter, count)) => {
                let iteration = self.load(self.t.int, counter)?;
                let running = self
                    .b
                    .s_less_than(self.t.boolean, None, iteration, count)
                    .map_err(|_| failure())?;
                Some(running)
            }
            None => None,
        };
        self.b
            .loop_merge(merge, next, spirv::LoopControl::NONE, [])
            .map_err(|_| failure())?;
        match running {
            Some(running) => self
                .b
                .branch_conditional(running, body, merge, [])
                .map_err(|_| failure())?,
            None => self.branch(body)?,
        }
        self.block(body)?;
        Ok((header, next, merge))
    }

    fn open_switch(
        &mut self,
        selector: Option<Word>,
        code: &[Instruction],
        frames: &mut Vec<Frame>,
    ) -> Result<(), Error> {
        let x = self.lane(self.t.float, selector.ok_or_else(failure)?, 0)?;
        let selector = self
            .b
            .bitcast(self.t.uint, None, x)
            .map_err(|_| failure())?;
        let merge = self.b.id();
        let (mut depth, mut cases, mut default, mut targets) = (0, Vec::new(), None, Vec::new());
        for i in code {
            match i.op {
                Opcode::Switch => depth += 1,
                Opcode::EndSwitch if depth == 0 => break,
                Opcode::EndSwitch => depth -= 1,
                Opcode::Case | Opcode::Default if depth == 0 => {
                    let label = self.b.id();
                    cases.push(label);
                    if i.op == Opcode::Default {
                        default = Some(label);
                    } else {
                        targets.push((Operand::LiteralBit32(i.operands[0].token), label));
                    }
                }
                _ => {}
            }
        }
        self.b
            .selection_merge(merge, spirv::SelectionControl::NONE)
            .map_err(|_| failure())?;
        self.b
            .switch(selector, default.unwrap_or(merge), targets)
            .map_err(|_| failure())?;
        let unreachable = self.b.id();
        self.block(unreachable)?;
        frames.push(Frame::Switch {
            merge,
            cases,
            began: 0,
        });
        Ok(())
    }

    fn comparison(&mut self, i: &Instruction, sources: &[Option<Word>; 5]) -> Result<Word, Error> {
        let (Some(left), Some(right)) = (sources[0], sources[1]) else {
            return Err(failure());
        };
        let left = self.lane(self.t.float, left, 0)?;
        let right = self.lane(self.t.float, right, 0)?;
        self.compare(self.t.boolean, (i.token >> 16) & 7, left, right)
    }

    pub(super) fn flow(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
        frames: &mut Vec<Frame>,
        routines: &std::collections::BTreeMap<usize, Word>,
        rest: &[Instruction],
    ) -> Result<bool, Error> {
        use Opcode::*;
        let a = i.operands;
        match i.op {
            If => {
                let condition = self.condition(a[0])?;
                self.open(condition, frames)?;
            }
            IfC => {
                let condition = self.comparison(i, sources)?;
                self.open(condition, frames)?;
            }
            Else => {
                let Some(Frame::If {
                    otherwise,
                    merge,
                    split,
                }) = frames.last_mut()
                else {
                    return Err(failure());
                };
                if std::mem::replace(split, true) {
                    return Err(failure());
                }
                let (otherwise, merge) = (*otherwise, *merge);
                self.branch(merge)?;
                self.block(otherwise)?;
            }
            EndIf => {
                let Some(Frame::If {
                    otherwise,
                    merge,
                    split,
                }) = frames.pop()
                else {
                    return Err(failure());
                };
                self.branch(merge)?;
                if !split {
                    self.block(otherwise)?;
                    self.branch(merge)?;
                }
                self.block(merge)?;
            }
            Loop | Rep => {
                let integer = self.integer_register(a[usize::from(i.op == Loop)].index())?;
                let count = self.lane(self.t.int, integer, 0)?;
                let saved = if i.op == Loop {
                    Some(self.load(self.t.int, self.r.loop_counter)?)
                } else {
                    None
                };
                let zero = self.int(0);
                let counter = self.private(self.t.int, zero);
                self.store(counter, zero)?;
                let (header, next, merge) = self.open_loop(Some((counter, count)))?;
                if i.op == Loop {
                    let iteration = self.load(self.t.int, counter)?;
                    let first = self.lane(self.t.int, integer, 1)?;
                    let step = self.lane(self.t.int, integer, 2)?;
                    let offset = self
                        .b
                        .i_mul(self.t.int, None, iteration, step)
                        .map_err(|_| failure())?;
                    let register = self
                        .b
                        .i_add(self.t.int, None, first, offset)
                        .map_err(|_| failure())?;
                    self.store(self.r.loop_counter, register)?;
                }
                frames.push(Frame::Loop {
                    header,
                    next,
                    merge,
                    counter: Some(counter),
                    saved,
                });
            }
            While => {
                let (header, next, merge) = self.open_loop(None)?;
                frames.push(Frame::Loop {
                    header,
                    next,
                    merge,
                    counter: None,
                    saved: None,
                });
            }
            EndLoop | EndRep | EndWhile => {
                let Some(Frame::Loop {
                    header,
                    next,
                    merge,
                    counter,
                    saved,
                }) = frames.pop()
                else {
                    return Err(failure());
                };
                if counter.is_some() != (i.op != EndWhile) {
                    return Err(failure());
                }
                self.branch(next)?;
                self.block(next)?;
                if let Some(counter) = counter {
                    let iteration = self.load(self.t.int, counter)?;
                    let one = self.int(1);
                    let iteration = self
                        .b
                        .i_add(self.t.int, None, iteration, one)
                        .map_err(|_| failure())?;
                    self.store(counter, iteration)?;
                }
                self.branch(header)?;
                self.block(merge)?;
                if let Some(saved) = saved {
                    self.store(self.r.loop_counter, saved)?;
                }
            }
            Break => self.leave(Self::break_target(frames)?)?,
            Continue => self.leave(Self::continue_target(frames)?)?,
            BreakC | BreakP | BreakZero | BreakNonzero | ContinueZero | ContinueNonzero => {
                let condition = match i.op {
                    BreakC => self.comparison(i, sources)?,
                    BreakP => self.condition(a[0])?,
                    _ => self.test(sources[0], matches!(i.op, BreakNonzero | ContinueNonzero))?,
                };
                let target = if matches!(i.op, ContinueZero | ContinueNonzero) {
                    Self::continue_target(frames)?
                } else {
                    Self::break_target(frames)?
                };
                self.branch_when(condition, target)?;
            }
            IfZero | IfNonzero => {
                let condition = self.test(sources[0], i.op == IfNonzero)?;
                self.open(condition, frames)?;
            }
            DiscardZero | DiscardNonzero => {
                let condition = self.test(sources[0], i.op == DiscardNonzero)?;
                self.kill_when(condition)?;
            }
            Switch => self.open_switch(sources[0], rest, frames)?,
            Case | Default => {
                let Some(Frame::Switch { cases, began, .. }) = frames.last_mut() else {
                    return Err(failure());
                };
                let label = *cases.get(*began).ok_or_else(failure)?;
                *began += 1;
                // A case that does not break falls through to the next.
                self.branch(label)?;
                self.block(label)?;
            }
            EndSwitch => {
                let Some(Frame::Switch {
                    merge,
                    cases,
                    began,
                }) = frames.pop()
                else {
                    return Err(failure());
                };
                if began != cases.len() {
                    return Err(failure());
                }
                self.branch(merge)?;
                self.block(merge)?;
            }
            Exit => {
                self.b.ret().map_err(|_| failure())?;
                let unreachable = self.b.id();
                self.block(unreachable)?;
            }
            Call | CallNz => {
                let &routine = routines.get(&a[0].index()).ok_or_else(failure)?;
                let call = |e: &mut Self| {
                    e.b.function_call(e.t.void, None, routine, [])
                        .map(|_| ())
                        .map_err(|_| failure())
                };
                if i.op == CallNz {
                    let condition = self.condition(a[1])?;
                    self.when(condition, call)?;
                } else {
                    call(self)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
