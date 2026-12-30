use crate::bytecode::{Instruction, Opcode, Operand, Stage};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Register {
    kind: u32,
    index: usize,
    relative: Option<u32>,
    absolute: bool,
}
impl From<Operand> for Register {
    fn from(value: Operand) -> Self {
        Self {
            kind: value.kind(),
            index: value.index(),
            relative: value.relative,
            absolute: value.kind() == 2 && matches!((value.token >> 24) & 15, 11 | 12),
        }
    }
}

pub(crate) fn constants(stage: Stage, major: u8) -> usize {
    match (stage, major) {
        (Stage::Fragment, 1) => 8,
        (Stage::Fragment, 2) => 32,
        (Stage::Fragment, 3) => 224,
        _ => 256,
    }
}

pub(crate) fn valid(i: Instruction, stage: Stage, major: u8) -> bool {
    if !i.op.executable() {
        return true;
    }
    let mut banks = [None; 3];
    let mut reads = [0; 3];
    for at in 0..i.count {
        if !i.is_source(at) {
            continue;
        }
        let operand = i.operands[at];
        if operand.kind() == 2 && operand.index() >= constants(stage, major) {
            return false;
        }
        // SM2 SINCOS coefficients still obey bank bounds, but belong to
        // separate expansion steps rather than the ordinary operand ports.
        if !i.value_source(at) {
            continue;
        }
        if stage == Stage::Vertex
            && major == 1
            && match operand.kind() {
                0 => operand.index() >= 12,
                1 => operand.index() >= 16,
                _ => false,
            }
        {
            return false;
        }
        let (bank, maximum) = match operand.kind() {
            2 => (0, if major == 2 { 2 } else { u32::MAX }),
            1 if stage == Stage::Fragment && major == 2 && operand.index() < 8 => (1, 1),
            1 => (2, u32::MAX),
            _ => continue,
        };
        let register = Register::from(operand);
        reads[bank] += 1;
        if reads[bank] > maximum || banks[bank].is_some_and(|old| old != register) {
            return false;
        }
        banks[bank] = Some(register);
    }
    true
}

// Only compiler-owned SM1/fixed programs use these scratch registers. Guest
// programs are validated as written; their illegal reads are never rewritten.
pub(crate) fn sources(
    op: Opcode,
    input: &[u32],
    major: u8,
    output: &mut [u32; 8],
    mut mov: impl FnMut(u32, u32, Option<u32>),
) -> usize {
    if !op.executable() {
        output[..input.len()].copy_from_slice(input);
        return input.len();
    }
    let register = |at: usize| {
        let token = input[at];
        Register::from(Operand {
            index: None,
            token,
            relative: if token & 0x2000 != 0 {
                Some(input[at + 1])
            } else {
                None
            },
        })
    };
    let mut banks = [None; 3];
    let mut reads = [0; 3];
    let mut moved: [Option<(Register, u32)>; 3] = [None; 3];
    let mut copies = 0;
    let mut first_matrix = false;
    if op.matrix().is_some() {
        let first = register(0);
        let second = register(1 + usize::from(first.relative.is_some()));
        if (1..=3).contains(&second.kind) {
            banks[(second.kind - 1) as usize] = Some(second);
            first_matrix = first.kind == second.kind;
        }
    }
    let (mut at, mut written) = (0, 0);
    while at < input.len() {
        let token = input[at];
        let value = register(at);
        let width = 1 + usize::from(value.relative.is_some());
        let mut replacement = None;
        if (1..=3).contains(&value.kind) {
            let bank = (value.kind - 1) as usize;
            let maximum = if major == 2 && value.kind == 2 {
                2
            } else if major == 2 && value.kind == 3 {
                1
            } else {
                u32::MAX
            };
            if at == 0 && first_matrix
                || reads[bank] == maximum
                || banks[bank].is_some_and(|old| old != value)
            {
                let scratch = moved[..copies]
                    .iter()
                    .flatten()
                    .find_map(|&(old, scratch)| (old == value).then_some(scratch))
                    .unwrap_or_else(|| {
                        let scratch = 29 + copies as u32;
                        mov(
                            0x800f0000 | scratch,
                            (token & !0x0fff0000) | 0x00e40000,
                            value.relative,
                        );
                        moved[copies] = Some((value, scratch));
                        copies += 1;
                        scratch
                    });
                replacement = Some((token & !0x70003fff) | scratch);
            } else {
                banks[bank] = Some(value);
                reads[bank] += 1;
            }
        }
        output[written] = replacement.unwrap_or(token);
        written += 1;
        if replacement.is_none()
            && let Some(relative) = value.relative
        {
            output[written] = relative;
            written += 1;
        }
        at += width;
    }
    written
}

#[cfg(test)]
mod tests;
