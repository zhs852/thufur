//! 64-bit integers, as two lanes, low word first, on the 32-bit instructions
//! the device already runs: carry and borrow forms, 32-bit high products and
//! `movc`, with division a 64-step loop.
use crate::lower::{Arguments, Location, Lower, Pointer, temp_read, temp_write};
use crate::module::{BinaryOp, CastOp, Constant, Type, ValueId};
use crate::tokens::{Index, Operand, op};
use crate::{Error, Result};

/// A 64-bit value's low and high words.
pub(crate) type Pair = [Operand; 2];

fn literal(value: u32) -> Operand {
    Operand::literal(value)
}

impl Lower<'_> {
    pub(crate) fn is_wide(&self, id: ValueId) -> Result<bool> {
        Ok(matches!(self.ty(id)?, Type::Integer(64)))
    }

    /// A 64-bit value's words as sources.
    pub(crate) fn wide(&mut self, id: ValueId) -> Result<Pair> {
        if let Some(constant) = self.constant(id) {
            let bits = match constant {
                Constant::Int(value) => *value as u64,
                Constant::Undef | Constant::Null => 0,
                _ => return Err(Error::Malformed("64-bit constant")),
            };
            return Ok([literal(bits as u32), literal((bits >> 32) as u32)]);
        }
        match self.locations.get(&id) {
            Some(Location::Wide(pair)) => Ok(pair.clone()),
            Some(_) => Err(Error::Malformed("not a 64-bit value")),
            None => Err(Error::Malformed("value used before it is defined")),
        }
    }

    pub(crate) fn define_wide(&mut self, id: ValueId) -> Pair {
        let (low, high) = (self.lane(), self.lane());
        self.locations
            .insert(id, Location::Wide([temp_read(low), temp_read(high)]));
        [temp_write(low), temp_write(high)]
    }

    pub(crate) fn compute(&mut self, opcode: u32, sources: &[&Operand]) -> Operand {
        let lane = self.lane();
        let dest = temp_write(lane);
        let mut operands = vec![&dest];
        operands.extend_from_slice(sources);
        self.out.emit(opcode, &operands);
        temp_read(lane)
    }

    /// Two destinations at once, as `umul`, `uaddc` and `usubb` give them.
    fn compute_two(&mut self, opcode: u32, a: &Operand, b: &Operand) -> (Operand, Operand) {
        let (first, second) = (self.lane(), self.lane());
        self.out
            .emit(opcode, &[&temp_write(first), &temp_write(second), a, b]);
        (temp_read(first), temp_read(second))
    }

    pub(crate) fn store_pair(&mut self, dest: &Pair, value: &Pair) {
        self.out.emit(op::MOV, &[&dest[0], &value[0]]);
        self.out.emit(op::MOV, &[&dest[1], &value[1]]);
    }

    pub(crate) fn add_pairs(&mut self, a: &Pair, b: &Pair) -> Pair {
        let (low, carry) = self.compute_two(op::UADDC, &a[0], &b[0]);
        let high = self.compute(op::IADD, &[&a[1], &b[1]]);
        let high = self.compute(op::IADD, &[&high, &carry]);
        [low, high]
    }

    fn subtract_pairs(&mut self, a: &Pair, b: &Pair) -> Pair {
        let (low, borrow) = self.compute_two(op::USUBB, &a[0], &b[0]);
        let minus = self.compute(op::INEG, &[&b[1]]);
        let high = self.compute(op::IADD, &[&a[1], &minus]);
        let minus = self.compute(op::INEG, &[&borrow]);
        let high = self.compute(op::IADD, &[&high, &minus]);
        [low, high]
    }

    fn negate_pair(&mut self, a: &Pair) -> Pair {
        self.subtract_pairs(&[literal(0), literal(0)], a)
    }

    pub(crate) fn multiply_pairs(&mut self, a: &Pair, b: &Pair) -> Pair {
        let (high, low) = self.compute_two(op::UMUL, &a[0], &b[0]);
        let (_, cross) = self.compute_two(op::UMUL, &a[0], &b[1]);
        let (_, other) = self.compute_two(op::UMUL, &a[1], &b[0]);
        let high = self.compute(op::IADD, &[&high, &cross]);
        let high = self.compute(op::IADD, &[&high, &other]);
        [low, high]
    }

    pub(crate) fn select_pair(&mut self, condition: &Operand, a: &Pair, b: &Pair) -> Pair {
        [
            self.compute(op::MOVC, &[condition, &a[0], &b[0]]),
            self.compute(op::MOVC, &[condition, &a[1], &b[1]]),
        ]
    }

    /// A shift by the low six bits of `amount`; `kind` is `op::ISHL`,
    /// `op::USHR` or `op::ISHR`.
    fn shift_pair(&mut self, kind: u32, a: &Pair, amount: &Operand) -> Pair {
        let n = self.compute(op::AND, &[amount, &literal(63)]);
        let big = self.compute(op::UGE, &[&n, &literal(32)]);
        // 31 - (n & 31): what the word crossing over is shifted by after a
        // first shift by one, so a shift by zero moves nothing across.
        let rest = self.compute(op::XOR, &[&n, &literal(31)]);
        if kind == op::ISHL {
            let low = self.compute(op::ISHL, &[&a[0], &n]);
            let across = self.compute(op::USHR, &[&a[0], &literal(1)]);
            let across = self.compute(op::USHR, &[&across, &rest]);
            let high = self.compute(op::ISHL, &[&a[1], &n]);
            let high = self.compute(op::OR, &[&high, &across]);
            let high = self.compute(op::MOVC, &[&big, &low, &high]);
            let low = self.compute(op::MOVC, &[&big, &literal(0), &low]);
            return [low, high];
        }
        let high = self.compute(kind, &[&a[1], &n]);
        let low = self.compute(op::USHR, &[&a[0], &n]);
        let across = self.compute(op::ISHL, &[&a[1], &literal(1)]);
        let across = self.compute(op::ISHL, &[&across, &rest]);
        let low = self.compute(op::OR, &[&low, &across]);
        let fill = if kind == op::ISHR {
            self.compute(op::ISHR, &[&a[1], &literal(31)])
        } else {
            literal(0)
        };
        let low = self.compute(op::MOVC, &[&big, &high, &low]);
        let high = self.compute(op::MOVC, &[&big, &fill, &high]);
        [low, high]
    }

    /// Whether `a` is below `b`, as all ones or zero.
    pub(crate) fn below(&mut self, a: &Pair, b: &Pair, signed: bool) -> Operand {
        let high = if signed { op::ILT } else { op::ULT };
        let less = self.compute(high, &[&a[1], &b[1]]);
        let same = self.compute(op::IEQ, &[&a[1], &b[1]]);
        let low = self.compute(op::ULT, &[&a[0], &b[0]]);
        let low = self.compute(op::AND, &[&same, &low]);
        self.compute(op::OR, &[&less, &low])
    }

    fn equal(&mut self, a: &Pair, b: &Pair) -> Operand {
        let low = self.compute(op::IEQ, &[&a[0], &b[0]]);
        let high = self.compute(op::IEQ, &[&a[1], &b[1]]);
        self.compute(op::AND, &[&low, &high])
    }

    /// Unsigned quotient and remainder: restoring division, a bit a step
    /// from the top. A divisor of zero gives all ones and the dividend.
    fn divide_pairs(&mut self, a: &Pair, b: &Pair) -> (Pair, Pair) {
        let state = self.register();
        let rest = self.register();
        let step = self.lane();
        let [q_low, q_high, r_low, r_high] =
            [0, 1, 2, 3].map(|lane| (Operand::temp_lane(state, lane), (state, lane)));
        for lane in 0..4 {
            self.out.emit(
                op::MOV,
                &[&Operand::temp_write(state, 1 << lane), &literal(0)],
            );
        }
        self.out.emit(op::MOV, &[&temp_write(step), &literal(64)]);
        self.out.emit(op::LOOP, &[]);
        let counter = temp_read(step);
        self.out.control(op::IF, 0, &[&counter]);
        self.out.emit(op::BREAK, &[]);
        self.out.emit(op::END_IF, &[]);
        self.out
            .emit(op::IADD, &[&temp_write(step), &counter, &literal(u32::MAX)]);
        // The remainder shifted up by one, the bit it pushes out kept.
        let out_bit = |lane: u32| Operand::temp_lane(rest, lane);
        let rest_write = |lane: u32| Operand::temp_write(rest, 1 << lane);
        self.out
            .emit(op::USHR, &[&rest_write(0), &r_high.0, &literal(31)]);
        self.out
            .emit(op::USHR, &[&rest_write(1), &r_low.0, &literal(31)]);
        self.out
            .emit(op::ISHL, &[&temp_write(r_high.1), &r_high.0, &literal(1)]);
        self.out
            .emit(op::OR, &[&temp_write(r_high.1), &r_high.0, &out_bit(1)]);
        self.out
            .emit(op::ISHL, &[&temp_write(r_low.1), &r_low.0, &literal(1)]);
        // The dividend's bit at the counter.
        let big = self.compute(op::UGE, &[&counter, &literal(32)]);
        let word = self.compute(op::MOVC, &[&big, &a[1], &a[0]]);
        let bit = self.compute(op::USHR, &[&word, &counter]);
        let bit = self.compute(op::AND, &[&bit, &literal(1)]);
        self.out
            .emit(op::OR, &[&temp_write(r_low.1), &r_low.0, &bit]);
        // Subtract where the remainder reaches the divisor.
        let remainder = [r_low.0.clone(), r_high.0.clone()];
        let below = self.below(&remainder, b, false);
        let reaches = self.compute(op::NOT, &[&below]);
        let carried = self.compute(op::INE, &[&out_bit(0), &literal(0)]);
        let reaches = self.compute(op::OR, &[&reaches, &carried]);
        let difference = self.subtract_pairs(&remainder, b);
        self.out.emit(
            op::MOVC,
            &[&temp_write(r_low.1), &reaches, &difference[0], &r_low.0],
        );
        self.out.emit(
            op::MOVC,
            &[&temp_write(r_high.1), &reaches, &difference[1], &r_high.0],
        );
        let mask = self.compute(op::ISHL, &[&literal(1), &counter]);
        let mask = self.compute(op::AND, &[&mask, &reaches]);
        let low_mask = self.compute(op::MOVC, &[&big, &literal(0), &mask]);
        let high_mask = self.compute(op::MOVC, &[&big, &mask, &literal(0)]);
        self.out
            .emit(op::OR, &[&temp_write(q_low.1), &q_low.0, &low_mask]);
        self.out
            .emit(op::OR, &[&temp_write(q_high.1), &q_high.0, &high_mask]);
        self.out.emit(op::END_LOOP, &[]);
        ([q_low.0, q_high.0], [r_low.0, r_high.0])
    }

    /// Signed division through magnitudes: the quotient is negative when
    /// the signs differ, the remainder takes the dividend's.
    fn divide_signed(&mut self, a: &Pair, b: &Pair, remainder: bool) -> Pair {
        let zero = [literal(0), literal(0)];
        let a_negative = self.compute(op::ILT, &[&a[1], &literal(0)]);
        let b_negative = self.compute(op::ILT, &[&b[1], &literal(0)]);
        let minus_a = self.negate_pair(a);
        let minus_b = self.negate_pair(b);
        let a_size = self.select_pair(&a_negative, &minus_a, a);
        let b_size = self.select_pair(&b_negative, &minus_b, b);
        let (quotient, rest) = self.divide_pairs(&a_size, &b_size);
        let (value, negative) = if remainder {
            (rest, a_negative)
        } else {
            let differ = self.compute(op::XOR, &[&a_negative, &b_negative]);
            (quotient, differ)
        };
        let flipped = self.subtract_pairs(&zero, &value);
        self.select_pair(&negative, &flipped, &value)
    }

    pub(crate) fn wide_binary(
        &mut self,
        result: ValueId,
        binary: BinaryOp,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<()> {
        let a = self.wide(lhs)?;
        let value = match binary {
            BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => {
                let amount = self.wide(rhs)?;
                let kind = match binary {
                    BinaryOp::Shl => op::ISHL,
                    BinaryOp::LShr => op::USHR,
                    _ => op::ISHR,
                };
                self.shift_pair(kind, &a, &amount[0])
            }
            _ => {
                let b = self.wide(rhs)?;
                match binary {
                    BinaryOp::Add => self.add_pairs(&a, &b),
                    BinaryOp::Sub => self.subtract_pairs(&a, &b),
                    BinaryOp::Mul => self.multiply_pairs(&a, &b),
                    BinaryOp::UDiv => self.divide_pairs(&a, &b).0,
                    BinaryOp::URem => self.divide_pairs(&a, &b).1,
                    BinaryOp::SDiv => self.divide_signed(&a, &b, false),
                    BinaryOp::SRem => self.divide_signed(&a, &b, true),
                    BinaryOp::And | BinaryOp::Or | BinaryOp::Xor => {
                        let opcode = match binary {
                            BinaryOp::And => op::AND,
                            BinaryOp::Or => op::OR,
                            _ => op::XOR,
                        };
                        [
                            self.compute(opcode, &[&a[0], &b[0]]),
                            self.compute(opcode, &[&a[1], &b[1]]),
                        ]
                    }
                    _ => unreachable!(),
                }
            }
        };
        let dest = self.define_wide(result);
        self.store_pair(&dest, &value);
        Ok(())
    }

    pub(crate) fn wide_compare(
        &mut self,
        result: ValueId,
        predicate: u32,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<()> {
        let (a, b) = (self.wide(lhs)?, self.wide(rhs)?);
        // Each is whether it is signed, whether to swap, whether to invert.
        let value = match predicate {
            32 => self.equal(&a, &b),
            33 => {
                let same = self.equal(&a, &b);
                self.compute(op::NOT, &[&same])
            }
            34..=41 => {
                let signed = predicate >= 38;
                let (swap, invert) = match (predicate - 34) % 4 {
                    // Greater, greater or equal, less, less or equal.
                    0 => (true, false),
                    1 => (false, true),
                    2 => (false, false),
                    _ => (true, true),
                };
                let (x, y) = if swap { (&b, &a) } else { (&a, &b) };
                let less = self.below(x, y, signed);
                if invert {
                    self.compute(op::NOT, &[&less])
                } else {
                    less
                }
            }
            _ => return Err(Error::Malformed("64-bit compare predicate")),
        };
        let dest = self.define(result);
        self.out.emit(op::MOV, &[&dest, &value]);
        Ok(())
    }

    pub(crate) fn wide_select(
        &mut self,
        result: ValueId,
        condition: ValueId,
        then: ValueId,
        otherwise: ValueId,
    ) -> Result<()> {
        let condition = self.source(condition)?;
        let (a, b) = (self.wide(then)?, self.wide(otherwise)?);
        let value = self.select_pair(&condition, &a, &b);
        let dest = self.define_wide(result);
        self.store_pair(&dest, &value);
        Ok(())
    }

    pub(crate) fn wide_cast(
        &mut self,
        result: ValueId,
        cast: CastOp,
        value: ValueId,
    ) -> Result<()> {
        let from = self.ty(value)?.clone();
        let to = self.ty(result)?.clone();
        if matches!(from, Type::Double) || matches!(to, Type::Double) {
            return Err(Error::Unsupported("double precision"));
        }
        if from == Type::Integer(64) && to == Type::Integer(64) {
            let pair = self.wide(value)?;
            let dest = self.define_wide(result);
            self.store_pair(&dest, &pair);
            return Ok(());
        }
        if from == Type::Integer(64) {
            let pair = self.wide(value)?;
            let dest = self.define(result);
            match cast {
                CastOp::Trunc if to == Type::Integer(1) => {
                    let low = self.compute(op::AND, &[&pair[0], &literal(1)]);
                    self.out.emit(op::INE, &[&dest, &low, &literal(0)]);
                }
                CastOp::Trunc => self.out.emit(op::MOV, &[&dest, &pair[0]]),
                CastOp::UiToFp => {
                    let value = self.float_of(&pair);
                    self.out.emit(op::MOV, &[&dest, &value]);
                }
                CastOp::SiToFp => {
                    let negative = self.compute(op::ILT, &[&pair[1], &literal(0)]);
                    let minus = self.negate_pair(&pair);
                    let size = self.select_pair(&negative, &minus, &pair);
                    let value = self.float_of(&size);
                    let sign = self.compute(op::AND, &[&negative, &literal(0x8000_0000)]);
                    self.out.emit(op::XOR, &[&dest, &value, &sign]);
                }
                _ => return Err(Error::Malformed("cast of a 64-bit integer")),
            }
            return Ok(());
        }
        let source = self.source(value)?;
        let value = match cast {
            CastOp::ZExt => {
                let low = match from {
                    Type::Integer(bits) if bits < 32 => {
                        self.compute(op::AND, &[&source, &literal((1 << bits) - 1)])
                    }
                    _ => source,
                };
                [low, literal(0)]
            }
            CastOp::SExt => {
                let low = match from {
                    // A true boolean is all ones already.
                    Type::Integer(bits) if bits > 1 && bits < 32 => {
                        self.compute(op::IBFE, &[&literal(bits), &literal(0), &source])
                    }
                    _ => source,
                };
                let high = self.compute(op::ISHR, &[&low, &literal(31)]);
                [low, high]
            }
            CastOp::FpToUi => self.integer_of(&source),
            CastOp::FpToSi => {
                let negative = self.compute(op::LT, &[&source, &literal(0)]);
                let size = source.clone().with_modifier(2);
                let size = self.integer_of(&size);
                let minus = self.negate_pair(&size);
                self.select_pair(&negative, &minus, &size)
            }
            _ => return Err(Error::Malformed("cast to a 64-bit integer")),
        };
        let dest = self.define_wide(result);
        self.store_pair(&dest, &value);
        Ok(())
    }

    /// An unsigned 64-bit integer as the nearest float: its top 32 bits from
    /// the highest set one, the rest as a sticky bit, converted once and
    /// scaled by a power of two, which rounds as one conversion would.
    fn float_of(&mut self, a: &Pair) -> Operand {
        // Leading zeros of the high word, which is zero only for small values.
        let leading = self.compute(op::FIRSTBIT_HI, &[&a[1]]);
        let small = self.compute(op::IEQ, &[&a[1], &literal(0)]);
        let leading = self.compute(op::MOVC, &[&small, &literal(32), &leading]);
        let shifted = self.shift_pair(op::ISHL, a, &leading);
        let sticky = self.compute(op::INE, &[&shifted[0], &literal(0)]);
        let sticky = self.compute(op::AND, &[&sticky, &literal(1)]);
        let top = self.compute(op::OR, &[&shifted[1], &sticky]);
        let top = self.compute(op::UTOF, &[&top]);
        // 2^(32 - leading), built from its exponent field.
        let exponent = self.compute(op::INEG, &[&leading]);
        let exponent = self.compute(op::IADD, &[&exponent, &literal(127 + 32)]);
        let scale = self.compute(op::ISHL, &[&exponent, &literal(23)]);
        let value = self.compute(op::MUL, &[&top, &scale]);
        let low = self.compute(op::UTOF, &[&a[0]]);
        self.compute(op::MOVC, &[&small, &low, &value])
    }

    /// A non-negative float's integer part as an unsigned 64-bit integer:
    /// its high word is the float divided by 2^32, exactly, and the rest
    /// fits the low word.
    fn integer_of(&mut self, value: &Operand) -> Pair {
        const TWO_TO_32: u32 = 0x4f80_0000;
        const TWO_TO_MINUS_32: u32 = 0x2f80_0000;
        let high = self.compute(op::MUL, &[value, &literal(TWO_TO_MINUS_32)]);
        let high = self.compute(op::FTOU, &[&high]);
        let whole = self.compute(op::UTOF, &[&high]);
        let whole = self.compute(op::MUL, &[&whole, &literal(TWO_TO_32)]);
        let minus = crate::lower::negated(&whole);
        let rest = self.compute(op::ADD, &[value, &minus]);
        let low = self.compute(op::FTOU, &[&rest]);
        [low, high]
    }

    /// `dx.op` calls with a 64-bit overload: bit counts and searches,
    /// reversal, and integer min and max.
    pub(crate) fn wide_operation(
        &mut self,
        number: u32,
        result: ValueId,
        args: Arguments<'_>,
    ) -> Result<()> {
        let a = self.wide(args.at(1)?)?;
        match number {
            30 => {
                let low = self.compute(op::BFREV, &[&a[1]]);
                let high = self.compute(op::BFREV, &[&a[0]]);
                let dest = self.define_wide(result);
                self.store_pair(&dest, &[low, high]);
            }
            31 => {
                let low = self.compute(op::COUNTBITS, &[&a[0]]);
                let high = self.compute(op::COUNTBITS, &[&a[1]]);
                let dest = self.define(result);
                self.out.emit(op::IADD, &[&dest, &low, &high]);
            }
            32..=34 => {
                // From the bottom for 32; from the top for 33 and 34, which
                // counts a negative value's leading ones as zeros.
                let a = if number == 34 {
                    let sign = self.compute(op::ISHR, &[&a[1], &literal(31)]);
                    [
                        self.compute(op::XOR, &[&a[0], &sign]),
                        self.compute(op::XOR, &[&a[1], &sign]),
                    ]
                } else {
                    a
                };
                let (first, second, opcode) = if number == 32 {
                    (&a[0], &a[1], op::FIRSTBIT_LO)
                } else {
                    (&a[1], &a[0], op::FIRSTBIT_HI)
                };
                let found = self.compute(opcode, &[first]);
                let other = self.compute(opcode, &[second]);
                let none = self.compute(op::IEQ, &[&other, &literal(u32::MAX)]);
                let other = self.compute(op::IADD, &[&other, &literal(32)]);
                let other = self.compute(op::MOVC, &[&none, &literal(u32::MAX), &other]);
                let empty = self.compute(op::IEQ, &[first, &literal(0)]);
                let dest = self.define(result);
                self.out.emit(op::MOVC, &[&dest, &empty, &other, &found]);
            }
            37..=40 => {
                let b = self.wide(args.at(2)?)?;
                let less = self.below(&a, &b, number <= 38);
                let take_a = if matches!(number, 37 | 39) {
                    self.compute(op::NOT, &[&less])
                } else {
                    less
                };
                let value = self.select_pair(&take_a, &a, &b);
                let dest = self.define_wide(result);
                self.store_pair(&dest, &value);
            }
            48 | 49 => {
                let (b, c) = (self.wide(args.at(2)?)?, self.wide(args.at(3)?)?);
                let product = self.multiply_pairs(&a, &b);
                let value = self.add_pairs(&product, &c);
                let dest = self.define_wide(result);
                self.store_pair(&dest, &value);
            }
            _ => return Err(Error::Unsupported("a 64-bit overload of this dx.op")),
        }
        Ok(())
    }

    pub(crate) fn wide_load(&mut self, result: ValueId, pointer: Pointer) -> Result<()> {
        let next = pointer.next()?;
        let parts = [self.load_word(pointer)?, self.load_word(next)?];
        let dest = self.define_wide(result);
        self.store_pair(&dest, &parts);
        Ok(())
    }

    pub(crate) fn wide_store(&mut self, pointer: Pointer, value: ValueId) -> Result<()> {
        let pair = self.wide(value)?;
        let next = pointer.next()?;
        self.store(pointer, &pair[0])?;
        self.store(next, &pair[1])
    }
}

impl Pointer {
    fn next(&self) -> Result<Self> {
        let step = |index: &Index, by: u32| match index {
            Index::Immediate(value) => Index::Immediate(value + by),
            Index::Relative(value, operand) => Index::Relative(value + by, operand.clone()),
        };
        Ok(match self {
            Pointer::Local { array, index } => Pointer::Local {
                array: *array,
                index: step(index, 1),
            },
            Pointer::Shared { memory, offset } => Pointer::Shared {
                memory: *memory,
                offset: step(offset, 4),
            },
            Pointer::Immediate { index } => Pointer::Immediate {
                index: step(index, 1),
            },
        })
    }
}
