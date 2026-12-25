//! x87 extended-precision arithmetic, exactly rounded from the Intel
//! manual's rules: a 64-bit significand with an explicit integer bit and a
//! 15-bit exponent; addition, multiplication, division and square roots
//! rounded to the precision control's 24, 53 or 64 bits under its rounding
//! control; remainders, rounding to integers and scaling; conversions to
//! and from binary16, binary32, binary64 and integers; and comparisons. A NaN
//! operand propagates quietened, the larger significand's of two; an
//! encoding the x87 does not support raises invalid. Masked exceptions
//! give their default results; an unmasked overflow or underflow keeps the
//! result with its exponent wrapped by 3 * 2^13, and the caller drops a
//! result for the others.
use std::cmp::Ordering;

/// Exceptions in the status word's layout.
pub const INVALID: u16 = 1;
pub const DENORMAL: u16 = 1 << 1;
pub const ZERO_DIVIDE: u16 = 1 << 2;
pub const OVERFLOW: u16 = 1 << 3;
pub const UNDERFLOW: u16 = 1 << 4;
pub const PRECISION: u16 = 1 << 5;

const BIAS: i32 = 16383;
const MAX_EXPONENT: u16 = 0x7fff;
const WRAP: i32 = 24576;
const INTEGER: u64 = 1 << 63;
const QUIET: u64 = 1 << 62;

/// The rounding controls.
pub const NEAREST: u16 = 0;
pub const DOWN: u16 = 1;
pub const UP: u16 = 2;
pub const ZERO: u16 = 3;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct F80 {
    pub significand: u64,
    /// The sign above the biased exponent.
    pub top: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Class {
    Zero,
    Denormal,
    Normal,
    Infinity,
    Quiet,
    Signaling,
    /// Unnormals, pseudo-infinities and pseudo-NaNs.
    Unsupported,
}

/// How a result rounds: the control word's rounding and precision, and
/// its exception masks.
#[derive(Clone, Copy, Debug)]
pub struct Control {
    pub rounding: u16,
    pub precision: u32,
    pub masks: u16,
}

impl Control {
    pub fn new(word: u16) -> Self {
        let precision = match word >> 8 & 3 {
            0 => 24,
            2 => 53,
            _ => 64,
        };
        Self {
            rounding: word >> 10 & 3,
            precision,
            masks: word & 0x3f,
        }
    }

    /// The same control at full precision, for the operations that the
    /// precision control does not narrow.
    pub fn full(self) -> Self {
        Self {
            precision: 64,
            ..self
        }
    }
}

/// A result and the exceptions it raised, and whether it was rounded up in
/// magnitude, which C1 shows.
#[derive(Clone, Copy, Debug)]
pub struct Outcome {
    pub value: F80,
    pub flags: u16,
    pub up: bool,
}

impl Outcome {
    fn exact(value: F80) -> Self {
        Self {
            value,
            flags: 0,
            up: false,
        }
    }

    fn invalid() -> Self {
        Self {
            value: F80::INDEFINITE,
            flags: INVALID,
            up: false,
        }
    }

    fn with(mut self, flags: u16) -> Self {
        self.flags |= flags;
        self
    }
}

/// A finite nonzero value: `significand / 2^63 * 2^exponent`, normalized.
#[derive(Clone, Copy)]
struct Finite {
    sign: bool,
    exponent: i32,
    significand: u64,
}

fn sticky_shift(value: u128, shift: u32) -> u128 {
    match shift {
        0 => value,
        1..128 => value >> shift | u128::from(value & ((1 << shift) - 1) != 0),
        _ => u128::from(value != 0),
    }
}

fn increments(rounding: u16, sign: bool, odd: bool, rest: u128, half: u128) -> bool {
    match rounding {
        NEAREST => rest > half || (rest == half && odd),
        DOWN => rest != 0 && sign,
        UP => rest != 0 && !sign,
        _ => false,
    }
}

impl F80 {
    /// The QNaN floating-point indefinite.
    pub const INDEFINITE: Self = Self {
        significand: INTEGER | QUIET,
        top: 0xffff,
    };
    pub const ONE: Self = Self {
        significand: INTEGER,
        top: BIAS as u16,
    };

    pub fn from_bytes(low: u64, high: u64) -> Self {
        Self {
            significand: low,
            top: high as u16,
        }
    }

    pub fn sign(self) -> bool {
        self.top & 0x8000 != 0
    }

    fn exponent(self) -> u16 {
        self.top & MAX_EXPONENT
    }

    pub fn zero(sign: bool) -> Self {
        Self {
            significand: 0,
            top: u16::from(sign) << 15,
        }
    }

    pub fn infinity(sign: bool) -> Self {
        Self {
            significand: INTEGER,
            top: u16::from(sign) << 15 | MAX_EXPONENT,
        }
    }

    pub fn negate(self) -> Self {
        Self {
            top: self.top ^ 0x8000,
            ..self
        }
    }

    pub fn abs(self) -> Self {
        Self {
            top: self.top & MAX_EXPONENT,
            ..self
        }
    }

    pub fn class(self) -> Class {
        let integer = self.significand & INTEGER != 0;
        match self.exponent() {
            0 if self.significand == 0 => Class::Zero,
            0 => Class::Denormal,
            MAX_EXPONENT if !integer => Class::Unsupported,
            MAX_EXPONENT if self.significand == INTEGER => Class::Infinity,
            MAX_EXPONENT if self.significand & QUIET != 0 => Class::Quiet,
            MAX_EXPONENT => Class::Signaling,
            _ if !integer => Class::Unsupported,
            _ => Class::Normal,
        }
    }

    fn nan(self) -> bool {
        matches!(self.class(), Class::Quiet | Class::Signaling)
    }

    fn quiet(self) -> Self {
        Self {
            significand: self.significand | QUIET,
            ..self
        }
    }

    /// A normal value, which arithmetic takes without classifying it.
    #[inline]
    fn ordinary(self) -> bool {
        self.significand & INTEGER != 0 && !matches!(self.exponent(), 0 | MAX_EXPONENT)
    }

    /// A finite nonzero value's normalized form; a pseudo-denormal's
    /// exponent is the smallest normal one's.
    fn finite(self) -> Finite {
        let sign = self.sign();
        if self.exponent() == 0 {
            let shift = self.significand.leading_zeros();
            return Finite {
                sign,
                exponent: 1 - BIAS - shift as i32,
                significand: self.significand << shift,
            };
        }
        Finite {
            sign,
            exponent: i32::from(self.exponent()) - BIAS,
            significand: self.significand,
        }
    }

    /// An integer, exactly.
    pub fn from_int(value: i64) -> Self {
        if value == 0 {
            return Self::zero(false);
        }
        let magnitude = value.unsigned_abs();
        let shift = magnitude.leading_zeros();
        Self {
            significand: magnitude << shift,
            top: u16::from(value < 0) << 15 | (BIAS + 63 - shift as i32) as u16,
        }
    }
}

/// The result where an operand is a NaN or unsupported, and the denormal
/// flag of the others.
fn special(operands: &[F80]) -> Result<u16, Outcome> {
    let (mut denormal, mut signaling) = (false, false);
    let mut nans = [None; 2];
    for &operand in operands {
        match operand.class() {
            Class::Unsupported => return Err(Outcome::invalid()),
            Class::Denormal => denormal = true,
            class @ (Class::Quiet | Class::Signaling) => {
                signaling |= class == Class::Signaling;
                if let Some(slot) = nans.iter_mut().find(|slot| slot.is_none()) {
                    *slot = Some((operand, class));
                }
            }
            _ => {}
        }
    }
    let chosen = match nans {
        [None, _] => return Ok(if denormal { DENORMAL } else { 0 }),
        [Some((nan, _)), None] => nan,
        [Some((a, a_class)), Some((b, b_class))] => match (a_class, b_class) {
            (Class::Quiet, Class::Signaling) => a,
            (Class::Signaling, Class::Quiet) => b,
            _ if b.significand > a.significand => b,
            _ => a,
        },
    };
    let flags = if signaling { INVALID } else { 0 };
    Err(Outcome::exact(chosen.quiet()).with(flags))
}

/// Rounds `sign * significand / 2^127 * 2^exponent`, whose significand
/// has its top bit set and its lost bits folded into bit 0.
pub fn round(sign: bool, exponent: i32, significand: u128, control: Control) -> Outcome {
    let mut flags = 0;
    let mut biased = exponent + BIAS;
    let mut significand = significand;
    let tiny = biased <= 0;
    let underflow_masked = control.masks & UNDERFLOW != 0;
    if tiny && !underflow_masked {
        biased += WRAP;
        flags |= UNDERFLOW;
    }
    if biased <= 0 {
        significand = sticky_shift(significand, (1 - biased) as u32);
        biased = 0;
    }
    let low = 64 - control.precision;
    let cut = 64 + low;
    let rest = significand & ((1 << cut) - 1);
    let mut kept = significand >> cut;
    let up = increments(control.rounding, sign, kept & 1 != 0, rest, 1 << (cut - 1));
    if rest != 0 {
        flags |= PRECISION;
        if tiny && underflow_masked {
            flags |= UNDERFLOW;
        }
    }
    if up {
        kept += 1;
        if kept >> control.precision != 0 {
            kept >>= 1;
            biased += 1;
        }
    }
    let mut significand = (kept as u64) << low;
    if biased == 0 && significand & INTEGER != 0 {
        biased = 1;
    }
    if biased >= i32::from(MAX_EXPONENT) {
        if control.masks & OVERFLOW == 0 {
            biased -= WRAP;
            flags |= OVERFLOW;
        } else {
            flags |= OVERFLOW | PRECISION;
            let infinite = match control.rounding {
                NEAREST => true,
                DOWN => sign,
                UP => !sign,
                _ => false,
            };
            if infinite {
                return Outcome {
                    value: F80::infinity(sign),
                    flags,
                    up: true,
                };
            }
            biased = i32::from(MAX_EXPONENT) - 1;
            significand = u64::MAX << low;
        }
    }
    Outcome {
        value: F80 {
            significand,
            top: u16::from(sign) << 15 | biased.clamp(0, i32::from(MAX_EXPONENT)) as u16,
        },
        flags,
        up,
    }
}

/// `value` rounded to the control's precision.
pub fn narrow(value: F80, control: Control) -> Outcome {
    match value.class() {
        Class::Normal | Class::Denormal => {
            let finite = value.finite();
            let flags = if value.class() == Class::Denormal {
                DENORMAL
            } else {
                0
            };
            let significand = u128::from(finite.significand) << 64;
            round(finite.sign, finite.exponent, significand, control).with(flags)
        }
        _ => Outcome::exact(value),
    }
}

pub fn add(a: F80, b: F80, control: Control, subtract: bool) -> Outcome {
    if a.ordinary() && b.ordinary() {
        let b = if subtract { b.negate() } else { b };
        return add_finite(a.finite(), b.finite(), control);
    }
    let flags = match special(&[a, b]) {
        Ok(flags) => flags,
        Err(outcome) => return outcome,
    };
    let b = if subtract { b.negate() } else { b };
    let outcome = match (a.class(), b.class()) {
        (Class::Infinity, Class::Infinity) if a.sign() != b.sign() => Outcome::invalid(),
        (Class::Infinity, _) => Outcome::exact(a),
        (_, Class::Infinity) => Outcome::exact(b),
        (Class::Zero, Class::Zero) => {
            let sign = match a.sign() == b.sign() {
                true => a.sign(),
                false => control.rounding == DOWN,
            };
            Outcome::exact(F80::zero(sign))
        }
        (Class::Zero, _) => narrow(b, control),
        (_, Class::Zero) => narrow(a, control),
        _ => add_finite(a.finite(), b.finite(), control),
    };
    outcome.with(flags)
}

fn add_finite(mut x: Finite, mut y: Finite, control: Control) -> Outcome {
    if (y.exponent, y.significand) > (x.exponent, x.significand) {
        std::mem::swap(&mut x, &mut y);
    }
    let shift = (x.exponent - y.exponent) as u32;
    let big = u128::from(x.significand) << 62;
    let small = sticky_shift(u128::from(y.significand) << 62, shift);
    let sum = match x.sign == y.sign {
        true => big + small,
        false => big - small,
    };
    if sum == 0 {
        return Outcome::exact(F80::zero(control.rounding == DOWN));
    }
    let shift = sum.leading_zeros();
    round(x.sign, x.exponent + 2 - shift as i32, sum << shift, control)
}

pub fn mul(a: F80, b: F80, control: Control) -> Outcome {
    if a.ordinary() && b.ordinary() {
        return mul_finite(a.finite(), b.finite(), control);
    }
    let flags = match special(&[a, b]) {
        Ok(flags) => flags,
        Err(outcome) => return outcome,
    };
    let sign = a.sign() != b.sign();
    let outcome = match (a.class(), b.class()) {
        (Class::Infinity, Class::Zero) | (Class::Zero, Class::Infinity) => Outcome::invalid(),
        (Class::Infinity, _) | (_, Class::Infinity) => Outcome::exact(F80::infinity(sign)),
        (Class::Zero, _) | (_, Class::Zero) => Outcome::exact(F80::zero(sign)),
        _ => mul_finite(a.finite(), b.finite(), control),
    };
    outcome.with(flags)
}

fn mul_finite(x: Finite, y: Finite, control: Control) -> Outcome {
    let mut product = u128::from(x.significand) * u128::from(y.significand);
    let mut exponent = x.exponent + y.exponent + 1;
    if product >> 127 == 0 {
        product <<= 1;
        exponent -= 1;
    }
    round(x.sign != y.sign, exponent, product, control)
}

pub fn div(a: F80, b: F80, control: Control) -> Outcome {
    if a.ordinary() && b.ordinary() {
        return div_finite(a.finite(), b.finite(), control);
    }
    let flags = match special(&[a, b]) {
        Ok(flags) => flags,
        Err(outcome) => return outcome,
    };
    let sign = a.sign() != b.sign();
    let outcome = match (a.class(), b.class()) {
        (Class::Infinity, Class::Infinity) | (Class::Zero, Class::Zero) => Outcome::invalid(),
        (Class::Infinity, _) => Outcome::exact(F80::infinity(sign)),
        (_, Class::Infinity) | (Class::Zero, _) => Outcome::exact(F80::zero(sign)),
        (_, Class::Zero) => Outcome::exact(F80::infinity(sign)).with(ZERO_DIVIDE),
        _ => div_finite(a.finite(), b.finite(), control),
    };
    outcome.with(flags)
}

fn div_finite(x: Finite, y: Finite, control: Control) -> Outcome {
    let (dividend, divisor) = (u128::from(x.significand) << 64, u128::from(y.significand));
    let (high, remainder) = (dividend / divisor, dividend % divisor);
    let low = (remainder << 64) / divisor;
    let sticky = u128::from((remainder << 64) % divisor != 0);
    let (quotient, exponent) = match high >> 64 {
        0 => (high << 64 | low | sticky, x.exponent - y.exponent - 1),
        _ => (
            high << 63 | low >> 1 | (low & 1) | sticky,
            x.exponent - y.exponent,
        ),
    };
    round(x.sign != y.sign, exponent, quotient, control)
}

pub fn sqrt(a: F80, control: Control) -> Outcome {
    let flags = match special(&[a]) {
        Ok(flags) => flags,
        Err(outcome) => return outcome,
    };
    let outcome = match a.class() {
        Class::Zero => Outcome::exact(a),
        _ if a.sign() => Outcome::invalid(),
        Class::Infinity => Outcome::exact(a),
        _ => {
            let x = a.finite();
            // The root of the significand as an integer times 2^68,
            // digit by digit.
            let mut exponent = x.exponent - 63;
            let mut radicand = u128::from(x.significand);
            if exponent & 1 != 0 {
                radicand <<= 1;
                exponent -= 1;
            }
            let (mut root, mut remainder) = (0u128, 0u128);
            for pair in (0..(65 + 68) / 2 + 1).rev() {
                let position = 2 * pair;
                let bits = if position >= 68 {
                    radicand >> (position - 68) & 3
                } else {
                    0
                };
                remainder = remainder << 2 | bits;
                let trial = root << 2 | 1;
                root <<= 1;
                if remainder >= trial {
                    remainder -= trial;
                    root |= 1;
                }
            }
            let shift = root.leading_zeros();
            let significand = root << shift | u128::from(remainder != 0);
            round(
                false,
                127 + exponent / 2 - 34 - shift as i32,
                significand,
                control,
            )
        }
    };
    outcome.with(flags)
}

/// FPREM's or FPREM1's partial remainder of `a` by `b`, truncating the
/// quotient or rounding it to nearest, with its low three bits, or `None`
/// for them where the remainder is only partial.
pub fn remainder(a: F80, b: F80, nearest: bool) -> (Outcome, Option<u64>) {
    let flags = match special(&[a, b]) {
        Ok(flags) => flags,
        Err(outcome) => return (outcome, Some(0)),
    };
    match (a.class(), b.class()) {
        (Class::Infinity, _) | (_, Class::Zero) => return (Outcome::invalid(), Some(0)),
        (Class::Zero, _) | (_, Class::Infinity) => return (Outcome::exact(a).with(flags), Some(0)),
        _ => {}
    }
    let (x, y) = (a.finite(), b.finite());
    let difference = x.exponent - y.exponent;
    let partial = difference >= 64;
    // How far a partial remainder reduces: the amount AMD's manuals give and
    // Intel's processors follow, so a loop's last step sees the quotient's
    // low bits.
    let reduced = 32 + difference % 32;
    // The dividend's significand scaled to the divisor's exponent, which a
    // partial remainder lowers by that amount.
    let (dividend, divisor, scale) = match difference {
        64.. => (
            u128::from(x.significand) << reduced,
            u128::from(y.significand),
            x.exponent - reduced,
        ),
        0.. => (
            u128::from(x.significand) << difference,
            u128::from(y.significand),
            y.exponent,
        ),
        -63..0 => (
            u128::from(x.significand),
            u128::from(y.significand) << -difference,
            x.exponent,
        ),
        _ => return (Outcome::exact(a).with(flags), Some(0)),
    };
    let (mut quotient, mut remainder) = (dividend / divisor, dividend % divisor);
    let mut sign = x.sign;
    if nearest
        && !partial
        && (2 * remainder > divisor || (2 * remainder == divisor && quotient & 1 != 0))
    {
        quotient += 1;
        remainder = divisor - remainder;
        sign = !sign;
    }
    let value = match remainder {
        0 => F80::zero(x.sign),
        _ => {
            let shift = remainder.leading_zeros();
            let control = Control {
                rounding: NEAREST,
                precision: 64,
                masks: 0x3f,
            };
            // Exact: the remainder fits the divisor's significand.
            round(sign, scale + 64 - shift as i32, remainder << shift, control).value
        }
    };
    let quotient = (!partial).then_some(quotient as u64 & 7);
    (Outcome::exact(value).with(flags), quotient)
}

/// FRNDINT under the rounding control.
pub fn round_int(a: F80, control: Control) -> Outcome {
    let flags = match special(&[a]) {
        Ok(flags) => flags,
        Err(outcome) => return outcome,
    };
    if !matches!(a.class(), Class::Normal | Class::Denormal) {
        return Outcome::exact(a).with(flags);
    }
    let x = a.finite();
    if x.exponent >= 63 {
        return Outcome::exact(a).with(flags);
    }
    let (integer, rest, half) = match x.exponent {
        0.. => {
            let fraction = (63 - x.exponent) as u32;
            let significand = u128::from(x.significand);
            (
                (significand >> fraction) as u64,
                significand & ((1 << fraction) - 1),
                1u128 << (fraction - 1),
            )
        }
        // Below one: compared with a half at bit 64 of 2^64 times it.
        _ => {
            let scaled = sticky_shift(u128::from(x.significand), (-1 - x.exponent) as u32);
            (0, scaled, 1 << 63)
        }
    };
    let up = increments(control.rounding, x.sign, integer & 1 != 0, rest, half);
    let magnitude = integer + u64::from(up);
    let value = match magnitude {
        0 => F80::zero(x.sign),
        _ => {
            let value = F80::from_int(magnitude as i64);
            if x.sign { value.negate() } else { value }
        }
    };
    let precision = if rest != 0 { PRECISION } else { 0 };
    Outcome {
        value,
        flags: flags | precision,
        up,
    }
}

/// FSCALE: `a` times 2 to `b` truncated.
pub fn scale(a: F80, b: F80, control: Control) -> Outcome {
    let flags = match special(&[a, b]) {
        Ok(flags) => flags,
        Err(outcome) => return outcome,
    };
    let outcome = match (a.class(), b.class()) {
        (Class::Zero, Class::Infinity) if !b.sign() => Outcome::invalid(),
        (Class::Infinity, Class::Infinity) if b.sign() => Outcome::invalid(),
        (Class::Zero | Class::Infinity, _) => Outcome::exact(a),
        (_, Class::Infinity) if b.sign() => Outcome::exact(F80::zero(a.sign())),
        (_, Class::Infinity) => Outcome::exact(F80::infinity(a.sign())),
        _ => {
            let count = match b.class() {
                Class::Zero => 0,
                _ => {
                    let y = b.finite();
                    let magnitude = match y.exponent {
                        ..0 => 0,
                        0..=20 => (y.significand >> (63 - y.exponent)) as i32,
                        _ => 1 << 21,
                    };
                    if y.sign { -magnitude } else { magnitude }
                }
            };
            let x = a.finite();
            round(
                x.sign,
                x.exponent + count,
                u128::from(x.significand) << 64,
                control.full(),
            )
        }
    };
    outcome.with(flags)
}

/// FXTRACT: the true exponent and the significand with a zero exponent.
pub fn extract(a: F80) -> (Outcome, F80) {
    let flags = match special(&[a]) {
        Ok(flags) => flags,
        Err(outcome) => return (outcome, outcome.value),
    };
    match a.class() {
        Class::Zero => (Outcome::exact(F80::infinity(true)).with(ZERO_DIVIDE), a),
        Class::Infinity => (Outcome::exact(F80::infinity(false)), a),
        _ => {
            let x = a.finite();
            let significand = F80 {
                significand: x.significand,
                top: u16::from(x.sign) << 15 | BIAS as u16,
            };
            (
                Outcome::exact(F80::from_int(x.exponent.into())).with(flags),
                significand,
            )
        }
    }
}

/// Compares `a` with `b`: `None` for unordered, which raises invalid for
/// a signaling NaN, or for any NaN where `signaling`.
pub fn compare(a: F80, b: F80, signaling: bool) -> (Option<Ordering>, u16) {
    let classes = [a.class(), b.class()];
    if classes.contains(&Class::Unsupported) {
        return (None, INVALID);
    }
    if a.nan() || b.nan() {
        let invalid = signaling || classes.contains(&Class::Signaling);
        return (None, if invalid { INVALID } else { 0 });
    }
    let flags = if classes.contains(&Class::Denormal) {
        DENORMAL
    } else {
        0
    };
    // Magnitudes in order: zero, finite by exponent and significand, then
    // infinity.
    let key = |value: F80| -> (u8, i32, u64) {
        match value.class() {
            Class::Zero => (0, 0, 0),
            Class::Infinity => (2, 0, 0),
            _ => {
                let x = value.finite();
                (1, x.exponent, x.significand)
            }
        }
    };
    let (ka, kb) = (key(a), key(b));
    let magnitude = ka.cmp(&kb);
    let order = match (ka.0 == 0 && kb.0 == 0, a.sign(), b.sign()) {
        (true, _, _) => Ordering::Equal,
        (_, false, false) => magnitude,
        (_, true, true) => magnitude.reverse(),
        (_, false, true) => Ordering::Greater,
        (_, true, false) => Ordering::Less,
    };
    (Some(order), flags)
}

/// A binary16, binary32 or binary64 of `fraction` and `exponent` bits, exactly.
pub fn from_ieee(bits: u64, fraction: u32, exponent: u32) -> Outcome {
    let sign = bits >> (fraction + exponent) & 1 != 0;
    let field = (bits >> fraction & ((1 << exponent) - 1)) as i32;
    let mantissa = bits & ((1 << fraction) - 1);
    let bias = (1 << (exponent - 1)) - 1;
    let shifted = mantissa << (63 - fraction);
    match (field, mantissa) {
        (0, 0) => Outcome::exact(F80::zero(sign)),
        (0, _) => {
            let shift = shifted.leading_zeros();
            let value = F80 {
                significand: shifted << shift,
                top: u16::from(sign) << 15 | (BIAS - bias + 1 - shift as i32) as u16,
            };
            Outcome::exact(value).with(DENORMAL)
        }
        _ if field == (1 << exponent) - 1 => {
            let value = F80 {
                significand: INTEGER | shifted,
                top: u16::from(sign) << 15 | MAX_EXPONENT,
            };
            match value.class() {
                Class::Signaling => Outcome::exact(value.quiet()).with(INVALID),
                _ => Outcome::exact(value),
            }
        }
        _ => Outcome::exact(F80 {
            significand: INTEGER | shifted,
            top: u16::from(sign) << 15 | (field - bias + BIAS) as u16,
        }),
    }
}

/// `a` as a binary16, binary32 or binary64 of `fraction` and `exponent` bits
/// under the rounding control; a denormal source raises nothing, as FST's does
/// not.
pub fn to_ieee(a: F80, fraction: u32, exponent: u32, control: Control) -> (u64, u16, bool) {
    let max = (1u64 << exponent) - 1;
    let sign = u64::from(a.sign()) << (fraction + exponent);
    let quiet = 1 << (fraction - 1);
    match a.class() {
        Class::Unsupported => {
            return (
                1 << (fraction + exponent) | max << fraction | quiet,
                INVALID,
                false,
            );
        }
        Class::Zero => return (sign, 0, false),
        Class::Infinity => return (sign | max << fraction, 0, false),
        Class::Quiet | Class::Signaling => {
            let flags = if a.class() == Class::Signaling {
                INVALID
            } else {
                0
            };
            let payload = (a.significand & !INTEGER) >> (63 - fraction);
            return (sign | max << fraction | payload | quiet, flags, false);
        }
        _ => {}
    }
    let x = a.finite();
    let bias = (1i32 << (exponent - 1)) - 1;
    let mut biased = x.exponent + bias;
    let mut significand = u128::from(x.significand) << 64;
    let underflow_masked = control.masks & UNDERFLOW != 0;
    let cut = 127 - fraction;
    let round = |significand: u128| {
        let rest = significand & ((1 << cut) - 1);
        let kept = (significand >> cut) as u64;
        let odd = kept & 1 != 0;
        let up = increments(control.rounding, x.sign, odd, rest, 1 << (cut - 1));
        (kept + u64::from(up), rest, up)
    };
    let carries = |kept: u64| kept >> (fraction + 1) != 0;
    // Tiny as rounded with an unbounded exponent.
    let tiny = biased < 0 || (biased == 0 && !carries(round(significand).0));
    if biased <= 0 {
        significand = sticky_shift(significand, (1 - biased) as u32);
        biased = 0;
    }
    let (mut kept, rest, up) = round(significand);
    let mut flags = 0;
    if rest != 0 {
        flags |= PRECISION;
    }
    if tiny && (rest != 0 || !underflow_masked) {
        flags |= UNDERFLOW;
    }
    if carries(kept) {
        kept >>= 1;
        biased += 1;
    }
    if biased == 0 && kept >> fraction != 0 {
        biased = 1;
    }
    if biased as u64 >= max {
        flags |= OVERFLOW | PRECISION;
        let infinite = match control.rounding {
            NEAREST => true,
            DOWN => x.sign,
            UP => !x.sign,
            _ => false,
        };
        return match infinite {
            true => (sign | max << fraction, flags, true),
            false => (
                sign | (max - 1) << fraction | ((quiet << 1) - 1),
                flags,
                false,
            ),
        };
    }
    let bits = sign | (biased as u64) << fraction | (kept & ((1 << fraction) - 1));
    (bits, flags, up)
}

/// `a` as a signed integer of `bits` rounded under the control, or toward
/// zero where `truncate`; the integer indefinite and invalid out of range.
pub fn to_int(a: F80, bits: u32, control: Control, truncate: bool) -> (u64, u16, bool) {
    let indefinite = 1u64 << (bits - 1);
    if special(&[a]).is_err() {
        return (indefinite, INVALID, false);
    }
    let control = Control {
        rounding: if truncate { ZERO } else { control.rounding },
        ..control
    };
    match a.class() {
        Class::Zero => return (0, 0, false),
        Class::Infinity => return (indefinite, INVALID, false),
        _ => {}
    }
    let x = a.finite();
    if x.exponent >= 64 {
        return (indefinite, INVALID, false);
    }
    let outcome = round_int(a, control);
    let magnitude = match outcome.value.class() {
        Class::Zero => 0,
        _ => {
            let y = outcome.value.finite();
            if y.exponent >= 64 {
                return (indefinite, INVALID, false);
            }
            y.significand >> (63 - y.exponent)
        }
    };
    let limit = if x.sign { indefinite } else { indefinite - 1 };
    if magnitude > limit {
        return (indefinite, INVALID, false);
    }
    let value = if x.sign {
        magnitude.wrapping_neg()
    } else {
        magnitude
    };
    let mask = u64::MAX >> (64 - bits);
    (value & mask, outcome.flags & PRECISION, outcome.up)
}

/// `a` as the nearest binary64, for the operations computed in it.
pub fn to_f64(a: F80) -> f64 {
    let control = Control {
        rounding: NEAREST,
        precision: 64,
        masks: 0x3f,
    };
    f64::from_bits(to_ieee(a, 52, 11, control).0)
}

pub fn from_f64(value: f64) -> F80 {
    from_ieee(value.to_bits(), 52, 11).value
}
