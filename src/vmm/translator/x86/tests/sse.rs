//! The reference computes each lane with x86 semantics, including the
//! second operand of MIN/MAX on NaN. Reciprocal estimates need only meet
//! the architecture's error bound.
mod common;

use iced_x86::code_asm::*;
use thufur_translator::Ram;
use thufur_x86::X86;

const CODE: u64 = 0x1000;
const DATA: u64 = 0x2_0000;
const OUT: u64 = 0x3_0000;
const SAVE: u64 = 0x4_0000;
/// Unaligned 16 bytes across a page, loaded and then stored.
const CROSS: u64 = 0x5_0ff8;
const COPY: u64 = 0x6_0ffc;
const STACK: u64 = 0xf_0000;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXSAVE: u64 = 1 << 18;

const A: u128 = 0x8000_7fff_0102_ff80_1234_5678_9abc_def0;
const B: u128 = 0x7f80_8001_fefe_0101_ffff_0000_8000_7fff;
const NAN: u32 = 0x7fc0_0001;

enum Expected {
    Exact(u128),
    /// Single lanes within RCPPS's relative error.
    Near([f32; 4]),
}

/// Code that stores checked registers in order at [`OUT`], with what each
/// should be, and the constants it loads at [`DATA`].
struct Checks {
    a: CodeAssembler,
    expected: Vec<(Expected, &'static str)>,
    data: Vec<u128>,
}

impl Checks {
    fn constant(&mut self, value: u128) -> u64 {
        self.data.push(value);
        DATA + 16 * (self.data.len() as u64 - 1)
    }

    fn load(&mut self, register: AsmRegisterXmm, value: u128) {
        let at = self.constant(value);
        self.a.movdqa(register, xmmword_ptr(at)).unwrap();
    }

    fn out(&self) -> u64 {
        OUT + 16 * self.expected.len() as u64
    }

    fn xmm(&mut self, register: AsmRegisterXmm, value: u128, what: &'static str) {
        self.a.movdqu(xmmword_ptr(self.out()), register).unwrap();
        self.expected.push((Expected::Exact(value), what));
    }

    fn near(&mut self, register: AsmRegisterXmm, value: [f32; 4], what: &'static str) {
        self.a.movdqu(xmmword_ptr(self.out()), register).unwrap();
        self.expected.push((Expected::Near(value), what));
    }

    fn gpr(&mut self, register: AsmRegister64, value: u64, what: &'static str) {
        self.a.mov(qword_ptr(self.out()), register).unwrap();
        self.expected.push((Expected::Exact(value.into()), what));
    }

    /// `op` of [`A`] and [`B`] in XMM0 and XMM1.
    fn binary(
        &mut self,
        op: fn(&mut CodeAssembler, AsmRegisterXmm, AsmRegisterXmm) -> Result<(), IcedError>,
        value: u128,
        what: &'static str,
    ) {
        self.load(xmm0, A);
        self.load(xmm1, B);
        op(&mut self.a, xmm0, xmm1).unwrap();
        self.xmm(xmm0, value, what);
    }
}

fn lanes(value: u128, bits: u32) -> Vec<u64> {
    let mask = u128::MAX >> (128 - bits);
    (0..128 / bits)
        .map(|lane| (value >> (bits * lane) & mask) as u64)
        .collect()
}

fn join(values: &[u64], bits: u32) -> u128 {
    let mask = u128::MAX >> (128 - bits);
    values.iter().enumerate().fold(0, |all, (lane, &value)| {
        all | (u128::from(value) & mask) << (bits * lane as u32)
    })
}

fn map(a: u128, b: u128, bits: u32, op: impl Fn(u64, u64) -> u64) -> u128 {
    let (a, b) = (lanes(a, bits), lanes(b, bits));
    join(
        &a.iter()
            .zip(&b)
            .map(|(&a, &b)| op(a, b))
            .collect::<Vec<_>>(),
        bits,
    )
}

fn signed(value: u64, bits: u32) -> i64 {
    ((value << (64 - bits)) as i64) >> (64 - bits)
}

fn floats(values: [f32; 4]) -> u128 {
    join(&values.map(|value| value.to_bits().into()), 32)
}

fn doubles(values: [f64; 2]) -> u128 {
    join(&values.map(f64::to_bits), 64)
}

fn bits(values: [u32; 4]) -> u128 {
    join(&values.map(u64::from), 32)
}

fn integers(c: &mut Checks) {
    let wrap = |bits: u32| move |value: i64| value as u64 & (u64::MAX >> (64 - bits));
    let clamp = |bits: u32, value: i64| {
        let max = (1i64 << (bits - 1)) - 1;
        wrap(bits)(value.clamp(-max - 1, max))
    };
    c.binary(CodeAssembler::paddb, map(A, B, 8, |a, b| a + b), "PADDB");
    c.binary(
        CodeAssembler::psubw,
        map(A, B, 16, |a, b| a.wrapping_sub(b)),
        "PSUBW",
    );
    c.binary(CodeAssembler::paddd, map(A, B, 32, |a, b| a + b), "PADDD");
    c.binary(
        CodeAssembler::psubq,
        map(A, B, 64, u64::wrapping_sub),
        "PSUBQ",
    );
    let saturated = map(A, B, 8, |a, b| clamp(8, signed(a, 8) + signed(b, 8)));
    c.binary(CodeAssembler::paddsb, saturated, "PADDSB");
    let saturated = map(A, B, 16, |a, b| (a + b).min(0xffff));
    c.binary(CodeAssembler::paddusw, saturated, "PADDUSW");
    let saturated = map(A, B, 16, |a, b| clamp(16, signed(a, 16) - signed(b, 16)));
    c.binary(CodeAssembler::psubsw, saturated, "PSUBSW");
    c.binary(
        CodeAssembler::psubusb,
        map(A, B, 8, u64::saturating_sub),
        "PSUBUSB",
    );
    c.binary(CodeAssembler::pmullw, map(A, B, 16, |a, b| a * b), "PMULLW");
    let high = map(A, B, 16, |a, b| {
        wrap(16)((signed(a, 16) * signed(b, 16)) >> 16)
    });
    c.binary(CodeAssembler::pmulhw, high, "PMULHW");
    c.binary(
        CodeAssembler::pmulhuw,
        map(A, B, 16, |a, b| (a * b) >> 16),
        "PMULHUW",
    );
    let wide = map(A, B, 64, |a, b| (a & 0xffff_ffff) * (b & 0xffff_ffff));
    c.binary(CodeAssembler::pmuludq, wide, "PMULUDQ");
    let pairs = map(A, B, 32, |a, b| {
        let product = |shift| signed(a >> shift, 16) * signed(b >> shift, 16);
        wrap(32)(product(0) + product(16))
    });
    c.binary(CodeAssembler::pmaddwd, pairs, "PMADDWD");
    let sums = map(A, B, 64, |a, b| {
        (0..8)
            .map(|byte| (a >> (8 * byte) & 0xff).abs_diff(b >> (8 * byte) & 0xff))
            .sum()
    });
    c.binary(CodeAssembler::psadbw, sums, "PSADBW");
    c.binary(
        CodeAssembler::pavgb,
        map(A, B, 8, |a, b| (a + b + 1) >> 1),
        "PAVGB",
    );
    c.binary(CodeAssembler::pminub, map(A, B, 8, u64::min), "PMINUB");
    let max = map(A, B, 16, |a, b| wrap(16)(signed(a, 16).max(signed(b, 16))));
    c.binary(CodeAssembler::pmaxsw, max, "PMAXSW");
    let greater = map(A, B, 32, |a, b| {
        wrap(32)(-i64::from(signed(a, 32) > signed(b, 32)))
    });
    c.binary(CodeAssembler::pcmpgtd, greater, "PCMPGTD");
    let changed = A ^ 0x00ff_0000_ff00_00ff_0000_ff00_00ff_0000;
    c.load(xmm0, A);
    c.load(xmm1, changed);
    c.a.pcmpeqb(xmm0, xmm1).unwrap();
    c.xmm(
        xmm0,
        map(A, changed, 8, |a, b| wrap(8)(-i64::from(a == b))),
        "PCMPEQB",
    );

    let pack = |bits: u32, unsigned: bool| {
        let narrow = |value: u64| {
            let value = signed(value, bits);
            match unsigned {
                true => value.clamp(0, (1 << (bits / 2)) - 1) as u64,
                false => clamp(bits / 2, value),
            }
        };
        let both: Vec<u64> = [lanes(A, bits), lanes(B, bits)]
            .concat()
            .into_iter()
            .map(narrow)
            .collect();
        join(&both, bits / 2)
    };
    c.binary(CodeAssembler::packsswb, pack(16, false), "PACKSSWB");
    c.binary(CodeAssembler::packuswb, pack(16, true), "PACKUSWB");
    c.binary(CodeAssembler::packssdw, pack(32, false), "PACKSSDW");

    // Shifts.
    c.load(xmm0, A);
    c.a.psllw(xmm0, 3).unwrap();
    c.xmm(xmm0, map(A, 0, 16, |a, _| a << 3), "PSLLW by 3");
    c.load(xmm0, A);
    c.a.psrad(xmm0, 40).unwrap();
    c.xmm(
        xmm0,
        map(A, 0, 32, |a, _| wrap(32)(signed(a, 32) >> 31)),
        "PSRAD past the width",
    );
    c.load(xmm0, A);
    c.load(xmm1, 70);
    c.a.psrlq(xmm0, xmm1).unwrap();
    c.xmm(xmm0, 0, "PSRLQ by a count past the width");
    c.load(xmm0, A);
    c.load(xmm1, 9);
    c.a.psraw(xmm0, xmm1).unwrap();
    c.xmm(
        xmm0,
        map(A, 0, 16, |a, _| wrap(16)(signed(a, 16) >> 9)),
        "PSRAW by a count",
    );
    let count = c.constant(4);
    c.load(xmm0, A);
    c.a.psllq(xmm0, xmmword_ptr(count)).unwrap();
    c.xmm(
        xmm0,
        map(A, 0, 64, |a, _| a << 4),
        "PSLLQ by a count in memory",
    );
    c.load(xmm0, A);
    c.a.pslldq(xmm0, 3).unwrap();
    c.xmm(xmm0, A << 24, "PSLLDQ");
    c.load(xmm0, A);
    c.a.psrldq(xmm0, 5).unwrap();
    c.xmm(xmm0, A >> 40, "PSRLDQ");

    // Unpacks and shuffles.
    let interleave = |bits: u32, high: bool| {
        let (a, b) = (lanes(A, bits), lanes(B, bits));
        let start = if high { a.len() / 2 } else { 0 };
        let both: Vec<u64> = (start..start + a.len() / 2)
            .flat_map(|lane| [a[lane], b[lane]])
            .collect();
        join(&both, bits)
    };
    c.binary(CodeAssembler::punpcklbw, interleave(8, false), "PUNPCKLBW");
    c.binary(CodeAssembler::punpckhwd, interleave(16, true), "PUNPCKHWD");
    c.binary(CodeAssembler::punpckldq, interleave(32, false), "PUNPCKLDQ");
    c.binary(
        CodeAssembler::punpckhqdq,
        interleave(64, true),
        "PUNPCKHQDQ",
    );
    c.binary(CodeAssembler::unpcklps, interleave(32, false), "UNPCKLPS");
    c.binary(CodeAssembler::unpckhpd, interleave(64, true), "UNPCKHPD");
    let choose = |source: &[u64], imm: u32, picks: usize| -> Vec<u64> {
        (0..picks)
            .map(|i| source[(imm >> (2 * i) & 3) as usize])
            .collect()
    };
    let (words, halves) = (lanes(A, 32), lanes(A, 16));
    let at = c.constant(A);
    c.a.pshufd(xmm0, xmmword_ptr(at), 0x1b).unwrap();
    c.xmm(
        xmm0,
        join(&choose(&words, 0x1b, 4), 32),
        "PSHUFD from memory",
    );
    c.load(xmm1, A);
    c.a.pshuflw(xmm0, xmm1, 0xb1).unwrap();
    let low = [choose(&halves[..4], 0xb1, 4), halves[4..].to_vec()].concat();
    c.xmm(xmm0, join(&low, 16), "PSHUFLW");
    c.a.pshufhw(xmm0, xmm1, 0x4e).unwrap();
    let high = [halves[..4].to_vec(), choose(&halves[4..], 0x4e, 4)].concat();
    c.xmm(xmm0, join(&high, 16), "PSHUFHW");
    let shuffled = [choose(&words, 0x9c, 2), choose(&lanes(B, 32), 0x9c >> 4, 2)].concat();
    c.binary(
        |a, x, y| a.shufps(x, y, 0x9c),
        join(&shuffled, 32),
        "SHUFPS",
    );
    c.binary(
        |a, x, y| a.shufpd(x, y, 1),
        join(&[lanes(A, 64)[1], lanes(B, 64)[0]], 64),
        "SHUFPD",
    );
    c.binary(CodeAssembler::pandn, !A & B, "PANDN");
    c.binary(CodeAssembler::por, A | B, "POR");
    c.binary(CodeAssembler::pxor, A ^ B, "PXOR");

    // Masks and words.
    c.load(xmm0, A);
    c.a.pmovmskb(eax, xmm0).unwrap();
    let mask = |bits: u32| {
        lanes(A, bits)
            .iter()
            .enumerate()
            .fold(0, |mask, (lane, &value)| {
                mask | (value >> (bits - 1)) << lane
            })
    };
    c.gpr(rax, mask(8), "PMOVMSKB");
    c.a.movmskps(ecx, xmm0).unwrap();
    c.gpr(rcx, mask(32), "MOVMSKPS");
    c.a.movmskpd(rdx, xmm0).unwrap();
    c.gpr(rdx, mask(64), "MOVMSKPD");
    c.a.pextrw(eax, xmm0, 5).unwrap();
    c.gpr(rax, halves[5], "PEXTRW");
    c.a.mov(eax, 0x1234_beef).unwrap();
    c.a.pinsrw(xmm0, eax, 2).unwrap();
    c.xmm(xmm0, A & !(0xffff << 32) | 0xbeef << 32, "PINSRW");
}

fn moves(c: &mut Checks) {
    c.load(xmm0, A);
    c.a.mov(rax, -1i64).unwrap();
    c.a.movd(xmm0, eax).unwrap();
    c.xmm(xmm0, 0xffff_ffff, "MOVD zero-extends");
    c.load(xmm0, A);
    c.a.movq(rax, xmm0).unwrap();
    c.gpr(rax, A as u64, "MOVQ to a register");
    c.load(xmm1, B);
    c.a.movq(xmm1, xmm0).unwrap();
    c.xmm(xmm1, u128::from(A as u64), "MOVQ clears the high half");
    c.load(xmm1, B);
    c.a.movss(xmm1, xmm0).unwrap();
    c.xmm(
        xmm1,
        B & !0xffff_ffff | A & 0xffff_ffff,
        "MOVSS between registers merges",
    );
    let at = c.constant(A);
    c.a.movss(xmm1, dword_ptr(at)).unwrap();
    c.xmm(xmm1, A & 0xffff_ffff, "MOVSS from memory clears the rest");
    c.load(xmm1, B);
    c.a.movhps(xmm1, qword_ptr(at)).unwrap();
    c.xmm(xmm1, B & u128::from(u64::MAX) | A << 64, "MOVHPS");
    c.a.movhlps(xmm1, xmm0).unwrap();
    c.xmm(xmm1, A.rotate_right(64), "MOVHLPS");
    c.a.movlhps(xmm1, xmm1).unwrap();
    c.xmm(xmm1, (A >> 64) * (1 << 64 | 1), "MOVLHPS");
    c.a.movups(xmm2, xmmword_ptr(CROSS)).unwrap();
    c.a.movups(xmmword_ptr(COPY), xmm2).unwrap();
    c.a.movdqu(xmm3, xmmword_ptr(COPY)).unwrap();
    c.xmm(xmm3, B, "MOVUPS across pages");
}

fn floating(c: &mut Checks) {
    let fa = [1.5f32, -2.25, 3.0e38, f32::from_bits(NAN)];
    let fb = [0.5f32, 4.0, 3.0e38, 1.0];
    let lanewise = |op: fn(f32, f32) -> f32| floats(std::array::from_fn(|i| op(fa[i], fb[i])));
    let packed =
        |c: &mut Checks,
         op: fn(&mut CodeAssembler, AsmRegisterXmm, AsmRegisterXmm) -> Result<(), IcedError>,
         value: u128,
         what| {
            c.load(xmm0, floats(fa));
            c.load(xmm1, floats(fb));
            op(&mut c.a, xmm0, xmm1).unwrap();
            c.xmm(xmm0, value, what);
        };
    let nan = |value: u128| value & !(u128::from(u32::MAX) << 96) | u128::from(NAN) << 96;
    packed(
        c,
        CodeAssembler::addps,
        nan(lanewise(|a, b| a + b)),
        "ADDPS",
    );
    packed(
        c,
        CodeAssembler::mulps,
        nan(lanewise(|a, b| a * b)),
        "MULPS",
    );
    packed(
        c,
        CodeAssembler::divps,
        nan(lanewise(|a, b| a / b)),
        "DIVPS",
    );
    let min = lanewise(|a, b| if a < b { a } else { b });
    packed(
        c,
        CodeAssembler::minps,
        min,
        "MINPS takes the second for a NaN",
    );
    let max = lanewise(|a, b| if a > b { a } else { b });
    packed(c, CodeAssembler::maxps, max, "MAXPS");
    let mut scalar = fa;
    scalar[0] = fa[0] - fb[0];
    packed(
        c,
        CodeAssembler::subss,
        floats(scalar),
        "SUBSS keeps the upper lanes",
    );
    packed(
        c,
        CodeAssembler::sqrtps,
        floats(fb.map(f32::sqrt)),
        "SQRTPS",
    );
    let mask = |values: [bool; 4]| bits(values.map(|set| if set { u32::MAX } else { 0 }));
    let less = |a: f32, b: f32| a < b;
    let compared = mask(std::array::from_fn(|i| less(fa[i], fb[i])));
    packed(c, |a, x, y| a.cmpps(x, y, 1), compared, "CMPLTPS");
    let unordered = mask(std::array::from_fn(|i| fa[i].is_nan() || fb[i].is_nan()));
    packed(c, |a, x, y| a.cmpps(x, y, 3), unordered, "CMPUNORDPS");
    let not_less_equal = mask(std::array::from_fn(|i| {
        fa[i].partial_cmp(&fb[i]).is_none_or(|order| order.is_gt())
    }));
    packed(c, |a, x, y| a.cmpps(x, y, 6), not_less_equal, "CMPNLEPS");

    let (da, db) = ([10.0f64, -0.0], [4.0f64, 0.0]);
    c.load(xmm0, doubles(da));
    c.load(xmm1, doubles(db));
    c.a.movapd(xmm2, xmm0).unwrap();
    c.a.maxpd(xmm2, xmm1).unwrap();
    c.xmm(
        xmm2,
        doubles([10.0, 0.0]),
        "MAXPD takes the second for zeros",
    );
    c.a.movapd(xmm2, xmm0).unwrap();
    c.a.minsd(xmm2, xmm1).unwrap();
    c.xmm(xmm2, doubles([4.0, -0.0]), "MINSD");
    c.a.movapd(xmm2, xmm0).unwrap();
    c.a.divpd(xmm2, xmm1).unwrap();
    c.xmm(xmm2, doubles([2.5, f64::NAN.copysign(-1.0)]), "DIVPD's 0/0");
    c.a.cmpsd_3(xmm0, xmm1, 4).unwrap();
    c.xmm(
        xmm0,
        u128::from(u64::MAX) | doubles(da) >> 64 << 64,
        "CMPNEQSD",
    );

    let estimates = [0.5f32, 4.0, 3.0, 100.0];
    c.load(xmm1, floats(estimates));
    c.a.rcpps(xmm0, xmm1).unwrap();
    c.near(xmm0, estimates.map(f32::recip), "RCPPS");
    c.a.rsqrtps(xmm0, xmm1).unwrap();
    c.near(xmm0, estimates.map(|value| value.sqrt().recip()), "RSQRTPS");

    // COMISS and UCOMISS: SETB, SETE, SETP and SETA, and a JP taken.
    for (a, b, flags, what) in [
        (1.0f32, 2.0f32, 0x01, "less"),
        (2.0, 2.0, 0x0100, "equal"),
        (3.0, 2.0, 0x0100_0000, "greater"),
        (f32::from_bits(NAN), 2.0, 0x0001_0101, "unordered"),
    ] {
        c.load(xmm0, floats([a, 0.0, 0.0, 0.0]));
        c.load(xmm1, floats([b, 0.0, 0.0, 0.0]));
        c.a.xor(eax, eax).unwrap();
        c.a.ucomiss(xmm0, xmm1).unwrap();
        c.a.setb(al).unwrap();
        c.a.sete(ah).unwrap();
        c.a.setp(cl).unwrap();
        c.a.seta(dl).unwrap();
        c.a.movzx(ecx, cl).unwrap();
        c.a.shl(ecx, 16).unwrap();
        c.a.or(eax, ecx).unwrap();
        c.a.movzx(edx, dl).unwrap();
        c.a.shl(edx, 24).unwrap();
        c.a.or(eax, edx).unwrap();
        c.gpr(rax, flags, what);
    }
    let mut skipped = c.a.create_label();
    c.load(xmm0, floats([f32::from_bits(NAN), 0.0, 0.0, 0.0]));
    c.a.mov(eax, 1).unwrap();
    c.a.comiss(xmm0, xmm0).unwrap();
    c.a.jp(skipped).unwrap();
    c.a.xor(eax, eax).unwrap();
    c.a.set_label(&mut skipped).unwrap();
    c.gpr(rax, 1, "COMISS's JP");
}

fn conversions(c: &mut Checks) {
    let at = |c: &mut Checks, value: f64| c.constant(doubles([value, 0.0]));
    let nan = at(c, f64::NAN);
    c.a.cvttsd2si(rax, qword_ptr(nan)).unwrap();
    c.gpr(rax, 1 << 63, "CVTTSD2SI of a NaN");
    let large = at(c, 3e9);
    c.a.cvttsd2si(eax, qword_ptr(large)).unwrap();
    c.gpr(rax, 1 << 31, "a 32-bit CVTTSD2SI out of range");
    let large = at(c, 1e19);
    c.a.cvttsd2si(rax, qword_ptr(large)).unwrap();
    c.gpr(rax, 1 << 63, "a 64-bit CVTTSD2SI out of range");
    let half = at(c, -2.5);
    c.a.cvtsd2si(eax, qword_ptr(half)).unwrap();
    c.gpr(rax, 0xffff_fffe, "CVTSD2SI rounds to even");
    c.a.cvttsd2si(ecx, qword_ptr(half)).unwrap();
    c.gpr(rcx, 0xffff_fffe, "CVTTSD2SI truncates");
    c.load(xmm0, A);
    c.a.mov(rax, -3i64).unwrap();
    c.a.cvtsi2sd(xmm0, rax).unwrap();
    c.xmm(
        xmm0,
        A >> 64 << 64 | doubles([-3.0, 0.0]),
        "CVTSI2SD keeps the high half",
    );
    c.a.mov(eax, i32::MAX as u32).unwrap();
    c.a.cvtsi2ss(xmm0, eax).unwrap();
    let low = u128::from((i32::MAX as f32).to_bits());
    c.xmm(
        xmm0,
        A >> 64 << 64 | doubles([-3.0, 0.0]) & !0xffff_ffff | low,
        "CVTSI2SS rounds",
    );

    let truncated = [1.9f32, -1.9, 3e9, f32::NAN];
    c.load(xmm1, floats(truncated));
    c.a.cvttps2dq(xmm0, xmm1).unwrap();
    c.xmm(xmm0, bits([1, -1i32 as u32, 1 << 31, 1 << 31]), "CVTTPS2DQ");
    c.a.cvtps2dq(xmm0, xmm1).unwrap();
    c.xmm(xmm0, bits([2, -2i32 as u32, 1 << 31, 1 << 31]), "CVTPS2DQ");
    c.load(xmm1, doubles([2.5, -3.5]));
    c.a.cvtpd2dq(xmm0, xmm1).unwrap();
    c.xmm(
        xmm0,
        bits([2, -4i32 as u32, 0, 0]),
        "CVTPD2DQ clears the high half",
    );
    c.a.cvttpd2dq(xmm0, xmm1).unwrap();
    c.xmm(xmm0, bits([2, -3i32 as u32, 0, 0]), "CVTTPD2DQ");
    c.load(xmm1, bits([7, -8i32 as u32, 9, 10]));
    c.a.cvtdq2pd(xmm0, xmm1).unwrap();
    c.xmm(xmm0, doubles([7.0, -8.0]), "CVTDQ2PD");
    c.a.cvtdq2ps(xmm0, xmm1).unwrap();
    c.xmm(xmm0, floats([7.0, -8.0, 9.0, 10.0]), "CVTDQ2PS");
    c.load(xmm1, floats([1.5, -2.25, 5.0, 6.0]));
    c.a.cvtps2pd(xmm0, xmm1).unwrap();
    c.xmm(xmm0, doubles([1.5, -2.25]), "CVTPS2PD");
    c.load(xmm1, doubles([0.1, 2.0]));
    c.a.cvtpd2ps(xmm0, xmm1).unwrap();
    c.xmm(xmm0, floats([0.1, 2.0, 0.0, 0.0]), "CVTPD2PS");
    c.load(xmm0, A);
    c.a.cvtsd2ss(xmm0, xmm1).unwrap();
    c.xmm(
        xmm0,
        A & !0xffff_ffff | u128::from(0.1f32.to_bits()),
        "CVTSD2SS",
    );
}

/// MXCSR's flags and rounding, FXSAVE64 and FXRSTOR64, and the x87
/// control word.
fn environment(c: &mut Checks) {
    let control = |c: &mut Checks, value: u32| {
        let at = c.constant(value.into());
        c.a.ldmxcsr(dword_ptr(at)).unwrap();
    };
    let stored = |c: &mut Checks, value: u64, what| {
        c.a.stmxcsr(dword_ptr(c.out())).unwrap();
        c.expected.push((Expected::Exact(value.into()), what));
    };
    control(c, 0x1f80);
    c.load(xmm0, floats([1.0, 0.0, 0.0, 0.0]));
    c.load(xmm1, 0);
    c.a.divss(xmm0, xmm1).unwrap();
    stored(c, 0x1f84, "a division by zero's flag");
    control(c, 0x5f80);
    let value = c.constant(doubles([2.1, 0.0]));
    c.a.cvtsd2si(eax, qword_ptr(value)).unwrap();
    c.gpr(rax, 3, "CVTSD2SI rounding up");
    stored(c, 0x5fa0, "and its inexact flag");
    control(c, 0x5f80);
    let above = 1.0f32.next_up();
    c.load(xmm1, floats([f32::from_bits(1), above, -above, 0.0]));
    c.a.vcvtps2ph(xmm0, xmm1, 4).unwrap();
    c.xmm(xmm0, 0xbc00_3c01_0001, "VCVTPS2PH rounding up");
    stored(c, 0x5fb2, "with a denormal, an underflow and inexact");
    control(c, 0x1fc0);
    c.load(xmm1, 1);
    c.a.vcvtps2ph(xmm0, xmm1, 4).unwrap();
    c.xmm(xmm0, 0, "VCVTPS2PH of a denormal taken as zero");
    stored(c, 0x1fc0, "which raises nothing");
    control(c, 0x1f80);
    c.load(xmm1, 0x7c01_0001);
    c.a.vcvtph2ps(xmm0, xmm1).unwrap();
    c.xmm(
        xmm0,
        bits([0x3380_0000, 0x7fc0_2000, 0, 0]),
        "VCVTPH2PS of a denormal and a signaling NaN",
    );
    stored(c, 0x1f81, "raises only invalid");
    control(c, 0x1f80);
    let infinite = f32::INFINITY;
    c.load(xmm0, floats([infinite; 4]));
    c.load(xmm1, floats([-infinite, infinite, -infinite, infinite]));
    c.a.addsubps(xmm0, xmm1).unwrap();
    c.xmm(xmm0, floats([infinite; 4]), "ADDSUBPS of infinities");
    stored(c, 0x1f80, "raises nothing for the other operation");

    c.load(xmm3, A);
    c.a.fxsave64(ptr(SAVE)).unwrap();
    c.load(xmm3, B);
    c.a.fxrstor64(ptr(SAVE)).unwrap();
    c.xmm(xmm3, A, "FXRSTOR64 after FXSAVE64");
    c.a.mov(eax, dword_ptr(SAVE + 24)).unwrap();
    c.gpr(rax, 0x1f80, "FXSAVE64's MXCSR");

    c.a.fninit().unwrap();
    c.a.fnstcw(word_ptr(c.out())).unwrap();
    c.expected
        .push((Expected::Exact(0x37f), "FNINIT's control word"));
    let word = c.constant(0x27f);
    c.a.fldcw(word_ptr(word)).unwrap();
    c.a.fnstcw(word_ptr(c.out())).unwrap();
    c.expected.push((Expected::Exact(0x27f), "FLDCW"));
    c.a.mov(eax, -1i32).unwrap();
    c.a.fnstsw(ax).unwrap();
    c.gpr(rax, 0xffff_0000, "FNSTSW AX");
}

fn wrap(bits: u32, value: i64) -> u64 {
    value as u64 & (u64::MAX >> (64 - bits))
}

fn saturate(bits: u32, value: i64) -> u64 {
    let max = (1i64 << (bits - 1)) - 1;
    wrap(bits, value.clamp(-max - 1, max))
}

fn bytes(value: u128) -> [u8; 16] {
    value.to_le_bytes()
}

/// SSE3, SSSE3, SSE4.1 and SSE4.2.
fn later(c: &mut Checks) {
    c.binary(
        CodeAssembler::pabsw,
        map(B, 0, 16, |b, _| wrap(16, signed(b, 16).abs())),
        "PABSW",
    );
    let sign = map(A, B, 8, |a, b| match signed(b, 8) {
        0 => 0,
        b if b < 0 => wrap(8, -signed(a, 8)),
        _ => a,
    });
    c.binary(CodeAssembler::psignb, sign, "PSIGNB");
    let pairs = map(A, B, 16, |a, b| {
        let product = |shift: u32| (a >> shift & 0xff) as i64 * signed(b >> shift, 8);
        saturate(16, product(0) + product(8))
    });
    c.binary(CodeAssembler::pmaddubsw, pairs, "PMADDUBSW");
    let p = join(
        &[0x8000, 0x7fff, 0x8000, 0x1234, 0xffff, 2, 0x4000, 0xc000],
        16,
    );
    let q = join(
        &[
            0x8000, 0x7fff, 0x7fff, 0x5678, 0xffff, 0xfffe, 0x4000, 0x4000,
        ],
        16,
    );
    c.load(xmm0, p);
    c.load(xmm1, q);
    c.a.pmulhrsw(xmm0, xmm1).unwrap();
    let rounded = map(p, q, 16, |a, b| {
        wrap(16, (((signed(a, 16) * signed(b, 16)) >> 14) + 1) >> 1)
    });
    c.xmm(xmm0, rounded, "PMULHRSW wraps -2^15 squared");
    let indices = u128::from_le_bytes([15, 0x80, 3, 0x1f, 0, 1, 2, 0xff, 8, 9, 10, 11, 7, 6, 5, 4]);
    c.load(xmm0, A);
    c.load(xmm1, indices);
    c.a.pshufb(xmm0, xmm1).unwrap();
    let looked = bytes(indices).map(|index| match index & 0x80 {
        0 => bytes(A)[usize::from(index & 15)],
        _ => 0,
    });
    c.xmm(xmm0, u128::from_le_bytes(looked), "PSHUFB");
    let joined = [bytes(B), bytes(A)].concat();
    let aligned: [u8; 16] = std::array::from_fn(|i| joined[i + 5]);
    c.binary(
        |a, x, y| a.palignr(x, y, 5),
        u128::from_le_bytes(aligned),
        "PALIGNR",
    );
    let horizontal = |bits: u32, op: &dyn Fn(u64, u64) -> u64| {
        let all = [lanes(A, bits), lanes(B, bits)].concat();
        let sums: Vec<u64> = all.chunks(2).map(|pair| op(pair[0], pair[1])).collect();
        join(&sums, bits)
    };
    c.binary(
        CodeAssembler::phaddw,
        horizontal(16, &|a, b| a + b),
        "PHADDW",
    );
    let saturated = horizontal(16, &|a, b| saturate(16, signed(a, 16) - signed(b, 16)));
    c.binary(CodeAssembler::phsubsw, saturated, "PHSUBSW");

    let (fa, fb) = ([1.5f32, -2.25, 3.0, 8.0], [0.5f32, 4.0, 10.0, 1.0]);
    let floating =
        |c: &mut Checks,
         op: fn(&mut CodeAssembler, AsmRegisterXmm, AsmRegisterXmm) -> Result<(), IcedError>,
         value: u128,
         what| {
            c.load(xmm0, floats(fa));
            c.load(xmm1, floats(fb));
            op(&mut c.a, xmm0, xmm1).unwrap();
            c.xmm(xmm0, value, what);
        };
    let added = floats([fa[0] + fa[1], fa[2] + fa[3], fb[0] + fb[1], fb[2] + fb[3]]);
    floating(c, CodeAssembler::haddps, added, "HADDPS");
    let alternating = floats([fa[0] - fb[0], fa[1] + fb[1], fa[2] - fb[2], fa[3] + fb[3]]);
    floating(c, CodeAssembler::addsubps, alternating, "ADDSUBPS");
    floating(
        c,
        CodeAssembler::movshdup,
        floats([fb[1], fb[1], fb[3], fb[3]]),
        "MOVSHDUP",
    );
    let dot = (fa[0] * fb[0] + fa[1] * fb[1]) + (fa[2] * fb[2] + fa[3] * fb[3]);
    floating(
        c,
        |a, x, y| a.dpps(x, y, 0xf1),
        floats([dot, 0.0, 0.0, 0.0]),
        "DPPS",
    );
    let partial = fa[0] * fb[0] + fa[1] * fb[1] + fa[2] * fb[2];
    let broadcast = floats([0.0, partial, 0.0, partial]);
    floating(
        c,
        |a, x, y| a.dpps(x, y, 0x7a),
        broadcast,
        "DPPS with masks",
    );
    let inserted = bits([fa[0].to_bits(), fb[2].to_bits(), fa[2].to_bits(), 0]);
    floating(c, |a, x, y| a.insertps(x, y, 0x98), inserted, "INSERTPS");
    c.load(xmm0, doubles([10.0, 4.0]));
    c.load(xmm1, doubles([3.0, 1.5]));
    c.a.movapd(xmm2, xmm0).unwrap();
    c.a.hsubpd(xmm2, xmm1).unwrap();
    c.xmm(xmm2, doubles([6.0, 1.5]), "HSUBPD");
    c.a.movapd(xmm2, xmm0).unwrap();
    c.a.dppd(xmm2, xmm1, 0x12).unwrap();
    c.xmm(xmm2, doubles([0.0, 30.0]), "DPPD");
    let at = c.constant(doubles([7.5, -1.0]));
    c.a.movddup(xmm2, qword_ptr(at)).unwrap();
    c.xmm(xmm2, doubles([7.5, 7.5]), "MOVDDUP from memory");

    let rounded = [1.5f32, -2.5, 2.7, -0.3];
    for (imm, values, what) in [
        (0, [2.0, -2.0, 3.0, -0.0], "ROUNDPS to nearest"),
        (1, [1.0, -3.0, 2.0, -1.0], "ROUNDPS down"),
        (2, [2.0, -2.0, 3.0, -0.0], "ROUNDPS up"),
        (3, [1.0, -2.0, 2.0, -0.0], "ROUNDPS toward zero"),
        (4, [2.0, -2.0, 3.0, -0.0], "ROUNDPS under MXCSR"),
    ] {
        c.load(xmm1, floats(rounded));
        c.a.roundps(xmm0, xmm1, imm).unwrap();
        c.xmm(xmm0, floats(values), what);
    }
    c.load(xmm0, A);
    c.load(xmm1, doubles([-1.5, 0.0]));
    c.a.roundsd(xmm0, xmm1, 1).unwrap();
    c.xmm(
        xmm0,
        A >> 64 << 64 | doubles([-2.0, 0.0]),
        "ROUNDSD keeps the high half",
    );

    let signed32 = |value: u64| signed(value, 32);
    c.binary(
        CodeAssembler::pminsd,
        map(A, B, 32, |a, b| wrap(32, signed32(a).min(signed32(b)))),
        "PMINSD",
    );
    c.binary(CodeAssembler::pmaxuw, map(A, B, 16, u64::max), "PMAXUW");
    c.binary(CodeAssembler::pmulld, map(A, B, 32, |a, b| a * b), "PMULLD");
    c.binary(
        CodeAssembler::pmuldq,
        map(A, B, 64, |a, b| wrap(64, signed32(a) * signed32(b))),
        "PMULDQ",
    );
    c.binary(
        CodeAssembler::pcmpgtq,
        map(A, B, 64, |a, b| {
            wrap(64, -i64::from((a as i64) > (b as i64)))
        }),
        "PCMPGTQ",
    );
    let both = [lanes(A, 32), lanes(B, 32)].concat();
    let packed: Vec<u64> = both
        .iter()
        .map(|&value| signed32(value).clamp(0, 0xffff) as u64)
        .collect();
    c.binary(CodeAssembler::packusdw, join(&packed, 16), "PACKUSDW");
    c.load(xmm1, A);
    c.a.pmovsxbd(xmm0, xmm1).unwrap();
    let extended: Vec<u64> = lanes(A, 8)[..4]
        .iter()
        .map(|&b| wrap(32, signed(b, 8)))
        .collect();
    c.xmm(xmm0, join(&extended, 32), "PMOVSXBD");
    let at = c.constant(A);
    c.a.pmovzxwq(xmm0, dword_ptr(at)).unwrap();
    c.xmm(xmm0, join(&lanes(A, 16)[..2], 64), "PMOVZXWQ from memory");
    let blended = |bits: u32, mask: u32| {
        let (a, b) = (lanes(A, bits), lanes(B, bits));
        let picked: Vec<u64> = (0..a.len())
            .map(|i| if mask >> i & 1 != 0 { b[i] } else { a[i] })
            .collect();
        join(&picked, bits)
    };
    c.binary(
        |a, x, y| a.pblendw(x, y, 0xa5),
        blended(16, 0xa5),
        "PBLENDW",
    );
    c.binary(|a, x, y| a.blendps(x, y, 6), blended(32, 6), "BLENDPS");
    let signs = join(&[1, 0x8000_0000_0000_0000], 64);
    c.load(xmm0, signs);
    c.load(xmm1, A);
    c.load(xmm2, B);
    c.a.blendvpd(xmm1, xmm2).unwrap();
    c.xmm(xmm1, blended(64, 2), "BLENDVPD by XMM0's signs");
    c.load(xmm0, 0x80 << 8 | 0xff << 32);
    c.load(xmm1, A);
    c.a.pblendvb(xmm1, xmm2).unwrap();
    c.xmm(xmm1, blended(8, 0b1_0010), "PBLENDVB");

    c.load(xmm0, A);
    c.a.pextrb(eax, xmm0, 13).unwrap();
    c.gpr(rax, bytes(A)[13].into(), "PEXTRB");
    c.a.pextrq(rax, xmm0, 1).unwrap();
    c.gpr(rax, (A >> 64) as u64, "PEXTRQ");
    c.a.extractps(dword_ptr(c.out()), xmm0, 2).unwrap();
    c.expected.push((
        Expected::Exact(A >> 64 & 0xffff_ffff),
        "EXTRACTPS to memory",
    ));
    c.a.mov(eax, 0x5a).unwrap();
    c.a.pinsrb(xmm0, eax, 9).unwrap();
    c.a.mov(rax, 0x1122_3344_5566_7788u64).unwrap();
    c.a.pinsrq(xmm0, rax, 0).unwrap();
    let inserted = A & !(0xff << 72) | 0x5a << 72;
    c.xmm(
        xmm0,
        inserted >> 64 << 64 | 0x1122_3344_5566_7788,
        "PINSRB and PINSRQ",
    );
    c.a.pextrw(word_ptr(c.out()), xmm0, 7).unwrap();
    c.expected
        .push((Expected::Exact(inserted >> 112), "PEXTRW to memory"));

    for (other, value, what) in [
        (!A, 0x01, "PTEST of disjoint registers"),
        (A, 0x0100, "PTEST of a register with itself"),
    ] {
        c.load(xmm0, A);
        c.load(xmm1, other);
        c.a.xor(eax, eax).unwrap();
        c.a.ptest(xmm0, xmm1).unwrap();
        c.a.setz(al).unwrap();
        c.a.setc(ah).unwrap();
        c.gpr(rax, value, what);
    }

    let (a, b) = (bytes(A), bytes(B));
    let sums: Vec<u64> = (0..8)
        .map(|i| {
            (0..4)
                .map(|k| u64::from(a[4 + i + k].abs_diff(b[4 + k])))
                .sum()
        })
        .collect();
    c.binary(|x, y, z| x.mpsadbw(y, z, 5), join(&sums, 16), "MPSADBW");
    let words = lanes(B, 16);
    let least = (0..8).min_by_key(|&i| (words[i], i)).unwrap();
    c.binary(
        CodeAssembler::phminposuw,
        u128::from(words[least]) | (least as u128) << 16,
        "PHMINPOSUW",
    );

    // The string comparisons.
    let text = |value: &[u8]| {
        let mut bytes = [0; 16];
        bytes[..value.len()].copy_from_slice(value);
        u128::from_le_bytes(bytes)
    };
    for (needle, haystack, imm, index, flags, what) in [
        (
            &b", "[..],
            &b"hello, world"[..],
            0x00,
            5,
            0xc1,
            "PCMPISTRI's equal any",
        ),
        (b"az", b"123abc", 0x44, 5, 0xc1, "PCMPISTRI's ranges, last"),
    ] {
        c.load(xmm1, text(needle));
        c.load(xmm2, text(haystack));
        c.a.pcmpistri(xmm1, xmm2, imm).unwrap();
        c.a.pushfq().unwrap();
        c.a.pop(rax).unwrap();
        c.a.and(eax, 0x8c1).unwrap();
        c.gpr(rcx, index, what);
        c.gpr(rax, flags, "and its flags");
    }
    c.load(xmm1, text(b"abcdef"));
    c.load(xmm2, text(b"abXdeY"));
    c.a.pcmpistrm(xmm1, xmm2, 0x38).unwrap();
    c.xmm(xmm0, 0xffe4, "PCMPISTRM's masked negative equal each");
    c.load(xmm1, text(b"lo"));
    // String comparisons read memory at any alignment.
    let at = c.constant(text(b" hello world"));
    c.a.mov(eax, 2).unwrap();
    c.a.mov(edx, 11).unwrap();
    c.a.pcmpestri(xmm1, xmmword_ptr(at + 1), 0x0c).unwrap();
    c.gpr(rcx, 3, "PCMPESTRI's equal ordered from unaligned memory");
}

/// The examples in Intel's white papers on AES-NI and PCLMULQDQ.
fn ciphers(c: &mut Checks) {
    const STATE: u128 = 0x7b5b_5465_7374_5665_6374_6f72_5d53_475d;
    const KEY: u128 = 0x4869_2853_6861_7929_5b47_7565_726f_6e5d;
    c.load(xmm2, KEY);
    let mut round =
        |op: fn(&mut CodeAssembler, AsmRegisterXmm, AsmRegisterXmm) -> Result<(), IcedError>,
         value,
         what| {
            c.load(xmm1, STATE);
            op(&mut c.a, xmm1, xmm2).unwrap();
            c.xmm(xmm1, value, what);
        };
    round(
        CodeAssembler::aesenc,
        0xa831_1c2f_9fdb_a3c5_8b10_4b58_ded7_e595,
        "AESENC",
    );
    round(
        CodeAssembler::aesenclast,
        0xc7fb_881e_938c_5964_177e_c425_53fd_c611,
        "AESENCLAST",
    );
    round(
        CodeAssembler::aesdec,
        0x138a_c342_faea_2787_b58e_b95e_b730_392a,
        "AESDEC",
    );
    round(
        CodeAssembler::aesdeclast,
        0xc5a3_91ef_6b31_7f95_d410_637b_72a5_93d0,
        "AESDECLAST",
    );
    c.load(xmm3, STATE);
    c.a.aesimc(xmm1, xmm3).unwrap();
    c.xmm(xmm1, 0x627a_6f66_44b1_09c8_2b18_330a_81c3_b3e5, "AESIMC");
    c.load(xmm3, 0x3c4f_cf09_8815_f7ab_a6d2_ae28_1615_7e2b);
    c.a.aeskeygenassist(xmm1, xmm3, 1).unwrap();
    c.xmm(
        xmm1,
        0x01eb_848b_eb84_8a01_3424_b5e5_24b5_e434,
        "AESKEYGENASSIST",
    );
    for (halves, product) in [
        (0x00, 0x1d4d_84c8_5c34_40c0_9296_33d5_d36f_0451),
        (0x10, 0x1bd1_7c8d_556a_b5a1_7fa5_40ac_2a28_1315),
        (0x01, 0x1a2b_f6db_3a30_862f_babf_262d_f4b7_d5c9),
        (0x11, 0x1d1e_1f2c_592e_7c45_d66e_e03e_410f_d4ed),
    ] {
        c.load(xmm1, STATE);
        c.a.pclmulqdq(xmm1, xmm2, halves).unwrap();
        c.xmm(xmm1, product, "PCLMULQDQ");
    }
}

/// Both halves of `register`, through YMM15.
fn ymm(c: &mut Checks, register: AsmRegisterYmm, halves: [u128; 2], what: &'static str) {
    c.a.vperm2i128(ymm15, register, register, 1).unwrap();
    c.a.vmovdqu(xmmword_ptr(c.out() + 16), xmm15).unwrap();
    c.a.vperm2i128(ymm15, register, register, 0).unwrap();
    c.xmm(xmm15, halves[0], what);
    c.expected
        .push((Expected::Exact(halves[1]), "and its upper half"));
}

/// The gathers and the rest of AVX the corpus leaves out.
fn extended(c: &mut Checks) {
    let table = c.constant(bits([0xa0, 0xa1, 0xa2, 0xa3]));
    c.constant(bits([0xa4, 0xa5, 0xa6, 0xa7]));
    let words = c.constant(bits([7, 0, 3, 5]));
    c.constant(bits([1, 1, 6, 2]));
    let pairs = c.constant(3 | 2 << 64);
    c.constant(0x1_ffff_ffff_ffff_ffff);
    let mask = c.constant(bits([1 << 31, 0, !0, !0]));
    c.constant(bits([0, 1 << 31, 0x7fff_ffff, !0]));
    let old = u128::from_le_bytes([0x11; 16]);
    c.load(xmm5, old);
    c.a.vinserti128(ymm5, ymm5, xmm5, 1).unwrap();
    c.a.mov(rbx, table).unwrap();
    c.a.vmovdqu(ymm6, ymmword_ptr(words)).unwrap();
    c.a.vmovdqu(ymm7, ymmword_ptr(pairs)).unwrap();

    c.a.vmovdqa(ymm1, ymm5).unwrap();
    c.a.vmovdqu(ymm3, ymmword_ptr(mask)).unwrap();
    c.a.vpgatherdd_3(ymm1, dword_ptr(rbx + ymm6 * 4), ymm3)
        .unwrap();
    let kept = 0x1111_1111;
    let halves = [
        bits([0xa7, kept, 0xa3, 0xa5]),
        bits([kept, 0xa1, kept, 0xa2]),
    ];
    ymm(c, ymm1, halves, "VPGATHERDD of the marked elements");
    ymm(c, ymm3, [0, 0], "its mask, cleared");

    // Four indices of 8 bytes, one of them negative, name four singles.
    c.a.vmovdqa(ymm1, ymm5).unwrap();
    c.a.vpcmpeqd(xmm3, xmm3, xmm3).unwrap();
    c.a.vgatherqps_3(xmm1, dword_ptr(rbx + ymm7 * 4 + 4), xmm3)
        .unwrap();
    ymm(
        c,
        ymm1,
        [bits([0xa4, 0xa3, 0xa0, 0xa2]), 0],
        "VGATHERQPS, which clears the upper half",
    );
    c.a.vmovdqa(ymm1, ymm5).unwrap();
    c.a.vpcmpeqd(xmm3, xmm3, xmm3).unwrap();
    c.a.vpgatherqd_3(xmm1, dword_ptr(rbx + xmm7 * 4), xmm3)
        .unwrap();
    ymm(
        c,
        ymm1,
        [bits([0xa3, 0xa2, 0, 0]), 0],
        "VPGATHERQD of two elements",
    );
    c.a.vmovdqa(ymm1, ymm5).unwrap();
    c.a.vpcmpeqd(ymm3, ymm3, ymm3).unwrap();
    c.a.vgatherdpd_3(ymm1, qword_ptr(ebx + xmm6 * 1), ymm3)
        .unwrap();
    // At bytes 7, 0, 3 and 5 of the table.
    let bytes = |at: u32| -> u64 {
        let table = 0xa0u128 | 0xa1 << 32 | 0xa2 << 64 | 0xa3 << 96;
        (table >> (8 * at)) as u64
    };
    let pair = |a, b| u128::from(bytes(a)) | u128::from(bytes(b)) << 64;
    ymm(
        c,
        ymm1,
        [pair(7, 0), pair(3, 5)],
        "VGATHERDPD with a 32-bit address",
    );

    c.load(xmm2, floats([4.0, 0.25, 100.0, 1.0]));
    c.a.vrcpps(xmm1, xmm2).unwrap();
    c.near(xmm1, [0.25, 4.0, 0.01, 1.0], "VRCPPS");
    c.a.vrsqrtps(xmm1, xmm2).unwrap();
    c.near(xmm1, [0.5, 2.0, 0.1, 1.0], "VRSQRTPS");
    let factors = [floats([1.0, 2.0, 3.0, 4.0]), floats([5.0, 6.0, 7.0, 8.0])];
    c.load(xmm2, factors[0]);
    let upper = c.constant(factors[1]);
    c.a.vinsertf128(ymm2, ymm2, xmmword_ptr(upper), 1).unwrap();
    c.a.vdpps(ymm1, ymm2, ymm2, 0x71).unwrap();
    let sums = [14.0, 110.0].map(|sum| floats([sum, 0.0, 0.0, 0.0]));
    ymm(c, ymm1, sums, "VDPPS of the first three lanes");
    c.load(xmm3, doubles([3.0, 4.0]));
    c.a.vdppd(xmm1, xmm3, xmm3, 0x32).unwrap();
    ymm(c, ymm1, [doubles([0.0, 25.0]), 0], "VDPPD");

    c.load(xmm1, A);
    c.load(xmm2, 0x80);
    c.a.mov(rdi, c.out()).unwrap();
    c.a.vmaskmovdqu(xmm1, xmm2).unwrap();
    c.expected
        .push((Expected::Exact(A & 0xff), "VMASKMOVDQU of one byte"));
    let control = c.constant(0x3f80);
    c.a.vldmxcsr(dword_ptr(control)).unwrap();
    c.a.vstmxcsr(dword_ptr(c.out())).unwrap();
    c.expected
        .push((Expected::Exact(0x3f80), "VSTMXCSR after VLDMXCSR"));
    // PCMPESTRI with its lengths in RAX and RDX whole.
    c.load(xmm1, u128::from_le_bytes(*b"lo.............."));
    c.load(xmm2, u128::from_le_bytes(*b"hello world....."));
    c.a.mov(rax, 0x1_0000_0002u64).unwrap();
    c.a.mov(rdx, 11u64).unwrap();
    c.a.pcmpestri64(xmm1, xmm2, 0x0c).unwrap();
    c.gpr(rcx, 16, "PCMPESTRI with 64-bit lengths");
}

fn program() -> Result<(Vec<u8>, Checks), IcedError> {
    let mut c = Checks {
        a: CodeAssembler::new(64)?,
        expected: Vec::new(),
        data: Vec::new(),
    };
    integers(&mut c);
    moves(&mut c);
    floating(&mut c);
    conversions(&mut c);
    later(&mut c);
    ciphers(&mut c);
    extended(&mut c);
    environment(&mut c);
    c.a.hlt()?;
    let code = c.a.assemble(CODE)?;
    Ok((code, c))
}

#[test]
fn sse_instructions_match_their_references() {
    let (code, checks) = program().unwrap();
    let mut ram = Ram::new(1 << 20).unwrap();
    let memory = ram.as_mut_slice();
    memory[CODE as usize..][..code.len()].copy_from_slice(&code);
    for (index, value) in checks.data.iter().enumerate() {
        memory[DATA as usize + 16 * index..][..16].copy_from_slice(&value.to_le_bytes());
    }
    memory[CROSS as usize..][..16].copy_from_slice(&B.to_le_bytes());
    common::run(&mut ram, X86::default(), 1 << 20, |state| {
        (state.rip, state.regs[4]) = (CODE, STACK);
        state.cr4 = CR4_OSFXSR | CR4_OSXSAVE;
        state.extended.xcr0 = 7;
    });

    let memory = ram.as_slice();
    for (index, (expected, what)) in checks.expected.iter().enumerate() {
        let at = OUT as usize + 16 * index;
        let stored = u128::from_le_bytes(memory[at..at + 16].try_into().unwrap());
        match *expected {
            Expected::Exact(value) => {
                assert_eq!(stored, value, "{what}: {stored:#x}, not {value:#x}");
            }
            Expected::Near(values) => {
                for (lane, &value) in lanes(stored, 32).iter().zip(&values) {
                    let estimate = f32::from_bits(*lane as u32);
                    let error = ((estimate - value) / value).abs();
                    assert!(error <= 1.5 / 4096.0, "{what}: {estimate} for {value}");
                }
            }
        }
    }
}
