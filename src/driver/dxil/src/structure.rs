//! Structures a reducible CFG after Ramsey's "Beyond Relooper", except loop
//! exits are placed after the loop rather than inside its body so all threads
//! reconverge before any post-loop barrier.
use crate::module::{BasicBlock, Instruction, ValueId};
use crate::{Error, Result};

pub type Label = u32;

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    Code(u32),
    Edge {
        from: u32,
        to: u32,
    },
    If {
        condition: ValueId,
        then: Vec<Statement>,
        otherwise: Vec<Statement>,
    },
    Switch {
        condition: ValueId,
        cases: Vec<(Vec<ValueId>, Vec<Statement>)>,
        default: Vec<Statement>,
    },
    /// Runs until something leaves; `exits` names regions that end where it
    /// does, so a plain break of the loop leaves them too.
    Loop {
        label: Label,
        body: Vec<Statement>,
        exits: Vec<Label>,
    },
    Region {
        label: Label,
        body: Vec<Statement>,
    },
    Break(Label),
    Continue(Label),
    Return,
}

struct Graph<'a> {
    blocks: &'a [BasicBlock],
    order: Vec<usize>,
    headers: Vec<bool>,
    breaks: Vec<bool>,
    /// Merge children and loop exits, each in reverse postorder.
    merges: Vec<Vec<u32>>,
    after: Vec<Vec<u32>>,
}

const UNREACHED: usize = usize::MAX;

fn terminator(block: &BasicBlock) -> Result<&Instruction> {
    block
        .instructions
        .last()
        .map(|located| &located.instruction)
        .ok_or(Error::Malformed("empty block"))
}

impl<'a> Graph<'a> {
    fn new(blocks: &'a [BasicBlock]) -> Result<Self> {
        if blocks.is_empty() {
            return Err(Error::Malformed("no blocks"));
        }
        let count = blocks.len();
        let successors = |block: usize| -> Result<Vec<u32>> {
            let targets = terminator(&blocks[block])?.successors();
            if targets.iter().any(|&target| target as usize >= count) {
                return Err(Error::Malformed("branch target"));
            }
            Ok(targets)
        };
        // Depth first without recursion, since a shader may hold many blocks.
        let mut predecessors = vec![Vec::new(); count];
        let mut seen = vec![false; count];
        let mut postorder = Vec::with_capacity(count);
        let mut stack = vec![(0u32, successors(0)?, 0usize)];
        seen[0] = true;
        while let Some((block, targets, next)) = stack.last_mut() {
            if let Some(&target) = targets.get(*next) {
                *next += 1;
                predecessors[target as usize].push(*block);
                if !seen[target as usize] {
                    seen[target as usize] = true;
                    let more = successors(target as usize)?;
                    stack.push((target, more, 0));
                }
            } else {
                postorder.push(*block);
                stack.pop();
            }
        }
        let mut order = vec![UNREACHED; count];
        for (position, &block) in postorder.iter().rev().enumerate() {
            order[block as usize] = position;
        }
        // Cooper, Harvey and Kennedy's iteration.
        let mut dominator = vec![u32::MAX; count];
        dominator[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &block in postorder.iter().rev().skip(1) {
                let mut best = u32::MAX;
                for &p in &predecessors[block as usize] {
                    if dominator[p as usize] == u32::MAX {
                        continue;
                    }
                    best = if best == u32::MAX {
                        p
                    } else {
                        let (mut a, mut b) = (best, p);
                        while a != b {
                            while order[a as usize] > order[b as usize] {
                                a = dominator[a as usize];
                            }
                            while order[b as usize] > order[a as usize] {
                                b = dominator[b as usize];
                            }
                        }
                        a
                    };
                }
                if dominator[block as usize] != best {
                    dominator[block as usize] = best;
                    changed = true;
                }
            }
        }
        let dominates = |a: u32, mut b: u32| {
            while b != a {
                if b == 0 {
                    return false;
                }
                b = dominator[b as usize];
            }
            true
        };
        let mut headers = vec![false; count];
        let mut breaks = vec![false; count];
        for &block in &postorder {
            let block = block as usize;
            let mut forward = 0;
            for &p in &predecessors[block] {
                if order[p as usize] < order[block] {
                    forward += 1;
                } else if dominates(block as u32, p) {
                    headers[block] = true;
                } else {
                    return Err(Error::Unsupported("irreducible control flow"));
                }
            }
            breaks[block] = forward >= 2;
        }
        // Reverse postorder visits outer loops first so a shared exit lands
        // after the outermost loop.
        let mut loops = Vec::new();
        for &block in postorder.iter().rev() {
            let header = block as usize;
            if !headers[header] {
                continue;
            }
            let mut inside = vec![false; count];
            inside[header] = true;
            let mut pending: Vec<u32> = predecessors[header]
                .iter()
                .copied()
                .filter(|&p| dominates(block, p))
                .collect();
            while let Some(block) = pending.pop() {
                if !inside[block as usize] {
                    inside[block as usize] = true;
                    pending.extend(&predecessors[block as usize]);
                }
            }
            loops.push((header, inside));
        }
        let mut merges = vec![Vec::new(); count];
        let mut after = vec![Vec::new(); count];
        for &block in postorder.iter().rev().skip(1) {
            let index = block as usize;
            let parent = dominator[index] as usize;
            if let Some((header, _)) = loops
                .iter()
                .find(|(_, inside)| inside[parent] && !inside[index])
            {
                breaks[index] = true;
                after[*header].push(block);
            } else if breaks[index] {
                merges[parent].push(block);
            }
        }
        Ok(Self {
            blocks,
            order,
            headers,
            breaks,
            merges,
            after,
        })
    }

    fn tree(&self, block: u32, out: &mut Vec<Statement>) -> Result<()> {
        let index = block as usize;
        let body =
            |out: &mut Vec<_>| self.regions(&self.merges[index], out, |out| self.block(block, out));
        if !self.headers[index] {
            return body(out);
        }
        self.regions(&self.after[index], out, |out| {
            let mut statements = Vec::new();
            body(&mut statements)?;
            out.push(Statement::Loop {
                label: block,
                body: statements,
                exits: Vec::new(),
            });
            Ok(())
        })
    }

    /// A branch to a target leaves its region and runs the block just
    /// outside it. The latest target encloses all the earlier regions.
    fn regions(
        &self,
        targets: &[u32],
        out: &mut Vec<Statement>,
        emit: impl FnOnce(&mut Vec<Statement>) -> Result<()>,
    ) -> Result<()> {
        let Some((&last, earlier)) = targets.split_last() else {
            return emit(out);
        };
        let mut body = Vec::new();
        emit(&mut body)?;
        for &label in earlier {
            let inner = core::mem::take(&mut body);
            body.push(Statement::Region { label, body: inner });
            self.tree(label, &mut body)?;
        }
        out.push(Statement::Region { label: last, body });
        self.tree(last, out)
    }

    fn block(&self, block: u32, out: &mut Vec<Statement>) -> Result<()> {
        out.push(Statement::Code(block));
        match terminator(&self.blocks[block as usize])? {
            Instruction::Branch { target } => self.branch(block, *target, out),
            Instruction::CondBranch {
                condition,
                then,
                otherwise,
            } => {
                let (mut yes, mut no) = (Vec::new(), Vec::new());
                self.branch(block, *then, &mut yes)?;
                self.branch(block, *otherwise, &mut no)?;
                out.push(Statement::If {
                    condition: *condition,
                    then: yes,
                    otherwise: no,
                });
                Ok(())
            }
            Instruction::Switch {
                condition,
                default,
                cases,
            } => {
                let mut groups: Vec<(Vec<ValueId>, u32)> = Vec::new();
                for &(value, target) in cases {
                    match groups.iter_mut().find(|(_, t)| *t == target) {
                        Some((values, _)) => values.push(value),
                        None => groups.push((vec![value], target)),
                    }
                }
                let mut arms = Vec::new();
                for (values, target) in groups {
                    let mut arm = Vec::new();
                    self.branch(block, target, &mut arm)?;
                    arms.push((values, arm));
                }
                let mut otherwise = Vec::new();
                self.branch(block, *default, &mut otherwise)?;
                out.push(Statement::Switch {
                    condition: *condition,
                    cases: arms,
                    default: otherwise,
                });
                Ok(())
            }
            Instruction::Return => {
                out.push(Statement::Return);
                Ok(())
            }
            Instruction::Unreachable => Ok(()),
            _ => Err(Error::Malformed("block without a terminator")),
        }
    }

    fn branch(&self, from: u32, to: u32, out: &mut Vec<Statement>) -> Result<()> {
        out.push(Statement::Edge { from, to });
        if self.order[to as usize] <= self.order[from as usize] {
            out.push(Statement::Continue(to));
        } else if self.breaks[to as usize] {
            out.push(Statement::Break(to));
        } else {
            self.tree(to, out)?;
        }
        Ok(())
    }
}

fn breaks(statements: &[Statement], label: Label) -> bool {
    statements.iter().any(|statement| match statement {
        Statement::Break(target) => *target == label,
        Statement::If {
            then, otherwise, ..
        } => breaks(then, label) || breaks(otherwise, label),
        Statement::Switch { cases, default, .. } => {
            breaks(default, label) || cases.iter().any(|(_, arm)| breaks(arm, label))
        }
        Statement::Loop { body, exits, .. } => !exits.contains(&label) && breaks(body, label),
        Statement::Region { body, .. } => breaks(body, label),
        _ => false,
    })
}

fn drop_tail_breaks(statements: &mut Vec<Statement>, labels: &mut Vec<Label>) {
    loop {
        match statements.last_mut() {
            Some(Statement::Break(label)) if labels.contains(label) => {
                statements.pop();
                // What came before an edge's break still has to run.
                continue;
            }
            Some(Statement::If {
                then, otherwise, ..
            }) => {
                drop_tail_breaks(then, labels);
                drop_tail_breaks(otherwise, labels);
            }
            Some(Statement::Switch { cases, default, .. }) => {
                for (_, arm) in cases {
                    drop_tail_breaks(arm, labels);
                }
                drop_tail_breaks(default, labels);
            }
            Some(Statement::Region { label, body }) => {
                labels.push(*label);
                drop_tail_breaks(body, labels);
                labels.pop();
            }
            _ => {}
        }
        return;
    }
}

fn absorb_exits(statements: &mut [Statement], label: Label) {
    if let Some(Statement::Loop { exits, .. }) = statements.last_mut() {
        exits.push(label);
    } else if let Some(Statement::Region { body, .. }) = statements.last_mut() {
        absorb_exits(body, label);
    }
}

fn simplify(statements: Vec<Statement>) -> Vec<Statement> {
    let mut out = Vec::with_capacity(statements.len());
    for statement in statements {
        match statement {
            Statement::If {
                condition,
                then,
                otherwise,
            } => out.push(Statement::If {
                condition,
                then: simplify(then),
                otherwise: simplify(otherwise),
            }),
            Statement::Switch {
                condition,
                cases,
                default,
            } => out.push(Statement::Switch {
                condition,
                cases: cases
                    .into_iter()
                    .map(|(v, arm)| (v, simplify(arm)))
                    .collect(),
                default: simplify(default),
            }),
            Statement::Loop { label, body, exits } => out.push(Statement::Loop {
                label,
                body: simplify(body),
                exits,
            }),
            Statement::Region { label, body } => {
                let mut body = simplify(body);
                drop_tail_breaks(&mut body, &mut vec![label]);
                absorb_exits(&mut body, label);
                if breaks(&body, label) {
                    out.push(Statement::Region { label, body });
                } else {
                    out.extend(body);
                }
            }
            other => out.push(other),
        }
    }
    out
}

pub fn structure(blocks: &[BasicBlock]) -> Result<Vec<Statement>> {
    let graph = Graph::new(blocks)?;
    let mut out = Vec::new();
    graph.tree(0, &mut out)?;
    Ok(simplify(out))
}
