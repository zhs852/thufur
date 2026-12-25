//! The AArch64 patterns of the IR's vector and floating-point operations.
//! Operands load from their context fields into NEON registers v0 to v5,
//! which no value outlives a pattern in, and results store back, only the
//! low lane of a scalar one; shuffle indices and constants load from the
//! block's literal pool. The guest's environment is the host's FPCR while
//! generated code runs, and FPSR collects the exceptions it raises. With
//! FEAT_AFP, FPCR.AH gives an environment's alternate handling: the default
//! NaN's sign bit, as x86 has it, and inputs and results flushed apart;
//! without it, flushing results flushes inputs too, and the default NaN is
//! positive.
use super::{Asm, CONTEXT, Label, Reg, S0, S1, ZR, r};
use crate::os::{self, Feature};
use std::sync::OnceLock;

use crate::{
    Environment, Rounding,
    ir::{
        Accumulate, Arithmetic, ByteProduct, Convert, Float, FloatForm, Indices, IntConversion,
        Lanes, Narrowing, Precision, Reduction, Relation, Saturating, Saturation, Type, Vector,
        VectorSize, Widening,
    },
};

const Q: u32 = 1 << 30;
const EQ: u32 = 0;
const NE: u32 = 1;
const VS: u32 = 6;
const VC: u32 = 7;
const LT: u32 = 11;

/// MOVI of zero to v0.
const ZERO: u32 = 0x6f00_e400;
/// FPCR's alternate handling and its flushing of inputs, from FEAT_AFP.
const AH: u64 = 1 << 1;
const FIZ: u64 = 1;
const FZ: u64 = 1 << 24;

/// FPCR for `environment`: its rounding mode and flushing.
pub fn control(environment: Environment) -> u64 {
    static AFP: OnceLock<bool> = OnceLock::new();
    let rounding: u64 = match environment.rounding {
        Rounding::Nearest => 0,
        Rounding::Up => 1,
        Rounding::Down => 2,
        Rounding::Zero => 3,
    };
    let set = |condition: bool, bit: u64| if condition { bit } else { 0 };
    let afp = *AFP.get_or_init(|| os::has(Feature::Afp));
    let flushing = match environment.alternate && afp {
        true => AH | set(environment.flush_inputs, FIZ) | set(environment.flush_results, FZ),
        false => set(environment.flush_results, FZ),
    };
    rounding << 22 | flushing | u64::from(environment.default_nan) << 25
}

/// The exceptions FPSR records, whose cumulative bits are the IR's.
pub fn exceptions(fpsr: u64) -> u32 {
    fpsr as u32 & (0x9f | crate::SATURATED)
}

fn size(lanes: Lanes) -> u32 {
    match lanes {
        Lanes::B => 0,
        Lanes::H => 1,
        Lanes::S => 2,
        Lanes::D => 3,
    }
}

/// A precision's bit in a floating-point encoding.
fn sz(precision: Precision) -> u32 {
    u32::from(precision == Precision::Double) << 22
}

/// The log2 of a precision's bytes.
fn bytes(precision: Precision) -> u32 {
    match precision {
        Precision::Single => 2,
        Precision::Double => 3,
    }
}

/// A three-same integer operation on 128 bits.
fn same(unsigned: bool, opcode: u32, lanes: Lanes) -> u32 {
    0x4e20_0400 | u32::from(unsigned) << 29 | size(lanes) << 22 | opcode << 11
}

/// A three-same or two-register vector operation's scalar form.
fn form(vector: u32, scalar: bool) -> u32 {
    match scalar {
        true => vector | 1 << 28,
        false => vector,
    }
}

fn shape(size: VectorSize) -> u32 {
    match size {
        VectorSize::Scalar => Q | 1 << 28,
        VectorSize::Half => 0,
        VectorSize::Full => Q,
    }
}

/// The bits of `lanes` copies of `value`.
fn splat(value: u64, lanes: u32) -> u128 {
    let bits = 128 / lanes;
    (0..lanes).fold(0, |all, lane| all | u128::from(value) << (bits * lane))
}

impl Asm {
    fn three(&mut self, base: u32, rd: u32, rn: u32, rm: u32) {
        self.emit(base | rm << 16 | rn << 5 | rd);
    }

    fn two(&mut self, base: u32, rd: u32, rn: u32) {
        self.emit(base | rn << 5 | rd);
    }

    /// A load or store of `1 << size` bytes, 4 to 16, of NEON register `rt`
    /// at `offset` in the context.
    fn vector_memory(&mut self, store: bool, size: u32, rt: u32, offset: u32) {
        let (field, opc) = match size {
            4 => (0, 2),
            size => (size, 0),
        };
        let op = 0x3d00_0000 | field << 30 | (opc | u32::from(!store)) << 22;
        let scaled = offset >> size;
        if offset & ((1 << size) - 1) == 0 && scaled < 4096 {
            self.emit(op | scaled << 10 | r(CONTEXT) << 5 | rt);
        } else {
            self.add_imm(S1, CONTEXT, u64::from(offset));
            self.emit(op | r(S1) << 5 | rt);
        }
    }

    fn literal(&mut self, rt: u32, value: u128) {
        let label = match self.pool.iter().find(|&&(held, _)| held == value) {
            Some(&(_, label)) => label,
            None => {
                let label = self.label();
                self.pool.push((value, label));
                label
            }
        };
        self.branch_short(0x9c00_0000 | rt, label);
    }

    /// Places the literal pool, aligned, after the code.
    pub(super) fn place_pool(&mut self) {
        let pool: Vec<(u128, Label)> = std::mem::take(&mut self.pool);
        if pool.is_empty() {
            return;
        }
        while !self.here().is_multiple_of(16) {
            self.emit(0);
        }
        for (value, label) in pool {
            self.bind(label);
            for word in 0..4 {
                self.emit((value >> (32 * word)) as u32);
            }
        }
    }

    /// `dst = a op b` on 128-bit fields at context offsets.
    pub fn vector(&mut self, op: Vector, dst: u32, a: u32, b: u32) {
        let [first, second] = op.inputs();
        if first {
            self.vector_memory(false, 4, 0, a);
        }
        if second {
            self.vector_memory(false, 4, 1, b);
        }
        let result = self.vector_op(op, dst);
        let stored = op.scalar().map_or(4, bytes);
        self.vector_memory(true, stored, result, dst);
    }

    pub fn clear(&mut self, offset: u32, count: u32) {
        self.emit(ZERO);
        let end = offset + 16 * count;
        let mut at = offset;
        if count > 1 {
            self.add_imm(S1, CONTEXT, u64::from(offset));
            while at + 32 <= end {
                // STP of a pair of Q registers, after which S1 steps on.
                self.emit(0xac81_0000 | r(S1) << 5);
                at += 32;
            }
        }
        if at < end {
            self.vector_memory(true, 4, 0, at);
        }
    }

    /// The pattern of `op` on v0 and v1, returning the register its result
    /// is in.
    fn vector_op(&mut self, op: Vector, dst: u32) -> u32 {
        match op {
            Vector::And => self.three(0x4e20_1c00, 0, 0, 1),
            Vector::AndNot => self.three(0x4e60_1c00, 0, 1, 0),
            Vector::Or => self.three(0x4ea0_1c00, 0, 0, 1),
            Vector::Xor => self.three(0x6e20_1c00, 0, 0, 1),
            Vector::Add(lanes) => self.three(same(false, 0b10000, lanes), 0, 0, 1),
            Vector::Sub(lanes) => self.three(same(true, 0b10000, lanes), 0, 0, 1),
            Vector::Saturating {
                op,
                lanes,
                size: width,
            } => {
                let opcode = match op {
                    Saturating::Add { signed } => same(!signed, 1, lanes),
                    Saturating::MixedAdd { signed } => {
                        let base = 0x0e20_3800 | u32::from(!signed) << 29;
                        self.two(base | size(lanes) << 22 | shape(width), 0, 1);
                        return 0;
                    }
                    Saturating::Sub { signed } => same(!signed, 5, lanes),
                    Saturating::Abs => {
                        self.two(0x0e20_7800 | size(lanes) << 22 | shape(width), 0, 1);
                        return 0;
                    }
                    Saturating::DoubleMulHigh { round } => same(round, 22, lanes),
                };
                self.three(opcode & !Q | shape(width), 0, 0, 1);
            }
            Vector::AddSaturate(lanes, signed) => {
                self.three(same(!signed, 0b00001, lanes), 0, 0, 1);
            }
            Vector::SubSaturate(lanes, signed) => {
                self.three(same(!signed, 0b00101, lanes), 0, 0, 1);
            }
            Vector::RoundMulAcc {
                lanes,
                size: width,
                subtract,
            } => {
                self.vector_memory(false, 4, 2, dst);
                let sz = size(lanes) << 22;
                if std::arch::is_aarch64_feature_detected!("rdm") {
                    self.three(
                        0x2e00_8400 | shape(width) | sz | u32::from(subtract) << 11,
                        2,
                        0,
                        1,
                    );
                    return 2;
                }
                // SSHLL scales the accumulator so SMLAL/SMLSL can keep
                // the full product. Only the final SQRSHRN may set QC.
                let bits = 8 << size(lanes);
                for high in 0..=u32::from(width == VectorSize::Full) {
                    let q = high << 30;
                    self.two(0x0f00_a400 | q | (2 * bits - 1) << 16, 3, 2);
                    self.three(0x0e20_8000 | q | sz | u32::from(subtract) << 13, 3, 0, 1);
                    let form = if width == VectorSize::Scalar {
                        shape(width)
                    } else {
                        q
                    };
                    self.two(0x0f00_9c00 | form | (bits + 1) << 16, 4, 3);
                }
                return 4;
            }
            Vector::Mul(lanes, Accumulate::None) => {
                self.three(same(false, 0b10011, lanes), 0, 0, 1)
            }
            Vector::Polynomial => self.three(0x6e20_9c00, 0, 0, 1),
            Vector::Polynomial64 { high } => {
                self.three(0x0ee0_e000 | u32::from(high) << 30, 0, 0, 1)
            }
            Vector::AesRound { inverse } => self.two(0x4e28_4800 | u32::from(inverse) << 12, 0, 1),
            Vector::AesMixColumns { inverse } => {
                self.two(0x4e28_6800 | u32::from(inverse) << 12, 0, 1)
            }
            Vector::AesKeyed { inverse, last } => {
                let inverse = u32::from(inverse) << 12;
                self.emit(ZERO | 2);
                self.two(0x4e28_4800 | inverse, 0, 2);
                if !last {
                    self.two(0x4e28_6800 | inverse, 0, 0);
                }
                self.three(0x6e20_1c00, 0, 0, 1);
            }
            Vector::MulAdd {
                precision,
                scalar,
                neg_product,
                neg_addend,
            } => {
                self.vector_memory(false, op.scalar().map_or(4, bytes), 2, dst);
                if scalar {
                    let sub = neg_product ^ neg_addend;
                    self.emit(
                        0x1f01_0802
                            | u32::from(neg_addend) << 21
                            | u32::from(sub) << 15
                            | sz(precision),
                    );
                } else {
                    if neg_addend {
                        self.two(0x6ea0_f800 | sz(precision), 2, 2);
                    }
                    self.emit(0x4e21_cc02 | u32::from(neg_product) << 23 | sz(precision));
                }
                return 2;
            }
            Vector::Crypto(round) => {
                use crate::ir::CryptoOp::*;
                if round != Sm4EKey {
                    self.vector_memory(false, 4, 2, dst);
                }
                match round {
                    Sm4E => self.two(0xcec0_8400, 2, 0),
                    Sm4EKey => self.three(0xce60_c800, 2, 0, 1),
                    Sm3PartW1 => self.three(0xce60_c000, 2, 0, 1),
                    Sm3PartW2 => self.three(0xce60_c400, 2, 0, 1),
                    Sm3Tt {
                        tt2,
                        variant_b,
                        lane,
                    } => self.three(
                        0xce40_8000
                            | u32::from(tt2) << 11
                            | u32::from(variant_b) << 10
                            | u32::from(lane) << 12,
                        2,
                        0,
                        1,
                    ),
                    Sha1Su1 => self.two(0x5e28_1800, 2, 0),
                    Sha256Su0 => self.two(0x5e28_2800, 2, 0),
                    Sha512Su0 => self.two(0xcec0_8000, 2, 0),
                    Sha1C => self.three(0x5e00_0000, 2, 0, 1),
                    Sha1P => self.three(0x5e00_1000, 2, 0, 1),
                    Sha1M => self.three(0x5e00_2000, 2, 0, 1),
                    Sha1Su0 => self.three(0x5e00_3000, 2, 0, 1),
                    Sha256H => self.three(0x5e00_4000, 2, 0, 1),
                    Sha256H2 => self.three(0x5e00_5000, 2, 0, 1),
                    Sha256Su1 => self.three(0x5e00_6000, 2, 0, 1),
                    Sha512H => self.three(0xce60_8000, 2, 0, 1),
                    Sha512H2 => self.three(0xce60_8400, 2, 0, 1),
                    Sha512Su1 => self.three(0xce60_8800, 2, 0, 1),
                }
                return 2;
            }
            Vector::DotBytes(kind) | Vector::MatrixBytes(kind) => {
                self.byte_products(dst, kind, matches!(op, Vector::MatrixBytes(_)));
                return 2;
            }
            Vector::Mul(lanes, accumulate) => {
                self.vector_memory(false, 4, 2, dst);
                self.three(same(accumulate == Accumulate::Sub, 0b10010, lanes), 2, 0, 1);
                return 2;
            }
            Vector::MulHigh(signed) => {
                // The words of the low and high products, then their high
                // halves.
                let unsigned = u32::from(!signed) << 29;
                self.three(0x0e60_c000 | unsigned, 2, 0, 1);
                self.three(0x4e60_c000 | unsigned, 3, 0, 1);
                self.three(0x4e40_5800, 0, 2, 3);
            }
            Vector::MulWide(signed) => {
                self.two(0x0ea1_2800, 2, 0);
                self.two(0x0ea1_2800, 3, 1);
                self.three(0x0ea0_c000 | u32::from(!signed) << 29, 0, 2, 3);
            }
            Vector::Widen {
                op,
                lanes,
                signed,
                high,
            } => {
                let base = 0x0e20_0000
                    | u32::from(high) << 30
                    | u32::from(!signed) << 29
                    | size(lanes) << 22;
                if matches!(
                    op,
                    Widening::Mul(Accumulate::Add | Accumulate::Sub)
                        | Widening::DoubleMul {
                            accumulate: Accumulate::Add | Accumulate::Sub,
                            ..
                        }
                        | Widening::AccumulateDiff
                ) {
                    self.vector_memory(false, 4, 2, dst);
                }
                let opcode = match op {
                    Widening::Add => 0,
                    Widening::AddWide => 0x1000,
                    Widening::Sub => 0x2000,
                    Widening::SubWide => 0x3000,
                    Widening::AccumulateDiff => 0x5000,
                    Widening::AbsDiff => 0x7000,
                    Widening::Mul(Accumulate::Add) => 0x8000,
                    Widening::Mul(Accumulate::Sub) => 0xa000,
                    Widening::Mul(Accumulate::None) => 0xc000,
                    Widening::DoubleMul { accumulate, scalar } => {
                        let op = match accumulate {
                            Accumulate::Add => 0x9000,
                            Accumulate::Sub => 0xb000,
                            Accumulate::None => 0xd000,
                        };
                        if scalar {
                            op | shape(VectorSize::Scalar)
                        } else {
                            op
                        }
                    }
                    Widening::Polynomial => 0xe000,
                };
                self.three(base | opcode, 2, 0, 1);
                return 2;
            }
            Vector::Narrow {
                op,
                lanes,
                size: width,
                round,
            } => {
                let q = shape(width);
                if width == VectorSize::Full {
                    self.vector_memory(false, 3, 2, dst);
                }
                match op {
                    Narrowing::Add | Narrowing::Sub => {
                        let base = 0x0e20_4000 | q | size(lanes) << 22 | u32::from(round) << 29;
                        self.three(
                            base | u32::from(matches!(op, Narrowing::Sub)) << 13,
                            2,
                            0,
                            1,
                        );
                    }
                    Narrowing::Saturate(sat, n) => {
                        let base = match (sat, n) {
                            (Saturation::Signed, 0) => 0x0e21_4800,
                            (Saturation::Unsigned, 0) => 0x2e21_4800,
                            (Saturation::SignedToUnsigned, 0) => 0x2e21_2800,
                            (Saturation::Signed, _) => 0x0f00_9400,
                            (Saturation::Unsigned, _) => 0x2f00_9400,
                            (Saturation::SignedToUnsigned, _) => 0x2f00_8400,
                        };
                        let amount = if n == 0 {
                            size(lanes) << 22
                        } else {
                            ((16 << size(lanes)) - u32::from(n)) << 16 | u32::from(round) << 11
                        };
                        self.two(base | q | amount, 2, 0);
                    }
                    Narrowing::Shift(0) => self.two(0x0e21_2800 | q | size(lanes) << 22, 2, 0),
                    Narrowing::Shift(n) => {
                        let imm = (16 << size(lanes)) - u32::from(n);
                        self.two(0x0f00_8400 | q | imm << 16 | u32::from(round) << 11, 2, 0);
                    }
                }
                return 2;
            }
            Vector::PairSum {
                lanes,
                signed,
                accumulate,
            } => {
                if accumulate {
                    self.vector_memory(false, 4, 1, dst);
                }
                let base = 0x4e20_2800 | u32::from(!signed) << 29 | size(lanes) << 22;
                self.two(base | u32::from(accumulate) << 14, 1, 0);
                return 1;
            }
            Vector::MulPairs => {
                self.three(0x0e60_c000, 2, 0, 1);
                self.three(0x4e60_c000, 3, 0, 1);
                self.three(same(false, 0b10111, Lanes::S), 0, 2, 3);
            }
            Vector::MulPairsBytes => {
                // The products of the widened bytes in v2 and v3, then the
                // saturated sums of their even and odd halfwords.
                self.two(0x2f08_a400, 2, 0);
                self.two(0x6f08_a400, 3, 0);
                self.two(0x0f08_a400, 4, 1);
                self.three(same(false, 0b10011, Lanes::H), 2, 2, 4);
                self.two(0x4f08_a400, 4, 1);
                self.three(same(false, 0b10011, Lanes::H), 3, 3, 4);
                self.three(0x4e40_1800, 4, 2, 3);
                self.three(0x4e40_5800, 0, 2, 3);
                self.three(same(false, 0b00001, Lanes::H), 0, 4, 0);
            }
            Vector::MulHighRound => {
                // SQRDMULH, whose one saturation, of -2^15 squared, wraps
                // back to -2^15.
                self.three(0x6e60_b400, 2, 0, 1);
                self.three(same(true, 0b10001, Lanes::H), 3, 0, 1);
                self.literal(4, splat(0x8000, 8));
                self.three(same(true, 0b10001, Lanes::H), 0, 0, 4);
                self.three(0x4e20_1c00, 3, 3, 0);
                self.three(0x6e60_1c00, 3, 4, 2);
                return 3;
            }
            Vector::Lookup => {
                self.literal(2, splat(0x8f, 16));
                self.three(0x4e20_1c00, 1, 1, 2);
                self.three(0x4e00_0000, 0, 0, 1);
            }
            Vector::LeadingZeros(lanes) => self.two(0x6e20_4800 | size(lanes) << 22, 0, 1),
            Vector::CountBits => self.two(0x4e20_5800, 0, 1),
            Vector::Reduce(op, lanes, wide) => {
                let base = match op {
                    Reduction::Sum => 0x0e31_b800,
                    Reduction::WidenSum(signed) => 0x0e30_3800 | u32::from(!signed) << 29,
                    Reduction::Min(signed) => 0x0e31_a800 | u32::from(!signed) << 29,
                    Reduction::Max(signed) => 0x0e30_a800 | u32::from(!signed) << 29,
                };
                self.two(base | u32::from(wide) << 30 | size(lanes) << 22, 0, 1);
            }
            Vector::Abs(lanes) => self.two(0x4e20_b800 | size(lanes) << 22, 0, 1),
            Vector::ReverseBits => self.two(0x6e60_5800, 0, 1),
            Vector::Sign(lanes) => {
                let size = size(lanes) << 22;
                self.two(0x4e20_a800 | size, 2, 1);
                self.two(0x4e20_9800 | size, 3, 1);
                self.two(0x6e20_b800 | size, 4, 0);
                self.three(0x6e60_1c00, 2, 4, 0);
                self.three(0x4e60_1c00, 0, 2, 3);
            }
            Vector::Negative(lanes) => self.two(0x4e20_a800 | size(lanes) << 22, 0, 1),
            Vector::Extend(from, to, signed) => {
                // SXTL or UXTL, once per doubling.
                let base = if signed { 0x0f00_a400 } else { 0x2f00_a400 };
                let mut source = 1;
                for step in size(from)..size(to) {
                    self.two(base | 8 << (16 + step), 0, source);
                    source = 0;
                }
            }
            Vector::DotProduct(precision, mask) => self.dot_product(precision, mask),
            Vector::SumDifferences => {
                self.three(same(true, 0b01110, Lanes::B), 0, 0, 1);
                for lanes in [Lanes::B, Lanes::H, Lanes::S] {
                    self.two(0x6e20_2800 | size(lanes) << 22, 0, 0);
                }
            }
            Vector::Average(lanes) => self.three(same(true, 0b00010, lanes), 0, 0, 1),
            Vector::Min(lanes, signed) => self.three(same(!signed, 0b01101, lanes), 0, 0, 1),
            Vector::Max(lanes, signed) => self.three(same(!signed, 0b01100, lanes), 0, 0, 1),
            Vector::Test(lanes) => self.three(same(false, 0b10001, lanes), 0, 0, 1),
            Vector::Equal(lanes) => self.three(same(true, 0b10001, lanes), 0, 0, 1),
            Vector::Greater(lanes, signed) => self.three(same(!signed, 0b00110, lanes), 0, 0, 1),
            Vector::ShiftLeft(lanes, count) => {
                let bits = 8 << size(lanes);
                self.two(0x4f00_5400 | (bits + u32::from(count)) << 16, 0, 0);
            }
            Vector::ShiftRight(_, 0, _) => {}
            Vector::ShiftRight(lanes, count, signed) | Vector::RoundRight(lanes, count, signed) => {
                let bits = 8 << size(lanes);
                let base = 0x4f00_0400
                    | u32::from(!signed) << 29
                    | u32::from(matches!(op, Vector::RoundRight(..))) << 13;
                self.two(base | (2 * bits - u32::from(count)) << 16, 0, 0);
            }
            Vector::ShiftInsert(lanes, count) => {
                let bits = 8 << size(lanes);
                let (op, imm) = if count < 0 {
                    (0x6f00_4400, 2 * bits - u32::from(count.unsigned_abs()))
                } else {
                    (0x6f00_5400, bits + count as u32)
                };
                self.two(op | imm << 16, 0, 1);
            }
            Vector::Shift(lanes, signed) => {
                // DUP of the count's lane, then SSHL or USHL.
                self.two(0x4e00_0400 | 1 << (16 + size(lanes)), 1, 1);
                self.three(same(!signed, 0b01000, lanes), 0, 0, 1);
            }
            Vector::ShiftEach {
                lanes,
                size,
                signed,
                round,
                saturate,
            } => {
                let opcode = 8 | u32::from(round) << 1 | u32::from(saturate);
                self.three(same(!signed, opcode, lanes) & !Q | shape(size), 0, 0, 1);
            }
            Vector::Pack(lanes, unsigned) => {
                let narrow = (size(lanes) - 1) << 22;
                let base = if unsigned { 0x2e21_2800 } else { 0x0e21_4800 };
                self.two(base | narrow, 2, 0);
                self.two(base | Q | narrow, 2, 1);
                return 2;
            }
            Vector::Float(op, precision, scalar) => return self.float(op, precision, scalar),
            Vector::Convert(convert) => self.convert(convert),
        }
        0
    }

    fn float(&mut self, op: Float, precision: Precision, scalar: bool) -> u32 {
        let sz = sz(precision);
        // The data-processing form of a scalar operation, else the vector
        // form.
        let arithmetic = |opcode: u32, vector: u32| match scalar {
            true => 0x1e20_0800 | sz | opcode << 12,
            false => vector | sz,
        };
        let compare = |vector: u32| form(vector, scalar) | sz;
        let (fmul, fcmgt) = (arithmetic(0, 0x6e20_dc00), compare(0x6ea0_e400));
        match op {
            Float::Add => self.three(arithmetic(2, 0x4e20_d400), 0, 0, 1),
            Float::Sub => self.three(arithmetic(3, 0x4ea0_d400), 0, 0, 1),
            Float::Mul => self.three(fmul, 0, 0, 1),
            Float::Div => self.three(arithmetic(1, 0x6e20_fc00), 0, 0, 1),
            Float::Min | Float::Max => {
                let (n, m) = match op {
                    Float::Min => (1, 0),
                    _ => (0, 1),
                };
                self.three(fcmgt, 2, n, m);
                self.three(0x6e60_1c00, 2, 0, 1);
                return 2;
            }
            Float::Sqrt => match scalar {
                true => self.two(0x1e21_c000 | sz, 0, 1),
                false => self.two(0x6ea1_f800 | sz, 0, 1),
            },
            Float::Reciprocal => {
                // The estimate and one Newton-Raphson step.
                self.two(compare(0x4ea1_d800), 2, 1);
                self.three(compare(0x4e20_fc00), 3, 1, 2);
                self.three(fmul, 0, 2, 3);
            }
            Float::ReciprocalRoot => {
                self.two(compare(0x6ea1_d800), 2, 1);
                self.three(fmul, 3, 2, 2);
                self.three(compare(0x4ea0_fc00), 3, 1, 3);
                self.three(fmul, 0, 2, 3);
            }
            Float::Round(rounding, inexact) => {
                // FRINTN, FRINTM, FRINTP, FRINTZ, FRINTX or FRINTI.
                let (scalar_op, vector_op) = match rounding {
                    Some(Rounding::Nearest) => (0x1e24_4000, 0x4e21_8800),
                    Some(Rounding::Down) => (0x1e25_4000, 0x4e21_9800),
                    Some(Rounding::Up) => (0x1e24_c000, 0x4ea1_8800),
                    Some(Rounding::Zero) => (0x1e25_c000, 0x4ea1_9800),
                    None if inexact => (0x1e27_4000, 0x6e21_9800),
                    None => (0x1e27_c000, 0x6ea1_9800),
                };
                let op = if scalar { scalar_op } else { vector_op };
                self.two(op | sz, 0, 1);
            }
            Float::Compare(relation) => {
                let (fcmeq, fcmge) = (compare(0x4e20_e400), compare(0x6e20_e400));
                match relation {
                    Relation::Equal | Relation::NotEqual => self.three(fcmeq, 0, 0, 1),
                    Relation::Less | Relation::NotLess => self.three(fcmgt, 0, 1, 0),
                    Relation::LessEqual | Relation::NotLessEqual => self.three(fcmge, 0, 1, 0),
                    Relation::Unordered | Relation::Ordered => {
                        self.three(fcmeq, 2, 0, 0);
                        self.three(fcmeq, 3, 1, 1);
                        self.three(0x4e20_1c00, 0, 2, 3);
                    }
                }
                if matches!(
                    relation,
                    Relation::NotEqual
                        | Relation::NotLess
                        | Relation::NotLessEqual
                        | Relation::Unordered
                ) {
                    self.two(0x6e20_5800, 0, 0);
                }
            }
        }
        0
    }

    fn byte_products(&mut self, dst: u32, kind: ByteProduct, matrix: bool) {
        let mixed = kind == ByteProduct::UnsignedSigned;
        let u = u32::from(kind == ByteProduct::Unsigned) << 29;
        let native = if matrix || mixed {
            std::arch::is_aarch64_feature_detected!("i8mm")
        } else {
            std::arch::is_aarch64_feature_detected!("dotprod")
        };
        if native {
            self.vector_memory(false, 4, 2, dst);
            let base = if matrix { 0x4e80_a400 } else { 0x4e80_9400 };
            self.three(base | u | (u32::from(mixed) << 11), 2, 0, 1);
            return;
        }
        if !matrix && !mixed {
            self.three(0x0e20_c000 | u, 4, 0, 1);
            self.three(0x4e20_c000 | u, 0, 0, 1);
        } else {
            for (reg, unsigned) in [0, 1].into_iter().zip(kind.unsigned()) {
                let extend = 0x0f08_a400 | u32::from(unsigned) << 29;
                self.two(extend, reg + 2, reg);
                self.two(extend | Q, reg, reg);
            }
            self.three(0x4e60_9c00, 4, 2, 3);
            if matrix {
                self.three(0x4e60_9c00, 5, 2, 1);
                self.three(0x4e60_9c00, 2, 0, 3);
            }
            self.three(0x4e60_9c00, 0, 0, 1);
        }
        // Widen before summing. A pair of unsigned byte products may need 17 bits.
        for reg in [4, 0, 5, 2].into_iter().take(if matrix { 4 } else { 2 }) {
            self.two(0x4e60_2800 | u, reg, reg);
        }
        if matrix {
            self.three(0x4ea0_bc00, 4, 4, 5);
            self.three(0x4ea0_bc00, 0, 2, 0);
        }
        self.three(0x4ea0_bc00, 0, 4, 0);
        self.vector_memory(false, 4, 2, dst);
        self.three(0x4ea0_8400, 2, 2, 0);
    }

    /// DPPS or DPPD: the picked lanes' products, with the others zero
    /// before they multiply, summed pairwise into the lanes picked.
    fn dot_product(&mut self, precision: Precision, mask: u8) {
        let (lanes, all) = match precision {
            Precision::Single => (4, u64::from(u32::MAX)),
            Precision::Double => (2, u64::MAX),
        };
        // The lanes that the mask's bits from `shift` pick.
        let field = |shift: u32| {
            (0..lanes).fold(0u128, |picked, lane| match mask >> (shift + lane) & 1 {
                1 => picked | u128::from(all) << (128 / lanes * lane),
                _ => picked,
            })
        };
        let sz = sz(precision);
        self.literal(2, field(4));
        self.three(0x4e20_1c00, 0, 0, 2);
        self.three(0x4e20_1c00, 1, 1, 2);
        self.three(0x6e20_dc00 | sz, 0, 0, 1);
        for _ in 0..lanes / 2 {
            self.three(0x6e20_d400 | sz, 0, 0, 0);
        }
        self.literal(3, field(0));
        self.three(0x4e20_1c00, 0, 0, 3);
    }

    fn convert(&mut self, convert: Convert) {
        match convert {
            Convert::Saturate {
                precision,
                size,
                unsigned,
            } => self.two(
                0x0ea1_b800 | shape(size) | sz(precision) | u32::from(unsigned) << 29,
                0,
                1,
            ),
            Convert::Widen(true) => self.two(0x1e22_c000, 0, 1),
            Convert::Widen(false) => self.two(0x0e61_7800, 0, 1),
            Convert::Narrow(true) => self.two(0x1e62_4000, 0, 1),
            Convert::Narrow(false) => self.two(0x0e61_6800, 0, 1),
            Convert::FromInt(Precision::Single) => self.two(0x4e21_d800, 0, 1),
            Convert::FromInt(Precision::Double) => {
                self.two(0x0f20_a400, 0, 1);
                self.two(0x4e61_d800, 0, 0);
            }
            Convert::ToInt(precision, truncate) => {
                let sz = sz(precision);
                if !truncate {
                    self.two(0x6e21_9800 | sz, 1, 1);
                }
                self.two(0x4ea1_b800 | sz, 0, 1);
                if precision == Precision::Double {
                    // 32-bit conversions raise what these 64-bit ones do not.
                    self.emit(0x5e18_0400 | 1 << 5 | 2);
                    self.emit(0x1e78_0000 | 1 << 5 | r(ZR));
                    self.emit(0x1e78_0000 | 2 << 5 | r(ZR));
                }
                // The lanes below 2^31 in magnitude keep their conversion;
                // the others take the minimum.
                let (limit, minimum) = match precision {
                    Precision::Single => (splat(0x4f00_0000, 4), splat(0x8000_0000, 4)),
                    Precision::Double => (splat(0x41e0_0000_0000_0000, 2), splat(0x8000_0000, 2)),
                };
                self.literal(2, limit);
                self.three(0x6ea0_ec00 | sz, 2, 2, 1);
                self.literal(3, minimum);
                self.three(0x6ee0_1c00, 0, 3, 2);
                if precision == Precision::Double {
                    self.two(0x0ea1_2800, 0, 0);
                }
            }
        }
    }

    pub fn table(&mut self, dst: u32, rows: &[u32], indices: Indices) {
        for (reg, &offset) in rows.iter().enumerate() {
            self.vector_memory(false, 4, reg as u32, offset);
        }
        let keep = match indices {
            Indices::Constant(bytes) => {
                self.literal(4, u128::from_le_bytes(bytes));
                false
            }
            Indices::Field { offset, keep } => {
                self.vector_memory(false, 4, 4, offset);
                keep
            }
        };
        if keep {
            self.vector_memory(false, 4, 5, dst);
        }
        let op = 0x4e00_0000 | (rows.len() as u32 - 1) << 13 | u32::from(keep) << 12;
        self.three(op, 5, 0, 4);
        self.vector_memory(true, 4, 5, dst);
    }

    pub fn arithmetic(
        &mut self,
        op: Arithmetic,
        p: Precision,
        form: FloatForm,
        [dst, a, b]: [u32; 3],
        _exact_flush: bool,
    ) -> Option<Label> {
        use Arithmetic::*;
        let width = match form {
            FloatForm::Scalar { .. } => bytes(p),
            FloatForm::Packed { wide, .. } => 3 + u32::from(wide),
        };
        self.vector_memory(false, width, 0, a);
        if !matches!(op, Sqrt) {
            self.vector_memory(false, width, 1, b);
        }
        let mut result = 0;
        let opcode = match form {
            FloatForm::Scalar { addend } => match op {
                Mul => 0x1e21_0800,
                MulExtended => 0x5e21_dc00,
                Div => 0x1e21_1800,
                Add => 0x1e21_2800,
                Sub => 0x1e21_3800,
                Sqrt => 0x1e21_c000,
                MulAdd {
                    neg_product,
                    neg_addend,
                } => {
                    self.vector_memory(false, width, 2, addend);
                    let sub = neg_product ^ neg_addend;
                    0x1f01_0800 | u32::from(neg_addend) << 21 | u32::from(sub) << 15
                }
            },
            FloatForm::Packed { wide, .. } => {
                let base = match op {
                    Mul => 0x2e21_dc00,
                    MulExtended => 0x0e21_dc00,
                    Div => 0x2e21_fc00,
                    Add => 0x0e21_d400,
                    Sub => 0x0ea1_d400,
                    Sqrt => 0x2ea1_f800,
                    MulAdd {
                        neg_product,
                        neg_addend,
                    } => {
                        self.vector_memory(false, width, 2, dst);
                        if neg_addend {
                            self.two(0x2ea0_f800 | sz(p) | u32::from(wide) << 30, 2, 2);
                        }
                        result = 2;
                        0x0e21_cc02 | u32::from(neg_product) << 23
                    }
                };
                base | u32::from(wide) << 30
            }
        };
        self.emit(opcode | sz(p));
        self.vector_memory(true, 4, result, dst);
        None
    }

    /// `rd` as the float at context `offset` converted to a signed integer.
    pub fn float_to_int(
        &mut self,
        ty: Type,
        rd: Reg,
        offset: u32,
        precision: Precision,
        conversion: IntConversion,
    ) {
        let sz = sz(precision);
        self.vector_memory(false, bytes(precision), 0, offset);
        if let IntConversion::Saturate { unsigned } = conversion {
            self.emit(
                0x1e38_0000
                    | u32::from(ty == Type::I64) << 31
                    | u32::from(unsigned) << 16
                    | sz
                    | r(rd),
            );
            return;
        }
        if conversion == IntConversion::Round {
            self.two(0x1e27_4000 | sz, 0, 0);
        }
        self.emit(0x9e38_0000 | sz | r(rd));
        let wide = ty == Type::I64;
        if !wide {
            // A 32-bit conversion raises what the 64-bit one does not.
            self.emit(0x1e38_0000 | sz | r(ZR));
        }
        self.mov_imm(S0, if wide { 1 << 63 } else { 1 << 31 });
        self.emit(0x1e20_2000 | sz);
        self.emit(0x9a80_0000 | r(rd) << 16 | VS << 12 | r(S0) << 5 | r(rd));
        if wide {
            // Only an overflow gives the maximum.
            self.emit(0xd100_0400 | r(S0) << 5 | r(S1));
            self.emit(0xeb00_0000 | r(S1) << 16 | r(rd) << 5 | r(ZR));
            self.emit(0x9a80_0000 | r(rd) << 16 | EQ << 12 | r(S0) << 5 | r(rd));
        } else {
            // A 64-bit conversion that does not fit in 32 bits.
            self.emit(0xeb20_c000 | r(rd) << 16 | r(rd) << 5 | r(ZR));
            self.emit(0x1a80_0000 | r(rd) << 16 | NE << 12 | r(S0) << 5 | r(rd));
        }
    }

    /// The signed `from`, `I32` or `I64`, in `rn` rounded to a float at
    /// context `offset`.
    pub fn int_to_float(&mut self, offset: u32, precision: Precision, from: Type, rn: Reg) {
        let sf = u32::from(from == Type::I64) << 31;
        self.emit(0x1e22_0000 | sf | sz(precision) | r(rn) << 5);
        self.vector_memory(true, bytes(precision), 0, offset);
    }

    /// `rd` as the relation of the floats at context offsets `a` and `b`:
    /// bit 0 for less or unordered, bit 1 for equal or unordered.
    pub fn float_compare(
        &mut self,
        rd: Reg,
        (a, b): (u32, u32),
        precision: Precision,
        signaling: bool,
    ) {
        let size = bytes(precision);
        self.vector_memory(false, size, 0, a);
        self.vector_memory(false, size, 1, b);
        self.emit(0x1e20_2000 | sz(precision) | 1 << 16 | u32::from(signaling) << 4);
        self.emit(0x1a9f_07e0 | (LT ^ 1) << 12 | r(rd));
        self.emit(0x1a9f_07e0 | (EQ ^ 1) << 12 | r(S0));
        self.emit(0x1a80_0400 | r(ZR) << 16 | VC << 12 | r(S0) << 5 | r(S0));
        self.emit(0x2a00_0000 | r(S0) << 16 | 1 << 10 | r(rd) << 5 | r(rd));
    }
}
