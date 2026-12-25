//! SSE through SSE4.2. State fields need not be aligned, and a scalar
//! destination keeps all lanes above its low one.
use super::{AX, Asm, CTX, CX, DI, DX, Label, Operand, R8, R9, Reg, SI, SOFTWARE_FLAGS, SP, fused};
use crate::{
    Environment, Head, Rounding,
    ir::{
        Accumulate, Arithmetic, Condition, Convert, Float, FloatForm, Indices, IntConversion,
        Lanes, Narrowing, Precision, Reduction, Saturation, Type, Vector, VectorSize, Widening,
    },
};
use std::{arch::asm, mem::offset_of};

pub fn fpcr() -> u64 {
    let mut word = 0u32;
    // SAFETY: STMXCSR writes the local word.
    unsafe { asm!("stmxcsr [{}]", in(reg) &mut word, options(nostack)) };
    word.into()
}
pub fn set_fpcr(value: u64) {
    // SAFETY: The dispatcher restores the MXCSR saved on this thread.
    unsafe { asm!("ldmxcsr [{}]", in(reg) &value, options(readonly, nostack)) };
}
fn rounding(r: Rounding) -> u8 {
    match r {
        Rounding::Nearest => 0,
        Rounding::Down => 1,
        Rounding::Up => 2,
        Rounding::Zero => 3,
    }
}
pub fn control(env: Environment) -> u64 {
    0x1f80
        | u64::from(rounding(env.rounding)) << 13
        | u64::from(env.flush_inputs) << 6
        | u64::from(env.flush_results) << 15
}
pub fn exceptions(status: u64) -> u32 {
    let s = status as u32;
    s & 1 | (s & 0x3c) >> 1 | (s & 2) << 6 | (status >> 32) as u32
}
fn prefix(p: Precision, scalar: bool) -> u8 {
    match (p, scalar) {
        (Precision::Single, false) => 0,
        (Precision::Double, false) => 0x66,
        (Precision::Single, true) => 0xf3,
        (Precision::Double, true) => 0xf2,
    }
}
fn extreme(lanes: Lanes, signed: bool, max: bool) -> u16 {
    let min = if signed {
        [0x3838, 0xea, 0x3839]
    } else {
        [0xda, 0x383a, 0x383b]
    };
    min[lanes as usize] + 4 * u16::from(max)
}

fn first_nan() -> bool {
    static FIRST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FIRST.get_or_init(|| {
        let mut a = f32::from_bits(0x7fc0_0001);
        let b = f32::from_bits(0x7fc0_0002);
        // SAFETY: SSE is baseline. Both quiet NaNs leave MXCSR unchanged.
        unsafe {
            asm!("divss {a}, {b}", a = inout(xmm_reg) a, b = in(xmm_reg) b, options(nostack, nomem))
        };
        a.to_bits() == 0x7fc0_0001
    })
}

extern "sysv64" fn shift_each<const ROUND: bool, const SATURATE: bool>(
    values: u128,
    counts: u128,
    width: i32,
    status: &mut u32,
) -> u128 {
    let bits = width.unsigned_abs();
    let mask = (1u128 << bits) - 1;
    let sign = if width < 0 { 1i128 << (bits - 1) } else { 0 };
    let mut output = 0;
    for shift in (0..128).step_by(bits as usize) {
        let count = (counts >> shift) as i8;
        let value = (((values >> shift) & mask) as i128 ^ sign) - sign;
        let amount = u32::from(count.unsigned_abs());
        let shifted = if count < 0 {
            // A shift by the full width still has a rounding bit.
            let n = amount.min(bits + 1);
            if ROUND {
                ((value >> (n - 1)) + 1) >> 1
            } else {
                value >> n
            }
        } else {
            let full = value << amount.min(bits);
            if SATURATE {
                let result = if width < 0 {
                    full.clamp(-sign, sign - 1)
                } else {
                    (full as u128).min(mask) as i128
                };
                if result != full {
                    *status |= crate::SATURATED;
                }
                result
            } else {
                full
            }
        };
        output |= (shifted as u128 & mask) << shift;
    }
    output
}

impl Asm {
    pub fn raised(&mut self, d: Reg) {
        let off = offset_of!(Head, fpsr) as u32;
        self.mem(false, &[0x0f, 0xae], 3, CTX, off);
        self.load_context(Type::I32, d, off);
        self.immediate(false, 4, d, 0x3f)
    }
    fn sse(&mut self, prefix: u8, opcode: u16, d: Reg, s: Reg) {
        if prefix != 0 {
            self.code.push(prefix)
        }
        self.code.push(0x0f);
        if opcode > 255 {
            self.code.push((opcode >> 8) as u8)
        }
        self.emit(&[opcode as u8, 0xc0 | d << 3 | s])
    }
    fn mask(&mut self, mask: [u8; 16]) {
        let label = match self.masks.iter().find(|(_, bytes)| *bytes == mask) {
            Some(&(label, _)) => label,
            None => {
                let label = self.label();
                self.masks.push((label, mask));
                label
            }
        };
        // MOVDQU XMM2, [RIP + disp32]. PSHUFB itself needs an aligned source.
        self.emit(&[0xf3, 0x0f, 0x6f, 0x15]);
        self.relative(label);
    }
    // Look up the high and low nibbles of each byte in XMM1 into XMM2 and XMM3.
    fn nibbles(&mut self, table: [u8; 16]) {
        self.sse(0, 0x28, 0, 1);
        self.sse(0x66, 0x71, 2, 0);
        self.code.push(4);
        self.mask([15; 16]);
        self.sse(0x66, 0xdb, 0, 2);
        self.sse(0x66, 0xdb, 1, 2);
        self.mask(table);
        self.sse(0, 0x28, 3, 2);
        self.sse(0x66, 0x3800, 2, 0);
        self.sse(0x66, 0x3800, 3, 1);
    }
    fn reverse_bytes_bits(&mut self) {
        self.nibbles(std::array::from_fn(|n| (n as u8).reverse_bits() >> 4));
        self.sse(0x66, 0x71, 6, 3);
        self.code.push(4);
        self.sse(0x66, 0xeb, 2, 3);
    }
    pub(super) fn reverse_in_bytes(&mut self, wide: bool, d: Reg, s: Reg) {
        self.code.push(0x66);
        self.rr(wide, &[0x0f, 0x6e], 1, s);
        self.reverse_bytes_bits();
        self.code.push(0x66);
        self.rr(wide, &[0x0f, 0x7e], 2, d);
    }
    fn shuffle(&mut self, rows: &[u32], indices: [u8; 16]) {
        let mut dst = 0;
        for (n, &off) in rows.iter().enumerate() {
            let mask = indices.map(|i| {
                let index = i.wrapping_sub(16 * n as u8);
                if index < 16 { index } else { 0x80 }
            });
            if mask == [0x80; 16] {
                continue;
            }
            self.mem(false, &[0x0f, 0x10], dst, CTX, off);
            self.mask(mask);
            self.sse(0x66, 0x3800, dst, 2);
            if dst != 0 {
                self.sse(0x66, 0xeb, 0, dst);
            }
            dst = 1;
        }
        if dst == 0 {
            self.sse(0x66, 0xef, 0, 0);
        }
    }
    fn float_op(&mut self, op: Float, p: Precision, scalar: bool) {
        let prefix = prefix(p, scalar);
        let opcode = match op {
            Float::Add => 0x58,
            Float::Sub => 0x5c,
            Float::Mul => 0x59,
            Float::Div => 0x5e,
            Float::Min => 0x5d,
            Float::Max => 0x5f,
            Float::Sqrt => 0x51,
            Float::Reciprocal => 0x53,
            Float::ReciprocalRoot => 0x52,
            Float::Compare(rel) => {
                self.sse(prefix, 0xc2, 0, 1);
                self.code.push(rel as u8);
                return;
            }
            Float::Round(mode, inexact) => {
                self.sse(
                    0x66,
                    0x3a08 + u16::from(scalar) * 2 + u16::from(p == Precision::Double),
                    0,
                    1,
                );
                self.code
                    .push(mode.map_or(4, rounding) | u8::from(!inexact) << 3);
                return;
            }
        };
        if matches!(op, Float::Add | Float::Sub | Float::Mul | Float::Div) && !first_nan() {
            // Preserve the first NaN on hosts that prefer a larger payload.
            // Compare both inputs before masking so a signalling second NaN
            // still raises invalid.
            for (dst, src) in [(3, 1), (2, 0)] {
                self.sse(0, 0x28, dst, src);
                self.sse(prefix, 0xc2, dst, src);
                self.code.push(3);
            }
            self.sse(0x66, 0xdf, 2, 1);
            self.sse(prefix, opcode, 0, 2);
        } else {
            self.sse(prefix, opcode, 0, 1);
        }
    }
    // Bias the upper half of the unsigned range into signed range. Clamp
    // first so even a huge overflow cannot raise inexact on subtraction.
    // XMM3 holds the biased values and XMM1 the upper-half mask.
    fn unsigned_input(&mut self, p: Precision, wide: bool) {
        let pre = prefix(p, false);
        let splat = |v: f64| match p {
            Precision::Single => std::array::from_fn(|i| (v as f32).to_le_bytes()[i % 4]),
            Precision::Double => std::array::from_fn(|i| v.to_le_bytes()[i % 8]),
        };
        let half = if wide {
            -(i64::MIN as f64)
        } else {
            -(i32::MIN as f64)
        };
        // Values <= -1 and NaNs become NaN, yielding the indefinite
        // integer and invalid. Values in (-1, 0) truncate to zero.
        self.mask(splat(-1.0));
        self.sse(pre, 0xc2, 2, 1);
        self.code.push(5);
        self.sse(0x66, 0xeb, 1, 2);
        self.mask(splat(half * 2.0));
        self.sse(pre, 0x5d, 2, 1);
        self.sse(0, 0x28, 3, 2);
        self.mask(splat(half));
        self.sse(0, 0x28, 1, 2);
        self.sse(pre, 0xc2, 1, 3);
        self.code.push(2);
        self.sse(0x66, 0xdb, 2, 1);
        self.sse(pre, 0x5c, 3, 2);
    }

    fn convert(&mut self, op: Convert) {
        use Precision::*;
        let (pre, code) = match op {
            Convert::Saturate { unsigned: true, .. } => {
                self.unsigned_input(Single, false);
                self.sse(0xf3, 0x5b, 0, 3);
                // Only the indefinite result is negative. MAX picks zero
                // or UINT_MAX for it, then restore the bias on valid lanes.
                self.sse(0x66, 0x383d, 0, 1);
                self.sse(0x66, 0x72, 6, 1);
                self.code.push(31);
                self.sse(0x66, 0xeb, 0, 1);
                return;
            }
            Convert::Saturate {
                unsigned: false, ..
            } => {
                // CVTTPS2DQ returns INT_MIN on invalid input. Complement
                // positive overflows to INT_MAX, then clear NaN lanes.
                self.sse(0xf3, 0x5b, 0, 1);
                self.mask(std::array::from_fn(|i| 0x4f00_0000u32.to_le_bytes()[i % 4]));
                self.sse(0, 0xc2, 2, 1);
                self.code.push(2);
                self.sse(0x66, 0xef, 0, 2);
                self.sse(0, 0xc2, 1, 1);
                self.code.push(7);
                self.sse(0x66, 0xdb, 0, 1);
                return;
            }
            Convert::Widen(s) => (prefix(Single, s), 0x5a),
            Convert::Narrow(s) => (prefix(Double, s), 0x5a),
            Convert::FromInt(Single) => (0, 0x5b),
            Convert::FromInt(Double) => (0xf3, 0xe6),
            Convert::ToInt(Single, t) => (if t { 0xf3 } else { 0x66 }, 0x5b),
            Convert::ToInt(Double, t) => (if t { 0x66 } else { 0xf2 }, 0xe6),
        };
        self.sse(pre, code, 0, 1);
    }
    fn lane_shift(&mut self, l: Lanes, signed: bool) {
        // A signed count selects direction. MOVD clears the other count bits.
        self.emit(&[0x66, 0x0f, 0x7e, 0xc8, 0x0f, 0xbe, 0xc0, 0x85, 0xc0]);
        let right = self.branch_if(Condition::Slt);
        self.emit(&[0x66, 0x0f, 0x6e, 0xc8]);
        self.sse(0x66, 0xf0 + l as u16, 0, 1);
        let done = self.always();
        self.bind(right);
        self.emit(&[0xf7, 0xd8, 0x66, 0x0f, 0x6e, 0xc8]);
        self.sse(0x66, if signed { 0xe0 } else { 0xd0 } + l as u16, 0, 1);
        self.bind(done)
    }
    fn abs(&mut self, lane: usize, src: Reg) {
        if lane == Lanes::D as usize {
            self.sse(0x66, 0xef, 2, 2);
            self.sse(0x66, 0x3837, 2, src);
            if src != 0 {
                self.sse(0, 0x28, 0, src);
            }
            self.sse(0x66, 0xef, 0, 2);
            self.sse(0x66, 0xfb, 0, 2);
        } else {
            self.sse(0x66, 0x381c + lane as u16, 0, src)
        }
    }

    fn saturation(&mut self, mask: Reg) {
        self.sse(0x66, 0x3817, mask, mask);
        let exact = self.branch_if(Condition::Eq);
        self.store_context(
            Type::I32,
            Operand::Imm(u64::from(crate::SATURATED)),
            SOFTWARE_FLAGS,
        );
        self.bind(exact);
    }

    fn saturating_sum(&mut self, lanes: Lanes, signed: bool, sub: bool) {
        let add = [0xfc, 0xfd, 0xfe, 0xd4][lanes as usize];
        self.sse(0, 0x28, 3, 0);
        self.sse(0x66, if sub { 0xf8 + lanes as u16 } else { add }, 3, 1);
        if matches!(lanes, Lanes::B | Lanes::H) {
            let base = if sub { 0xd8 } else { 0xdc };
            self.sse(0x66, base + lanes as u16 + 16 * u16::from(signed), 0, 1);
            self.sse(0x66, 0xef, 3, 0);
            self.saturation(3);
            return;
        }
        let gt = if lanes == Lanes::D { 0x3837 } else { 0x66 };
        self.sign_bits(lanes);
        if signed {
            // Overflow changes the first sign when the operand signs agree
            // for addition or differ for subtraction.
            self.sse(0x66, 0xef, 1, 0);
            self.sse(0x66, 0xef, 0, 3);
            self.sse(0x66, if sub { 0xdb } else { 0xdf }, 1, 0);
            self.sse(0x66, 0xef, 0, 0);
            self.sse(0x66, gt, 0, 1);
            self.saturation(0);
            self.sse(0x66, 0xef, 1, 1);
            self.sse(0x66, gt, 1, 3);
            self.sse(0x66, 0xef, 1, 2);
            self.sse(0x66, 0x3810, 3, 1);
            self.sse(0, 0x28, 0, 3);
        } else {
            // A borrow means b > a. A carry means a > the wrapped sum.
            if !sub {
                self.sse(0, 0x28, 1, 3);
            }
            self.sse(0x66, 0xef, 0, 2);
            self.sse(0x66, 0xef, 1, 2);
            if sub {
                self.sse(0x66, gt, 1, 0);
                self.sse(0, 0x28, 0, 1);
            } else {
                self.sse(0x66, gt, 0, 1);
            }
            self.saturation(0);
            self.sse(0x66, if sub { 0xdf } else { 0xeb }, 0, 3);
        }
    }

    fn keep_low_lane(&mut self, lanes: Lanes) {
        self.mask(std::array::from_fn(|k| {
            if k < 1 << lanes as u8 { 255 } else { 0 }
        }));
        self.sse(0x66, 0xdb, 0, 2);
    }

    fn sign_bits(&mut self, lanes: Lanes) {
        let size = 1 << lanes as usize;
        self.mask(std::array::from_fn(|n| {
            if (n + 1) % size == 0 { 0x80 } else { 0 }
        }));
    }

    fn shift_by(&mut self, lanes: Lanes, reg: Reg, direction: u8, count: u8) {
        self.sse(0x66, 0x70 + (lanes as u16).max(1), direction, reg);
        self.code.push(count);
    }

    fn shift_right(&mut self, l: Lanes, n: u8, signed: bool, round: bool) {
        if round {
            // Add the last discarded bit after shifting so a carry cannot wrap.
            self.sse(0, 0x28, 3, 0);
            self.shift_by(l, 3, 2, n - 1);
            self.mask(std::array::from_fn(|k| {
                u8::from(k % (1 << l as usize) == 0)
            }));
            self.sse(0x66, 0xdb, 3, 2);
        }
        match (l, signed) {
            (Lanes::B, true) => {
                self.sse(0, 0x28, 1, 0);
                self.sse(0x66, 0x60, 0, 0);
                self.sse(0x66, 0x68, 1, 1);
                for reg in [0, 1] {
                    self.shift_by(Lanes::H, reg, 4, n + 8);
                }
                self.sse(0x66, 0x63, 0, 1);
            }
            (Lanes::D, true) => {
                self.sse(0x66, 0xef, 1, 1);
                self.sse(0x66, 0x3837, 1, 0);
                self.shift_by(l, 0, 2, n);
                self.shift_by(l, 1, 6, 64 - n);
                self.sse(0x66, 0xeb, 0, 1);
            }
            _ => {
                self.shift_by(l, 0, if signed { 4 } else { 2 }, n);
                if l == Lanes::B {
                    self.mask([(0xffu16 >> n) as u8; 16]);
                    self.sse(0x66, 0xdb, 0, 2);
                }
            }
        }
        if round {
            self.sse(0x66, [0xfc, 0xfd, 0xfe, 0xd4][l as usize], 0, 3);
        }
    }

    fn narrow(&mut self, op: Narrowing, lanes: Lanes, round: bool) {
        let bytes = 1 << lanes as usize;
        let add = [0xfd, 0xfe, 0xd4][lanes as usize];
        let shift = match op {
            Narrowing::Add | Narrowing::Sub => {
                let opcode = if matches!(op, Narrowing::Add) {
                    add
                } else {
                    0xf9 + lanes as u16
                };
                self.sse(0x66, opcode, 0, 1);
                bytes as u8 * 8
            }
            Narrowing::Shift(n) => n,
            Narrowing::Saturate(..) => unreachable!(),
        };
        if round {
            let mut bias = [0; 16];
            for lane in bias.chunks_exact_mut(2 * bytes) {
                lane[usize::from(shift - 1) / 8] = 1 << ((shift - 1) % 8);
            }
            self.mask(bias);
            self.sse(0x66, add, 0, 2);
        }
        let byte = usize::from(shift) / 8;
        if shift % 8 != 0 {
            self.sse(0x66, 0x71 + lanes as u16, 2, 0);
            self.code.push(shift % 8);
        }
        self.mask(std::array::from_fn(|n| {
            if n < 8 {
                (2 * n - n % bytes + byte) as u8
            } else {
                0x80
            }
        }));
        self.sse(0x66, 0x3800, 0, 2);
    }

    fn double_mul_high(&mut self, lanes: Lanes, round: bool) {
        if lanes == Lanes::H {
            if round {
                self.sse(0x66, 0x380b, 0, 1);
            } else {
                self.sse(0, 0x28, 2, 0);
                self.sse(0x66, 0xe5, 0, 1);
                self.sse(0x66, 0xd5, 2, 1);
                self.shift_by(lanes, 0, 6, 1);
                self.shift_by(lanes, 2, 2, 15);
                self.sse(0x66, 0xeb, 0, 2);
            }
        } else {
            for reg in [0, 1] {
                self.sse(0, 0x28, reg + 3, reg);
                self.shift_by(Lanes::D, reg + 3, 2, 32);
            }
            if round {
                self.mask(std::array::from_fn(|n| if n % 8 == 3 { 0x40 } else { 0 }));
            }
            for reg in [0, 3] {
                self.sse(0x66, 0x3828, reg, reg + 1);
                if round {
                    self.sse(0x66, 0xd4, reg, 2);
                }
                self.shift_by(Lanes::D, reg, 2, 31);
                self.sse(0x66, 0x70, reg, reg);
                self.code.push(0x88);
            }
            self.sse(0x66, 0x62, 0, 3);
        }
        self.clamp_min(lanes);
    }

    // Only abs(MIN) and MIN * MIN wrap to MIN. Flip it to MAX and remember QC.
    fn clamp_min(&mut self, lanes: Lanes) {
        self.sign_bits(lanes);
        let equal = if lanes == Lanes::D {
            0x3829
        } else {
            0x74 + lanes as u16
        };
        self.sse(0x66, equal, 2, 0);
        self.sse(0x66, 0xef, 0, 2);
        self.saturation(2);
    }

    fn saturate(&mut self, l: Lanes, sat: Saturation) {
        // Extend the packed result back and compare to the unclamped input.
        self.sse(0, 0x28, 3, 0);
        let signed = sat == Saturation::Signed;
        if l == Lanes::S {
            // There is no packed 64-to-32 saturation. Clamp before the shuffle.
            self.sse(0, 0x28, 1, 0);
            if sat == Saturation::Unsigned {
                self.shift_by(Lanes::D, 0, 2, 32);
                self.sse(0x66, 0xef, 2, 2);
                self.sse(0x66, 0x3837, 0, 2);
                self.sse(0x66, 0xeb, 1, 0);
            } else {
                let min = if signed { i64::from(i32::MIN) } else { 0 };
                let max = min + i64::from(u32::MAX);
                self.mask(std::array::from_fn(|n| max.to_le_bytes()[n % 8]));
                self.sse(0x66, 0x3837, 0, 2);
                self.sse(0x66, 0x3810, 1, 2);
                self.mask(std::array::from_fn(|n| min.to_le_bytes()[n % 8]));
                self.sse(0, 0x28, 0, 2);
                self.sse(0x66, 0x3837, 0, 1);
                self.sse(0x66, 0x3810, 1, 2);
            }
            self.mask([
                0, 1, 2, 3, 8, 9, 10, 11, 128, 128, 128, 128, 128, 128, 128, 128,
            ]);
            self.sse(0x66, 0x3800, 1, 2);
            self.sse(0, 0x28, 0, 1);
        } else {
            if sat == Saturation::Unsigned {
                let bytes = 1 << l as usize;
                self.mask(std::array::from_fn(
                    |n| if n & bytes == 0 { 255 } else { 0 },
                ));
                self.sse(0x66, 0x383a + l as u16, 0, 2);
            }
            self.sse(0x66, 0xef, 1, 1);
            let pack = match (l, signed) {
                (Lanes::B, true) => 0x63,
                (Lanes::B, false) => 0x67,
                (_, true) => 0x6b,
                (_, false) => 0x382b,
            };
            self.sse(0x66, pack, 0, 1);
        }
        let extend = [0x3820, 0x3823, 0x3825][l as usize] + 16 * u16::from(!signed);
        self.sse(0x66, extend, 1, 0);
        self.sse(0x66, 0xef, 1, 3);
        self.saturation(1);
    }

    fn pair_sum(&mut self, lanes: Lanes, signed: bool) {
        match lanes {
            Lanes::B => {
                self.mask([1; 16]);
                if signed {
                    self.sse(0x66, 0x3804, 2, 0);
                    self.sse(0, 0x28, 0, 2);
                } else {
                    self.sse(0x66, 0x3804, 0, 2);
                }
            }
            Lanes::H if signed => {
                self.mask(std::array::from_fn(|n| u8::from(n % 2 == 0)));
                self.sse(0x66, 0xf5, 0, 2);
            }
            Lanes::H | Lanes::S => {
                let wide = if lanes == Lanes::H {
                    Lanes::S
                } else {
                    Lanes::D
                };
                let bits = 8 << lanes as u8;
                self.sse(0, 0x28, 1, 0);
                self.shift_by(wide, 1, 2, bits);
                if signed {
                    for r in [0, 1] {
                        self.sse(0x66, 0x70, r, r);
                        self.code.push(0x88);
                        self.sse(0x66, 0x3825, r, r);
                    }
                } else {
                    self.shift_by(wide, 0, 6, bits);
                    self.shift_by(wide, 0, 2, bits);
                }
                self.sse(0x66, if lanes == Lanes::H { 0xfe } else { 0xd4 }, 0, 1);
            }
            Lanes::D => unreachable!(),
        }
    }

    fn store_accumulated(&mut self, dst: u32, lane: usize, accumulate: Accumulate) {
        let result = if accumulate == Accumulate::None {
            0
        } else {
            let opcode = if accumulate == Accumulate::Add {
                [0xfc, 0xfd, 0xfe, 0xd4][lane]
            } else {
                0xf8 + lane as u16
            };
            self.mem(false, &[0x0f, 0x10], 1, CTX, dst);
            self.sse(0x66, opcode, 1, 0);
            1
        };
        self.mem(false, &[0x0f, 0x11], result, CTX, dst);
    }

    // Form each polynomial from its high bit down. Doubling each lane
    // shifts it without carrying into its neighbor.
    fn polynomial(&mut self, wide: bool) {
        let lane = u16::from(wide);
        if wide {
            self.shift_by(Lanes::H, 1, 6, 8);
        }
        for bit in (0..8).rev() {
            let mask = if bit == 7 { 2 } else { 3 };
            self.sse(0x66, 0xef, mask, mask);
            self.sse(0x66, 0x64 + lane, mask, 1);
            self.sse(0x66, 0xdb, mask, 0);
            if bit != 7 {
                self.sse(0x66, 0xfc + lane, 2, 2);
                self.sse(0x66, 0xef, 2, 3);
            }
            if bit != 0 {
                self.sse(0x66, 0xfc + lane, 1, 1);
            }
        }
        self.sse(0, 0x28, 0, 2);
    }

    fn sha(&mut self, op: crate::ir::CryptoOp, dst: u32) {
        use crate::ir::CryptoOp::*;
        self.mem(false, &[0x0f, 0x10], 3, CTX, dst);
        match op {
            Sha1C | Sha1P | Sha1M | Sha1Su0 | Sha1Su1 => {
                // SHA-1's first word occupies the high lane on this host.
                let reverse = |asm: &mut Self, r| {
                    asm.sse(0x66, 0x70, r, r);
                    asm.code.push(0x1b);
                };
                reverse(self, 3);
                if matches!(op, Sha1Su0 | Sha1Su1) {
                    reverse(self, 0);
                    if op == Sha1Su0 {
                        self.sse(0, 0x38c9, 3, 0);
                        reverse(self, 1);
                        self.sse(0x66, 0xef, 3, 1);
                    } else {
                        self.sse(0, 0x38ca, 3, 0);
                    }
                } else {
                    // SHA1RNDS4 adds K internally and expects E in W0.
                    let (round, k): (_, u32) = match op {
                        Sha1C => (0, 0x5a82_7999),
                        Sha1P => (1, 0x6ed9_eba1),
                        _ => (2, 0x8f1b_bcdc),
                    };
                    self.mask(std::array::from_fn(|n| k.to_le_bytes()[n % 4]));
                    self.sse(0x66, 0xfa, 1, 2);
                    reverse(self, 1);
                    self.sse(0x66, 0x73, 7, 0);
                    self.code.push(12);
                    self.sse(0x66, 0xfe, 1, 0);
                    self.sse(0, 0x3acc, 3, 1);
                    self.code.push(round);
                }
                reverse(self, 3);
            }
            Sha256Su0 => self.sse(0, 0x38cc, 3, 0),
            Sha256Su1 => {
                self.sse(0, 0x28, 2, 1);
                self.sse(0x66, 0x3a0f, 2, 0);
                self.code.push(4);
                self.sse(0x66, 0xfe, 3, 2);
                self.sse(0, 0x38cd, 3, 1);
            }
            Sha256H | Sha256H2 => {
                // SHA256RNDS2 alternates ABEF and CDGH with WK in XMM0.
                let (x, y) = if op == Sha256H { (3, 0) } else { (0, 3) };
                for (r, lanes) in [(4, 0xbb), (5, 0x11)] {
                    self.sse(0, 0x28, r, y);
                    self.sse(0, 0xc6, r, x);
                    self.code.push(lanes);
                }
                self.sse(0, 0x28, 0, 1);
                self.sse(0, 0x38cb, 4, 5);
                self.sse(0x66, 0x73, 3, 0);
                self.code.push(8);
                self.sse(0, 0x38cb, 5, 4);
                self.sse(0, 0xc6, 5, 4);
                self.code.push(if op == Sha256H { 0xbb } else { 0x11 });
                self.mem(false, &[0x0f, 0x11], 5, CTX, dst);
                return;
            }
            _ => unreachable!(),
        }
        self.mem(false, &[0x0f, 0x11], 3, CTX, dst);
    }

    pub fn vector(&mut self, op: Vector, dst: u32, a: u32, b: u32) {
        use Vector::*;
        if let RoundMulAcc {
            lanes,
            size,
            subtract,
        } = op
        {
            let (wide, extend, mul, add) = match lanes {
                Lanes::H => (Lanes::S, 0x23, 0x3840, 0xfe),
                Lanes::S => (Lanes::D, 0x25, 0x3828, 0xd4),
                _ => unreachable!(),
            };
            let shift = (8 << lanes as u8) - 1;
            // MIN * MIN can cancel a negative accumulator. Keep both
            // terms wide until the single rounding and saturation.
            for high in (0..=u32::from(size == VectorSize::Full)).rev() {
                for (reg, src) in [(0, dst), (1, a), (2, b)] {
                    self.code.push(0x66);
                    self.mem(false, &[0x0f, 0x38, extend], reg, CTX, src + 8 * high);
                }
                self.shift_by(wide, 0, 6, shift);
                self.sse(0x66, mul, 1, 2);
                self.sse(0x66, if subtract { 0xf8 + wide as u16 } else { add }, 0, 1);
                if size == VectorSize::Scalar {
                    self.keep_low_lane(wide);
                }
                // The scaled accumulator leaves room for the rounding bit.
                let bias = (1u64 << (shift - 1)).to_le_bytes();
                self.mask(std::array::from_fn(|k| bias[k % (1 << wide as u8)]));
                self.sse(0x66, add, 0, 2);
                self.shift_right(wide, shift, true, false);
                self.saturate(lanes, Saturation::Signed);
                if high != 0 {
                    self.sse(0, 0x28, 4, 0);
                }
            }
            if size == VectorSize::Full {
                self.sse(0x66, 0x6c, 0, 4);
            }
            return self.mem(false, &[0x0f, 0x11], 0, CTX, dst);
        }
        if let Widen {
            op,
            lanes,
            signed,
            high,
        } = op
        {
            // PMOVSX/ZX reads exactly eight bytes. PMUL(U)DQ takes the
            // low word of each widened doubleword.
            let (extend, mul) = match lanes {
                Lanes::B => (0x20, 0xd5),
                Lanes::H => (0x23, 0x3840),
                Lanes::S => (0x25, if signed { 0x3828 } else { 0xf4 }),
                Lanes::D => unreachable!(),
            };
            for (reg, src) in [(0, a), (1, b)] {
                if reg == 0 && matches!(op, Widening::AddWide | Widening::SubWide) {
                    self.mem(false, &[0x0f, 0x10], 0, CTX, a);
                    continue;
                }
                self.code.push(0x66);
                self.mem(
                    false,
                    &[
                        0x0f,
                        0x38,
                        extend + 16 * u8::from(!signed || op == Widening::Polynomial),
                    ],
                    reg,
                    CTX,
                    src + 8 * u32::from(high),
                );
            }
            let mut accumulate = Accumulate::None;
            match op {
                Widening::Polynomial => self.polynomial(true),
                Widening::Mul(kind) => {
                    self.sse(0x66, mul, 0, 1);
                    accumulate = kind;
                }
                Widening::DoubleMul { accumulate, scalar } => {
                    let wide = if lanes == Lanes::H {
                        Lanes::S
                    } else {
                        Lanes::D
                    };
                    self.sse(0x66, mul, 0, 1);
                    self.shift_by(wide, 0, 6, 1);
                    if scalar {
                        self.keep_low_lane(wide);
                    }
                    self.clamp_min(wide);
                    if accumulate != Accumulate::None {
                        self.sse(0, 0x28, 1, 0);
                        self.mem(false, &[0x0f, 0x10], 0, CTX, dst);
                        if scalar {
                            self.keep_low_lane(wide);
                        }
                        self.saturating_sum(wide, true, accumulate == Accumulate::Sub);
                    }
                }
                Widening::Add | Widening::AddWide => {
                    self.sse(0x66, [0xfd, 0xfe, 0xd4][lanes as usize], 0, 1);
                }
                Widening::Sub | Widening::SubWide => self.sse(0x66, 0xf9 + lanes as u16, 0, 1),
                Widening::AbsDiff | Widening::AccumulateDiff => {
                    self.sse(0x66, 0xf9 + lanes as u16, 0, 1);
                    self.abs(lanes as usize + 1, 0);
                    if op == Widening::AccumulateDiff {
                        accumulate = Accumulate::Add;
                    }
                }
            }
            return self.store_accumulated(dst, lanes as usize + 1, accumulate);
        }
        if let ShiftEach {
            lanes,
            size,
            signed,
            round,
            saturate,
        } = op
            && (signed
                || round
                || saturate
                || matches!(lanes, Lanes::B | Lanes::H)
                || !is_x86_feature_detected!("avx2"))
        {
            let width = 8i64 << lanes as u8;
            let helper = match (round, saturate) {
                (false, false) => shift_each::<false, false>,
                (true, false) => shift_each::<true, false>,
                (false, true) => shift_each::<false, true>,
                (true, true) => shift_each::<true, true>,
            };
            self.call_leaf(helper as *const () as usize as u64, |asm| {
                let ty = if size == VectorSize::Scalar {
                    [Type::I8, Type::I16, Type::I32, Type::I64][lanes as usize]
                } else {
                    Type::I64
                };
                asm.load_context(ty, DI, a);
                asm.load_context(Type::I64, DX, b);
                if size == VectorSize::Full {
                    asm.load_context(Type::I64, SI, a + 8);
                    asm.load_context(Type::I64, CX, b + 8);
                } else {
                    asm.mov_imm(SI, 0);
                    asm.mov_imm(CX, 0);
                }
                asm.mov_imm(R8, if signed { -width } else { width } as u64);
                asm.mem(true, &[0x8d], R9, CTX, SOFTWARE_FLAGS);
            });
            self.store_context(Type::I64, Operand::Reg(AX), dst);
            self.store_context(Type::I64, Operand::Reg(DX), dst + 8);
            return;
        }
        let [first, second] = op.inputs();
        // Inactive lanes must not raise exceptions or set the saturation flag.
        let bytes = match op {
            Convert(crate::ir::Convert::Saturate {
                precision: Precision::Double,
                size,
                unsigned,
            }) => {
                let op = IntConversion::Saturate { unsigned };
                self.float_to_int(Type::I64, CX, b, Precision::Double, op);
                if size == VectorSize::Full {
                    self.float_to_int(Type::I64, DX, b + 8, Precision::Double, op);
                } else {
                    self.mov_imm(DX, 0);
                }
                self.store_context(Type::I64, Operand::Reg(CX), dst);
                self.store_context(Type::I64, Operand::Reg(DX), dst + 8);
                return;
            }
            Convert(crate::ir::Convert::Saturate { size, .. }) => match size {
                VectorSize::Scalar => 4,
                VectorSize::Half => 8,
                VectorSize::Full => 16,
            },
            Saturating { size, lanes, .. } | ShiftEach { size, lanes, .. } => match size {
                VectorSize::Scalar => 1 << lanes as u8,
                VectorSize::Half => 8,
                VectorSize::Full => 16,
            },
            Narrow {
                size: VectorSize::Scalar,
                lanes,
                ..
            } => 2 << lanes as u8,
            _ => 16,
        };
        let mut load = |reg, src| match bytes {
            1 | 2 => {
                self.sse(0x66, 0xef, reg, reg);
                self.code.push(0x66);
                let insert: &[u8] = if bytes == 1 {
                    &[0x0f, 0x3a, 0x20]
                } else {
                    &[0x0f, 0xc4]
                };
                self.mem(false, insert, reg, CTX, src);
                self.code.push(0);
            }
            4 | 8 => {
                self.code.push(if bytes == 4 { 0x66 } else { 0xf3 });
                self.mem(
                    false,
                    &[0x0f, if bytes == 4 { 0x6e } else { 0x7e }],
                    reg,
                    CTX,
                    src,
                );
            }
            _ => self.mem(false, &[0x0f, 0x10], reg, CTX, src),
        };
        if first {
            load(0, a);
        }
        if second && !(a == b && matches!(op, Test(..))) {
            load(1, b);
        }
        let packed = match op {
            And => 0xdb,
            AndNot => 0xdf,
            Or => 0xeb,
            Xor => 0xef,
            Add(l) => [0xfc, 0xfd, 0xfe, 0xd4][l as usize],
            Sub(l) => 0xf8 + l as u16,
            AddSaturate(l, s) => 0xdc + l as u16 + 16 * u16::from(s),
            SubSaturate(l, s) => 0xd8 + l as u16 + 16 * u16::from(s),
            Saturating { op, lanes, .. } => {
                match op {
                    crate::ir::Saturating::Abs => {
                        self.abs(lanes as usize, 1);
                        self.clamp_min(lanes);
                    }
                    crate::ir::Saturating::MixedAdd { signed } => {
                        // Bias the first operand into the second's range.
                        self.sign_bits(lanes);
                        self.sse(0x66, 0xef, 0, 2);
                        self.saturating_sum(lanes, !signed, false);
                        self.sign_bits(lanes);
                        self.sse(0x66, 0xef, 0, 2);
                    }
                    crate::ir::Saturating::DoubleMulHigh { round } => {
                        self.double_mul_high(lanes, round)
                    }
                    crate::ir::Saturating::Add { signed }
                    | crate::ir::Saturating::Sub { signed } => {
                        let sub = matches!(op, crate::ir::Saturating::Sub { .. });
                        self.saturating_sum(lanes, signed, sub);
                    }
                }
                0
            }
            Polynomial => {
                self.polynomial(false);
                0
            }
            Polynomial64 { high } => {
                self.sse(0x66, 0x3a44, 0, 1);
                self.code.push(if high { 0x11 } else { 0 });
                0
            }
            AesRound { inverse } => {
                // AESENCLAST and AESDECLAST add the key after the permutation.
                self.sse(0x66, 0xef, 0, 1);
                self.sse(0x66, 0xef, 1, 1);
                if inverse { 0x38df } else { 0x38dd }
            }
            AesMixColumns { inverse: true } => 0x38db,
            Crypto(op) => return self.sha(op, dst),
            AesMixColumns { inverse: false } => {
                // Cancel AESENC's substitution and row shift with AESDECLAST.
                self.sse(0x66, 0xef, 0, 0);
                self.sse(0x66, 0x38df, 1, 0);
                self.sse(0x66, 0x38dc, 1, 0);
                self.mem(false, &[0x0f, 0x11], 1, CTX, dst);
                return;
            }
            AesKeyed { inverse, last } => 0x38dc + u16::from(last) + 2 * u16::from(inverse),
            MulAdd {
                precision,
                scalar,
                neg_product,
                neg_addend,
            } => {
                let signs = u8::from(neg_product) << 1 | u8::from(neg_addend);
                return self.fused(precision, scalar, signs, [a, b, dst]);
            }
            Mul(Lanes::B, _) => {
                // The low byte of each word product is already correct.
                // Multiply the high bytes separately and interleave.
                self.sse(0, 0x28, 2, 0);
                self.sse(0x66, 0xd5, 0, 1);
                for (direction, reg) in [(2, 1), (2, 2), (6, 0), (2, 0)] {
                    self.shift_by(Lanes::H, reg, direction, 8);
                }
                self.sse(0x66, 0xd5, 2, 1);
                self.shift_by(Lanes::H, 2, 6, 8);
                self.sse(0x66, 0xeb, 0, 2);
                0
            }
            Mul(Lanes::H, _) => 0xd5,
            Mul(_, _) => 0x3840,
            MulHigh(true) => 0xe5,
            MulHigh(false) => 0xe4,
            MulWide(true) => 0x3828,
            MulWide(false) => 0xf4,
            Widen { .. } | RoundMulAcc { .. } => unreachable!(),
            Narrow {
                op,
                lanes,
                size,
                round,
            } => {
                if let Narrowing::Saturate(sat, n) = op {
                    if n != 0 {
                        let wide = [Lanes::H, Lanes::S, Lanes::D][lanes as usize];
                        self.shift_right(wide, n, sat != Saturation::Unsigned, round);
                    }
                    self.saturate(lanes, sat);
                } else {
                    self.narrow(op, lanes, round);
                }
                if size == VectorSize::Full {
                    self.code.push(0x66);
                    return self.mem(false, &[0x0f, 0xd6], 0, CTX, dst + 8);
                }
                0
            }
            PairSum {
                lanes,
                signed,
                accumulate,
            } => {
                self.pair_sum(lanes, signed);
                let kind = if accumulate {
                    Accumulate::Add
                } else {
                    Accumulate::None
                };
                return self.store_accumulated(dst, lanes as usize + 1, kind);
            }
            MulPairs => 0xf5,
            DotBytes(kind) | MatrixBytes(kind) => {
                // PMADDUBSW saturates; widening first keeps all four products exact.
                for (reg, unsigned) in [0, 1].into_iter().zip(kind.unsigned()) {
                    let extend = if unsigned { 0x3830 } else { 0x3820 };
                    self.sse(0x66, extend, reg + 2, reg);
                    self.sse(0x66, 0x73, 3, reg);
                    self.code.push(8);
                    self.sse(0x66, extend, reg, reg);
                }
                if matches!(op, MatrixBytes(_)) {
                    // Cross the low and high halves for the off-diagonal entries.
                    self.sse(0, 0x28, 4, 2);
                    self.sse(0, 0x28, 5, 0);
                    self.sse(0x66, 0xf5, 4, 1);
                    self.sse(0x66, 0xf5, 5, 1);
                    self.sse(0x66, 0xf5, 2, 3);
                    self.sse(0x66, 0xf5, 0, 3);
                    self.sse(0x66, 0x3802, 2, 4);
                    self.sse(0x66, 0x3802, 0, 5);
                } else {
                    self.sse(0x66, 0xf5, 2, 3);
                    self.sse(0x66, 0xf5, 0, 1);
                }
                self.sse(0x66, 0x3802, 2, 0);
                self.sse(0, 0x28, 0, 2);
                return self.store_accumulated(dst, Lanes::S as usize, Accumulate::Add);
            }
            MulPairsBytes => 0x3804,
            MulHighRound => 0x380b,
            SumDifferences => 0xf6,
            Average(Lanes::B) => 0xe0,
            Average(_) => 0xe3,
            Min(l, s) | Max(l, s) => extreme(l, s, matches!(op, Max(..))),
            Equal(l) | Test(l) => {
                let equal = if l == Lanes::D {
                    0x3829
                } else {
                    0x74 + l as u16
                };
                if matches!(op, Test(_)) {
                    if a != b {
                        self.sse(0x66, 0xdb, 0, 1);
                    }
                    self.sse(0x66, 0xef, 1, 1);
                    self.sse(0x66, equal, 0, 1);
                }
                equal
            }
            Greater(l, signed) => {
                if !signed {
                    self.sign_bits(l);
                    self.sse(0x66, 0xef, 0, 2);
                    self.sse(0x66, 0xef, 1, 2);
                }
                if l == Lanes::D {
                    0x3837
                } else {
                    0x64 + l as u16
                }
            }
            ShiftRight(l, n, signed) | RoundRight(l, n, signed) => {
                self.shift_right(l, n, signed, matches!(op, RoundRight(..)));
                0
            }
            ShiftLeft(l, _) | ShiftInsert(l, _) => {
                let (ext, n) = match op {
                    ShiftLeft(_, n) => (6, n),
                    ShiftInsert(_, n) => (if n < 0 { 2 } else { 6 }, n.unsigned_abs()),
                    _ => unreachable!(),
                };
                let insert = matches!(op, ShiftInsert(..));
                self.shift_by(l, Reg::from(insert), ext, n);
                // Byte lanes use a word shift, so mask off any bits that
                // crossed a lane even when there is nothing to insert into.
                if insert || l == Lanes::B {
                    let bits = 8 << l as u8;
                    let all = (1u128 << bits) - 1;
                    let keep = if ext == 6 { all << n & all } else { all >> n };
                    self.mask((keep * (u128::MAX / all)).to_le_bytes());
                    if insert {
                        self.sse(0x66, 0xef, 1, 0);
                        self.sse(0x66, 0xdb, 1, 2);
                        self.sse(0x66, 0xef, 0, 1);
                    } else {
                        self.sse(0x66, 0xdb, 0, 2);
                    }
                }
                0
            }
            Shift(l, s) => {
                self.lane_shift(l, s);
                0
            }
            ShiftEach { lanes: l, .. } => {
                // Negate only the low byte. The count in the opposite
                // direction exceeds the width, which shifts the lane to zero.
                let d = l == Lanes::D;
                self.sse(0x66, 0x76, 2, 2);
                self.sse(0x66, 0x70 + l as u16, 2, 2);
                self.code.push(if d { 56 } else { 24 });
                self.sse(0x66, 0xdb, 1, 2);
                self.sse(0x66, 0xef, 2, 2);
                self.sse(0x66, 0xf8, 2, 1);
                let vex = if d { 0xf9 } else { 0x79 };
                self.emit(&[0xc4, 0xe2, vex, 0x47, 0xc9, 0xc4, 0xe2, vex, 0x45, 0xc2]);
                0xeb
            }
            Pack(Lanes::H, false) => 0x63,
            Pack(Lanes::H, true) => 0x67,
            Pack(_, false) => 0x6b,
            Pack(_, true) => 0x382b,
            Lookup => 0x3800,
            ReverseBits => {
                self.reverse_bytes_bits();
                self.sse(0, 0x28, 0, 2);
                0
            }
            LeadingZeros(lanes) => {
                // A zero nibble contributes the full lane width. Merge
                // neighboring groups with min(high, low + group bits).
                self.nibbles(std::array::from_fn(|n| {
                    if n == 0 {
                        8 << lanes as u8
                    } else {
                        (n as u8).leading_zeros() as u8 - 4
                    }
                }));
                self.sse(0, 0x28, 0, 2);
                self.mask([4; 16]);
                self.sse(0x66, 0xfc, 3, 2);
                self.sse(0x66, 0xda, 0, 3);
                for group in 0..lanes as u8 {
                    self.sse(0, 0x28, 1, 0);
                    self.sse(0x66, 0x71 + u16::from(group), 2, 1);
                    self.code.push(8 << group);
                    self.mask([8 << group; 16]);
                    self.sse(0x66, 0xfc, 0, 2);
                    self.sse(0x66, 0xda, 0, 1);
                }
                0
            }
            CountBits => {
                self.nibbles(std::array::from_fn(|n| n.count_ones() as u8));
                self.sse(0, 0x28, 0, 2);
                self.sse(0x66, 0xfc, 0, 3);
                0
            }
            Reduce(op, l, wide) => {
                let mut width = 1 << l as u8;
                self.sse(0, 0x28, 0, 1);
                let fold = match op {
                    Reduction::Sum => 0xfc + l as u16,
                    Reduction::WidenSum(signed) => {
                        self.pair_sum(l, signed);
                        width *= 2;
                        [0xfd, 0xfe, 0xd4][l as usize]
                    }
                    Reduction::Min(signed) => extreme(l, signed, false),
                    Reduction::Max(signed) => extreme(l, signed, true),
                };
                let mut step = if wide { 8 } else { 4 };
                while step >= width {
                    self.sse(0, 0x28, 1, 0);
                    self.sse(0x66, 0x73, 3, 1);
                    self.code.push(step);
                    self.sse(0x66, fold, 0, 1);
                    step /= 2;
                }
                self.mask(std::array::from_fn(|n| {
                    if n < width as usize { 0xff } else { 0 }
                }));
                self.sse(0x66, 0xdb, 0, 2);
                0
            }
            Abs(l) => {
                self.abs(l as usize, 1);
                0
            }
            Sign(l) => 0x3808 + l as u16,
            Negative(l) => {
                self.sse(0x66, 0xef, 0, 0);
                if l == Lanes::D {
                    0x3837
                } else {
                    0x64 + l as u16
                }
            }
            Extend(from, to, signed) => {
                0x3820 + 16 * u16::from(!signed) + [0, 2, 3][from as usize] + to as u16 - 1
            }
            DotProduct(p, mask) => {
                self.sse(0x66, 0x3a40 + u16::from(p == Precision::Double), 0, 1);
                self.code.push(mask);
                0
            }
            Float(op, p, s) => {
                self.float_op(op, p, s);
                0
            }
            Convert(op) => {
                self.convert(op);
                0
            }
        };
        if packed != 0 {
            self.sse(0x66, packed, 0, 1)
        }
        if let Mul(lanes, accumulate) = op {
            return self.store_accumulated(dst, lanes as usize, accumulate);
        }
        if let Some(p) = op.scalar() {
            self.code.push(prefix(p, true))
        }
        self.mem(false, &[0x0f, 0x11], 0, CTX, dst)
    }
    pub fn table(&mut self, dst: u32, rows: &[u32], indices: Indices) {
        let (offset, keep) = match indices {
            Indices::Constant(bytes) => {
                self.shuffle(rows, bytes);
                self.mem(false, &[0x0f, 0x11], 0, CTX, dst);
                return;
            }
            Indices::Field { offset, keep } => (offset, keep),
        };
        self.mem(false, &[0x0f, 0x10], 1, CTX, offset);
        for (n, &row) in rows.iter().enumerate() {
            let target = if n == 0 { 0 } else { 3 };
            self.mem(false, &[0x0f, 0x10], target, CTX, row);
            self.sse(0, 0x28, 4, 1);
            if n != 0 {
                self.mask([16 * n as u8; 16]);
                self.sse(0x66, 0xf8, 4, 2);
            }
            // Saturating addition sets PSHUFB's zero bit exactly outside
            // this row, without changing an in-range index's low nibble.
            self.mask([0x70; 16]);
            self.sse(0x66, 0xdc, 4, 2);
            self.sse(0x66, 0x3800, target, 4);
            if n != 0 {
                self.sse(0x66, 0xeb, 0, target);
            }
        }
        if keep {
            self.mask([128 - 16 * rows.len() as u8; 16]);
            self.sse(0x66, 0xdc, 1, 2);
            self.sse(0x66, 0xef, 2, 2);
            self.sse(0x66, 0x64, 2, 1);
            self.mem(false, &[0x0f, 0x10], 1, CTX, dst);
            self.sse(0x66, 0xdb, 1, 2);
            self.sse(0x66, 0xeb, 0, 1);
        }
        self.mem(false, &[0x0f, 0x11], 0, CTX, dst);
    }
    fn extended_factors(&mut self, p: Precision) {
        // Select the other operand wherever one is zero, respecting DAZ.
        // Recognize either sign of infinity before MUL can raise invalid.
        let (add, equal, bits, frac) = match p {
            Precision::Single => (0xfe, 0x76, 32, 23),
            Precision::Double => (0xd4, 0x3829, 64, 52),
        };
        for i in 0..2 {
            self.sse(0x66, 0xef, 3 + i, 3 + i);
            self.sse(prefix(p, false), 0xc2, 3 + i, i);
            self.code.push(0);
            self.sse(0x66, 0xdb, 3 + i, 1 - i);
        }
        self.sse(0x66, 0xeb, 3, 4);
        self.sse(0x66, add, 3, 3);
        let repeat = u128::MAX / ((1 << bits) - 1);
        let sign = 1u128 << (bits - 1);
        let splat = |v: u128| (v * repeat).to_le_bytes();
        self.mask(splat((sign - (1 << frac)) << 1));
        self.sse(0x66, equal, 3, 2);
        self.sse(0x66, 0x3817, 3, 3);
        let ordinary = self.branch_if(Condition::Eq);
        // Keep both signs and replace the magnitudes with 2 and 1.
        self.mask(splat(sign - 1));
        self.sse(0x66, 0xdb, 3, 2);
        for i in 0..2 {
            self.mask(splat((sign >> 1) - (u128::from(i) << frac)));
            self.sse(0x66, 0xef, 2, i);
            self.sse(0x66, 0xdb, 2, 3);
            self.sse(0x66, 0xef, i, 2);
        }
        self.bind(ordinary);
    }

    fn compute(&mut self, op: Arithmetic, p: Precision, form: FloatForm, [dst, a, b]: [u32; 3]) {
        use Arithmetic::*;
        let count = match op {
            Sqrt => 1,
            MulAdd { .. } => 3,
            _ => 2,
        };
        let (scalar, c) = match form {
            FloatForm::Scalar { addend } => (true, addend),
            FloatForm::Packed { .. } => (false, dst),
        };
        let pre = prefix(p, scalar);
        let fields = [a, b, c];
        let soft = count == 3 && !is_x86_feature_detected!("fma");
        if !soft {
            for (reg, off) in fields.into_iter().take(count).enumerate() {
                // Duplicate both active singles instead of evaluating unused
                // lanes, where even 0/0 would raise an unwanted exception.
                let (prefix, load) = match form {
                    FloatForm::Scalar { .. } => (pre, 0x10),
                    FloatForm::Packed { wide: false, .. } => (0xf2, 0x12),
                    FloatForm::Packed { wide: true, .. } => (0, 0x10),
                };
                if prefix != 0 {
                    self.code.push(prefix);
                }
                self.mem(false, &[0x0f, load], reg as Reg, CTX, off);
            }
        }
        match op {
            Add => self.sse(pre, 0x58, 0, 1),
            Sub => self.sse(pre, 0x5c, 0, 1),
            Mul | MulExtended => {
                if matches!(op, MulExtended) {
                    self.extended_factors(p);
                }
                self.sse(pre, 0x59, 0, 1);
            }
            Div => self.sse(pre, 0x5e, 0, 1),
            Sqrt => self.sse(pre, 0x51, 0, 0),
            MulAdd {
                neg_product,
                neg_addend,
            } => {
                let signs = u8::from(neg_product) << 1 | u8::from(neg_addend);
                if soft {
                    self.soft_mul_add(p, signs, fields, form);
                } else {
                    let w = u8::from(p == Precision::Double) << 7;
                    self.emit(&[
                        0xc4,
                        0xe2,
                        w | 0x71,
                        0xa8 + u8::from(scalar) + 2 * signs,
                        0xc2,
                    ]);
                }
            }
        }
    }

    // Tininess before rounding can differ from MXCSR only where the result
    // rounds up to the least normal. Retry toward zero there, keeping just
    // the extra underflow bit and the original rounded result.
    fn tiny_before_rounding(
        &mut self,
        op: Arithmetic,
        p: Precision,
        form: FloatForm,
        fields: [u32; 3],
    ) {
        let (shift, equal, bits) = match p {
            Precision::Single => (0xfe, 0x76, 32),
            Precision::Double => (0xd4, 0x3829, 64),
        };
        let min = if bits == 32 { 1u128 << 24 } else { 1 << 53 };
        self.mask((min * (u128::MAX / ((1 << bits) - 1))).to_le_bytes());
        self.sse(0, 0x28, 1, 0);
        self.sse(0x66, shift, 1, 1);
        self.sse(0x66, equal, 1, 2);
        self.sse(0x66, 0x3817, 1, 1);
        let done = self.branch_if(Condition::Eq);
        self.mem(false, &[0x0f, 0xae], 3, SP, 0);
        self.mem(false, &[0x8b], AX, SP, 0);
        self.immediate(false, 1, AX, 3 << 13);
        let status = offset_of!(Head, fpsr) as u32;
        self.store_context(Type::I32, Operand::Reg(AX), status);
        self.mem(false, &[0x0f, 0xae], 2, CTX, status);
        self.immediate(true, 5, SP, 16);
        self.mem(false, &[0x0f, 0x11], 0, SP, 0);
        self.compute(op, p, form, fields);
        self.raised(AX);
        self.immediate(false, 4, AX, 1 << 4);
        self.mem(false, &[0x0f, 0x10], 0, SP, 0);
        self.immediate(true, 0, SP, 16);
        self.mem(false, &[0x09], AX, SP, 0);
        self.mem(false, &[0x0f, 0xae], 2, SP, 0);
        self.bind(done);
    }

    pub fn arithmetic(
        &mut self,
        op: Arithmetic,
        p: Precision,
        form: FloatForm,
        fields: [u32; 3],
        exact_flush: bool,
    ) -> Option<Label> {
        let [dst, a, b] = fields;
        // The entry's call-alignment slot preserves sticky flags while
        // computing the contribution of each flushed lane.
        if exact_flush {
            self.mem(false, &[0x0f, 0xae], 3, SP, 0);
        }
        self.compute(op, p, form, fields);
        if exact_flush {
            const UF: u32 = 1 << 4;
            const IX: u32 = 1 << 5;
            self.raised(AX);
            self.immediate(false, 4, AX, UF | IX);
            self.immediate(false, 7, AX, UF | IX);
            let done = self.branch_if(Condition::Ne);
            self.mem(false, &[0x8b], AX, SP, 0);
            self.immediate(false, 4, AX, IX);
            self.jcc(Condition::Ne, done);
            // FTZ also reports inexact for the flushed lane. Only when
            // both flags are present do we need separate lane results.
            let step = if p == Precision::Single { 4 } else { 8 };
            let (bytes, addend) = match form {
                FloatForm::Scalar { addend } => (step, addend),
                FloatForm::Packed { wide, scratch } => {
                    self.mem(false, &[0x0f, 0x11], 0, CTX, scratch);
                    (if wide { 16 } else { 8 }, dst)
                }
            };
            for lane in 0..bytes / step {
                let at = lane * step;
                self.mem(false, &[0x0f, 0xae], 2, CTX, offset_of!(Head, fpcr) as u32);
                self.compute(
                    op,
                    p,
                    FloatForm::Scalar {
                        addend: addend + at,
                    },
                    [dst, a + at, b + at],
                );
                self.raised(AX);
                self.mov(CX, AX);
                self.immediate(false, 4, CX, UF);
                self.shift(false, 4, CX, 1);
                self.rr(false, &[0xf7], 2, CX);
                self.rr(false, &[0x21], CX, AX);
                self.mem(false, &[0x09], AX, SP, 0);
            }
            self.mem(false, &[0x0f, 0xae], 2, SP, 0);
            if let FloatForm::Packed { scratch, .. } = form {
                self.mem(false, &[0x0f, 0x10], 0, CTX, scratch);
            }
            self.bind(done);
        } else if matches!(
            op,
            Arithmetic::Mul | Arithmetic::MulExtended | Arithmetic::Div | Arithmetic::MulAdd { .. }
        ) {
            self.tiny_before_rounding(op, p, form, fields);
        }
        let pre = prefix(p, false);
        // Preserve aliased sources until the guest NaN payload is known.
        let unordered = self.label();
        match form {
            FloatForm::Scalar { .. } => {
                self.sse(prefix(p, false), 0x2e, 0, 0);
                self.emit(&[0x0f, 0x8a]);
                self.relative(unordered);
            }
            FloatForm::Packed { wide, scratch } => {
                if !wide {
                    self.sse(0xf3, 0x7e, 0, 0);
                }
                self.sse(0, 0x28, 1, 0);
                self.sse(pre, 0xc2, 1, 0);
                self.code.push(3);
                self.sse(0x66, 0x3817, 1, 1);
                let ordered = self.label();
                self.jcc(Condition::Eq, ordered);
                self.mem(false, &[0x0f, 0x11], 0, CTX, scratch);
                self.branch(unordered);
                self.bind(ordered);
            }
        }
        self.mem(false, &[0x0f, 0x11], 0, CTX, dst);
        Some(unordered)
    }
    /// Adds XMM0 times XMM1, loaded from the first two `fields`, to the last.
    fn fused(&mut self, p: Precision, scalar: bool, signs: u8, fields: [u32; 3]) {
        let dst = fields[2];
        let pre = prefix(p, scalar);
        let mut result = 0;
        if is_x86_feature_detected!("fma") {
            if pre != 0 {
                self.code.push(pre);
            }
            self.mem(false, &[0x0f, 0x10], 2, CTX, dst);
            // The form that adds to its destination takes NaNs in the
            // guest's order.
            let w = u8::from(p == Precision::Double) << 7;
            let op = 0xb8 + u8::from(scalar) + 2 * signs;
            self.emit(&[0xc4, 0xe2, w | 0x79, op, 0xd1]);
            result = 2;
        } else {
            let form = match scalar {
                true => FloatForm::Scalar { addend: dst },
                false => FloatForm::Packed {
                    wide: true,
                    scratch: dst,
                },
            };
            self.soft_mul_add(p, signs, fields, form);
        }
        if pre != 0 {
            self.code.push(pre);
        }
        self.mem(false, &[0x0f, 0x11], result, CTX, dst);
    }
    pub fn clear(&mut self, offset: u32, count: u32) {
        self.sse(0, 0x57, 0, 0);
        for index in 0..count {
            self.mem(false, &[0x0f, 0x11], 0, CTX, offset + 16 * index);
        }
    }
    fn soft_mul_add(&mut self, p: Precision, signs: u8, fields: [u32; 3], form: FloatForm) {
        let (helper, width) = match p {
            Precision::Single => (fused::single as *const (), 4),
            Precision::Double => (fused::double as *const (), 8),
        };
        let bytes = match form {
            FloatForm::Scalar { .. } => width,
            FloatForm::Packed { wide, .. } => {
                if wide {
                    16
                } else {
                    8
                }
            }
        };
        for lane in 0..bytes / width {
            let offset = width * lane;
            for (reg, at) in fields.into_iter().enumerate() {
                self.code.push(prefix(p, true));
                self.mem(false, &[0x0f, 0x10], reg as Reg, CTX, at + offset);
            }
            self.call_leaf(helper as usize as u64, |asm| asm.mov_imm(DI, signs.into()));
            if let FloatForm::Packed { scratch, .. } = form {
                self.code.push(prefix(p, true));
                self.mem(false, &[0x0f, 0x11], 0, CTX, scratch + offset);
            }
        }
        match form {
            FloatForm::Packed { scratch, .. } => self.mem(false, &[0x0f, 0x10], 0, CTX, scratch),
            // Only the low lane is defined by the return convention.
            FloatForm::Scalar { .. } if p == Precision::Single => {
                self.sse(0x66, 0x3a21, 0, 0);
                self.code.push(0x0e);
            }
            FloatForm::Scalar { .. } => self.sse(0xf3, 0x7e, 0, 0),
        }
    }
    pub fn float_to_int(
        &mut self,
        ty: Type,
        d: Reg,
        off: u32,
        p: Precision,
        conversion: IntConversion,
    ) {
        let wide = ty == Type::I64;
        self.code.push(prefix(p, true));
        if matches!(conversion, IntConversion::Saturate { unsigned: true }) {
            self.mem(false, &[0x0f, 0x10], 1, CTX, off);
            self.unsigned_input(p, wide);
            self.code.push(prefix(p, true));
            self.rr(wide, &[0x0f, 0x2c], d, 3);
            // Only the low input lane was loaded, so MOVMSK gives 0 or 1.
            self.sse(prefix(p, false), 0x50, AX, 1);
            self.rr(wide, &[0xf7], 3, AX);
            self.rr(wide, &[0x85], d, d);
            self.rr(wide, &[0x0f, 0x48], d, AX);
            self.shift(wide, 4, AX, if wide { 63 } else { 31 });
            self.rr(wide, &[0x09], AX, d);
            return;
        }
        self.mem(
            wide,
            &[
                0x0f,
                if conversion == IntConversion::Round {
                    0x2d
                } else {
                    0x2c
                },
            ],
            d,
            CTX,
            off,
        );
        if matches!(conversion, IntConversion::Saturate { .. }) {
            // Subtracting one overflows only for INT_MIN, also the
            // indefinite result. Choose the endpoint by comparing 0 to x.
            self.immediate(wide, 7, d, 1);
            let done = self.label();
            self.emit(&[0x0f, 0x81]);
            self.relative(done);
            self.sse(0, 0x57, 0, 0);
            if p == Precision::Double {
                self.code.push(0x66);
            }
            self.mem(false, &[0x0f, 0x2e], 0, CTX, off);
            self.mov_imm(
                AX,
                if wide {
                    i64::MAX as u64
                } else {
                    i32::MAX as u64
                },
            );
            self.rr(wide, &[0x0f, 0x42], d, AX);
            self.mov_imm(AX, 0);
            self.rr(wide, &[0x0f, 0x44], d, AX);
            self.bind(done);
        }
    }
    pub fn int_to_float(&mut self, off: u32, p: Precision, ty: Type, r: Reg) {
        self.code.push(prefix(p, true));
        self.rr(ty == Type::I64, &[0x0f, 0x2a], 0, r);
        self.code.push(prefix(p, true));
        self.mem(false, &[0x0f, 0x11], 0, CTX, off)
    }
    pub fn float_compare(&mut self, d: Reg, (a, b): (u32, u32), p: Precision, signaling: bool) {
        self.code.push(prefix(p, true));
        self.mem(false, &[0x0f, 0x10], 0, CTX, a);
        if p == Precision::Double {
            self.code.push(0x66)
        }
        self.mem(false, &[0x0f, 0x2e + u8::from(signaling)], 0, CTX, b);
        self.set(Condition::Ult, d);
        self.set(Condition::Eq, AX);
        self.rr(false, &[0x01], AX, AX);
        self.rr(false, &[0x09], AX, d)
    }
}
