//! The translator's IR: one guest block as a list of typed instructions in
//! order, each defining at most one value, and the exit that ends it.
//! Frontends build it; [codegen](crate::codegen) lowers it. The CPU state is
//! reached by offset, guest memory by guest address through the TLB. Values
//! are integers; vector operations work on 128-bit fields of the state in
//! place, which values reach as 64-bit halves.
mod crypto;

use crate::Rounding;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Type {
    I8,
    I16,
    I32,
    I64,
}

impl Type {
    pub fn bytes(self) -> u8 {
        match self {
            Self::I8 => 1,
            Self::I16 => 2,
            Self::I32 => 4,
            Self::I64 => 8,
        }
    }
}

/// The value an instruction defines, by its index in the block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Value(pub(crate) u32);

#[derive(Clone, Copy, Debug)]
pub enum Binary {
    Add,
    Sub,
    And,
    Or,
    Xor,
    /// Shifts by the right operand, which must be below the width.
    Shl,
    Shr,
    Sar,
    /// Rotates right by the right operand, below the width; `I32` and `I64`
    /// only.
    Ror,
    Mul,
    /// The high half of the full product; `I64` only.
    MulHighUnsigned,
    MulHighSigned,
    /// Quotients rounded toward zero: the divisor is
    /// nonzero, and a signed quotient fits.
    DivUnsigned,
    DivSigned,
}

/// What an atomic read-modify-write makes of memory's old value with its
/// operand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Atomic {
    Add,
    /// The old value without the operand's bits.
    Clear,
    Xor,
    Set,
    MaxSigned,
    MinSigned,
    MaxUnsigned,
    MinUnsigned,
    /// The operand.
    Swap,
}

impl Atomic {
    /// Each operation at its discriminant, which a slow path receives.
    pub const ALL: [Self; 9] = [
        Self::Add,
        Self::Clear,
        Self::Xor,
        Self::Set,
        Self::MaxSigned,
        Self::MinSigned,
        Self::MaxUnsigned,
        Self::MinUnsigned,
        Self::Swap,
    ];

    /// The new value; the bits above the access's size are left to it.
    pub(crate) fn apply(self, old: u64, operand: u64, size: u64) -> u64 {
        let shift = 64 - 8 * size;
        match self {
            Self::Add => old.wrapping_add(operand),
            Self::Clear => old & !operand,
            Self::Set => old | operand,
            Self::Xor => old ^ operand,
            Self::MaxSigned => {
                ((old << shift) as i64).max((operand << shift) as i64) as u64 >> shift
            }
            Self::MinSigned => {
                ((old << shift) as i64).min((operand << shift) as i64) as u64 >> shift
            }
            Self::MaxUnsigned => (old << shift).max(operand << shift) >> shift,
            Self::MinUnsigned => (old << shift).min(operand << shift) >> shift,
            Self::Swap => operand,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Unary {
    Neg,
    Not,
    /// Leading and trailing zero bits, the width for zero, the bytes
    /// or bits reversed, and the one bits. `I32` and `I64` only.
    LeadingZeros,
    TrailingZeros,
    ReverseBits,
    Swap,
    PopCount,
}

#[derive(Clone, Copy, Debug)]
pub enum Condition {
    Eq,
    Ne,
    Slt,
    Sle,
    Sgt,
    Sge,
    Ult,
    Ule,
    Ugt,
    Uge,
}

/// A 128-bit vector's lanes: 16 bytes, 8 halfwords, 4 words or 2
/// doublewords.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lanes {
    B,
    H,
    S,
    D,
}

/// The active result lanes. Scalar and half-width results clear the rest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorSize {
    Scalar,
    Half,
    Full,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Precision {
    Single,
    Double,
}

/// Floating-point arithmetic with a positive default NaN and priority for
/// signaling inputs. Fused operations negate the product and addend
/// independently before rounding once.
#[derive(Clone, Copy, Debug)]
pub enum Arithmetic {
    Add,
    Sub,
    Mul,
    /// Multiplying zero by infinity returns a signed two.
    MulExtended,
    Div,
    Sqrt,
    MulAdd {
        neg_product: bool,
        neg_addend: bool,
    },
}

/// Scalar operations clear the high lanes. Packed operations accumulate
/// into the destination and leave the uncorrected result in scratch if
/// the frontend must repair a NaN.
#[derive(Clone, Copy, Debug)]
pub enum FloatForm {
    Scalar { addend: u32 },
    Packed { wide: bool, scratch: u32 },
}

/// A floating-point lane operation of the first operand with the second;
/// the unary ones take the second alone.
#[derive(Clone, Copy, Debug)]
pub enum Float {
    Add,
    Sub,
    Mul,
    Div,
    /// The first where it is below (above) the second, else the second, so
    /// a NaN or two zeros yield the second.
    Min,
    Max,
    Sqrt,
    /// Estimates within 1.5 * 2^-12 of the reciprocal and of the reciprocal
    /// square root.
    Reciprocal,
    ReciprocalRoot,
    /// To an integral value in a direction, or under the environment for
    /// `None`, which raises inexact for `true`.
    Round(Option<Rounding>, bool),
    /// All ones where the relation holds, else zero; less and less-or-equal
    /// and their negations raise invalid for any NaN, the others for a
    /// signaling one.
    Compare(Relation),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Relation {
    Equal,
    Less,
    LessEqual,
    Unordered,
    NotEqual,
    NotLess,
    NotLessEqual,
    Ordered,
}

/// Round and Truncate return the signed minimum on invalid input.
/// Saturating truncation maps NaN to zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntConversion {
    Round,
    Truncate,
    Saturate { unsigned: bool },
}

#[derive(Clone, Copy, Debug)]
pub enum Convert {
    /// Single to double: the low two lanes, or the low lane alone.
    Widen(bool),
    /// Double to single: into the low two lanes with the others zero, or
    /// the low lane alone.
    Narrow(bool),
    /// Signed 32-bit lanes to floats: all four to single, the low two to
    /// double.
    FromInt(Precision),
    /// Floats to signed 32-bit lanes rounded under the environment, or
    /// toward zero for `true`, the lane's minimum for a NaN or one out of
    /// range: single to all four, double to the low two with the others
    /// zero.
    ToInt(Precision, bool),
    /// Truncate floating-point lanes to integers of the same width.
    Saturate {
        precision: Precision,
        size: VectorSize,
        unsigned: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Accumulate {
    None,
    Add,
    Sub,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByteProduct {
    Signed,
    Unsigned,
    UnsignedSigned,
}

impl ByteProduct {
    pub(crate) fn unsigned(self) -> [bool; 2] {
        [self != Self::Signed, self == Self::Unsigned]
    }
}

/// A double-width result. AddWide and SubWide take an already widened
/// first operand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Widening {
    Add,
    AddWide,
    Sub,
    SubWide,
    AbsDiff,
    AccumulateDiff,
    Mul(Accumulate),
    /// Saturate the doubled signed product before a separately saturating sum.
    DoubleMul {
        accumulate: Accumulate,
        scalar: bool,
    },
    /// Carryless byte products, one halfword per product.
    Polynomial,
}

/// Keep the high half of a sum or difference, or shift then narrow.
#[derive(Clone, Copy, Debug)]
pub enum Narrowing {
    Add,
    Sub,
    Shift(u8),
    Saturate(Saturation, u8),
}

/// Clamp a narrowed result and record saturation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Saturation {
    Signed,
    Unsigned,
    SignedToUnsigned,
}

/// Operations whose overflow sets the cumulative saturation flag.
#[derive(Clone, Copy, Debug)]
pub enum Saturating {
    Add {
        signed: bool,
    },
    /// Add an operand of the opposite signedness to the first.
    MixedAdd {
        signed: bool,
    },
    Sub {
        signed: bool,
    },
    Abs,
    DoubleMulHigh {
        round: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Reduction {
    Sum,
    WidenSum(bool),
    Min(bool),
    Max(bool),
}

/// Cryptographic rounds and message schedules. Accumulating operations
/// read the old destination as well as the explicit operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryptoOp {
    Sha1C,
    Sha1P,
    Sha1M,
    Sha1Su0,
    Sha1Su1,
    Sha256H,
    Sha256H2,
    Sha256Su0,
    Sha256Su1,
    Sha512H,
    Sha512H2,
    Sha512Su0,
    Sha512Su1,
    Sm3PartW1,
    Sm3PartW2,
    Sm3Tt {
        tt2: bool,
        variant_b: bool,
        lane: u8,
    },
    Sm4E,
    Sm4EKey,
}

/// A vector operation of the first operand with the second, lane by lane
/// unless it says otherwise.
#[derive(Clone, Copy, Debug)]
pub enum Vector {
    And,
    /// The second without the first's bits.
    AndNot,
    Or,
    Xor,
    Add(Lanes),
    Sub(Lanes),
    /// Saturating, signed for `true`.
    AddSaturate(Lanes, bool),
    SubSaturate(Lanes, bool),
    /// Saturation is visible for the active lanes only.
    Saturating {
        op: Saturating,
        lanes: Lanes,
        size: VectorSize,
    },
    /// Round and saturate the sum of the signed accumulator and the
    /// doubled high product. Subtraction negates the product before rounding.
    RoundMulAcc {
        lanes: Lanes,
        size: VectorSize,
        subtract: bool,
    },
    /// The low half of each product, optionally accumulated. No doublewords.
    Mul(Lanes, Accumulate),
    /// Low byte of each carryless byte product.
    Polynomial,
    /// Full carryless product of the low or high doublewords.
    Polynomial64 {
        high: bool,
    },
    /// XOR the key, then substitute bytes and shift rows.
    AesRound {
        inverse: bool,
    },
    AesMixColumns {
        inverse: bool,
    },
    /// Shift rows and substitute bytes, mix columns but in the last round,
    /// then XOR the key.
    AesKeyed {
        inverse: bool,
        last: bool,
    },
    Crypto(CryptoOp),
    /// The high halves of the halfword products, signed for `true`.
    MulHigh(bool),
    /// The 64-bit products of the even words, signed for `true`.
    MulWide(bool),
    /// Widen the low or high half before the operation.
    Widen {
        op: Widening,
        lanes: Lanes,
        signed: bool,
        high: bool,
    },
    /// Narrow to `lanes`. Full results preserve the destination's low half
    /// and put the narrowed lanes in the high half.
    Narrow {
        op: Narrowing,
        lanes: Lanes,
        size: VectorSize,
        round: bool,
    },
    /// Add adjacent lanes into double-width lanes, optionally accumulating.
    PairSum {
        lanes: Lanes,
        signed: bool,
        accumulate: bool,
    },
    /// The sums of adjacent signed halfword products, as words.
    MulPairs,
    /// Accumulate groups of four byte products into words.
    DotBytes(ByteProduct),
    /// Accumulate the four dot products of two eight-byte rows and two columns.
    MatrixBytes(ByteProduct),
    /// The saturated sums of adjacent products of the first's unsigned
    /// bytes and the second's signed ones, as halfwords.
    MulPairsBytes,
    /// The halfword products' bits 15 to 30, rounded: `(a * b + 2^14) >>
    /// 15`, wrapping.
    MulHighRound,
    /// The sums of the absolute differences of each eight bytes, as
    /// doublewords.
    SumDifferences,
    /// Unsigned, rounding up.
    Average(Lanes),
    Min(Lanes, bool),
    Max(Lanes, bool),
    /// All ones where equal, or where the first is greater (signed for `true`).
    Equal(Lanes),
    Greater(Lanes, bool),
    /// All ones where the operands have a set bit in common.
    Test(Lanes),
    /// The first shifted left by less than the lane's width or right by
    /// up to its width, with sign extension for `true`.
    ShiftLeft(Lanes, u8),
    ShiftRight(Lanes, u8, bool),
    /// Like ShiftRight, rounded using the last bit shifted out.
    RoundRight(Lanes, u8, bool),
    /// Shift the second left (right for a negative count), filling the
    /// vacated bits from the first.
    ShiftInsert(Lanes, i8),
    /// The first by the signed byte at the start of the second, left where
    /// it is positive and right where negative, signed for `true`.
    Shift(Lanes, bool),
    /// As Shift, with a separate signed count in each lane. Left shifts
    /// may saturate, right shifts may round.
    ShiftEach {
        lanes: Lanes,
        size: VectorSize,
        signed: bool,
        round: bool,
        saturate: bool,
    },
    /// The first's lanes then the second's narrowed to half, saturating as
    /// signed, or from signed to unsigned for `true`.
    Pack(Lanes, bool),
    /// Bytes of the first by the second's: zero where its top bit is set,
    /// else its low four bits' byte.
    Lookup,
    /// Population count of each byte of the second operand.
    CountBits,
    /// Reverse the bits in each byte of the second operand.
    ReverseBits,
    LeadingZeros(Lanes),
    /// Reduce the second operand, including the high half for `true`.
    Reduce(Reduction, Lanes, bool),
    /// The second's absolute values, wrapping.
    Abs(Lanes),
    /// The first negated where the second is negative, zero where it is
    /// zero.
    Sign(Lanes),
    /// All ones where the second is negative.
    Negative(Lanes),
    /// The second's low lanes extended to wider ones, signed for `true`.
    Extend(Lanes, Lanes, bool),
    /// The sum of the products of the lanes the low bits of the mask's
    /// high nibble pick, in each lane its low nibble picks, zero in the
    /// others; summed in pairs, then the pairs.
    DotProduct(Precision, u8),
    /// On every lane, or only the low one, keeping the destination's
    /// others.
    Float(Float, Precision, bool),
    /// Add the product to the destination, rounding once, with either
    /// negated first: on every lane, or only the low one. The result of a
    /// NaN is the first operand that is one, or else the destination.
    MulAdd {
        precision: Precision,
        scalar: bool,
        neg_product: bool,
        neg_addend: bool,
    },
    Convert(Convert),
}

impl Vector {
    /// Whether the first and second input fields must be read.
    pub(crate) fn inputs(self) -> [bool; 2] {
        match self {
            Self::Float(
                Float::Sqrt | Float::Reciprocal | Float::ReciprocalRoot | Float::Round(..),
                ..,
            )
            | Self::Convert(_)
            | Self::AesMixColumns { .. }
            | Self::Abs(_)
            | Self::Saturating {
                op: Saturating::Abs,
                ..
            }
            | Self::CountBits
            | Self::ReverseBits
            | Self::LeadingZeros(_)
            | Self::Reduce(..)
            | Self::Negative(_)
            | Self::Extend(..) => [false, true],
            Self::Crypto(
                CryptoOp::Sha1Su1 | CryptoOp::Sha256Su0 | CryptoOp::Sha512Su0 | CryptoOp::Sm4E,
            )
            | Self::ShiftLeft(..)
            | Self::ShiftRight(..)
            | Self::RoundRight(..)
            | Self::PairSum { .. }
            | Self::Narrow {
                op: Narrowing::Shift(_) | Narrowing::Saturate(..),
                ..
            } => [true, false],
            _ => [true, true],
        }
    }

    pub(crate) fn scalar(self) -> Option<Precision> {
        match self {
            Self::Float(_, p, true)
            | Self::MulAdd {
                precision: p,
                scalar: true,
                ..
            } => Some(p),
            Self::Convert(Convert::Widen(true)) => Some(Precision::Double),
            Self::Convert(Convert::Narrow(true)) => Some(Precision::Single),
            _ => None,
        }
    }
}

/// Byte indices into a table of up to four vectors. Out-of-range
/// indices give zero or, with `keep`, preserve the destination byte.
#[derive(Clone, Copy, Debug)]
pub enum Indices {
    Constant([u8; 16]),
    Field { offset: u32, keep: bool },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Table {
    pub rows: [u32; 4],
    pub count: usize,
    pub indices: Indices,
}

#[derive(Clone, Copy, Debug)]
pub enum Inst {
    Const(u64),
    /// A field of the CPU state at its offset.
    Get(u32),
    Set(u32, Value),
    /// Guest memory at a guest address.
    Load(Value),
    Store(Value, Value),
    /// Compares guest memory at an address with the second value and, where
    /// they match, stores the third, atomically with a full order; yields
    /// what the memory held.
    Exchange(Value, Value, Value),
    /// Replaces guest memory at an address with what an operation makes of
    /// it and the second value, atomically with the ordering's acquire and
    /// release; yields what the memory held.
    Atomic(Atomic, Value, Value),
    Binary(Binary, Value, Value),
    Unary(Unary, Value),
    /// Yields an `I8` of 0 or 1.
    Compare(Condition, Value, Value),
    /// The second value where the first is nonzero, the third otherwise.
    Select(Value, Value, Value),
    Zext(Value),
    Sext(Value),
    Trunc(Value),
    /// The first value with the second's bits in place from a bit up, as
    /// wide as the second's type: an `I64`.
    Insert(Value, Value, u8),
    /// The value at a wider type with no code: the bits above its own type
    /// are what they were.
    Widen(Value),
    /// A helper the frontend provides, called with the CPU state and the
    /// arguments, yielding an `I64`.
    Call(extern "C" fn(*mut u8, u64, u64) -> u64, Value, Value),
    /// A helper that only reads the CPU state and its arguments: called
    /// like [`Inst::Call`] where something uses its value, and not at all
    /// otherwise.
    Read(extern "C" fn(*mut u8, u64, u64) -> u64, Value, Value),
    /// A helper called like [`Inst::Call`], with its effects, where the
    /// `I8` value is nonzero: the rare case of an operation lowered for the
    /// common one. It yields no value, and the builder gives none to use.
    CallIf(Value, extern "C" fn(*mut u8, u64, u64) -> u64, Value, Value),
    /// The element of an array of state fields at a run-time index, which
    /// wraps within the array; it reads the whole array.
    GetAt(Array, Value),
    /// Sets the element of an array at the first value's index to the
    /// second; it writes the whole array.
    SetAt(Array, Value, Value),
    /// Drops the TLB's entries for the page at a guest address, or all of
    /// them for `u64::MAX`.
    Flush(Value),
    /// Raises a frontend's fault at the boundary of the guest instruction
    /// it is in where the `I8` value is nonzero, before the instruction
    /// changes anything.
    Check(Value, u64),
    /// Raise a fault with the effective address if any masked low bit is set.
    Aligned(Value, u8, u64),
    /// A pinned field holds the value as far as a fault can tell, from here
    /// until it is set: only a fault's path out of line stores it.
    Keep(u32, Value),
    /// Nonzero, as an `I8`, where generated code has raised floating-point
    /// exceptions since it was entered.
    Raised,
    /// Orders every guest access before it before every one after it.
    Fence,
    /// A vector operation on the 128-bit state fields at the second and
    /// third offsets into the first.
    Vector(Vector, u32, u32, u32),
    /// A byte lookup into the block's table at the second index.
    Table(u32, u32),
    /// Clears 16-byte state fields from an offset, as many as the second.
    Clear(u32, u32),
    /// Arithmetic on [destination, a, b]. A host with different
    /// NaN propagation raises the frontend's fault before storing a NaN.
    /// With exact flush reporting, flushing an underflowing result must
    /// not set inexact or erase it for a different lane or operation.
    Arithmetic(Arithmetic, Precision, FloatForm, [u32; 3], u32, bool),
    /// The float at a state offset as a signed integer of the result type.
    FloatToInt(u32, Precision, IntConversion),
    /// The signed `I32` or `I64` value rounded to a float in the state at an
    /// offset, keeping the bytes after it.
    IntToFloat(u32, Precision, Value),
    /// The host's monotonic counter, an `I64` that counts at
    /// [`counter_frequency`](crate::codegen::counter_frequency) and never
    /// repeats on a vCPU, though the host's stands still for tens of
    /// nanoseconds at a time. Intel guarantees as much of RDTSC, and Windows
    /// hangs without it: its processors wait for each other's stamps to change.
    Counter,
    /// The `I32` CRC-32C of the first value continued over the second,
    /// whose type is its size, without inversion.
    Crc32c(Value, Value),
    /// Compares the floats at two offsets into an `I8`: 0 for greater, 1
    /// for less, 2 for equal and 3 for unordered, which raises invalid for
    /// a signaling NaN, or for any NaN for `true`.
    FloatCompare(u32, u32, Precision, bool),
}

/// State fields of one type indexed at run time, such as a register file
/// with a moving top: `count` elements, each `stride` bytes after the last
/// from `offset`, both powers of two. An index wraps within the array, so
/// no access reaches beyond it, and the emitter rejects an array that
/// overlaps a pinned field or the end of the state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Array {
    pub offset: u32,
    stride: u8,
    count: u8,
}

impl Array {
    /// The array of `count` elements `stride` bytes apart from `offset`.
    ///
    /// # Panics
    /// Where `stride` or `count` is not a power of two below 2^8, or `count`
    /// is 1.
    pub const fn new(offset: u32, stride: u32, count: u32) -> Self {
        assert!(stride.is_power_of_two() && count.is_power_of_two() && count > 1);
        assert!(stride < 1 << 8 && count < 1 << 8);
        Self {
            offset,
            stride: stride.trailing_zeros() as u8,
            count: count.trailing_zeros() as u8,
        }
    }

    /// The shift from an index to its element's offset.
    pub fn stride_shift(self) -> u32 {
        self.stride.into()
    }

    pub fn count(self) -> u32 {
        1 << self.count
    }

    /// The bytes an access of `ty` may reach from `offset` on.
    pub fn extent(self, ty: Type) -> u32 {
        ((self.count() - 1) << self.stride) + u32::from(ty.bytes())
    }
}

/// How a block ends; every exit first stores the next guest address. A
/// jump or branch within the block's page may be chained to its target; the
/// others always return to the dispatcher, which looks the target up again.
#[derive(Clone, Copy, Debug)]
pub enum Exit {
    Jump(u64),
    /// To the first address where the value is nonzero, else the second.
    Branch(Value, u64, u64),
    /// To an address after a change to what addresses mean, such as a
    /// paging change.
    Lookup(u64),
    /// To the address a value holds.
    Computed(Value),
    /// To the address a value holds, always through the dispatcher, which
    /// offers raised interrupt lines to the frontend first: after an
    /// instruction that may let an interrupt in.
    Dispatch(Value),
    /// Back to the dispatcher with a frontend's reason, at an address.
    Stop(u64, u64),
    /// Raises a frontend's fault at the boundary of the instruction at an
    /// address, as a guest access's slow path does.
    Raise(u64, u64),
    /// Back to the dispatcher, which runs a frontend's system operation for
    /// the instruction at an address: for instructions too rare or too
    /// complex to lower that may fault or change the mode key.
    System(u64, u64),
}

/// `a op b` at `ty`, for the operations a block's constants meet often.
fn fold(op: Binary, a: u64, b: u64, ty: Type) -> Option<u64> {
    let mask = u64::MAX >> (64 - 8 * u32::from(ty.bytes()));
    let value = match op {
        Binary::Add => a.wrapping_add(b),
        Binary::Sub => a.wrapping_sub(b),
        Binary::And => a & b,
        Binary::Or => a | b,
        Binary::Xor => a ^ b,
        Binary::Shl => a << (b & 63),
        Binary::Shr => (a & mask) >> (b & 63),
        _ => return None,
    };
    Some(value & mask)
}

#[derive(Default)]
pub struct Block {
    /// The block only finds out why it could not be decoded: it must not be
    /// kept, as its next run may decode.
    pub transient: bool,
    pub(crate) insts: Vec<(Type, Inst)>,
    pub(crate) exit: Option<Exit>,
    pub(crate) tables: Vec<Table>,
    /// Where each guest instruction's IR starts, with its address, which a
    /// fault within it reports.
    pub(crate) marks: Vec<(u32, u64)>,
    /// The address after the guest code the block covers.
    pub(crate) end: u64,
    /// Guest instructions lowered, for statistics.
    pub guest_instructions: u32,
}

impl Block {
    fn push(&mut self, ty: Type, inst: Inst) -> Value {
        self.insts.push((ty, inst));
        Value(self.insts.len() as u32 - 1)
    }

    pub fn ty(&self, value: Value) -> Type {
        self.insts[value.0 as usize].0
    }

    pub fn constant(&mut self, ty: Type, value: u64) -> Value {
        self.push(ty, Inst::Const(value))
    }

    pub fn get(&mut self, ty: Type, offset: u32) -> Value {
        // Adjacent guest instructions often pass a value through a register.
        // Reuse it only across an exact store, with no intervening effect.
        if let Some(&(stored, Inst::Set(at, value))) = self.insts.last()
            && at == offset
        {
            if stored == ty {
                return value;
            }
            // A narrow register write may have cleared the upper bits.
            if let Inst::Zext(inner) | Inst::Sext(inner) | Inst::Widen(inner) =
                self.insts[value.0 as usize].1
                && self.ty(inner) == ty
            {
                return inner;
            }
        }
        self.push(ty, Inst::Get(offset))
    }

    pub fn set(&mut self, offset: u32, value: Value) {
        self.push(self.ty(value), Inst::Set(offset, value));
    }

    /// Tells a fault from here on that the field at `offset` holds `value`,
    /// which it needs only if one comes.
    pub fn keep(&mut self, offset: u32, value: Value) {
        self.push(Type::I64, Inst::Keep(offset, value));
    }

    pub fn load(&mut self, ty: Type, address: Value) -> Value {
        self.push(ty, Inst::Load(address))
    }

    pub fn store(&mut self, address: Value, value: Value) {
        self.push(self.ty(value), Inst::Store(address, value));
    }

    pub fn exchange(&mut self, address: Value, expected: Value, new: Value) -> Value {
        self.push(self.ty(new), Inst::Exchange(address, expected, new))
    }

    pub fn atomic(&mut self, op: Atomic, address: Value, operand: Value) -> Value {
        self.push(self.ty(operand), Inst::Atomic(op, address, operand))
    }

    pub fn binary(&mut self, op: Binary, a: Value, b: Value) -> Value {
        let ty = self.ty(a);
        match (self.constant_of(a), self.constant_of(b)) {
            (Some(a), Some(b)) => {
                if let Some(folded) = fold(op, a, b, ty) {
                    return self.constant(ty, folded);
                }
            }
            (None, Some(0))
                if matches!(op, Binary::Add | Binary::Sub | Binary::Or | Binary::Xor) =>
            {
                return a;
            }
            (None, None) if a == b && matches!(op, Binary::And | Binary::Or) => return a,
            _ => {}
        }
        self.push(ty, Inst::Binary(op, a, b))
    }

    fn constant_of(&self, value: Value) -> Option<u64> {
        match self.insts[value.0 as usize].1 {
            Inst::Const(constant) => Some(constant),
            _ => None,
        }
    }

    /// Whether the bits above `value`'s type are zero, as the host's
    /// narrower operations leave them.
    fn zero_above(&self, value: Value) -> bool {
        let (ty, inst) = self.insts[value.0 as usize];
        match inst {
            Inst::Load(_) | Inst::Zext(_) | Inst::Compare(..) => true,
            Inst::Binary(..) | Inst::Unary(..) => ty == Type::I32,
            Inst::Widen(inner) => self.zero_above(inner),
            _ => false,
        }
    }

    pub fn unary(&mut self, op: Unary, value: Value) -> Value {
        let ty = self.ty(value);
        if matches!(op, Unary::LeadingZeros)
            && let Inst::Unary(Unary::ReverseBits, input) = self.insts[value.0 as usize].1
        {
            return self.push(ty, Inst::Unary(Unary::TrailingZeros, input));
        }
        let folded = match (op, self.constant_of(value)) {
            (Unary::Neg, Some(constant)) => Some(constant.wrapping_neg()),
            (Unary::Not, Some(constant)) => Some(!constant),
            _ => None,
        };
        if let Some(folded) = folded {
            return self.constant(ty, folded & (u64::MAX >> (64 - 8 * u32::from(ty.bytes()))));
        }
        self.push(ty, Inst::Unary(op, value))
    }

    pub fn check(&mut self, condition: Value, fault: u64) {
        self.push(Type::I8, Inst::Check(condition, fault));
    }

    /// Require natural alignment before any part of the access takes effect.
    pub fn aligned(&mut self, address: Value, bytes: u8, fault: u64) {
        assert!(bytes.is_power_of_two());
        if bytes > 1 {
            self.push(Type::I8, Inst::Aligned(address, bytes - 1, fault));
        }
    }

    pub fn raised(&mut self) -> Value {
        self.push(Type::I8, Inst::Raised)
    }

    pub fn fence(&mut self) {
        self.push(Type::I8, Inst::Fence);
    }

    /// `dst = a op b` on 128-bit state fields at offsets.
    pub fn vector(&mut self, op: Vector, dst: u32, a: u32, b: u32) {
        match op {
            Vector::Polynomial64 { high } if !crate::codegen::native_polynomial() => {
                self.polynomial64(dst, a, b, high);
            }
            Vector::AesRound { inverse } if !crate::codegen::native_aes() => {
                self.aes_round(dst, a, b, inverse);
            }
            Vector::AesMixColumns { inverse } if !crate::codegen::native_aes() => {
                self.aes_mix_columns(dst, b, inverse);
            }
            Vector::AesKeyed { inverse, last } if !crate::codegen::native_aes() => {
                self.aes_keyed(dst, a, b, inverse, last);
            }
            _ => {
                self.push(Type::I8, Inst::Vector(op, dst, a, b));
            }
        }
    }

    pub fn table(&mut self, dst: u32, sources: &[u32], indices: Indices) {
        let count = sources.len();
        assert!((1..=4).contains(&count));
        let mut rows = [0; 4];
        rows[..count].copy_from_slice(sources);
        let index = self.tables.len() as u32;
        self.tables.push(Table {
            rows,
            count,
            indices,
        });
        self.push(Type::I8, Inst::Table(dst, index));
    }

    pub fn clear(&mut self, offset: u32, count: u32) {
        self.push(Type::I8, Inst::Clear(offset, count));
    }

    pub fn arithmetic(
        &mut self,
        op: Arithmetic,
        p: Precision,
        form: FloatForm,
        fields: [u32; 3],
        nan: u32,
        exact_flush: bool,
    ) {
        self.push(
            Type::I8,
            Inst::Arithmetic(op, p, form, fields, nan, exact_flush),
        );
    }

    /// `dst`'s byte `i` as byte `indices[i]` of the 32 of `a` then `b`, or
    /// zero beyond them.
    pub fn shuffle(&mut self, dst: u32, a: u32, b: u32, indices: [u8; 16]) {
        self.table(dst, &[a, b], Indices::Constant(indices));
    }

    pub fn float_to_int(
        &mut self,
        ty: Type,
        offset: u32,
        precision: Precision,
        conversion: IntConversion,
    ) -> Value {
        self.push(ty, Inst::FloatToInt(offset, precision, conversion))
    }

    pub fn int_to_float(&mut self, offset: u32, precision: Precision, value: Value) {
        self.push(Type::I8, Inst::IntToFloat(offset, precision, value));
    }

    pub fn counter(&mut self) -> Value {
        self.push(Type::I64, Inst::Counter)
    }

    pub fn crc32c(&mut self, crc: Value, data: Value) -> Value {
        self.push(Type::I32, Inst::Crc32c(crc, data))
    }

    pub fn float_compare(
        &mut self,
        a: u32,
        b: u32,
        precision: Precision,
        signaling: bool,
    ) -> Value {
        self.push(Type::I8, Inst::FloatCompare(a, b, precision, signaling))
    }

    pub fn compare(&mut self, condition: Condition, a: Value, b: Value) -> Value {
        self.push(Type::I8, Inst::Compare(condition, a, b))
    }

    pub fn select(&mut self, condition: Value, a: Value, b: Value) -> Value {
        self.push(self.ty(a), Inst::Select(condition, a, b))
    }

    /// `value` at `ty`: zero-extended, sign-extended or truncated; the same
    /// value if it already has that type.
    pub fn zext(&mut self, ty: Type, value: Value) -> Value {
        let inst = match self.zero_above(value) {
            true => Inst::Widen(value),
            false => Inst::Zext(value),
        };
        self.resize(ty, value, inst)
    }

    pub fn insert(&mut self, base: Value, value: Value, shift: u8) -> Value {
        self.push(Type::I64, Inst::Insert(base, value, shift))
    }

    /// `value` as an `I64` whose upper bits nothing reads.
    pub fn widen(&mut self, value: Value) -> Value {
        self.resize(Type::I64, value, Inst::Widen(value))
    }

    pub fn sext(&mut self, ty: Type, value: Value) -> Value {
        self.resize(ty, value, Inst::Sext(value))
    }

    pub fn trunc(&mut self, ty: Type, value: Value) -> Value {
        self.resize(ty, value, Inst::Trunc(value))
    }

    fn resize(&mut self, ty: Type, value: Value, inst: Inst) -> Value {
        if self.ty(value) == ty {
            value
        } else {
            self.push(ty, inst)
        }
    }

    pub fn call(
        &mut self,
        helper: extern "C" fn(*mut u8, u64, u64) -> u64,
        a: Value,
        b: Value,
    ) -> Value {
        self.push(Type::I64, Inst::Call(helper, a, b))
    }

    pub fn call_if(
        &mut self,
        condition: Value,
        helper: extern "C" fn(*mut u8, u64, u64) -> u64,
        a: Value,
        b: Value,
    ) {
        self.push(Type::I64, Inst::CallIf(condition, helper, a, b));
    }

    pub fn get_at(&mut self, ty: Type, array: Array, index: Value) -> Value {
        self.push(ty, Inst::GetAt(array, index))
    }

    pub fn set_at(&mut self, array: Array, index: Value, value: Value) {
        self.push(self.ty(value), Inst::SetAt(array, index, value));
    }

    /// Calls a helper that changes nothing, if its value turns out to be
    /// used.
    pub fn read(
        &mut self,
        helper: extern "C" fn(*mut u8, u64, u64) -> u64,
        a: Value,
        b: Value,
    ) -> Value {
        self.push(Type::I64, Inst::Read(helper, a, b))
    }

    pub fn flush(&mut self, address: Value) {
        self.push(Type::I64, Inst::Flush(address));
    }

    pub fn covers(&mut self, end: u64) {
        self.end = end;
    }

    pub fn begin(&mut self, pc: u64) {
        self.marks.push((self.insts.len() as u32, pc));
    }

    /// How many instructions the block holds, which [`Block::truncate`]
    /// returns to, dropping the values defined since.
    pub fn len(&self) -> usize {
        self.insts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.insts.is_empty()
    }

    pub fn truncate(&mut self, len: usize) {
        self.insts.truncate(len);
        self.marks.retain(|&(start, _)| (start as usize) < len);
    }

    pub fn exit(&mut self, exit: Exit) {
        self.exit = Some(exit);
    }

    pub fn exited(&self) -> bool {
        self.exit.is_some()
    }
}
