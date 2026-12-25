//! The fused multiply-add of a host without FMA, with the NaNs, flags and
//! flushing of one that has it.
use super::vector::{fpcr, set_fpcr};

const INVALID: u32 = 1;
const DENORMAL: u32 = 1 << 1;
const OVERFLOW: u32 = 1 << 3;
const UNDERFLOW: u32 = 1 << 4;
const INEXACT: u32 = 1 << 5;
const DENORMALS_ARE_ZERO: u32 = 1 << 6;
const FLUSH_TO_ZERO: u32 = 1 << 15;

const NEAREST: u32 = 0;
const DOWN: u32 = 1;
const UP: u32 = 2;

pub extern "sysv64" fn single(a: f32, b: f32, c: f32, signs: u32) -> f32 {
    let operands = [a, b, c].map(|value| value.to_bits().into());
    f32::from_bits(raising(operands, signs, 23, 8) as u32)
}

pub extern "sysv64" fn double(a: f64, b: f64, c: f64, signs: u32) -> f64 {
    f64::from_bits(raising([a, b, c].map(f64::to_bits), signs, 52, 11))
}

fn raising(operands: [u64; 3], signs: u32, fraction: u32, exponent: u32) -> u64 {
    let mxcsr = fpcr() as u32;
    let (result, flags) = fused(operands, signs, fraction, exponent, mxcsr);
    set_fpcr((mxcsr | flags).into());
    result
}

/// `a * b + c` in the format of `fraction` and `exponent` bits, with the
/// product negated for bit 1 of `signs` and `c` for bit 0, and the flags it
/// raises.
fn fused(
    [mut a, mut b, mut c]: [u64; 3],
    signs: u32,
    fraction: u32,
    exponent: u32,
    mxcsr: u32,
) -> (u64, u32) {
    let sign = 1 << (fraction + exponent);
    let infinity = ((1 << exponent) - 1) << fraction;
    let quiet = 1 << (fraction - 1);
    let magnitude = |value: u64| value & (sign - 1);
    let mut nans = [a, b, c]
        .into_iter()
        .filter(|&value| magnitude(value) > infinity);
    if let Some(first) = nans.next() {
        let signaling = first & quiet == 0 || nans.any(|value| value & quiet == 0);
        return (first | quiet, if signaling { INVALID } else { 0 });
    }

    a ^= u64::from(signs >> 1 & 1) * sign;
    c ^= u64::from(signs & 1) * sign;
    let mut flags = 0;
    for value in [&mut a, &mut b, &mut c] {
        if magnitude(*value) >> fraction == 0 && magnitude(*value) != 0 {
            if mxcsr & DENORMALS_ARE_ZERO != 0 {
                *value &= sign;
            } else {
                flags = DENORMAL;
            }
        }
    }
    let product = (a ^ b) & sign;
    let addend = c & sign;
    let infinite = [a, b, c].map(|value| magnitude(value) == infinity);
    if infinite[0] || infinite[1] {
        let zero = magnitude(a) == 0 || magnitude(b) == 0;
        return match zero || (infinite[2] && product != addend) {
            true => (sign | infinity | quiet, INVALID),
            false => (product | infinity, flags),
        };
    }
    if infinite[2] {
        return (c, flags);
    }

    // Each is its significand times two to its scale, in units of the least
    // subnormal.
    let unpack = |value: u64| {
        let field = magnitude(value) >> fraction;
        let implicit = u64::from(field != 0) << fraction;
        let significand = magnitude(value) & ((1 << fraction) - 1) | implicit;
        (u128::from(significand), field.max(1) as i32 - 1)
    };
    let unit = 2 - (1 << (exponent - 1)) - fraction as i32;
    let ((x, x_scale), (y, y_scale), (z, z_scale)) = (unpack(a), unpack(b), unpack(c));
    // Room for a carry, and for the bits a shifted operand must keep.
    let aligned = |significand: u128, scale: i32| match significand {
        0 => (i32::MIN / 2, 0),
        _ => {
            let shift = significand.leading_zeros() as i32 - 2;
            (scale - shift, significand << shift)
        }
    };
    let mut high = (aligned(x * y, x_scale + y_scale + unit), product);
    let mut low = (aligned(z, z_scale), addend);
    if low.0 > high.0 {
        (high, low) = (low, high);
    }
    let ((scale, large), result) = high;
    let ((low_scale, small), low_sign) = low;
    let distance = (scale - low_scale) as u32;
    let small = match small.checked_shr(distance) {
        Some(shifted) => shifted | u128::from(shifted << distance != small),
        None => u128::from(small != 0),
    };
    let sum = match result == low_sign {
        true => large + small,
        false => large - small,
    };
    let rounding = mxcsr >> 13 & 3;
    if sum == 0 {
        let zero = match product == addend {
            true => product,
            false => u64::from(rounding == DOWN) * sign,
        };
        return (zero, flags);
    }

    let away = if result != 0 { DOWN } else { UP };
    // The sum without its low `count` bits, and whether they held anything.
    let round = |count: i32| {
        if count <= 0 {
            return ((sum << -count) as u64, false);
        }
        let kept = sum.checked_shr(count as u32).unwrap_or(0);
        let half = 1u128.checked_shl(count as u32 - 1).unwrap_or(u128::MAX);
        let rest = match count {
            128.. => sum,
            _ => sum & (half | (half - 1)),
        };
        let up = match rounding {
            NEAREST => rest > half || (rest == half && kept & 1 != 0),
            mode => mode == away && rest != 0,
        };
        (kept as u64 + u64::from(up), rest != 0)
    };
    let count = 127 - sum.leading_zeros() as i32 - fraction as i32;
    let (mut significand, mut inexact) = round(count);
    let mut field = scale + count + 1;
    if significand >> (fraction + 1) != 0 {
        significand >>= 1;
        field += 1;
    }
    if field < 1 {
        if mxcsr & FLUSH_TO_ZERO != 0 {
            return (result, flags | UNDERFLOW | INEXACT);
        }
        (significand, inexact) = round(-scale);
        if inexact {
            flags |= UNDERFLOW | INEXACT;
        }
        return (result | significand, flags);
    }
    if inexact {
        flags |= INEXACT;
    }
    if field as u64 >= infinity >> fraction {
        let bounded = rounding != NEAREST && rounding != away;
        return (
            result | (infinity - u64::from(bounded)),
            flags | OVERFLOW | INEXACT,
        );
    }
    let bits = ((field as u64) << fraction) + (significand - (1 << fraction));
    (result | bits, flags)
}
