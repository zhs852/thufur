use crate::{
    Gpr, Lower, State,
    extended::{self, Class, Control, DENORMAL, F80, INVALID, Outcome, PRECISION, ZERO_DIVIDE},
    fpu::{Fpu, SCRATCH, Xmm},
    system::{self, Raise},
};
use iced_x86::{ConditionCode, Instruction, MemorySize, Mnemonic, OpKind, Register};
use std::{cmp::Ordering, mem::offset_of};
use thufur_translator::{
    Memory,
    ir::{Binary, Condition, Type, Value},
};

mod inline;

pub const MATH_FAULT: u64 = 16;

const LOAD: u64 = 1;
const STORE: u64 = 2;
const ARITHMETIC: u64 = 3;
const COMPARE: u64 = 4;
const UNARY: u64 = 5;
const MOVE: u64 = 6;
const EXCHANGE: u64 = 7;
const FREE: u64 = 8;
const CONTROL: u64 = 9;

const REGISTER: u64 = 0;
const SINGLE: u64 = 1;
const DOUBLE: u64 = 2;
const EXTENDED: u64 = 3;
const WORD: u64 = 4;
const DWORD: u64 = 5;
const QWORD: u64 = 6;
const CONSTANT: u64 = 7;
const BCD: u64 = 8;

const fn operation(kind: u64, code: u64, index: u64, format: u64) -> u64 {
    kind | code << 8 | index << 16 | format << 20
}
const POPS: u32 = 24;
const REVERSE: u64 = 1 << 26;
const FLAG: u64 = 1 << 27;
const EFLAGS: u64 = 1 << 28;

const ADD: u64 = 0;
const MUL: u64 = 1;
const SUB: u64 = 2;
const SUBR: u64 = 3;
const DIV: u64 = 4;
const DIVR: u64 = 5;

const CHS: u64 = 0;
const ABS: u64 = 1;
const SQRT: u64 = 2;
const RNDINT: u64 = 3;
const SCALE: u64 = 4;
const XTRACT: u64 = 5;
const PREM: u64 = 6;
const PREM1: u64 = 7;
const SIN: u64 = 8;
const COS: u64 = 9;
const SINCOS: u64 = 10;
const PTAN: u64 = 11;
const PATAN: u64 = 12;
const F2XM1: u64 = 13;
const YL2X: u64 = 14;
const YL2XP1: u64 = 15;
const XAM: u64 = 16;
const INCSTP: u64 = 17;
const DECSTP: u64 = 18;
const NOP: u64 = 19;

const STACK_FAULT: u64 = 1 << 6;
const SUMMARY: u64 = 1 << 7 | 1 << 15;
const C0: u64 = 1 << 8;
const C1: u64 = 1 << 9;
const C2: u64 = 1 << 10;
const C3: u64 = 1 << 14;
const TOP: u64 = 7 << 11;

/// FLD1, FLDL2T, FLDL2E, FLDPI, FLDLG2, FLDLN2, FLDZ at 128-bit precision with
/// unbiased exponents.
const CONSTANTS: [(u128, i32); 7] = [
    (1 << 127, 0),
    (0xd49a_784b_cd1b_8afe_492b_f6ff_4daf_db4c, 1),
    (0xb8aa_3b29_5c17_f0bb_be87_fed0_691d_3e89, 0),
    (0xc90f_daa2_2168_c234_c4c6_628b_80dc_1cd1, 1),
    (0x9a20_9a84_fbcf_f798_8f89_59ac_0b7c_9178, -2),
    (0xb172_17f7_d1cf_79ab_c9e3_b398_03f2_f6af, -1),
    (0, 0),
];

fn constant(index: u64, control: Control) -> Outcome {
    match CONSTANTS[index as usize] {
        (0, _) => extended::narrow(F80::zero(false), control),
        // The constants round but raise nothing.
        (significand, exponent) => Outcome {
            flags: 0,
            ..extended::round(false, exponent, significand, control.full())
        },
    }
}

struct Unit<'a> {
    fpu: &'a mut Fpu,
    control: Control,
    raised: u16,
    stack_fault: bool,
    c1: bool,
}

impl Unit<'_> {
    fn top(&self) -> usize {
        (self.fpu.fsw >> 11 & 7) as usize
    }

    fn physical(&self, index: u64) -> usize {
        (self.top() + index as usize) & 7
    }

    fn empty(&self, index: u64) -> bool {
        self.fpu.ftw >> self.physical(index) & 1 == 0
    }

    fn fault(&mut self, overflow: bool) {
        self.raised |= INVALID;
        self.stack_fault = true;
        self.c1 = overflow;
    }

    fn read(&mut self, index: u64) -> F80 {
        if self.empty(index) {
            self.fault(false);
            return F80::INDEFINITE;
        }
        let register = self.fpu.st[self.physical(index)].0;
        F80::from_bytes(register[0], register[1])
    }

    fn write(&mut self, index: u64, value: F80) {
        let physical = self.physical(index);
        self.fpu.st[physical].0 = [value.significand, value.top.into()];
        self.fpu.ftw |= 1 << physical;
    }

    fn set_top(&mut self, top: usize) {
        self.fpu.fsw = self.fpu.fsw & !TOP | (top as u64) << 11;
    }

    fn push(&mut self, value: F80) {
        let top = (self.top() + 7) & 7;
        let value = match self.fpu.ftw >> top & 1 {
            0 => value,
            _ => {
                self.fault(true);
                F80::INDEFINITE
            }
        };
        self.set_top(top);
        self.write(0, value);
    }

    fn pop(&mut self) {
        let top = self.top();
        self.fpu.ftw &= !(1 << top);
        self.set_top((top + 1) & 7);
    }

    fn take(&mut self, outcome: Outcome) -> F80 {
        self.raised |= outcome.flags;
        self.c1 = outcome.up;
        outcome.value
    }

    fn conditions(&mut self, bits: u64) {
        self.fpu.fsw = self.fpu.fsw & !(C0 | C2 | C3) | bits;
    }

    fn kept(&self) -> bool {
        self.raised & !self.control.masks & (INVALID | DENORMAL | ZERO_DIVIDE) != 0
    }

    fn status(&self, mut fsw: u64) -> u64 {
        fsw |= u64::from(self.raised);
        if self.stack_fault {
            fsw |= STACK_FAULT;
        }
        fsw = fsw & !C1 | if self.c1 { C1 } else { 0 };
        if fsw & !self.fpu.fcw & 0x3f != 0 {
            fsw |= SUMMARY;
        }
        fsw
    }
}

fn memory(format: u64, operand: u64, scratch: [u64; 2]) -> Outcome {
    match format {
        BCD => Outcome {
            value: from_decimal(scratch[0], scratch[1]),
            flags: 0,
            up: false,
        },
        SINGLE => extended::from_ieee(operand & 0xffff_ffff, 23, 8),
        DOUBLE => extended::from_ieee(operand, 52, 11),
        EXTENDED => {
            let value = F80::from_bytes(scratch[0], scratch[1]);
            match value.class() {
                Class::Signaling => Outcome {
                    value: F80 {
                        significand: value.significand | 1 << 62,
                        ..value
                    },
                    flags: INVALID,
                    up: false,
                },
                _ => Outcome {
                    value,
                    flags: 0,
                    up: false,
                },
            }
        }
        WORD => Outcome {
            value: F80::from_int(i64::from(operand as i16)),
            flags: 0,
            up: false,
        },
        DWORD => Outcome {
            value: F80::from_int(i64::from(operand as i32)),
            flags: 0,
            up: false,
        },
        _ => Outcome {
            value: F80::from_int(operand as i64),
            flags: 0,
            up: false,
        },
    }
}

fn relation(order: Option<Ordering>, eflags: bool) -> u64 {
    let (zero, parity, carry) = match order {
        Some(Ordering::Greater) => (false, false, false),
        Some(Ordering::Less) => (false, false, true),
        Some(Ordering::Equal) => (true, false, false),
        None => (true, true, true),
    };
    let bits = match eflags {
        true => [(zero, 1 << 6), (parity, 1 << 2), (carry, 1)],
        false => [(zero, C3), (parity, C2), (carry, C0)],
    };
    bits.into_iter()
        .filter(|&(set, _)| set)
        .fold(0, |all, (_, bit)| all | bit)
}

fn examine(unit: &mut Unit) {
    let bits = if unit.empty(0) {
        C3 | C0
    } else {
        let value = unit.read(0);
        unit.c1 = value.sign();
        match value.class() {
            Class::Unsupported => 0,
            Class::Quiet | Class::Signaling => C0,
            Class::Normal => C2,
            Class::Infinity => C2 | C0,
            Class::Zero => C3,
            Class::Denormal => C3 | C2,
        }
    };
    unit.conditions(bits);
}

fn approximate(values: &[F80], function: impl Fn(&[f64]) -> f64) -> Outcome {
    let nan = values.iter().find(|value| {
        matches!(
            value.class(),
            Class::Quiet | Class::Signaling | Class::Unsupported
        )
    });
    if let Some(&nan) = nan {
        let invalid = matches!(nan.class(), Class::Signaling | Class::Unsupported);
        let value = match nan.class() {
            Class::Unsupported => F80::INDEFINITE,
            _ => F80 {
                significand: nan.significand | 1 << 62,
                ..nan
            },
        };
        return Outcome {
            value,
            flags: if invalid { INVALID } else { 0 },
            up: false,
        };
    }
    let inputs: Vec<f64> = values
        .iter()
        .map(|&value| extended::to_f64(value))
        .collect();
    let result = function(&inputs);
    let denormal = values.iter().any(|value| value.class() == Class::Denormal);
    let mut flags = if denormal { DENORMAL } else { 0 };
    if result.is_nan() {
        return Outcome {
            value: F80::INDEFINITE,
            flags: flags | INVALID,
            up: false,
        };
    }
    if result.is_infinite() && inputs.iter().all(|input| input.is_finite()) {
        flags |= ZERO_DIVIDE;
    } else if result.is_finite() {
        flags |= PRECISION;
    }
    Outcome {
        value: extended::from_f64(result),
        flags,
        up: false,
    }
}

fn reducible(value: F80) -> bool {
    !matches!(value.class(), Class::Normal | Class::Denormal) || (value.top & 0x7fff) < 16383 + 63
}

fn unary(unit: &mut Unit, code: u64) {
    let control = unit.control;
    match code {
        CHS | ABS => {
            let value = unit.read(0);
            let value = if code == CHS {
                value.negate()
            } else {
                value.abs()
            };
            unit.c1 = false;
            unit.write(0, value);
        }
        SQRT => {
            let value = unit.read(0);
            let value = unit.take(extended::sqrt(value, control));
            unit.write(0, value);
        }
        RNDINT => {
            let value = unit.read(0);
            let value = unit.take(extended::round_int(value, control));
            unit.write(0, value);
        }
        SCALE => {
            let (value, count) = (unit.read(0), unit.read(1));
            let value = unit.take(extended::scale(value, count, control));
            unit.write(0, value);
        }
        XTRACT => {
            let value = unit.read(0);
            let (exponent, significand) = extended::extract(value);
            let exponent = unit.take(exponent);
            unit.write(0, exponent);
            unit.push(significand);
        }
        PREM | PREM1 => {
            let (value, divisor) = (unit.read(0), unit.read(1));
            let (outcome, quotient) = extended::remainder(value, divisor, code == PREM1);
            let value = unit.take(outcome);
            unit.write(0, value);
            match quotient {
                Some(quotient) => {
                    unit.c1 = quotient & 1 != 0;
                    let bits = [(quotient & 4 != 0, C0), (quotient & 2 != 0, C3)];
                    let bits = bits
                        .into_iter()
                        .filter(|&(set, _)| set)
                        .fold(0, |all, (_, bit)| all | bit);
                    unit.conditions(bits);
                }
                None => unit.conditions(C2),
            }
        }
        SIN | COS | SINCOS | PTAN => {
            let value = unit.read(0);
            if !reducible(value) {
                unit.conditions(C2);
                return;
            }
            unit.conditions(0);
            if value.class() == Class::Infinity {
                unit.raised |= INVALID;
                unit.write(0, F80::INDEFINITE);
                if matches!(code, SINCOS | PTAN) {
                    unit.push(F80::INDEFINITE);
                }
                return;
            }
            let first = match code {
                COS => f64::cos,
                PTAN => f64::tan,
                _ => f64::sin,
            };
            let result = unit.take(approximate(&[value], |x| first(x[0])));
            unit.write(0, result);
            match code {
                SINCOS => {
                    let cosine = unit.take(approximate(&[value], |x| x[0].cos()));
                    unit.push(cosine);
                }
                PTAN => unit.push(F80::ONE),
                _ => {}
            }
        }
        PATAN | YL2X | YL2XP1 => {
            let (x, y) = (unit.read(0), unit.read(1));
            let function: fn(&[f64]) -> f64 = match code {
                PATAN => |v| v[1].atan2(v[0]),
                YL2X => |v| v[1] * v[0].log2(),
                _ => |v| v[1] * v[0].ln_1p() / std::f64::consts::LN_2,
            };
            let result = unit.take(approximate(&[x, y], function));
            unit.write(1, result);
            unit.pop();
        }
        F2XM1 => {
            let value = unit.read(0);
            let result = approximate(&[value], |x| (x[0] * std::f64::consts::LN_2).exp_m1());
            let result = unit.take(result);
            unit.write(0, result);
        }
        XAM => examine(unit),
        INCSTP | DECSTP => {
            let step = if code == INCSTP { 1 } else { 7 };
            unit.set_top((unit.top() + step) & 7);
            unit.c1 = false;
        }
        _ => {}
    }
}

extern "C" fn x87(state: *mut u8, operation: u64, operand: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    let state = unsafe { &mut *state.cast::<State>() };
    let (fcw, fsw, ftw) = (state.fpu.fcw, state.fpu.fsw, state.fpu.ftw);
    // Only an exception the guest unmasked may need the stack back.
    let stack: Option<[Xmm; 8]> = (fcw & 0x3f != 0x3f).then_some(state.fpu.st);
    let scratch = state.fpu.xmm[16].0;
    let mut unit = Unit {
        fpu: &mut state.fpu,
        control: Control::new(fcw as u16),
        raised: 0,
        stack_fault: false,
        c1: false,
    };
    let (kind, code) = (operation & 0xff, operation >> 8 & 0xff);
    let index = operation >> 16 & 7;
    let format = operation >> 20 & 0xf;
    let pops = operation >> POPS & 3;
    let flag = operation & FLAG != 0;
    let mut returned = 0;
    let mut stored = None;
    match kind {
        LOAD => {
            let value = match format {
                REGISTER => unit.read(index),
                CONSTANT => unit.take(constant(index, unit.control)),
                _ => unit.take(memory(format, operand, scratch)),
            };
            unit.c1 = false;
            unit.push(value);
        }
        STORE => {
            let value = unit.read(0);
            let control = unit.control;
            let (bits, flags, up) = match format {
                REGISTER | EXTENDED => (0, 0, false),
                BCD => extended::to_int(value, 64, control, false),
                SINGLE => extended::to_ieee(value, 23, 8, control),
                DOUBLE => extended::to_ieee(value, 52, 11, control),
                WORD => extended::to_int(value, 16, control, flag),
                DWORD => extended::to_int(value, 32, control, flag),
                _ => extended::to_int(value, 64, control, flag),
            };
            unit.raised |= flags;
            unit.c1 = up;
            match format {
                REGISTER => unit.write(index, value),
                EXTENDED => stored = Some([value.significand, value.top.into()]),
                BCD => match packed_decimal(bits, value.sign()) {
                    Some(decimal) => stored = Some(decimal),
                    None => {
                        unit.raised |= INVALID;
                        stored = Some([0xc000_0000_0000_0000, 0xffff]);
                    }
                },
                _ => stored = Some([bits, 0]),
            }
        }
        ARITHMETIC => {
            let (a, b, destination) = match (format, operation & REVERSE != 0) {
                (REGISTER, false) => (unit.read(0), unit.read(index), 0),
                (REGISTER, true) => (unit.read(index), unit.read(0), index),
                _ => {
                    let a = unit.read(0);
                    (a, unit.take(memory(format, operand, scratch)), 0)
                }
            };
            let control = unit.control;
            let outcome = match code {
                ADD => extended::add(a, b, control, false),
                MUL => extended::mul(a, b, control),
                SUB => extended::add(a, b, control, true),
                SUBR => extended::add(b, a, control, true),
                DIV => extended::div(a, b, control),
                _ => extended::div(b, a, control),
            };
            let value = unit.take(outcome);
            unit.write(destination, value);
        }
        COMPARE => {
            let a = unit.read(0);
            let b = match format {
                REGISTER => unit.read(index),
                CONSTANT => F80::zero(false),
                _ => unit.take(memory(format, operand, scratch)),
            };
            let (order, flags) = extended::compare(a, b, flag);
            unit.raised |= flags;
            unit.c1 = false;
            if operation & EFLAGS != 0 {
                returned = relation(order, true);
            } else {
                unit.conditions(relation(order, false));
            }
        }
        UNARY => unary(&mut unit, code),
        MOVE => {
            let value = unit.read(index);
            unit.c1 = false;
            if operand & 1 != 0 {
                unit.write(0, value);
            }
        }
        EXCHANGE => {
            let (a, b) = (unit.read(0), unit.read(index));
            unit.c1 = false;
            unit.write(0, b);
            unit.write(index, a);
        }
        FREE => {
            let physical = unit.physical(index);
            unit.fpu.ftw &= !(1 << physical);
        }
        _ => {
            // FLDCW: a flag the new word unmasks becomes pending.
            unit.fpu.fcw = operand & 0xffff;
            let fsw = unit.fpu.fsw & !SUMMARY;
            unit.fpu.fsw = match fsw & !unit.fpu.fcw & 0x3f {
                0 => fsw,
                _ => fsw | SUMMARY,
            };
            return 0;
        }
    }
    let kept = unit.kept();
    if !kept {
        for _ in 0..pops {
            unit.pop();
        }
    }
    let status = unit.status(if kept { fsw } else { unit.fpu.fsw });
    let after = unit.fpu.ftw;
    // A store to memory leaves the words to commit after it, and the
    // memory's old contents where it is kept.
    if kind == STORE && format != REGISTER {
        if let (Some(value), false) = (stored, kept) {
            state.fpu.xmm[16].0 = value;
        }
        state.fpu.stored = [status, if kept { ftw } else { after }];
        (state.fpu.fsw, state.fpu.ftw) = (fsw, ftw);
    } else {
        if kept {
            state.fpu.ftw = ftw;
            state.fpu.st = stack.expect("the stack an unmasked exception keeps");
        }
        state.fpu.fsw = status;
    }
    returned
}

fn packed_decimal(value: u64, negative: bool) -> Option<[u64; 2]> {
    let mut magnitude = (value as i64).unsigned_abs();
    if magnitude >= 1_000_000_000_000_000_000 {
        return None;
    }
    let mut digits = 0u128;
    for index in 0..18 {
        digits |= u128::from(magnitude % 10) << (4 * index);
        magnitude /= 10;
    }
    let sign = u128::from(negative) << 79;
    let all = digits | sign;
    Some([all as u64, (all >> 64) as u64])
}

fn from_decimal(low: u64, high: u64) -> F80 {
    let all = u128::from(high & 0xffff) << 64 | u128::from(low);
    let value = (0..18).rev().fold(0i64, |value, index| {
        value * 10 + (all >> (4 * index) & 0xf) as i64
    });
    let result = F80::from_int(value);
    match high >> 15 & 1 {
        0 => result,
        _ => result.negate(),
    }
}

fn full_tags(fpu: &Fpu) -> u64 {
    (0..8).fold(0, |tags, physical| {
        let tag = match fpu.ftw >> physical & 1 {
            0 => 3,
            _ => {
                let register = fpu.st[physical].0;
                match F80::from_bytes(register[0], register[1]).class() {
                    Class::Normal => 0,
                    Class::Zero => 1,
                    _ => 2,
                }
            }
        };
        tags | tag << (2 * physical)
    })
}

fn environment_image(state: &State, wide: bool) -> Vec<u8> {
    let fpu = &state.fpu;
    let protected = crate::segment::protected(state);
    let (ip, data, opcode) = (fpu.fip, fpu.fdp, fpu.fop & 0x7ff);
    let (cs, ds) = (
        state.segments[crate::segment::CS].selector,
        state.segments[crate::segment::DS].selector,
    );
    let words = match (protected, wide) {
        (true, true) => [ip, opcode << 16 | cs, data, ds],
        (true, false) => [ip, cs, data, ds],
        (false, true) => [
            ip & 0xffff,
            (ip >> 16 & 0xffff) << 12 | opcode,
            data & 0xffff,
            (data >> 16 & 0xffff) << 12,
        ],
        (false, false) => [
            ip & 0xffff,
            (ip >> 16 & 0xf) << 12 | opcode,
            data & 0xffff,
            (data >> 16 & 0xf) << 12,
        ],
    };
    let mut image = Vec::with_capacity(108);
    for word in [fpu.fcw, fpu.fsw, full_tags(fpu)].into_iter().chain(words) {
        match wide {
            true => image.extend_from_slice(&(word as u32).to_le_bytes()),
            false => image.extend_from_slice(&(word as u16).to_le_bytes()),
        }
    }
    image
}

pub(crate) fn save(
    state: &mut State,
    memory: &Memory,
    address: u64,
    registers: bool,
    wide: bool,
) -> Raise<()> {
    let fpu = state.fpu;
    let mut image = environment_image(state, wide);
    if registers {
        for index in 0..8 {
            let register = fpu.st[(fpu.fsw as usize >> 11).wrapping_add(index) & 7].0;
            image.extend_from_slice(&register[0].to_le_bytes());
            image.extend_from_slice(&(register[1] as u16).to_le_bytes());
        }
    }
    for at in [address, address + image.len() as u64 - 1] {
        system::walk(state, memory, at, thufur_translator::Access::Write)
            .map_err(|fault| system::Raised::Fault(fault, at))?;
    }
    for (offset, &byte) in image.iter().enumerate() {
        system::write(state, memory, address + offset as u64, byte.into(), 1)?;
    }
    if registers {
        initialize(&mut state.fpu);
    } else {
        state.fpu.fcw |= 0x3f;
    }
    Ok(())
}

pub(crate) fn restore(
    state: &mut State,
    memory: &Memory,
    address: u64,
    registers: bool,
    wide: bool,
) -> Raise<()> {
    let size = if wide { 4 } else { 2 };
    let environment = 7 * size;
    let len = environment + if registers { 80 } else { 0 };
    let mut image = vec![0u8; len];
    for (offset, byte) in image.iter_mut().enumerate() {
        *byte = system::read(state, memory, address + offset as u64, 1)? as u8;
    }
    let word = |index: usize| {
        let mut bytes = [0; 4];
        bytes[..size].copy_from_slice(&image[size * index..size * (index + 1)]);
        u64::from(u32::from_le_bytes(bytes))
    };
    let protected = crate::segment::protected(state);
    let (ip, data, opcode) = match (protected, wide) {
        (true, true) => (word(3), word(5), word(4) >> 16 & 0x7ff),
        (true, false) => (word(3), word(5), state.fpu.fop),
        (false, _) => (
            word(3) | (word(4) >> 12) << 16,
            word(5) | (word(6) >> 12) << 16,
            word(4) & 0x7ff,
        ),
    };
    let fpu = &mut state.fpu;
    fpu.ferr = 0;
    fpu.fcw = word(0) & 0xffff;
    let fsw = word(1) & 0xffff & !SUMMARY;
    fpu.fsw = match fsw & !fpu.fcw & 0x3f {
        0 => fsw,
        _ => fsw | SUMMARY,
    };
    let tags = word(2);
    fpu.ftw = (0..8).fold(0, |ftw, physical| match tags >> (2 * physical) & 3 {
        3 => ftw,
        _ => ftw | 1 << physical,
    });
    (fpu.fip, fpu.fdp, fpu.fop) = (ip, data, opcode);
    if registers {
        let top = fpu.fsw as usize >> 11 & 7;
        for index in 0..8 {
            let at = environment + 10 * index;
            let low = u64::from_le_bytes(image[at..at + 8].try_into().unwrap());
            let high = u16::from_le_bytes([image[at + 8], image[at + 9]]);
            fpu.st[(top + index) & 7].0 = [low, high.into()];
        }
    }
    Ok(())
}

pub(crate) fn initialize(fpu: &mut Fpu) {
    (fpu.fcw, fpu.fsw, fpu.ftw, fpu.fop, fpu.fip, fpu.fdp) = (0x37f, 0, 0, 0, 0, 0);
}

impl Lower<'_> {
    fn stack_index(register: Register) -> Option<u64> {
        let index = (register as usize).checked_sub(Register::ST0 as usize)?;
        (index < 8).then_some(index as u64)
    }

    fn format(instruction: &Instruction) -> Option<(u64, Type)> {
        Some(match instruction.memory_size() {
            MemorySize::Float32 => (SINGLE, Type::I32),
            MemorySize::Float64 => (DOUBLE, Type::I64),
            MemorySize::Float80 => (EXTENDED, Type::I64),
            MemorySize::Bcd => (BCD, Type::I64),
            MemorySize::Int16 => (WORD, Type::I16),
            MemorySize::Int32 => (DWORD, Type::I32),
            MemorySize::Int64 => (QWORD, Type::I64),
            _ => return None,
        })
    }

    pub(crate) fn wait(&mut self) {
        let fsw = self.block.get(Type::I64, offset_of!(State, fpu.fsw) as u32);
        let summary = self.block.constant(Type::I64, 1 << 7);
        let pending = self.block.binary(Binary::And, fsw, summary);
        let asserted = self
            .block
            .get(Type::I64, offset_of!(State, fpu.ferr) as u32);
        let seven = self.block.constant(Type::I64, 7);
        let asserted = self.block.binary(Binary::Shl, asserted, seven);
        let asserted = self
            .block
            .unary(thufur_translator::ir::Unary::Not, asserted);
        let pending = self.block.binary(Binary::And, pending, asserted);
        let zero = self.block.constant(Type::I64, 0);
        let pending = self.block.compare(Condition::Ne, pending, zero);
        self.block.check(pending, system::exception(MATH_FAULT));
    }

    fn load_operand(
        &mut self,
        instruction: &Instruction,
        format: u64,
        ty: Type,
    ) -> Option<(Value, Value)> {
        let address = self.address(instruction)?;
        let value = self.block.load(ty, address);
        if matches!(format, EXTENDED | BCD) {
            let eight = self.block.constant(Type::I64, 8);
            let next = self.block.binary(Binary::Add, address, eight);
            let high = self.block.load(Type::I16, next);
            self.block.set(SCRATCH, value);
            self.block.set(SCRATCH + 8, high);
        }
        Some((self.block.zext(Type::I64, value), address))
    }

    fn record(&mut self, instruction: &Instruction, address: Option<Value>) {
        let field = |offset: usize| offset as u32;
        let ip = self.block.constant(Type::I64, instruction.ip());
        self.block.set(field(offset_of!(State, fpu.fip)), ip);
        let at = (instruction.ip() - self.start) as usize;
        let bytes = &self.code[at..];
        let opcode = bytes
            .iter()
            .position(|&byte| (0xd8..=0xdf).contains(&byte))
            .and_then(|first| {
                Some(u64::from(bytes[first] & 7) << 8 | u64::from(*bytes.get(first + 1)?))
            })
            .unwrap_or(0);
        let opcode = self.block.constant(Type::I64, opcode);
        self.block.set(field(offset_of!(State, fpu.fop)), opcode);
        if let Some(address) = address {
            self.block.set(field(offset_of!(State, fpu.fdp)), address);
        }
    }

    fn call_x87(&mut self, operation: u64, operand: Option<Value>) -> Value {
        let operation = self.block.constant(Type::I64, operation);
        let operand = operand.unwrap_or_else(|| self.block.constant(Type::I64, 0));
        self.block.call(x87, operation, operand)
    }

    fn pair(instruction: &Instruction) -> Option<(u64, bool)> {
        let registers: Vec<u64> = (0..instruction.op_count())
            .filter(|&operand| instruction.op_kind(operand) == OpKind::Register)
            .map(|operand| Self::stack_index(instruction.op_register(operand)))
            .collect::<Option<_>>()?;
        Some(match registers[..] {
            [] => (1, true),
            [i] => (i, false),
            [0, i] => (i, false),
            [i, _] => (i, true),
            _ => return None,
        })
    }

    fn store_x87(
        &mut self,
        instruction: &Instruction,
        operation: u64,
        format: u64,
        ty: Type,
    ) -> Option<()> {
        let address = self.address(instruction)?;
        // The old contents stay where an unmasked exception drops the store.
        let eight = self.block.constant(Type::I64, 8);
        let next = self.block.binary(Binary::Add, address, eight);
        let old = self.block.load(ty, address);
        self.block.set(SCRATCH, old);
        if matches!(format, EXTENDED | BCD) {
            let high = self.block.load(Type::I16, next);
            self.block.set(SCRATCH + 8, high);
        }
        if self.inline_store(operation, format, address) {
            self.record(instruction, Some(address));
            return Some(());
        }
        self.call_x87(operation, None);
        let value = self.block.get(ty, SCRATCH);
        self.block.store(address, value);
        if matches!(format, EXTENDED | BCD) {
            let high = self.block.get(Type::I16, SCRATCH + 8);
            self.block.store(next, high);
        }
        for (from, to) in [
            (offset_of!(State, fpu.stored), offset_of!(State, fpu.fsw)),
            (
                offset_of!(State, fpu.stored) + 8,
                offset_of!(State, fpu.ftw),
            ),
        ] {
            let word = self.block.get(Type::I64, from as u32);
            self.block.set(to as u32, word);
        }
        self.record(instruction, Some(address));
        Some(())
    }

    pub(crate) fn x87(&mut self, instruction: &Instruction) -> Option<()> {
        use Mnemonic as M;
        let mnemonic = instruction.mnemonic();
        let field = |offset: usize| offset as u32;
        let (fcw, fsw) = (
            field(offset_of!(State, fpu.fcw)),
            field(offset_of!(State, fpu.fsw)),
        );
        let waiting = !matches!(
            mnemonic,
            M::Fninit
                | M::Fnclex
                | M::Fnstcw
                | M::Fnstsw
                | M::Fnstenv
                | M::Fnsave
                | M::Fldcw
                | M::Fldenv
                | M::Frstor
                | M::Fneni
                | M::Fndisi
                | M::Fnsetpm
        );
        let known = matches!(
            mnemonic,
            M::Fninit
                | M::Finit
                | M::Fnclex
                | M::Fclex
                | M::Fnstcw
                | M::Fstcw
                | M::Fnstsw
                | M::Fstsw
                | M::Fldcw
                | M::Wait
                | M::Fnstenv
                | M::Fstenv
                | M::Fnsave
                | M::Fsave
                | M::Fldenv
                | M::Frstor
                | M::Fneni
                | M::Feni
                | M::Fndisi
                | M::Fdisi
                | M::Fnsetpm
                | M::Fsetpm
        ) || self.x87_operation(instruction).is_some();
        if !known {
            return None;
        }
        if waiting {
            self.wait();
        }
        match mnemonic {
            M::Fninit | M::Finit => {
                let words = [
                    (fcw, 0x37f),
                    (fsw, 0),
                    (field(offset_of!(State, fpu.ferr)), 0),
                    (field(offset_of!(State, fpu.ftw)), 0),
                    (field(offset_of!(State, fpu.fop)), 0),
                    (field(offset_of!(State, fpu.fip)), 0),
                    (field(offset_of!(State, fpu.fdp)), 0),
                ];
                for (offset, value) in words {
                    let value = self.block.constant(Type::I64, value);
                    self.block.set(offset, value);
                }
            }
            M::Fnclex | M::Fclex => {
                let status = self.block.get(Type::I64, fsw);
                let kept = self.block.constant(Type::I64, !(0x80ff | STACK_FAULT));
                let status = self.block.binary(Binary::And, status, kept);
                self.block.set(fsw, status);
                let zero = self.block.constant(Type::I64, 0);
                self.block.set(field(offset_of!(State, fpu.ferr)), zero);
            }
            M::Fnstcw | M::Fstcw | M::Fnstsw | M::Fstsw => {
                let offset = match mnemonic {
                    M::Fnstcw | M::Fstcw => fcw,
                    _ => fsw,
                };
                let word = self.block.get(Type::I16, offset);
                match instruction.op0_kind() {
                    OpKind::Memory => {
                        let address = self.address(instruction)?;
                        self.block.store(address, word);
                    }
                    _ => self.put(Gpr::new(0, Type::I16), word),
                }
            }
            M::Fldcw => {
                let address = self.address(instruction)?;
                let word = self.block.load(Type::I16, address);
                let word = self.block.zext(Type::I64, word);
                self.call_x87(CONTROL, Some(word));
            }
            // The 8087's interrupt mask and the 80287's protected mode,
            // which later FPUs ignore.
            M::Wait | M::Fneni | M::Feni | M::Fndisi | M::Fdisi | M::Fnsetpm | M::Fsetpm => {}
            M::Fnstenv | M::Fstenv | M::Fnsave | M::Fsave | M::Fldenv | M::Frstor => {
                let wide = matches!(
                    instruction.memory_size(),
                    MemorySize::FpuEnv28 | MemorySize::FpuState108
                );
                let address = self.address(instruction)?;
                let detail = match mnemonic {
                    M::Fnstenv | M::Fstenv => 0,
                    M::Fnsave | M::Fsave => 1,
                    M::Fldenv => 2,
                    _ => 3,
                } | u64::from(wide) << 2;
                self.system(
                    instruction,
                    crate::X87_ENVIRONMENT | detail << 16,
                    Some(address),
                );
            }
            _ => {
                let (operation, memory) = self.x87_operation(instruction)?;
                match memory {
                    Some((format, ty)) if operation & 0xff == STORE => {
                        self.store_x87(instruction, operation, format, ty)?;
                    }
                    Some((format, ty)) => {
                        let (value, address) = self.load_operand(instruction, format, ty)?;
                        if !self.inline_x87(operation, Some(value)) {
                            self.call_x87(operation, Some(value));
                        }
                        self.record(instruction, Some(address));
                    }
                    None => {
                        let condition = match mnemonic {
                            M::Fcmovb => Some(ConditionCode::b),
                            M::Fcmove => Some(ConditionCode::e),
                            M::Fcmovbe => Some(ConditionCode::be),
                            M::Fcmovu => Some(ConditionCode::p),
                            M::Fcmovnb => Some(ConditionCode::ae),
                            M::Fcmovne => Some(ConditionCode::ne),
                            M::Fcmovnbe => Some(ConditionCode::a),
                            M::Fcmovnu => Some(ConditionCode::np),
                            _ => None,
                        };
                        let operand = condition.map(|cc| {
                            let taken = self.condition(cc);
                            self.block.zext(Type::I64, taken)
                        });
                        if operand.is_some() || !self.inline_x87(operation, None) {
                            let flags = self.call_x87(operation, operand);
                            if operation & EFLAGS != 0 {
                                self.set_raw(flags);
                            }
                        }
                        self.record(instruction, None);
                    }
                }
            }
        }
        Some(())
    }

    fn x87_operation(&self, instruction: &Instruction) -> Option<(u64, Option<(u64, Type)>)> {
        use Mnemonic as M;
        let mnemonic = instruction.mnemonic();
        let memory = (0..instruction.op_count())
            .any(|operand| instruction.op_kind(operand) == OpKind::Memory);
        let format = if memory {
            Some(Self::format(instruction)?)
        } else {
            None
        };
        let memory_format = format.map_or(REGISTER, |(format, _)| format);
        let pops = |count: u64| count << POPS;
        let arithmetic = |code: u64, pop: bool| -> Option<u64> {
            if memory {
                return Some(operation(ARITHMETIC, code, 0, memory_format));
            }
            let (index, reverse) = Self::pair(instruction)?;
            let reverse = if reverse { REVERSE } else { 0 };
            Some(operation(ARITHMETIC, code, index, REGISTER) | reverse | pops(u64::from(pop)))
        };
        let unary = |code: u64| Some(operation(UNARY, code, 0, REGISTER));
        let other = || Self::pair(instruction).map(|(index, _)| index);
        let compare = |pop: u64, signaling: bool, eflags: bool| -> Option<u64> {
            let index = if memory { 0 } else { other()? };
            let flags = if signaling { FLAG } else { 0 } | if eflags { EFLAGS } else { 0 };
            Some(operation(COMPARE, 0, index, memory_format) | flags | pops(pop))
        };
        let operation = match mnemonic {
            M::Fbld => operation(LOAD, 0, 0, memory_format),
            M::Fbstp => operation(STORE, 0, 0, memory_format) | pops(1),
            M::Fld | M::Fild => match memory {
                true => operation(LOAD, 0, 0, memory_format),
                false => operation(
                    LOAD,
                    0,
                    Self::stack_index(instruction.op0_register())?,
                    REGISTER,
                ),
            },
            M::Fld1 => operation(LOAD, 0, 0, CONSTANT),
            M::Fldl2t => operation(LOAD, 0, 1, CONSTANT),
            M::Fldl2e => operation(LOAD, 0, 2, CONSTANT),
            M::Fldpi => operation(LOAD, 0, 3, CONSTANT),
            M::Fldlg2 => operation(LOAD, 0, 4, CONSTANT),
            M::Fldln2 => operation(LOAD, 0, 5, CONSTANT),
            M::Fldz => operation(LOAD, 0, 6, CONSTANT),
            M::Fst | M::Fstp | M::Fstpnce | M::Fist | M::Fistp | M::Fisttp => {
                let pop = pops(u64::from(matches!(
                    mnemonic,
                    M::Fstp | M::Fstpnce | M::Fistp | M::Fisttp
                )));
                let truncate = if mnemonic == M::Fisttp { FLAG } else { 0 };
                match memory {
                    true => operation(STORE, 0, 0, memory_format) | pop | truncate,
                    false => {
                        let index = Self::stack_index(instruction.op0_register())?;
                        operation(STORE, 0, index, REGISTER) | pop
                    }
                }
            }
            M::Fadd | M::Fiadd => arithmetic(ADD, false)?,
            M::Faddp => arithmetic(ADD, true)?,
            M::Fmul | M::Fimul => arithmetic(MUL, false)?,
            M::Fmulp => arithmetic(MUL, true)?,
            M::Fsub | M::Fisub => arithmetic(SUB, false)?,
            M::Fsubp => arithmetic(SUB, true)?,
            M::Fsubr | M::Fisubr => arithmetic(SUBR, false)?,
            M::Fsubrp => arithmetic(SUBR, true)?,
            M::Fdiv | M::Fidiv => arithmetic(DIV, false)?,
            M::Fdivp => arithmetic(DIV, true)?,
            M::Fdivr | M::Fidivr => arithmetic(DIVR, false)?,
            M::Fdivrp => arithmetic(DIVR, true)?,
            M::Fcom | M::Ficom => compare(0, true, false)?,
            M::Fcomp | M::Ficomp => compare(1, true, false)?,
            M::Fcompp => compare(2, true, false)?,
            M::Fucom => compare(0, false, false)?,
            M::Fucomp => compare(1, false, false)?,
            M::Fucompp => compare(2, false, false)?,
            M::Fcomi => compare(0, true, true)?,
            M::Fcomip => compare(1, true, true)?,
            M::Fucomi => compare(0, false, true)?,
            M::Fucomip => compare(1, false, true)?,
            M::Ftst => operation(COMPARE, 0, 0, CONSTANT) | FLAG,
            M::Fchs => unary(CHS)?,
            M::Fabs => unary(ABS)?,
            M::Fsqrt => unary(SQRT)?,
            M::Frndint => unary(RNDINT)?,
            M::Fscale => unary(SCALE)?,
            M::Fxtract => unary(XTRACT)?,
            M::Fprem => unary(PREM)?,
            M::Fprem1 => unary(PREM1)?,
            M::Fsin => unary(SIN)?,
            M::Fcos => unary(COS)?,
            M::Fsincos => unary(SINCOS)?,
            M::Fptan => unary(PTAN)?,
            M::Fpatan => unary(PATAN)?,
            M::F2xm1 => unary(F2XM1)?,
            M::Fyl2x => unary(YL2X)?,
            M::Fyl2xp1 => unary(YL2XP1)?,
            M::Fxam => unary(XAM)?,
            M::Fincstp => unary(INCSTP)?,
            M::Fdecstp => unary(DECSTP)?,
            M::Fnop => unary(NOP)?,
            M::Fxch => operation(EXCHANGE, 0, other()?, REGISTER),
            M::Ffreep => {
                let index = Self::stack_index(instruction.op0_register())?;
                operation(FREE, 0, index, REGISTER) | pops(1)
            }
            M::Ffree => operation(
                FREE,
                0,
                Self::stack_index(instruction.op0_register())?,
                REGISTER,
            ),
            M::Fcmovb
            | M::Fcmove
            | M::Fcmovbe
            | M::Fcmovu
            | M::Fcmovnb
            | M::Fcmovne
            | M::Fcmovnbe
            | M::Fcmovnu => operation(MOVE, 0, other()?, REGISTER),
            _ => return None,
        };
        Some((operation, format))
    }
}

pub(crate) fn environment(
    state: &mut State,
    memory: &Memory,
    detail: u64,
    address: u64,
) -> Raise<()> {
    let wide = detail & 4 != 0;
    match detail & 3 {
        0 => save(state, memory, address, false, wide),
        1 => save(state, memory, address, true, wide),
        2 => restore(state, memory, address, false, wide),
        _ => restore(state, memory, address, true, wide),
    }
}
