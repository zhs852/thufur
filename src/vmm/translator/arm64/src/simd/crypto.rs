//! Software implementations so a translated guest resumes on hosts without
//! matching crypto instructions.
use super::*;
use thufur_translator::{
    codegen::native_crypto,
    ir::CryptoOp::{self, *},
};

fn decode(i: Insn) -> Option<CryptoOp> {
    Some(match i.0 & 0xffe0_fc00 {
        0x5e00_0000 => Sha1C,
        0x5e00_1000 => Sha1P,
        0x5e00_2000 => Sha1M,
        0x5e00_3000 => Sha1Su0,
        0x5e00_4000 => Sha256H,
        0x5e00_5000 => Sha256H2,
        0x5e00_6000 => Sha256Su1,
        0xce60_8000 => Sha512H,
        0xce60_8400 => Sha512H2,
        0xce60_8800 => Sha512Su1,
        0xce60_c000 => Sm3PartW1,
        0xce60_c400 => Sm3PartW2,
        0xce60_c800 => Sm4EKey,
        _ if i.0 & 0xffe0_c000 == 0xce40_8000 => Sm3Tt {
            tt2: i.bit(11),
            variant_b: i.bit(10),
            lane: i.field(12, 2) as u8,
        },
        _ => match i.0 & 0xffff_fc00 {
            0x5e28_1800 => Sha1Su1,
            0x5e28_2800 => Sha256Su0,
            0xcec0_8000 => Sha512Su0,
            0xcec0_8400 => Sm4E,
            _ => return None,
        },
    })
}

impl Lower<'_> {
    pub(super) fn crypto(&mut self, i: Insn) -> bool {
        let (d, n, m) = (vreg(i.rd()), vreg(i.rn()), vreg(i.rm()));
        if let Some(op) = decode(i) {
            if native_crypto(op) {
                self.block.vector(Vector::Crypto(op), d, n, m);
            } else {
                let word = self.block.constant(Type::I64, u64::from(i.0));
                self.block.call(compute, word, word);
            }
        } else if i.0 & 0xffff_fc00 == 0x5e28_0800 {
            let x = self.block.get(Type::I32, n);
            let x = self.shift(Binary::Ror, x, 2);
            let x = self.block.zext(Type::I64, x);
            self.halves(d, x, false);
        } else if i.0 & 0xffe0_8000 == 0xce40_0000 {
            let x = self.block.get(Type::I32, n + 12);
            let y = self.block.get(Type::I32, m + 12);
            let z = self.block.get(Type::I32, vreg(i.field(10, 5)) + 12);
            let x = self.shift(Binary::Ror, x, 20);
            let sum = self.block.binary(Binary::Add, x, y);
            let sum = self.block.binary(Binary::Add, sum, z);
            let result = self.shift(Binary::Ror, sum, 25);
            let result = self.block.zext(Type::I64, result);
            let high = self.shift(Binary::Shl, result, 32);
            let zero = self.block.constant(Type::I64, 0);
            self.block.set(d, zero);
            self.block.set(d + 8, high);
        } else if i.0 & 0xffc0_8000 == 0xce00_0000 {
            let op = if i.bit(21) {
                Vector::AndNot
            } else {
                Vector::Xor
            };
            self.block.vector(op, SCRATCH, vreg(i.field(10, 5)), m);
            self.block.vector(Vector::Xor, d, n, SCRATCH);
        } else {
            let xar = i.0 & 0xffe0_0000 == 0xce80_0000;
            if !xar && i.0 & 0xffe0_fc00 != 0xce60_8c00 {
                return false;
            }
            for at in [0, 8] {
                let a = self.block.get(Type::I64, n + at);
                let b = self.block.get(Type::I64, m + at);
                let result = if xar {
                    let xor = self.block.binary(Binary::Xor, a, b);
                    self.shift(Binary::Ror, xor, i.field(10, 6))
                } else {
                    let rotated = self.shift(Binary::Ror, b, 63);
                    self.block.binary(Binary::Xor, a, rotated)
                };
                self.block.set(d + at, result);
            }
        }
        true
    }
}

extern "C" fn compute(ptr: *mut u8, word: u64, _: u64) -> u64 {
    // SAFETY: The dispatcher passes this vCPU's exclusive state to helpers.
    let state = unsafe { &mut *ptr.cast::<State>() };
    let i = Insn(word as u32);
    let d = state.v[i.rd() as usize];
    let n = state.v[i.rn() as usize];
    let m = state.v[i.rm() as usize];
    state.v[i.rd() as usize] = round(decode(i).unwrap(), d, n, m);
    0
}

fn round(op: CryptoOp, dst: u128, n: u128, m: u128) -> u128 {
    let words = |v: u128| std::array::from_fn::<_, 4, _>(|i| (v >> (32 * i)) as u32);
    let pair = |x: u64, y: u64| u128::from(x) | (u128::from(y) << 64);
    let [a, b, c, d] = words(dst);
    let [e, f, g, h] = words(n);
    let w = words(m);
    let p1 = |x: u32| x ^ x.rotate_left(15) ^ x.rotate_left(23);
    let result = match op {
        Sm3Tt {
            tt2,
            variant_b,
            lane,
        } => {
            let mix = match (tt2, variant_b) {
                (_, false) => d ^ c ^ b,
                (false, true) => (d & c) | ((d ^ c) & b),
                (true, true) => b ^ (d & (b ^ c)),
            };
            let s = if tt2 { h } else { h ^ d.rotate_left(12) };
            let t = mix
                .wrapping_add(a)
                .wrapping_add(s)
                .wrapping_add(w[lane as usize]);
            if tt2 {
                [
                    b,
                    c.rotate_left(19),
                    d,
                    t ^ t.rotate_left(9) ^ t.rotate_left(17),
                ]
            } else {
                [b, c.rotate_left(9), d, t]
            }
        }
        Sm3PartW1 => {
            let first = p1(a ^ e ^ w[1].rotate_left(15));
            [
                first,
                p1(b ^ f ^ w[2].rotate_left(15)),
                p1(c ^ g ^ w[3].rotate_left(15)),
                p1(d ^ h ^ first.rotate_left(15)),
            ]
        }
        Sm3PartW2 => {
            let t = e ^ w[0].rotate_left(7);
            [
                a ^ t,
                b ^ f ^ w[1].rotate_left(7),
                c ^ g ^ w[2].rotate_left(7),
                d ^ h ^ w[3].rotate_left(7) ^ p1(t.rotate_left(15)),
            ]
        }
        Sm4E | Sm4EKey => {
            let key = op == Sm4EKey;
            let (mut state, keys) = if key {
                (words(n), w)
            } else {
                (words(dst), words(n))
            };
            for k in keys {
                let [a, b, c, d] = state;
                let x =
                    u32::from_le_bytes((b ^ c ^ d ^ k).to_le_bytes().map(|v| SM4_SBOX[v as usize]));
                let y = if key {
                    x ^ x.rotate_left(13) ^ x.rotate_left(23)
                } else {
                    x ^ x.rotate_left(2) ^ x.rotate_left(10) ^ x.rotate_left(18) ^ x.rotate_left(24)
                };
                state = [b, c, d, a ^ y];
            }
            state
        }
        Sha1C | Sha1P | Sha1M => {
            let [mut a, mut b, mut c, mut d, mut e] = [a, b, c, d, e];
            for k in w {
                let f = match op {
                    Sha1C => d ^ (b & (c ^ d)),
                    Sha1P => b ^ c ^ d,
                    _ => (b & c) | ((b ^ c) & d),
                };
                let t = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k);
                [a, b, c, d, e] = [t, a, b.rotate_right(2), c, d];
            }
            [a, b, c, d]
        }
        Sha1Su0 => return dst ^ m ^ ((dst >> 64) | (n << 64)),
        Sha1Su1 => {
            let first = (a ^ f).rotate_left(1);
            [
                first,
                (b ^ g).rotate_left(1),
                (c ^ h).rotate_left(1),
                (d ^ first).rotate_left(1),
            ]
        }
        Sha256H | Sha256H2 => {
            let (mut x, mut y) = if op == Sha256H {
                (words(dst), words(n))
            } else {
                (words(n), words(dst))
            };
            for k in w {
                let [a, b, c, d] = x;
                let [e, f, g, h] = y;
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let t = h
                    .wrapping_add(k)
                    .wrapping_add(s1)
                    .wrapping_add(g ^ (e & (f ^ g)));
                let u = s0.wrapping_add((a & b) | ((a ^ b) & c));
                x = [t.wrapping_add(u), a, b, c];
                y = [d.wrapping_add(t), e, f, g];
            }
            if op == Sha256H { x } else { y }
        }
        Sha256Su0 => {
            let s = |x: u32| x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            [
                a.wrapping_add(s(b)),
                b.wrapping_add(s(c)),
                c.wrapping_add(s(d)),
                d.wrapping_add(s(e)),
            ]
        }
        Sha256Su1 => {
            let step = |x: u32, y: u32, z: u32| {
                x.wrapping_add(y)
                    .wrapping_add(z.rotate_right(17) ^ z.rotate_right(19) ^ (z >> 10))
            };
            let lo = step(a, f, w[2]);
            let hi = step(b, g, w[3]);
            [lo, hi, step(c, h, lo), step(d, w[0], hi)]
        }
        _ => {
            let (a, b) = (dst as u64, (dst >> 64) as u64);
            let (e, f) = (n as u64, (n >> 64) as u64);
            let (x, y) = (m as u64, (m >> 64) as u64);
            return match op {
                Sha512H => {
                    let step = |x: u64, y: u64, z: u64| {
                        (x.rotate_right(14) ^ x.rotate_right(18) ^ x.rotate_right(41))
                            .wrapping_add(z ^ (x & (y ^ z)))
                    };
                    let hi = b.wrapping_add(step(y, e, f));
                    pair(a.wrapping_add(step(x.wrapping_add(hi), y, e)), hi)
                }
                Sha512H2 => {
                    let step = |x: u64, y: u64, z: u64| {
                        (x.rotate_right(28) ^ x.rotate_right(34) ^ x.rotate_right(39))
                            .wrapping_add((x & y) | ((x ^ y) & z))
                    };
                    let hi = b.wrapping_add(step(x, y, e));
                    pair(a.wrapping_add(step(hi, x, y)), hi)
                }
                Sha512Su0 => {
                    let s = |x: u64| x.rotate_right(1) ^ x.rotate_right(8) ^ (x >> 7);
                    pair(a.wrapping_add(s(b)), b.wrapping_add(s(e)))
                }
                Sha512Su1 => {
                    let s = |x: u64| x.rotate_right(19) ^ x.rotate_right(61) ^ (x >> 6);
                    pair(
                        a.wrapping_add(x).wrapping_add(s(e)),
                        b.wrapping_add(y).wrapping_add(s(f)),
                    )
                }
                _ => unreachable!(),
            };
        }
    };
    result
        .into_iter()
        .rev()
        .fold(0, |v, x| (v << 32) | u128::from(x))
}

const SM4_SBOX: [u8; 256] = [
    0xd6, 0x90, 0xe9, 0xfe, 0xcc, 0xe1, 0x3d, 0xb7, 0x16, 0xb6, 0x14, 0xc2, 0x28, 0xfb, 0x2c, 0x05,
    0x2b, 0x67, 0x9a, 0x76, 0x2a, 0xbe, 0x04, 0xc3, 0xaa, 0x44, 0x13, 0x26, 0x49, 0x86, 0x06, 0x99,
    0x9c, 0x42, 0x50, 0xf4, 0x91, 0xef, 0x98, 0x7a, 0x33, 0x54, 0x0b, 0x43, 0xed, 0xcf, 0xac, 0x62,
    0xe4, 0xb3, 0x1c, 0xa9, 0xc9, 0x08, 0xe8, 0x95, 0x80, 0xdf, 0x94, 0xfa, 0x75, 0x8f, 0x3f, 0xa6,
    0x47, 0x07, 0xa7, 0xfc, 0xf3, 0x73, 0x17, 0xba, 0x83, 0x59, 0x3c, 0x19, 0xe6, 0x85, 0x4f, 0xa8,
    0x68, 0x6b, 0x81, 0xb2, 0x71, 0x64, 0xda, 0x8b, 0xf8, 0xeb, 0x0f, 0x4b, 0x70, 0x56, 0x9d, 0x35,
    0x1e, 0x24, 0x0e, 0x5e, 0x63, 0x58, 0xd1, 0xa2, 0x25, 0x22, 0x7c, 0x3b, 0x01, 0x21, 0x78, 0x87,
    0xd4, 0x00, 0x46, 0x57, 0x9f, 0xd3, 0x27, 0x52, 0x4c, 0x36, 0x02, 0xe7, 0xa0, 0xc4, 0xc8, 0x9e,
    0xea, 0xbf, 0x8a, 0xd2, 0x40, 0xc7, 0x38, 0xb5, 0xa3, 0xf7, 0xf2, 0xce, 0xf9, 0x61, 0x15, 0xa1,
    0xe0, 0xae, 0x5d, 0xa4, 0x9b, 0x34, 0x1a, 0x55, 0xad, 0x93, 0x32, 0x30, 0xf5, 0x8c, 0xb1, 0xe3,
    0x1d, 0xf6, 0xe2, 0x2e, 0x82, 0x66, 0xca, 0x60, 0xc0, 0x29, 0x23, 0xab, 0x0d, 0x53, 0x4e, 0x6f,
    0xd5, 0xdb, 0x37, 0x45, 0xde, 0xfd, 0x8e, 0x2f, 0x03, 0xff, 0x6a, 0x72, 0x6d, 0x6c, 0x5b, 0x51,
    0x8d, 0x1b, 0xaf, 0x92, 0xbb, 0xdd, 0xbc, 0x7f, 0x11, 0xd9, 0x5c, 0x41, 0x1f, 0x10, 0x5a, 0xd8,
    0x0a, 0xc1, 0x31, 0x88, 0xa5, 0xcd, 0x7b, 0xbd, 0x2d, 0x74, 0xd0, 0x12, 0xb8, 0xe5, 0xb4, 0xb0,
    0x89, 0x69, 0x97, 0x4a, 0x0c, 0x96, 0x77, 0x7e, 0x65, 0xb9, 0xf1, 0x09, 0xc5, 0x6e, 0xc6, 0x84,
    0x18, 0xf0, 0x7d, 0xec, 0x3a, 0xdc, 0x4d, 0x20, 0x79, 0xee, 0x5f, 0x3e, 0xd7, 0xcb, 0x39, 0x48,
];
