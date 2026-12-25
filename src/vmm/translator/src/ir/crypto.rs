//! The guest's vector instructions must keep working when a saved machine
//! resumes on a host without AES or carryless multiplication.
use super::{Binary, Block, Indices, Type, Value};

const ONES: u64 = u64::from_ne_bytes([1; 8]);

// Multiply by x in each byte, reducing modulo x^8 + x^4 + x^3 + x + 1.
fn double(x: u64) -> u64 {
    ((x & (ONES * 0x7f)) << 1) ^ (((x >> 7) & ONES) * 0x1b)
}

fn product(mut a: u64, mut b: u64) -> u64 {
    let mut out = 0;
    for _ in 0..8 {
        out ^= a & ((b & ONES) * 0xff);
        a = double(a);
        b >>= 1;
    }
    out
}

extern "C" fn substitute<const INVERSE: bool>(_: *mut u8, a: u64, key: u64) -> u64 {
    let rotate = |x: u64, n: u32| {
        let mask = ONES * ((1 << n) - 1);
        ((x << n) & !mask) | ((x >> (8 - n)) & mask)
    };
    let mut x = a ^ key;
    if INVERSE {
        x = rotate(x, 1) ^ rotate(x, 3) ^ rotate(x, 6) ^ (ONES * 5);
    }
    // Invert all eight bytes as x^254 without key-dependent table lookups.
    let mut inverse = x;
    for _ in 0..6 {
        inverse = product(product(inverse, inverse), x);
    }
    let y = product(inverse, inverse);
    if INVERSE {
        y
    } else {
        y ^ rotate(y, 1) ^ rotate(y, 2) ^ rotate(y, 3) ^ rotate(y, 4) ^ (ONES * 0x63)
    }
}

extern "C" fn mix(_: *mut u8, mut x: u64, inverse: u64) -> u64 {
    let rotate = |x: u64| ((x >> 8) & 0x00ff_ffff_00ff_ffff) | ((x & 0x0000_00ff_0000_00ff) << 24);
    if inverse != 0 {
        x ^= double(double(x ^ rotate(rotate(x))));
    }
    let y = rotate(x);
    double(x ^ y) ^ y ^ rotate(y) ^ rotate(rotate(y))
}

extern "C" fn polynomial<const HIGH: bool>(_: *mut u8, a: u64, b: u64) -> u64 {
    let mut out = 0u128;
    for bit in 0..64 {
        out ^= (u128::from(a) << bit) & u128::from(b >> bit & 1).wrapping_neg();
    }
    if HIGH { (out >> 64) as u64 } else { out as u64 }
}

impl Block {
    pub(super) fn polynomial64(&mut self, dst: u32, a: u32, b: u32, high: bool) {
        let offset = u32::from(high) * 8;
        let a = self.get(Type::I64, a + offset);
        let b = self.get(Type::I64, b + offset);
        let lo = self.call(polynomial::<false>, a, b);
        let hi = self.call(polynomial::<true>, a, b);
        self.set(dst, lo);
        self.set(dst + 8, hi);
    }

    pub(super) fn aes_round(&mut self, dst: u32, a: u32, b: u32, inverse: bool) {
        let key = [0, 8].map(|offset| self.get(Type::I64, b + offset));
        self.aes_permute(dst, a, key, inverse);
    }

    fn aes_permute(&mut self, dst: u32, a: u32, key: [Value; 2], inverse: bool) {
        let helper = if inverse {
            substitute::<true>
        } else {
            substitute::<false>
        };
        for (offset, key) in [0, 8].into_iter().zip(key) {
            let x = self.get(Type::I64, a + offset);
            let result = self.call(helper, x, key);
            self.set(dst + offset, result);
        }
        let indices = std::array::from_fn(|i| {
            let column = if inverse { 3 } else { 1 };
            ((i + column * 4 * (i % 4)) % 16) as u8
        });
        self.table(dst, &[dst], Indices::Constant(indices));
    }

    pub(super) fn aes_keyed(&mut self, dst: u32, a: u32, b: u32, inverse: bool, last: bool) {
        let key = [0, 8].map(|offset| self.get(Type::I64, b + offset));
        let zero = self.constant(Type::I64, 0);
        self.aes_permute(dst, a, [zero; 2], inverse);
        if !last {
            self.aes_mix_columns(dst, dst, inverse);
        }
        for (offset, key) in [0, 8].into_iter().zip(key) {
            let state = self.get(Type::I64, dst + offset);
            let keyed = self.binary(Binary::Xor, state, key);
            self.set(dst + offset, keyed);
        }
    }

    pub(super) fn aes_mix_columns(&mut self, dst: u32, src: u32, inverse: bool) {
        let inverse = self.constant(Type::I64, u64::from(inverse));
        for offset in [0, 8] {
            let x = self.get(Type::I64, src + offset);
            let result = self.call(mix, x, inverse);
            self.set(dst + offset, result);
        }
    }
}
