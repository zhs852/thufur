//! Fast-path IR lowering for common x87 operations under Direct3D/CRT defaults
//! (all exceptions masked, round-to-nearest, double precision for arithmetic)
//! on zeros and tame normals; anything else preserves state and falls back to
//! the exact helper.
use super::{
    ADD, ARITHMETIC, C0, C1, C2, C3, COMPARE, DOUBLE, EFLAGS, LOAD, MUL, POPS, REGISTER, REVERSE,
    SINGLE, STORE, SUB, SUBR, TOP, x87,
};
use crate::{Lower, State};
use std::mem::offset_of;
use thufur_translator::ir::{Array, Binary, Block, Condition, Type, Unary, Value};

const FCW: u32 = offset_of!(State, fpu.fcw) as u32;
const FSW: u32 = offset_of!(State, fpu.fsw) as u32;
const FTW: u32 = offset_of!(State, fpu.ftw) as u32;
const STORED: u32 = offset_of!(State, fpu.stored) as u32;
const SIGNIFICANDS: Array = Array::new(offset_of!(State, fpu.st) as u32, 16, 8);
const TOPS: Array = Array::new(offset_of!(State, fpu.st) as u32 + 8, 16, 8);

const BIAS: u64 = 16383;
/// Arithmetic takes exponents within this of the bias, so that neither its
/// results nor the conversions leave the normal range.
const SPAN: u64 = 8000;
const PRECISION_FLAG: u64 = 1 << 5;

#[derive(Clone, Copy)]
struct Extended {
    significand: Value,
    top: Value,
}

struct Ir<'a>(&'a mut Block);

impl Ir<'_> {
    fn c(&mut self, value: u64) -> Value {
        self.0.constant(Type::I64, value)
    }

    fn op(&mut self, op: Binary, a: Value, b: Value) -> Value {
        self.0.binary(op, a, b)
    }

    fn and(&mut self, a: Value, mask: u64) -> Value {
        let mask = self.c(mask);
        self.op(Binary::And, a, mask)
    }

    fn shr(&mut self, a: Value, by: u64) -> Value {
        let by = self.c(by);
        self.op(Binary::Shr, a, by)
    }

    fn shl(&mut self, a: Value, by: u64) -> Value {
        let by = self.c(by);
        self.op(Binary::Shl, a, by)
    }

    fn add(&mut self, a: Value, b: u64) -> Value {
        let b = self.c(b);
        self.op(Binary::Add, a, b)
    }

    fn is(&mut self, condition: Condition, a: Value, b: u64) -> Value {
        let b = self.c(b);
        self.0.compare(condition, a, b)
    }

    fn all(&mut self, conditions: &[Value]) -> Value {
        conditions[1..].iter().fold(conditions[0], |all, &next| {
            self.0.binary(Binary::And, all, next)
        })
    }

    fn any(&mut self, a: Value, b: Value) -> Value {
        self.0.binary(Binary::Or, a, b)
    }

    fn not(&mut self, condition: Value) -> Value {
        let zero = self.0.constant(Type::I8, 0);
        self.0.compare(Condition::Eq, condition, zero)
    }

    fn flag(&mut self, condition: Value, bit: u64) -> Value {
        let (bit, zero) = (self.c(bit), self.c(0));
        self.0.select(condition, bit, zero)
    }

    fn select(&mut self, condition: Value, a: Value, b: Value) -> Value {
        self.0.select(condition, a, b)
    }

    fn register(&mut self, slot: Value) -> Extended {
        Extended {
            significand: self.0.get_at(Type::I64, SIGNIFICANDS, slot),
            top: self.0.get_at(Type::I64, TOPS, slot),
        }
    }

    fn zero(&mut self, value: Extended) -> Value {
        let exponent = self.and(value.top, 0x7fff);
        let any = self.op(Binary::Or, value.significand, exponent);
        self.is(Condition::Eq, any, 0)
    }

    fn tame(&mut self, value: Extended) -> Value {
        let exponent = self.and(value.top, 0x7fff);
        let offset = self.add(exponent, (BIAS - SPAN).wrapping_neg());
        let within = self.is(Condition::Ule, offset, 2 * SPAN);
        let nothing = self.c(0);
        let integer = self.0.compare(Condition::Slt, value.significand, nothing);
        self.all(&[within, integer])
    }

    fn narrow(&mut self, value: Extended) -> Value {
        let zero = self.zero(value);
        let tame = self.tame(value);
        let low = self.and(value.significand, 0x7ff);
        let short = self.is(Condition::Eq, low, 0);
        let number = self.all(&[tame, short]);
        self.any(zero, number)
    }

    fn extended_of(&mut self, bits: Value, fraction: u64, exponent: u64) -> (Extended, Value) {
        let field = self.shr(bits, fraction);
        let field = self.and(field, (1 << exponent) - 1);
        let sign = self.shr(bits, fraction + exponent);
        let magnitude = self.and(bits, (1 << (fraction + exponent)) - 1);
        let zero = self.is(Condition::Eq, magnitude, 0);
        let less = self.add(field, u64::MAX);
        let normal = self.is(Condition::Ult, less, (1 << exponent) - 2);
        let mantissa = self.and(bits, (1 << fraction) - 1);
        let mantissa = self.add(mantissa, 1 << fraction);
        let significand = self.shl(mantissa, 63 - fraction);
        let bias = (1 << (exponent - 1)) - 1;
        let biased = self.add(field, BIAS - bias);
        let sign = self.shl(sign, 15);
        let top = self.op(Binary::Or, sign, biased);
        let zero_value = self.c(0);
        let significand = self.select(zero, zero_value, significand);
        let top = self.select(zero, sign, top);
        let ok = self.any(zero, normal);
        (Extended { significand, top }, ok)
    }

    fn round(&mut self, significand: Value, cut: u64, sticky: Option<Value>) -> Rounded {
        let kept = self.shr(significand, cut);
        let rest = self.and(significand, (1 << cut) - 1);
        let half = 1 << (cut - 1);
        let above = self.is(Condition::Ugt, rest, half);
        let at_half = self.is(Condition::Eq, rest, half);
        let odd = self.and(kept, 1);
        let mut tie_up = self.is(Condition::Ne, odd, 0);
        if let Some(sticky) = sticky {
            tie_up = self.any(tie_up, sticky);
        }
        let tie = self.all(&[at_half, tie_up]);
        let up = self.any(above, tie);
        let mut inexact = self.is(Condition::Ne, rest, 0);
        if let Some(sticky) = sticky {
            inexact = self.any(inexact, sticky);
        }
        let increment = self.0.zext(Type::I64, up);
        let kept = self.op(Binary::Add, kept, increment);
        let carry = self.shr(kept, 64 - cut);
        let kept = self.op(Binary::Shr, kept, carry);
        Rounded {
            kept,
            carry,
            inexact,
            up,
        }
    }
}

struct Rounded {
    kept: Value,
    carry: Value,
    inexact: Value,
    up: Value,
}

struct Outcome {
    value: Extended,
    inexact: Value,
    up: Value,
}

#[derive(Clone, Copy)]
struct Stack {
    fsw: Value,
    ftw: Value,
    top: Value,
}

impl Ir<'_> {
    fn stack(&mut self, mask: u64, control: u64) -> (Stack, Value) {
        let fcw = self.0.get(Type::I64, FCW);
        let fcw = self.and(fcw, mask);
        let ok = self.is(Condition::Eq, fcw, control);
        let fsw = self.0.get(Type::I64, FSW);
        let ftw = self.0.get(Type::I64, FTW);
        let top = self.shr(fsw, 11);
        let top = self.and(top, 7);
        (Stack { fsw, ftw, top }, ok)
    }

    fn slot(&mut self, stack: Stack, index: u64) -> Value {
        let slot = self.add(stack.top, index);
        self.and(slot, 7)
    }

    fn valid(&mut self, stack: Stack, slot: Value) -> Value {
        let tag = self.op(Binary::Shr, stack.ftw, slot);
        let tag = self.and(tag, 1);
        self.is(Condition::Ne, tag, 0)
    }

    fn pop(&mut self, mut tags: Value, mut top: Value, pops: u64) -> (Value, Value) {
        for _ in 0..pops {
            let one = self.c(1);
            let bit = self.op(Binary::Shl, one, top);
            let kept = self.0.unary(Unary::Not, bit);
            tags = self.op(Binary::And, tags, kept);
            let next = self.add(top, 1);
            top = self.and(next, 7);
        }
        (tags, top)
    }

    fn rounding(&mut self, status: Value, inexact: Value, up: Value) -> Value {
        let inexact = self.flag(inexact, PRECISION_FLAG);
        let up = self.flag(up, C1);
        let status = self.op(Binary::Or, status, inexact);
        self.op(Binary::Or, status, up)
    }

    fn with_top(&mut self, status: Value, top: Value) -> Value {
        let top = self.shl(top, 11);
        self.op(Binary::Or, status, top)
    }
}

impl Lower<'_> {
    pub(super) fn inline_x87(&mut self, operation: u64, operand: Option<Value>) -> bool {
        let (kind, code) = (operation & 0xff, operation >> 8 & 0xff);
        let index = operation >> 16 & 7;
        let format = operation >> 20 & 0xf;
        let pops = operation >> POPS & 3;
        let covered = match kind {
            LOAD => pops == 0,
            ARITHMETIC => matches!(code, ADD | MUL | SUB | SUBR),
            COMPARE => operation & EFLAGS == 0,
            STORE => format == REGISTER,
            _ => false,
        } && matches!(format, REGISTER | SINGLE | DOUBLE);
        if self.exact_x87 || !covered {
            return false;
        }
        let ir = &mut Ir(&mut *self.block);
        let (stack, mut ok) = match kind {
            ARITHMETIC => ir.stack(0xf3f, 0x23f),
            _ => ir.stack(0xc3f, 0x03f),
        };
        let mut require = |ir: &mut Ir, condition: Value| ok = ir.all(&[ok, condition]);
        let other = |ir: &mut Ir| match format {
            REGISTER => {
                let slot = ir.slot(stack, index);
                let valid = ir.valid(stack, slot);
                (ir.register(slot), valid)
            }
            SINGLE => ir.extended_of(operand.expect("a memory operand"), 23, 8),
            _ => ir.extended_of(operand.expect("a memory operand"), 52, 11),
        };
        let st0 = ir.slot(stack, 0);
        let mut status = ir.and(stack.fsw, !(C1 | TOP));
        let mut top = stack.top;
        let written = match kind {
            LOAD => {
                let (value, number) = other(ir);
                require(ir, number);
                top = ir.slot(stack, 7);
                let full = ir.valid(stack, top);
                let empty = ir.not(full);
                require(ir, empty);
                Some((top, value))
            }
            ARITHMETIC => {
                let valid = ir.valid(stack, st0);
                require(ir, valid);
                let (b, number) = other(ir);
                require(ir, number);
                let narrow = ir.narrow(b);
                require(ir, narrow);
                let a = ir.register(st0);
                let narrow = ir.narrow(a);
                require(ir, narrow);
                let (a, b, destination) = match (format, operation & REVERSE != 0) {
                    (REGISTER, true) => (b, a, ir.slot(stack, index)),
                    _ => (a, b, st0),
                };
                let outcome = match code {
                    MUL => ir.multiply(a, b),
                    ADD => ir.sum(a, b, false),
                    SUB => ir.sum(a, b, true),
                    _ => ir.sum(b, a, true),
                };
                status = ir.rounding(status, outcome.inexact, outcome.up);
                Some((destination, outcome.value))
            }
            COMPARE => {
                let valid = ir.valid(stack, st0);
                require(ir, valid);
                let a = ir.register(st0);
                let (b, number) = other(ir);
                require(ir, number);
                for value in [a, b] {
                    let zero = ir.zero(value);
                    let normal = ir.tame(value);
                    let number = ir.any(zero, normal);
                    require(ir, number);
                }
                let codes = ir.compare(a, b);
                status = ir.and(status, !(C0 | C2 | C3));
                status = ir.op(Binary::Or, status, codes);
                None
            }
            _ => {
                let valid = ir.valid(stack, st0);
                require(ir, valid);
                let value = ir.register(st0);
                Some((ir.slot(stack, index), value))
            }
        };
        let mut tags = stack.ftw;
        if let Some((slot, value)) = written {
            let one = ir.c(1);
            let bit = ir.op(Binary::Shl, one, slot);
            tags = ir.op(Binary::Or, tags, bit);
            let old = ir.register(slot);
            let significand = ir.select(ok, value.significand, old.significand);
            let exponent = ir.select(ok, value.top, old.top);
            ir.0.set_at(SIGNIFICANDS, slot, significand);
            ir.0.set_at(TOPS, slot, exponent);
        }
        let (tags, top) = ir.pop(tags, top, pops);
        let status = ir.with_top(status, top);
        let status = ir.select(ok, status, stack.fsw);
        ir.0.set(FSW, status);
        let tags = ir.select(ok, tags, stack.ftw);
        ir.0.set(FTW, tags);
        let slow = ir.not(ok);
        let operation = ir.c(operation);
        let operand = operand.unwrap_or_else(|| ir.c(0));
        ir.0.call_if(slow, x87, operation, operand);
        true
    }

    pub(super) fn inline_store(&mut self, operation: u64, format: u64, address: Value) -> bool {
        if self.exact_x87 || !matches!(format, SINGLE | DOUBLE) {
            return false;
        }
        let ir = &mut Ir(&mut *self.block);
        let (stack, masked) = ir.stack(0xc3f, 0x03f);
        let valid = ir.valid(stack, stack.top);
        let value = ir.register(stack.top);
        let zero = ir.zero(value);
        let (fraction, field_bits) = if format == SINGLE { (23, 8) } else { (52, 11) };
        let rounded = ir.round(value.significand, 63 - fraction, None);
        let exponent = ir.and(value.top, 0x7fff);
        let exponent = ir.op(Binary::Add, exponent, rounded.carry);
        let bias = (1u64 << (field_bits - 1)) - 1;
        let field = ir.add(exponent, bias.wrapping_sub(BIAS));
        let less = ir.add(field, u64::MAX);
        let normal = ir.is(Condition::Ult, less, (1 << field_bits) - 2);
        let nothing = ir.c(0);
        let integer = ir.0.compare(Condition::Slt, value.significand, nothing);
        let normal = ir.all(&[normal, integer]);
        let number = ir.any(zero, normal);
        let ok = ir.all(&[masked, valid, number]);
        let sign = ir.shr(value.top, 15);
        let sign = ir.and(sign, 1);
        let sign = ir.shl(sign, fraction + field_bits);
        let field = ir.shl(field, fraction);
        let mantissa = ir.and(rounded.kept, (1 << fraction) - 1);
        let bits = ir.op(Binary::Or, field, mantissa);
        let bits = ir.op(Binary::Or, bits, sign);
        let bits = ir.select(zero, sign, bits);
        let status = ir.and(stack.fsw, !(C1 | TOP));
        let status = ir.rounding(status, rounded.inexact, rounded.up);
        let (tags, top) = ir.pop(stack.ftw, stack.top, operation >> POPS & 3);
        let status = ir.with_top(status, top);
        let slow = ir.not(ok);
        let operation = ir.c(operation);
        ir.0.call_if(slow, x87, operation, nothing);
        // The helper leaves its value in the scratch register and its
        // words to commit after the store.
        let ty = if format == SINGLE {
            Type::I32
        } else {
            Type::I64
        };
        let helped = ir.0.get(ty, super::SCRATCH);
        let bits = ir.0.trunc(ty, bits);
        let stored = ir.select(ok, bits, helped);
        ir.0.store(address, stored);
        for (field, lowered, words) in [(FSW, status, STORED), (FTW, tags, STORED + 8)] {
            let helped = ir.0.get(Type::I64, words);
            let word = ir.select(ok, lowered, helped);
            ir.0.set(field, word);
        }
        true
    }
}

impl Ir<'_> {
    fn multiply(&mut self, a: Extended, b: Extended) -> Outcome {
        let low = self.op(Binary::Mul, a.significand, b.significand);
        let high = self.op(Binary::MulHighUnsigned, a.significand, b.significand);
        let normal = self.shr(high, 63);
        let one = self.c(1);
        let shift = self.op(Binary::Xor, normal, one);
        let shifted = self.op(Binary::Shl, high, shift);
        let carried = self.shr(low, 63);
        let carried = self.op(Binary::And, carried, shift);
        let high = self.op(Binary::Or, shifted, carried);
        let low = self.op(Binary::Shl, low, shift);
        let sticky = self.is(Condition::Ne, low, 0);
        let rounded = self.round(high, 11, Some(sticky));
        let significand = self.shl(rounded.kept, 11);
        let ea = self.and(a.top, 0x7fff);
        let eb = self.and(b.top, 0x7fff);
        let exponent = self.op(Binary::Add, ea, eb);
        let exponent = self.add(exponent, 0u64.wrapping_sub(BIAS));
        let exponent = self.op(Binary::Add, exponent, normal);
        let exponent = self.op(Binary::Add, exponent, rounded.carry);
        let sign = self.op(Binary::Xor, a.top, b.top);
        let sign = self.and(sign, 0x8000);
        let top = self.op(Binary::Or, sign, exponent);
        let zero = {
            let za = self.zero(a);
            let zb = self.zero(b);
            self.any(za, zb)
        };
        let nothing = self.c(0);
        let significand = self.select(zero, nothing, significand);
        let top = self.select(zero, sign, top);
        let exact = self.0.constant(Type::I8, 0);
        let inexact = self.select(zero, exact, rounded.inexact);
        let up = self.select(zero, exact, rounded.up);
        Outcome {
            value: Extended { significand, top },
            inexact,
            up,
        }
    }

    fn sum(&mut self, a: Extended, b: Extended, subtract: bool) -> Outcome {
        let b = if subtract {
            let sign = self.c(0x8000);
            Extended {
                significand: b.significand,
                top: self.op(Binary::Xor, b.top, sign),
            }
        } else {
            b
        };
        let ea = self.and(a.top, 0x7fff);
        let eb = self.and(b.top, 0x7fff);
        let higher = self.0.compare(Condition::Ugt, ea, eb);
        let level = self.0.compare(Condition::Eq, ea, eb);
        let larger = self.0.compare(Condition::Uge, a.significand, b.significand);
        let even = self.all(&[level, larger]);
        let first = self.any(higher, even);
        let (x, y) = (
            Extended {
                significand: self.select(first, a.significand, b.significand),
                top: self.select(first, a.top, b.top),
            },
            Extended {
                significand: self.select(first, b.significand, a.significand),
                top: self.select(first, b.top, a.top),
            },
        );
        let ex = self.select(first, ea, eb);
        let ey = self.select(first, eb, ea);
        let distance = self.op(Binary::Sub, ex, ey);
        let far = self.is(Condition::Ugt, distance, 63);
        let limit = self.c(63);
        let distance = self.select(far, limit, distance);
        let big = self.shr(x.significand, 1);
        let small = self.shr(y.significand, 1);
        let aligned = self.op(Binary::Shr, small, distance);
        let one = self.c(1);
        let mask = self.op(Binary::Shl, one, distance);
        let mask = self.add(mask, u64::MAX);
        let lost = self.op(Binary::And, small, mask);
        let lost = self.is(Condition::Ne, lost, 0);
        let lost = self.0.zext(Type::I64, lost);
        let aligned = self.op(Binary::Or, aligned, lost);
        let signs = self.op(Binary::Xor, x.top, y.top);
        let signs = self.and(signs, 0x8000);
        let same = self.is(Condition::Eq, signs, 0);
        let added = self.op(Binary::Add, big, aligned);
        let taken = self.op(Binary::Sub, big, aligned);
        let total = self.select(same, added, taken);
        let cancelled = self.is(Condition::Eq, total, 0);
        let shift = self.0.unary(Unary::LeadingZeros, total);
        let normal = self.op(Binary::Shl, total, shift);
        let rounded = self.round(normal, 11, None);
        let significand = self.shl(rounded.kept, 11);
        let exponent = self.add(ex, 1);
        let exponent = self.op(Binary::Sub, exponent, shift);
        let exponent = self.op(Binary::Add, exponent, rounded.carry);
        let sign = self.and(x.top, 0x8000);
        let top = self.op(Binary::Or, sign, exponent);
        // A total of zero is +0 to nearest; where an operand is zero, the
        // result is the other one exactly, two zeros keeping a sign they
        // share.
        let za = self.zero(a);
        let zb = self.zero(b);
        let nothing = self.c(0);
        let significand = self.select(cancelled, nothing, significand);
        let top = self.select(cancelled, nothing, top);
        let significand = self.select(zb, a.significand, significand);
        let top = self.select(zb, a.top, top);
        let significand = self.select(za, b.significand, significand);
        let top = self.select(za, b.top, top);
        let both = self.all(&[za, zb]);
        let shared = self.op(Binary::And, a.top, b.top);
        let top = self.select(both, shared, top);
        let either = self.any(za, zb);
        let exact = self.any(either, cancelled);
        let never = self.0.constant(Type::I8, 0);
        let inexact = self.select(exact, never, rounded.inexact);
        let up = self.select(exact, never, rounded.up);
        Outcome {
            value: Extended { significand, top },
            inexact,
            up,
        }
    }

    fn compare(&mut self, a: Extended, b: Extended) -> Value {
        let ea = self.and(a.top, 0x7fff);
        let eb = self.and(b.top, 0x7fff);
        let higher = self.0.compare(Condition::Ugt, ea, eb);
        let level = self.0.compare(Condition::Eq, ea, eb);
        let more = self.0.compare(Condition::Ugt, a.significand, b.significand);
        let same = self.0.compare(Condition::Eq, a.significand, b.significand);
        let more = self.all(&[level, more]);
        let greater = self.any(higher, more);
        let equal = self.all(&[level, same]);
        let lower = self.not(greater);
        let unequal = self.not(equal);
        let smaller = self.all(&[lower, unequal]);
        let sa = self.shr(a.top, 15);
        let sb = self.shr(b.top, 15);
        let negative = self.is(Condition::Ne, sa, 0);
        let signs = self.op(Binary::Xor, sa, sb);
        let differ = self.is(Condition::Ne, signs, 0);
        let za = self.zero(a);
        let zb = self.zero(b);
        let zeros = self.all(&[za, zb]);
        let by_magnitude = self.select(negative, greater, smaller);
        let not_zeros = self.not(zeros);
        let by_sign = self.all(&[negative, not_zeros]);
        let less = self.select(differ, by_sign, by_magnitude);
        let same_sign = self.not(differ);
        let equal = self.all(&[equal, same_sign]);
        let equal = self.any(equal, zeros);
        let c3 = self.flag(equal, C3);
        let c0 = self.flag(less, C0);
        self.op(Binary::Or, c3, c0)
    }
}
