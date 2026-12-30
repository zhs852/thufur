//! Lane-flag control flow for a pixel shader's wave operations.
//!
//! Metal's fragment compiler runs a branch or a loop body for lanes the
//! program is not on and keeps them in its SIMD-group functions: a ballot in a
//! branch counts every lane of the group, and lanes that left a loop still
//! vote in its later iterations (macOS 27.2, Apple M5; compute kernels keep
//! the active lanes). Godot's cluster pass loops on `WaveReadLaneFirst` until
//! a lane reads its own value, which then never happens and the GPU drops the
//! command buffer. Where such a shader's wave operations meet its control
//! flow, every lane runs the whole program instead: `thufur_on` marks the
//! lanes the program is on, guards each instruction's effects and masks each
//! wave operation's operands, and a loop runs until no lane is left in it.
//! A construct with no such operation that no lane leaves early keeps its
//! own control flow under one guard: most of a scene shader's work lies in
//! them.
use super::failure;
use crate::bytecode::*;
use crate::program::Program;
use std::fmt::Write;

/// An open construct, named by its instruction's index.
#[derive(Clone, Copy)]
enum Frame {
    If(usize),
    Loop(usize),
    Switch(usize),
}

pub(super) struct Lockstep {
    frames: Vec<Frame>,
    returning: bool,
    /// The last instruction of the construct that keeps its control flow.
    native: Option<usize>,
}

fn over_lanes(op: Opcode) -> bool {
    op.wave() && !crate::dx::wave::quad(op) && op != Opcode::WaveIsHelper
}

pub(super) fn applies(p: &Program, code: &[Instruction]) -> bool {
    use Opcode::*;
    p.stage == Stage::Fragment
        && p.dx.is_some()
        && p.routines.labels.is_empty()
        && code.iter().any(|i| over_lanes(i.op))
        && code
            .iter()
            .any(|i| matches!(i.op, IfZero | IfNonzero | While | Switch | Exit))
}

impl Lockstep {
    pub(super) fn new(returning: bool, text: &mut String) -> Self {
        text.push_str("bool thufur_on = true;\n");
        Lockstep {
            frames: Vec::new(),
            returning,
            native: None,
        }
    }

    pub(super) fn native(&mut self, code: &[Instruction], n: usize) -> bool {
        if let Some(end) = self.native {
            if n == end {
                self.native = None;
            }
            return true;
        }
        if matches!(
            code[n].op,
            Opcode::IfZero | Opcode::IfNonzero | Opcode::While | Opcode::Switch
        ) && let Some(end) = closed(code, n)
        {
            self.native = Some(end);
            return true;
        }
        false
    }

    fn alive(&self) -> String {
        let mut alive = String::new();
        if self.returning {
            alive.push_str(" && thufur_running");
        }
        if let Some(b) = self.breakable() {
            write!(alive, " && !thufur_break{b}").unwrap();
        }
        if let Some(l) = self.innermost_loop() {
            write!(alive, " && !thufur_continue{l}").unwrap();
        }
        alive
    }

    fn breakable(&self) -> Option<usize> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Loop(n) | Frame::Switch(n) => Some(*n),
            Frame::If(_) => None,
        })
    }

    fn innermost_loop(&self) -> Option<usize> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Loop(n) => Some(*n),
            _ => None,
        })
    }

    /// Returns false for instructions left to the caller.
    pub(super) fn control(
        &mut self,
        code: &[Instruction],
        n: usize,
        condition: Option<&str>,
        killed: bool,
        text: &mut String,
    ) -> Result<bool, Error> {
        use Opcode::*;
        let i = &code[n];
        let condition = || condition.ok_or_else(failure);
        match i.op {
            IfZero | IfNonzero => {
                let c = condition()?;
                writeln!(
                    text,
                    "bool thufur_if{n} = thufur_on, thufur_then{n} = thufur_on && {c};\nthufur_on = thufur_then{n};"
                )
                .unwrap();
                self.frames.push(Frame::If(n));
            }
            Else => {
                let Some(&Frame::If(k)) = self.frames.last() else {
                    return Err(failure());
                };
                writeln!(text, "thufur_on = thufur_if{k} && !thufur_then{k};").unwrap();
            }
            EndIf => {
                let Some(Frame::If(k)) = self.frames.pop() else {
                    return Err(failure());
                };
                writeln!(text, "thufur_on = thufur_if{k}{};", self.alive()).unwrap();
            }
            While => {
                writeln!(
                    text,
                    "bool thufur_loop{n} = thufur_on, thufur_break{n} = false;\nwhile (true) {{\nbool thufur_continue{n} = false;"
                )
                .unwrap();
                self.frames.push(Frame::Loop(n));
                writeln!(
                    text,
                    "thufur_on = thufur_loop{n}{};\nif (simd_or(thufur_on ? 1u : 0u) == 0u) break;",
                    self.alive()
                )
                .unwrap();
            }
            EndWhile => {
                let Some(Frame::Loop(k)) = self.frames.pop() else {
                    return Err(failure());
                };
                writeln!(text, "}}\nthufur_on = thufur_loop{k}{};", self.alive()).unwrap();
            }
            Break => {
                let b = self.breakable().ok_or_else(failure)?;
                writeln!(
                    text,
                    "thufur_break{b} = thufur_break{b} || thufur_on;\nthufur_on = false;"
                )
                .unwrap();
            }
            BreakZero | BreakNonzero => {
                let (b, c) = (self.breakable().ok_or_else(failure)?, condition()?);
                writeln!(
                    text,
                    "thufur_break{b} = thufur_break{b} || (thufur_on && {c});\nthufur_on = thufur_on && !{c};"
                )
                .unwrap();
            }
            Continue => {
                let l = self.innermost_loop().ok_or_else(failure)?;
                writeln!(
                    text,
                    "thufur_continue{l} = thufur_continue{l} || thufur_on;\nthufur_on = false;"
                )
                .unwrap();
            }
            ContinueZero | ContinueNonzero => {
                let (l, c) = (self.innermost_loop().ok_or_else(failure)?, condition()?);
                writeln!(
                    text,
                    "thufur_continue{l} = thufur_continue{l} || (thufur_on && {c});\nthufur_on = thufur_on && !{c};"
                )
                .unwrap();
            }
            Switch => {
                writeln!(
                    text,
                    "uint thufur_select{n} = as_type<uint>(({}).x);\nbool thufur_switch{n} = thufur_on, thufur_break{n} = false, thufur_hit{n} = false;\nthufur_on = false;",
                    condition()?
                )
                .unwrap();
                self.frames.push(Frame::Switch(n));
            }
            Case | Default => {
                let Some(&Frame::Switch(k)) = self.frames.last() else {
                    return Err(failure());
                };
                let hit = if i.op == Case {
                    format!("thufur_select{k} == {}u", i.operands[0].token)
                } else {
                    let others: Vec<String> = cases(code, k)
                        .into_iter()
                        .map(|value| format!("thufur_select{k} != {value}u"))
                        .collect();
                    if others.is_empty() {
                        "true".to_owned()
                    } else {
                        format!("({})", others.join(" && "))
                    }
                };
                writeln!(
                    text,
                    "thufur_hit{k} = thufur_hit{k} || {hit};\nthufur_on = thufur_switch{k} && thufur_hit{k}{};",
                    self.alive()
                )
                .unwrap();
            }
            EndSwitch => {
                let Some(Frame::Switch(k)) = self.frames.pop() else {
                    return Err(failure());
                };
                writeln!(text, "thufur_on = thufur_switch{k}{};", self.alive()).unwrap();
            }
            Exit => {
                text.push_str(
                    "thufur_running = thufur_running && !thufur_on;\nthufur_on = false;\n",
                );
            }
            DiscardZero | DiscardNonzero => {
                let killed = if killed { "thufur_killed = true; " } else { "" };
                writeln!(
                    text,
                    "if (thufur_on && {}) {{ {killed}discard_fragment(); }}",
                    condition()?
                )
                .unwrap();
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// The end of the construct at `start` if it holds no wave operation over
/// lanes and no lane leaves it but at its end.
fn closed(code: &[Instruction], start: usize) -> Option<usize> {
    use Opcode::*;
    let (mut depth, mut loops, mut breakable) = (0u32, 0u32, 0u32);
    for (n, i) in code.iter().enumerate().skip(start) {
        match i.op {
            op if over_lanes(op) => return None,
            Exit => return None,
            Break | BreakZero | BreakNonzero if breakable == 0 => return None,
            Continue | ContinueZero | ContinueNonzero if loops == 0 => return None,
            IfZero | IfNonzero => depth += 1,
            While => (depth, loops, breakable) = (depth + 1, loops + 1, breakable + 1),
            Switch => (depth, breakable) = (depth + 1, breakable + 1),
            EndIf | EndWhile | EndSwitch => {
                depth -= 1;
                if i.op == EndWhile {
                    loops -= 1;
                }
                if i.op != EndIf {
                    breakable -= 1;
                }
                if depth == 0 {
                    return Some(n);
                }
            }
            _ => {}
        }
    }
    None
}

fn cases(code: &[Instruction], start: usize) -> Vec<u32> {
    let mut depth = 0u32;
    let mut values = Vec::new();
    for i in &code[start + 1..] {
        match i.op {
            Opcode::Switch => depth += 1,
            Opcode::EndSwitch if depth == 0 => break,
            Opcode::EndSwitch => depth -= 1,
            Opcode::Case if depth == 0 => values.push(i.operands[0].token),
            _ => {}
        }
    }
    values
}
