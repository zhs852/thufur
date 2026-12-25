//! The SSE and SSE2 instructions on XMM registers, which the state holds:
//! moves through 64-bit halves, and lane operations, shuffles and
//! conversions as the IR's vector operations on the registers in place;
//! [`sse4`](crate::sse4) has the later extensions and PEXTRW and PINSRW. A
//! memory operand loads into the scratch register first, a 16-byte one
//! raising #GP unless it is aligned or an unaligned move's. COMISS and
//! UCOMISS set ZF, PF and CF as raw flags. The VEX forms lower here too, by
//! the mnemonic of the legacy one: a first source of their own, and the
//! upper halves of 256-bit operands as the same operation once more.
use crate::{
    Lower,
    fpu::{SCRATCH, scratch, upper, xmm_offset},
    mmx, sse4,
    system::{self, GENERAL_PROTECTION},
    width,
};
use iced_x86::{EncodingKind, Instruction, Mnemonic, OpKind, Register};
use thufur_translator::ir::{
    Accumulate, Binary, Condition, Convert, Float, IntConversion, Lanes, Precision, Relation, Type,
    Unary, Value, Vector,
};

use Precision::{Double, Single};

/// The instructions that combine each lane of the destination with the
/// source's, or convert the source's into it.
pub(crate) const LANES: &[(Mnemonic, Vector)] = &[
    (Mnemonic::Andps, Vector::And),
    (Mnemonic::Andpd, Vector::And),
    (Mnemonic::Pand, Vector::And),
    (Mnemonic::Andnps, Vector::AndNot),
    (Mnemonic::Andnpd, Vector::AndNot),
    (Mnemonic::Pandn, Vector::AndNot),
    (Mnemonic::Orps, Vector::Or),
    (Mnemonic::Orpd, Vector::Or),
    (Mnemonic::Por, Vector::Or),
    (Mnemonic::Xorps, Vector::Xor),
    (Mnemonic::Xorpd, Vector::Xor),
    (Mnemonic::Pxor, Vector::Xor),
    (Mnemonic::Paddb, Vector::Add(Lanes::B)),
    (Mnemonic::Paddw, Vector::Add(Lanes::H)),
    (Mnemonic::Paddd, Vector::Add(Lanes::S)),
    (Mnemonic::Paddq, Vector::Add(Lanes::D)),
    (Mnemonic::Psubb, Vector::Sub(Lanes::B)),
    (Mnemonic::Psubw, Vector::Sub(Lanes::H)),
    (Mnemonic::Psubd, Vector::Sub(Lanes::S)),
    (Mnemonic::Psubq, Vector::Sub(Lanes::D)),
    (Mnemonic::Paddsb, Vector::AddSaturate(Lanes::B, true)),
    (Mnemonic::Paddsw, Vector::AddSaturate(Lanes::H, true)),
    (Mnemonic::Paddusb, Vector::AddSaturate(Lanes::B, false)),
    (Mnemonic::Paddusw, Vector::AddSaturate(Lanes::H, false)),
    (Mnemonic::Psubsb, Vector::SubSaturate(Lanes::B, true)),
    (Mnemonic::Psubsw, Vector::SubSaturate(Lanes::H, true)),
    (Mnemonic::Psubusb, Vector::SubSaturate(Lanes::B, false)),
    (Mnemonic::Psubusw, Vector::SubSaturate(Lanes::H, false)),
    (Mnemonic::Pmullw, Vector::Mul(Lanes::H, Accumulate::None)),
    (Mnemonic::Pmulhw, Vector::MulHigh(true)),
    (Mnemonic::Pmulhuw, Vector::MulHigh(false)),
    (Mnemonic::Pmuludq, Vector::MulWide(false)),
    (Mnemonic::Pmaddwd, Vector::MulPairs),
    (Mnemonic::Psadbw, Vector::SumDifferences),
    (Mnemonic::Pavgb, Vector::Average(Lanes::B)),
    (Mnemonic::Pavgw, Vector::Average(Lanes::H)),
    (Mnemonic::Pminub, Vector::Min(Lanes::B, false)),
    (Mnemonic::Pmaxub, Vector::Max(Lanes::B, false)),
    (Mnemonic::Pminsw, Vector::Min(Lanes::H, true)),
    (Mnemonic::Pmaxsw, Vector::Max(Lanes::H, true)),
    (Mnemonic::Pcmpeqb, Vector::Equal(Lanes::B)),
    (Mnemonic::Pcmpeqw, Vector::Equal(Lanes::H)),
    (Mnemonic::Pcmpeqd, Vector::Equal(Lanes::S)),
    (Mnemonic::Pcmpgtb, Vector::Greater(Lanes::B, true)),
    (Mnemonic::Pcmpgtw, Vector::Greater(Lanes::H, true)),
    (Mnemonic::Pcmpgtd, Vector::Greater(Lanes::S, true)),
    (Mnemonic::Packsswb, Vector::Pack(Lanes::H, false)),
    (Mnemonic::Packssdw, Vector::Pack(Lanes::S, false)),
    (Mnemonic::Packuswb, Vector::Pack(Lanes::H, true)),
    (Mnemonic::Cvtss2sd, Vector::Convert(Convert::Widen(true))),
    (Mnemonic::Cvtps2pd, Vector::Convert(Convert::Widen(false))),
    (Mnemonic::Cvtsd2ss, Vector::Convert(Convert::Narrow(true))),
    (Mnemonic::Cvtpd2ps, Vector::Convert(Convert::Narrow(false))),
    (
        Mnemonic::Cvtdq2ps,
        Vector::Convert(Convert::FromInt(Single)),
    ),
    (
        Mnemonic::Cvtdq2pd,
        Vector::Convert(Convert::FromInt(Double)),
    ),
    (
        Mnemonic::Cvtps2dq,
        Vector::Convert(Convert::ToInt(Single, false)),
    ),
    (
        Mnemonic::Cvttps2dq,
        Vector::Convert(Convert::ToInt(Single, true)),
    ),
    (
        Mnemonic::Cvtpd2dq,
        Vector::Convert(Convert::ToInt(Double, false)),
    ),
    (
        Mnemonic::Cvttpd2dq,
        Vector::Convert(Convert::ToInt(Double, true)),
    ),
];

/// The floating-point lane operations, in the packed single, packed
/// double, scalar single and scalar double forms.
const FLOATS: &[([Mnemonic; 4], Float)] = &[
    (
        [
            Mnemonic::Addps,
            Mnemonic::Addpd,
            Mnemonic::Addss,
            Mnemonic::Addsd,
        ],
        Float::Add,
    ),
    (
        [
            Mnemonic::Subps,
            Mnemonic::Subpd,
            Mnemonic::Subss,
            Mnemonic::Subsd,
        ],
        Float::Sub,
    ),
    (
        [
            Mnemonic::Mulps,
            Mnemonic::Mulpd,
            Mnemonic::Mulss,
            Mnemonic::Mulsd,
        ],
        Float::Mul,
    ),
    (
        [
            Mnemonic::Divps,
            Mnemonic::Divpd,
            Mnemonic::Divss,
            Mnemonic::Divsd,
        ],
        Float::Div,
    ),
    (
        [
            Mnemonic::Minps,
            Mnemonic::Minpd,
            Mnemonic::Minss,
            Mnemonic::Minsd,
        ],
        Float::Min,
    ),
    (
        [
            Mnemonic::Maxps,
            Mnemonic::Maxpd,
            Mnemonic::Maxss,
            Mnemonic::Maxsd,
        ],
        Float::Max,
    ),
    (
        [
            Mnemonic::Sqrtps,
            Mnemonic::Sqrtpd,
            Mnemonic::Sqrtss,
            Mnemonic::Sqrtsd,
        ],
        Float::Sqrt,
    ),
    (
        [
            Mnemonic::Rcpps,
            Mnemonic::INVALID,
            Mnemonic::Rcpss,
            Mnemonic::INVALID,
        ],
        Float::Reciprocal,
    ),
    (
        [
            Mnemonic::Rsqrtps,
            Mnemonic::INVALID,
            Mnemonic::Rsqrtss,
            Mnemonic::INVALID,
        ],
        Float::ReciprocalRoot,
    ),
    (
        [
            Mnemonic::Cmpps,
            Mnemonic::Cmppd,
            Mnemonic::Cmpss,
            Mnemonic::Cmpsd,
        ],
        Float::Compare(Relation::Equal),
    ),
];

/// CMPPS's predicates in their immediate's order.
const RELATIONS: [Relation; 8] = [
    Relation::Equal,
    Relation::Less,
    Relation::LessEqual,
    Relation::Unordered,
    Relation::NotEqual,
    Relation::NotLess,
    Relation::NotLessEqual,
    Relation::Ordered,
];

/// The forms' precision and whether they are scalar.
const FORMS: [(Precision, bool); 4] = [
    (Single, false),
    (Double, false),
    (Single, true),
    (Double, true),
];

pub(crate) fn vector_index(register: Register) -> Option<usize> {
    let first = match register.is_ymm() {
        true => Register::YMM0,
        false => Register::XMM0,
    };
    let index = (register as usize).checked_sub(first as usize)?;
    ((register.is_xmm() || register.is_ymm()) && index < 16).then_some(index)
}

pub(crate) fn is_vex(instruction: &Instruction) -> bool {
    instruction.encoding() == EncodingKind::VEX
}

/// How many operands come before the immediate.
fn operands(instruction: &Instruction) -> u32 {
    (0..instruction.op_count())
        .take_while(|&operand| instruction.op_kind(operand) != OpKind::Immediate8)
        .count() as u32
}

/// The bytes of source that half of a 256-bit widening operation takes.
fn widened(op: Vector) -> Option<usize> {
    match op {
        Vector::Extend(from, to, _) => Some(16 >> (to as u8 - from as u8)),
        Vector::Convert(Convert::Widen(false) | Convert::FromInt(Double)) => Some(8),
        _ => None,
    }
}

/// A 256-bit operation's immediate for its upper half.
fn upper_immediate(mnemonic: Mnemonic, imm: u8) -> u8 {
    match mnemonic {
        Mnemonic::Blendps => imm >> 4,
        Mnemonic::Mpsadbw => imm >> 3,
        Mnemonic::Blendpd | Mnemonic::Shufpd => imm >> 2,
        _ => imm,
    }
}

pub(crate) fn lane_operation(mnemonic: Mnemonic) -> Option<Vector> {
    LANES
        .iter()
        .chain(sse4::LANES)
        .find(|&&(lanes, _)| lanes == mnemonic)
        .map(|&(_, op)| op)
}

fn float_operation(mnemonic: Mnemonic) -> Option<(Float, Precision, bool)> {
    FLOATS.iter().find_map(|&(forms, op)| {
        let form = forms.iter().position(|&form| form == mnemonic)?;
        let (precision, scalar) = FORMS[form];
        Some((op, precision, scalar))
    })
}

/// Whether the operation writes only the low lane of its destination.
fn is_scalar(mnemonic: Mnemonic) -> bool {
    matches!(
        mnemonic,
        Mnemonic::Cvtss2sd | Mnemonic::Cvtsd2ss | Mnemonic::Roundss | Mnemonic::Roundsd
    ) || float_operation(mnemonic).is_some_and(|(.., scalar)| scalar)
}

/// A shift's lanes, whether it goes right and whether it is signed.
fn shift_lanes(mnemonic: Mnemonic) -> Option<(Lanes, bool, bool)> {
    Some(match mnemonic {
        Mnemonic::Psllw => (Lanes::H, false, false),
        Mnemonic::Pslld => (Lanes::S, false, false),
        Mnemonic::Psllq => (Lanes::D, false, false),
        Mnemonic::Psrlw => (Lanes::H, true, false),
        Mnemonic::Psrld => (Lanes::S, true, false),
        Mnemonic::Psrlq => (Lanes::D, true, false),
        Mnemonic::Psraw => (Lanes::H, true, true),
        Mnemonic::Psrad => (Lanes::S, true, true),
        _ => return None,
    })
}

fn is_shift(mnemonic: Mnemonic) -> bool {
    shift_lanes(mnemonic).is_some() || matches!(mnemonic, Mnemonic::Pslldq | Mnemonic::Psrldq)
}

/// A PUNPCK's or UNPCK's indices: the low or high elements of `bytes` of
/// the first operand and the second in turn.
fn interleave(bytes: usize, high: bool) -> [u8; 16] {
    let start = if high { 8 } else { 0 };
    std::array::from_fn(|i| {
        let (element, which, byte) = (i / (2 * bytes), i / bytes % 2, i % bytes);
        (16 * which + start + element * bytes + byte) as u8
    })
}

/// The indices of four-byte (or `size`-byte) elements chosen from the
/// sources each element names.
fn elements(size: usize, chosen: [usize; 4]) -> [u8; 16] {
    std::array::from_fn(|i| (chosen[i / size.max(4)] * size + i % size) as u8)
}

impl Lower<'_> {
    pub(crate) fn xmm(&self, instruction: &Instruction, operand: u32) -> Option<u32> {
        (instruction.op_kind(operand) == OpKind::Register).then_some(())?;
        let register = instruction.op_register(operand);
        if register.is_mm() {
            return Some(mmx::slot(operand));
        }
        Some(xmm_offset(vector_index(register)?))
    }

    /// Raises #GP(0) unless `address` is aligned to `bytes`.
    pub(crate) fn aligned(&mut self, address: Value, bytes: usize) {
        self.block
            .aligned(address, bytes as u8, system::fault(GENERAL_PROTECTION, 0));
    }

    pub(crate) fn after(&mut self, address: Value, bytes: u32) -> Value {
        if bytes == 0 {
            return address;
        }
        let bytes = self.block.constant(Type::I64, bytes.into());
        self.block.binary(Binary::Add, address, bytes)
    }

    /// Loads `bytes` at `address` into the register at `offset`, all of them
    /// before any store.
    pub(crate) fn load_into(&mut self, address: Value, offset: u32, bytes: usize) -> Option<()> {
        let ty = width(bytes.min(8))?;
        let words: Vec<Value> = (0..bytes as u32)
            .step_by(8)
            .map(|at| {
                let address = self.after(address, at);
                self.block.load(ty, address)
            })
            .collect();
        for (word, value) in words.into_iter().enumerate().rev() {
            self.block.set(Self::word(offset, word), value);
        }
        Some(())
    }

    /// The field of 64-bit word `word` of the register at `offset`.
    fn word(offset: u32, word: usize) -> u32 {
        let half = if word < 2 { offset } else { upper(offset) };
        half + 8 * (word as u32 % 2)
    }

    /// The field of XMM operand `operand`, or the scratch register holding
    /// the memory operand, which a legacy instruction needs aligned unless
    /// `unaligned`.
    pub(crate) fn source(
        &mut self,
        instruction: &Instruction,
        operand: u32,
        unaligned: bool,
    ) -> Option<u32> {
        if instruction.op_kind(operand) != OpKind::Memory {
            return self.xmm(instruction, operand);
        }
        let bytes = instruction.memory_size().size();
        let address = self.address(instruction)?;
        if bytes == 16 && !unaligned && !is_vex(instruction) {
            self.aligned(address, bytes);
        }
        self.load_into(address, SCRATCH, bytes)?;
        Some(SCRATCH)
    }

    pub(crate) fn copy(&mut self, dst: u32, src: u32) {
        if dst != src {
            self.block.vector(Vector::Or, dst, src, src);
        }
    }

    /// Copies a result's low lane where it is `scalar`, else all of it.
    pub(crate) fn copy_result(&mut self, dst: u32, src: u32, precision: Precision, scalar: bool) {
        if !scalar {
            return self.copy(dst, src);
        }
        let ty = match precision {
            Single => Type::I32,
            Double => Type::I64,
        };
        let low = self.block.get(ty, src);
        self.block.set(dst, low);
    }

    /// The operand a result's other lanes come from: the destination, or a
    /// VEX form's first source.
    pub(crate) fn first(&self, instruction: &Instruction) -> Option<u32> {
        self.xmm(instruction, u32::from(operands(instruction) > 2))
    }

    pub(crate) fn last(instruction: &Instruction) -> u32 {
        operands(instruction) - 1
    }

    /// A legacy mnemonic's lane operation, on 128 or 256 bits.
    pub(crate) fn lanes(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        let dst = self.xmm(instruction, 0)?;
        let last = Self::last(instruction);
        let wide = instruction.op0_register().is_ymm();
        let mut imm = instruction.immediate8();
        if instruction.op_count() > last + 1 && is_shift(mnemonic) {
            let src = self.xmm(instruction, last)?;
            if wide {
                self.shift_by(mnemonic, imm, upper(dst), upper(src));
            }
            self.shift_by(mnemonic, imm, dst, src);
            return Some(());
        }
        let a = self.first(instruction)?;
        let b = self.source(instruction, last, false)?;
        match mnemonic {
            Mnemonic::Cmpps | Mnemonic::Cmppd | Mnemonic::Cmpss | Mnemonic::Cmpsd => {
                imm &= if is_vex(instruction) { 31 } else { 7 };
            }
            // A single from memory has no lane to choose.
            Mnemonic::Insertps if instruction.op_kind(last) == OpKind::Memory => imm &= 0x3f,
            _ => {}
        }
        if a != dst && is_scalar(mnemonic) {
            let into = if b == dst { scratch(4) } else { dst };
            self.copy(into, a);
            self.packed(mnemonic, imm, into, a, b)?;
            self.copy(dst, into);
            return Some(());
        }
        let op = lane_operation(mnemonic);
        if wide {
            // The upper half first: the lower one overwrites what it reads.
            let high = if let Some(bytes) = op.and_then(widened) {
                let indices = std::array::from_fn(|i| (i + bytes) as u8);
                self.block.shuffle(scratch(1), b, b, indices);
                scratch(1)
            } else if is_shift(mnemonic) {
                b
            } else {
                upper(b)
            };
            let imm = upper_immediate(mnemonic, imm);
            self.packed(mnemonic, imm, upper(dst), upper(a), high)?;
        } else if let Some(op) = op
            && (instruction.op_register(last).is_ymm() || instruction.memory_size().size() == 32)
        {
            let (low, high) = (scratch(1), scratch(2));
            self.block.vector(op, low, low, b);
            self.block.vector(op, high, high, upper(b));
            self.block.shuffle(dst, low, high, interleave(8, false));
            return Some(());
        }
        self.packed(mnemonic, imm, dst, a, b)
    }

    /// A legacy mnemonic's 128-bit operation; `dst` may be `a` or `b`.
    pub(crate) fn packed(
        &mut self,
        mnemonic: Mnemonic,
        imm: u8,
        dst: u32,
        a: u32,
        b: u32,
    ) -> Option<()> {
        if let Some(op) = lane_operation(mnemonic) {
            self.block.vector(op, dst, a, b);
            return Some(());
        }
        if let Some((op, precision, scalar)) = float_operation(mnemonic) {
            match op {
                Float::Compare(_) => self.compare(imm, precision, scalar, [dst, a, b]),
                op => self
                    .block
                    .vector(Vector::Float(op, precision, scalar), dst, a, b),
            }
            return Some(());
        }
        if let Some((lanes, right, signed)) = shift_lanes(mnemonic) {
            let count = self.block.get(Type::I64, b);
            let limit = self.block.constant(Type::I64, 64);
            let over = self.block.compare(Condition::Ugt, count, limit);
            let mut count = self.block.select(over, limit, count);
            if right {
                count = self.block.unary(Unary::Neg, count);
            }
            self.block.set(scratch(1), count);
            self.block
                .vector(Vector::Shift(lanes, signed), dst, a, scratch(1));
            return Some(());
        }
        let imm = usize::from(imm);
        let (first, indices) = match mnemonic {
            Mnemonic::Punpcklbw => (a, interleave(1, false)),
            Mnemonic::Punpcklwd => (a, interleave(2, false)),
            Mnemonic::Punpckldq | Mnemonic::Unpcklps => (a, interleave(4, false)),
            Mnemonic::Punpcklqdq | Mnemonic::Unpcklpd => (a, interleave(8, false)),
            Mnemonic::Punpckhbw => (a, interleave(1, true)),
            Mnemonic::Punpckhwd => (a, interleave(2, true)),
            Mnemonic::Punpckhdq | Mnemonic::Unpckhps => (a, interleave(4, true)),
            Mnemonic::Punpckhqdq | Mnemonic::Unpckhpd => (a, interleave(8, true)),
            Mnemonic::Pshufd => (b, elements(4, std::array::from_fn(|i| imm >> (2 * i) & 3))),
            Mnemonic::Shufps => {
                let chosen = |i| (imm >> (2 * i) & 3) + 4 * (i / 2);
                (a, elements(4, std::array::from_fn(chosen)))
            }
            Mnemonic::Shufpd => (a, elements(8, [imm & 1, 2 + (imm >> 1 & 1), 0, 0])),
            Mnemonic::Pshuflw | Mnemonic::Pshufhw => {
                let high = mnemonic == Mnemonic::Pshufhw;
                let word = |i: usize| match (i / 4 == 1) == high {
                    true => 4 * usize::from(high) + (imm >> (2 * (i % 4)) & 3),
                    false => i,
                };
                (b, std::array::from_fn(|i| (2 * word(i / 2) + i % 2) as u8))
            }
            _ => return self.packed4(mnemonic, imm as u8, dst, a, b),
        };
        self.block.shuffle(dst, first, b, indices);
        Some(())
    }

    /// CMPPS and its kin, with AVX's 32 predicates.
    fn compare(&mut self, imm: u8, precision: Precision, scalar: bool, [dst, a, b]: [u32; 3]) {
        use Relation::{
            Equal, Less, LessEqual, NotEqual, NotLess, NotLessEqual, Ordered, Unordered,
        };
        let op = |relation| Vector::Float(Float::Compare(relation), precision, scalar);
        if let Some(&relation) = RELATIONS.get(usize::from(imm)) {
            return self.block.vector(op(relation), dst, a, b);
        }
        let (one, two, three) = (scratch(1), scratch(2), scratch(3));
        let out = if scalar { two } else { dst };
        let (relation, x, y) = match imm & 15 {
            9 => (NotLessEqual, b, a),
            10 => (NotLess, b, a),
            13 => (LessEqual, b, a),
            14 => (Less, b, a),
            index => (RELATIONS[usize::from(index & 7)], a, b),
        };
        let ordering = matches!(relation, Less | LessEqual | NotLess | NotLessEqual);
        if ordering && imm & 16 == 0 {
            return self.block.vector(op(relation), dst, x, y);
        }
        if ordering {
            // Quiet: a NaN's lane compares zeros.
            self.block.vector(op(Ordered), one, x, y);
            self.block.vector(Vector::And, two, one, x);
            self.block.vector(Vector::And, three, one, y);
            let (positive, negated) = match relation {
                Less | NotLess => (Less, relation == NotLess),
                _ => (LessEqual, relation == NotLessEqual),
            };
            self.block.vector(op(positive), two, two, three);
            self.block.vector(Vector::And, out, one, two);
            if negated {
                self.block.vector(Vector::Equal(Lanes::B), one, one, one);
                self.block.vector(Vector::Xor, out, out, one);
            }
        } else {
            if imm & 16 != 0 {
                // Signaling: any NaN raises invalid.
                self.block.vector(op(Less), one, a, b);
            }
            match imm & 15 {
                8 => {
                    self.block.vector(op(Equal), one, a, b);
                    self.block.vector(op(Unordered), three, a, b);
                    self.block.vector(Vector::Or, out, one, three);
                }
                12 => {
                    self.block.vector(op(NotEqual), one, a, b);
                    self.block.vector(op(Ordered), three, a, b);
                    self.block.vector(Vector::And, out, one, three);
                }
                11 | 15 => {
                    self.block.vector(op(Unordered), one, a, b);
                    let constant = match imm & 15 {
                        11 => Vector::Xor,
                        _ => Vector::Equal(Lanes::B),
                    };
                    self.block.vector(constant, out, one, one);
                }
                _ => return self.block.vector(op(relation), dst, a, b),
            }
        }
        self.copy_result(dst, out, precision, scalar);
    }

    fn shift_by(&mut self, mnemonic: Mnemonic, count: u8, dst: u32, src: u32) {
        let Some((lanes, right, signed)) = shift_lanes(mnemonic) else {
            let count = usize::from(count).min(16);
            let left = mnemonic == Mnemonic::Pslldq;
            let indices = std::array::from_fn(|i| match left {
                true if i >= count => (i - count) as u8,
                false if i + count < 16 => (i + count) as u8,
                _ => 0xff,
            });
            return self.block.shuffle(dst, src, src, indices);
        };
        let bits = 8 << lanes as u8;
        let op = match (right, signed) {
            _ if count == 0 => return self.copy(dst, src),
            (_, true) => Vector::ShiftRight(lanes, count.min(bits - 1), true),
            _ if count >= bits => Vector::Xor,
            (false, _) => Vector::ShiftLeft(lanes, count),
            (true, false) => Vector::ShiftRight(lanes, count, false),
        };
        self.block.vector(op, dst, src, src);
    }

    /// Copies a whole register to or from memory, or another's.
    pub(crate) fn move_whole(&mut self, instruction: &Instruction, unaligned: bool) -> Option<()> {
        let bytes = match instruction.op0_kind() {
            OpKind::Register => instruction.op0_register().size(),
            _ => instruction.op1_register().size(),
        };
        let words = 0..bytes / 8;
        if let (Some(dst), Some(src)) = (self.xmm(instruction, 0), self.xmm(instruction, 1)) {
            for word in words {
                let value = self.block.get(Type::I64, Self::word(src, word));
                self.block.set(Self::word(dst, word), value);
            }
            return Some(());
        }
        let address = self.address(instruction)?;
        if !unaligned {
            self.aligned(address, bytes);
        }
        if let Some(dst) = self.xmm(instruction, 0) {
            return self.load_into(address, dst, bytes);
        }
        let src = self.xmm(instruction, 1)?;
        let values: Vec<Value> = words
            .map(|word| self.block.get(Type::I64, Self::word(src, word)))
            .collect();
        for (word, value) in values.into_iter().enumerate() {
            let at = self.after(address, 8 * word as u32);
            self.block.store(at, value);
        }
        Some(())
    }

    /// Writes `value`, zero-extended, to an XMM register's low 64 bits and
    /// clears the rest.
    pub(crate) fn zero_extended(&mut self, dst: u32, value: Value) {
        let value = self.block.zext(Type::I64, value);
        let zero = self.block.constant(Type::I64, 0);
        self.block.set(dst, value);
        self.block.set(dst + 8, zero);
    }

    /// MOVSS and MOVSD with XMM operands, MOVD and MOVQ: the low `ty` of
    /// the source.
    fn move_low(&mut self, instruction: &Instruction, ty: Type, merge: bool) -> Option<()> {
        if let Some(dst) = self.xmm(instruction, 0) {
            let value = match instruction.op1_kind() {
                OpKind::Register if self.xmm(instruction, 1).is_some() => {
                    let src = self.xmm(instruction, Self::last(instruction))?;
                    let value = self.block.get(ty, src);
                    if merge {
                        let first = self.first(instruction)?;
                        self.copy(dst, first);
                        self.block.set(dst, value);
                        return Some(());
                    }
                    value
                }
                OpKind::Register => {
                    let gpr = self.register(instruction.op1_register())?;
                    self.get(gpr)
                }
                OpKind::Memory => {
                    let address = self.address(instruction)?;
                    self.block.load(ty, address)
                }
                _ => return None,
            };
            self.zero_extended(dst, value);
            return Some(());
        }
        let src = self.xmm(instruction, 1)?;
        let value = self.block.get(ty, src);
        if instruction.op0_kind() == OpKind::Register {
            self.register(instruction.op0_register())?;
        }
        self.set_operand(instruction, value)
    }

    /// A 64-bit half of an XMM register to or from memory, or another's.
    fn move_half(&mut self, instruction: &Instruction, to: u32, from: u32) -> Option<()> {
        if instruction.op0_kind() == OpKind::Memory {
            let src = self.xmm(instruction, 1)?;
            let address = self.address(instruction)?;
            let value = self.block.get(Type::I64, src + from);
            self.block.store(address, value);
            return Some(());
        }
        let (dst, first) = (self.xmm(instruction, 0)?, self.first(instruction)?);
        let value = match self.xmm(instruction, Self::last(instruction)) {
            Some(src) => self.block.get(Type::I64, src + from),
            None => {
                let address = self.address(instruction)?;
                self.block.load(Type::I64, address)
            }
        };
        if first != dst {
            let kept = self.block.get(Type::I64, first + 8 - to);
            self.block.set(dst + 8 - to, kept);
        }
        self.block.set(dst + to, value);
        Some(())
    }

    /// MOVMSKPS, MOVMSKPD and PMOVMSKB: the sign bits of the lanes.
    fn mask(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        let gpr = self.register(instruction.op0_register())?;
        let src = self.xmm(instruction, 1)?;
        let (signs, per_half): (&[u64], u64) = match mnemonic {
            Mnemonic::Movmskpd => (&[63], 1),
            Mnemonic::Movmskps => (&[31, 63], 2),
            _ => (&[], 8),
        };
        let mut bits = self.block.constant(Type::I64, 0);
        for half in 0..instruction.op1_register().size() / 8 {
            let value = self.block.get(Type::I64, Self::word(src, half));
            let gathered = if signs.is_empty() {
                // Each byte's top bit into the top byte, in order.
                let tops = self.block.constant(Type::I64, 0x8080_8080_8080_8080);
                let tops = self.block.binary(Binary::And, value, tops);
                let gather = self.block.constant(Type::I64, 0x0002_0408_1020_4081);
                let gathered = self.block.binary(Binary::Mul, tops, gather);
                let shift = self.block.constant(Type::I64, 56);
                self.block.binary(Binary::Shr, gathered, shift)
            } else {
                let mut gathered = self.block.constant(Type::I64, 0);
                for (lane, &sign) in signs.iter().enumerate() {
                    let shift = self.block.constant(Type::I64, sign);
                    let bit = self.block.binary(Binary::Shr, value, shift);
                    let one = self.block.constant(Type::I64, 1);
                    let bit = self.block.binary(Binary::And, bit, one);
                    let lane = self.block.constant(Type::I64, lane as u64);
                    let bit = self.block.binary(Binary::Shl, bit, lane);
                    gathered = self.block.binary(Binary::Or, gathered, bit);
                }
                gathered
            };
            let shift = self.block.constant(Type::I64, per_half * half as u64);
            let gathered = self.block.binary(Binary::Shl, gathered, shift);
            bits = self.block.binary(Binary::Or, bits, gathered);
        }
        self.put(gpr, bits);
        Some(())
    }

    fn compare_flags(
        &mut self,
        instruction: &Instruction,
        precision: Precision,
        signaling: bool,
    ) -> Option<()> {
        let a = self.xmm(instruction, 0)?;
        let b = self.source(instruction, 1, false)?;
        let code = self.block.float_compare(a, b, precision, signaling);
        let code = self.block.zext(Type::I64, code);
        let constant = |lower: &mut Self, value| lower.block.constant(Type::I64, value);
        let one = constant(self, 1);
        let carry = self.block.binary(Binary::And, code, one);
        let two = constant(self, 2);
        let zero = self.block.binary(Binary::And, code, two);
        let five = constant(self, 5);
        let zero = self.block.binary(Binary::Shl, zero, five);
        let three = constant(self, 3);
        let unordered = self.block.compare(Condition::Eq, code, three);
        let parity = self.block.zext(Type::I64, unordered);
        let shift = constant(self, 2);
        let parity = self.block.binary(Binary::Shl, parity, shift);
        let flags = self.block.binary(Binary::Or, carry, zero);
        let flags = self.block.binary(Binary::Or, flags, parity);
        self.set_raw(flags);
        Some(())
    }

    /// A legacy instruction, or a VEX one as its legacy `mnemonic`; `None` if
    /// the frontend lacks it.
    pub(crate) fn simd(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        self.sse(instruction, mnemonic)
            .or_else(|| self.sse4(instruction, mnemonic))
            .or_else(|| self.fpu(instruction, mnemonic))
            .or_else(|| self.lanes(instruction, mnemonic))
    }

    fn sse(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        match mnemonic {
            Mnemonic::Movaps
            | Mnemonic::Movapd
            | Mnemonic::Movdqa
            | Mnemonic::Movntps
            | Mnemonic::Movntpd
            | Mnemonic::Movntdq => self.move_whole(instruction, false)?,
            Mnemonic::Movups | Mnemonic::Movupd | Mnemonic::Movdqu => {
                self.move_whole(instruction, true)?;
            }
            Mnemonic::Movss | Mnemonic::Movsd => {
                let ty = match mnemonic {
                    Mnemonic::Movss => Type::I32,
                    _ => Type::I64,
                };
                self.move_low(instruction, ty, true)?;
            }
            Mnemonic::Movd => self.move_low(instruction, Type::I32, false)?,
            Mnemonic::Movq => self.move_low(instruction, Type::I64, false)?,
            Mnemonic::Movlps | Mnemonic::Movlpd => self.move_half(instruction, 0, 0)?,
            Mnemonic::Movhps | Mnemonic::Movhpd => self.move_half(instruction, 8, 8)?,
            Mnemonic::Movhlps => self.move_half(instruction, 0, 8)?,
            Mnemonic::Movlhps => self.move_half(instruction, 8, 0)?,
            Mnemonic::Movmskps | Mnemonic::Movmskpd | Mnemonic::Pmovmskb => {
                self.mask(instruction, mnemonic)?;
            }
            Mnemonic::Maskmovdqu => self.mask_move(instruction, true)?,
            Mnemonic::Comiss => self.compare_flags(instruction, Single, true)?,
            Mnemonic::Comisd => self.compare_flags(instruction, Double, true)?,
            Mnemonic::Ucomiss => self.compare_flags(instruction, Single, false)?,
            Mnemonic::Ucomisd => self.compare_flags(instruction, Double, false)?,
            Mnemonic::Cvtsi2ss | Mnemonic::Cvtsi2sd => {
                let (dst, first) = (self.xmm(instruction, 0)?, self.first(instruction)?);
                let last = Self::last(instruction);
                let ty = match instruction.op_kind(last) {
                    OpKind::Register => width(instruction.op_register(last).size())?,
                    _ => width(instruction.memory_size().size())?,
                };
                let value = self.operand(instruction, last, ty)?;
                self.copy(dst, first);
                let precision = match mnemonic {
                    Mnemonic::Cvtsi2ss => Single,
                    _ => Double,
                };
                self.block.int_to_float(dst, precision, value);
            }
            Mnemonic::Cvtss2si | Mnemonic::Cvttss2si | Mnemonic::Cvtsd2si | Mnemonic::Cvttsd2si => {
                let gpr = self.register(instruction.op0_register())?;
                let src = self.source(instruction, 1, false)?;
                let precision = match mnemonic {
                    Mnemonic::Cvtss2si | Mnemonic::Cvttss2si => Single,
                    _ => Double,
                };
                let conversion = match mnemonic {
                    Mnemonic::Cvttss2si | Mnemonic::Cvttsd2si => IntConversion::Truncate,
                    _ => IntConversion::Round,
                };
                let value = self.block.float_to_int(gpr.ty, src, precision, conversion);
                self.put(gpr, value);
            }
            _ => return None,
        }
        Some(())
    }
}
