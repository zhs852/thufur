//! Double-precision arithmetic can use the host's binary64 as a reference.
//! Extended precision needs independently derived significands and exponents.
mod common;
#[path = "../../../protocol/tests/support/random.rs"]
mod random;

use iced_x86::code_asm::*;
use random::XorShift;
use thufur_translator::Ram;
use thufur_x86::{X86, set_tsc};

const CODE: u64 = 0x1000;
const DATA: u64 = 0x2_0000;
const OUT: u64 = 0x3_0000;
const SAVE: u64 = 0x4_0000;
const STACK: u64 = 0xf_0000;

/// The status word's exceptions, stack fault, condition codes and top.
const IE: u64 = 1;
const DE: u64 = 1 << 1;
const OE: u64 = 1 << 3;
const UE: u64 = 1 << 4;
const PE: u64 = 1 << 5;
const SF: u64 = 1 << 6;
const C0: u64 = 1 << 8;
const C1: u64 = 1 << 9;
const C3: u64 = 1 << 14;
const ZF: u64 = 1 << 6;
const PF: u64 = 1 << 2;
const CF: u64 = 1;

/// Code that stores checked values in order at [`OUT`], with what each
/// should be, and the constants it loads at [`DATA`].
struct Checks {
    a: CodeAssembler,
    expected: Vec<(u128, &'static str)>,
    data: Vec<u64>,
}

impl Checks {
    fn constant(&mut self, value: u64) -> u64 {
        self.data.push(value);
        DATA + 8 * (self.data.len() as u64 - 1)
    }

    fn out(&self) -> u64 {
        OUT + 16 * self.expected.len() as u64
    }

    fn double(&mut self, value: f64) {
        let at = self.constant(value.to_bits());
        self.a.fld(qword_ptr(at)).unwrap();
    }

    fn integer(&mut self, value: i64) {
        let at = self.constant(value as u64);
        self.a.fild(qword_ptr(at)).unwrap();
    }

    fn control(&mut self, word: u16) {
        let at = self.constant(word.into());
        self.a.fldcw(word_ptr(at)).unwrap();
    }

    /// FSTP of ST(0) as a binary64.
    fn store_double(&mut self, value: f64, what: &'static str) {
        self.a.fstp(qword_ptr(self.out())).unwrap();
        self.expected.push((value.to_bits().into(), what));
    }

    /// FSTP of ST(0) at extended precision.
    fn store_extended(&mut self, significand: u64, top: u16, what: &'static str) {
        self.a.fstp(tword_ptr(self.out())).unwrap();
        self.expected
            .push((u128::from(significand) | u128::from(top) << 64, what));
    }

    fn integer_store(&mut self, value: i64, what: &'static str) {
        self.a.fistp(qword_ptr(self.out())).unwrap();
        self.expected.push((u128::from(value as u64), what));
    }

    fn gpr(&mut self, register: AsmRegister64, value: u64, what: &'static str) {
        self.a.mov(qword_ptr(self.out()), register).unwrap();
        self.expected.push((value.into(), what));
    }

    /// The status word's bits in `mask`, then clearing its exceptions.
    fn status(&mut self, mask: u64, value: u64, what: &'static str) {
        self.a.fnstsw(ax).unwrap();
        self.a.and(eax, mask as i32).unwrap();
        self.gpr(rax, value, what);
        self.a.fnclex().unwrap();
    }
}

/// Operands spread over magnitudes and signs, none whose results leave
/// binary64's normal range.
fn operands() -> impl Iterator<Item = (f64, f64)> {
    let mut random = XorShift(0x2545_f491_4f6c_dd1d);
    let mut next = move || {
        let seed = random.next();
        let exponent = (seed >> 52) % 80;
        let mantissa = seed & ((1 << 52) - 1);
        let sign = seed >> 63;
        f64::from_bits(sign << 63 | (1023 - 40 + exponent) << 52 | mantissa)
    };
    (0..24).map(move |_| (next(), next()))
}

fn arithmetic(c: &mut Checks) {
    c.control(0x27f);
    for (a, b) in operands() {
        for (op, value, what) in [
            (0, a + b, "FADD at double precision"),
            (1, a - b, "FSUB at double precision"),
            (2, a * b, "FMUL at double precision"),
            (3, a / b, "FDIV at double precision"),
        ] {
            c.double(a);
            c.double(b);
            match op {
                0 => c.a.faddp(st1, st0),
                1 => c.a.fsubp(st1, st0),
                2 => c.a.fmulp(st1, st0),
                _ => c.a.fdivp(st1, st0),
            }
            .unwrap();
            c.store_double(value, what);
        }
        c.double(a.abs());
        c.a.fsqrt().unwrap();
        c.store_double(a.abs().sqrt(), "FSQRT at double precision");
    }
    c.control(0x37f);
}

fn extended(c: &mut Checks) {
    c.a.fld1().unwrap();
    c.integer(3);
    c.a.fdivp(st1, st0).unwrap();
    c.store_extended(0xaaaa_aaaa_aaaa_aaab, 0x3ffd, "a third");
    c.control(0x07f);
    c.a.fld1().unwrap();
    c.integer(3);
    c.a.fdivp(st1, st0).unwrap();
    c.store_extended(0xaaaa_ab00_0000_0000, 0x3ffd, "a third at single precision");
    c.control(0x37f);
    c.integer(2);
    c.a.fsqrt().unwrap();
    c.store_extended(0xb504_f333_f9de_6484, 0x3fff, "the square root of two");
    c.a.fldpi().unwrap();
    c.store_extended(0xc90f_daa2_2168_c235, 0x4000, "FLDPI to nearest");
    c.control(0xf7f);
    c.a.fldpi().unwrap();
    c.store_extended(0xc90f_daa2_2168_c234, 0x4000, "FLDPI toward zero");
    c.control(0x37f);
    c.a.fldln2().unwrap();
    c.store_extended(0xb172_17f7_d1cf_79ac, 0x3ffe, "FLDLN2");

    for (value, rounded, what) in [
        (2.5, 2, "FISTP rounds to even"),
        (-2.5, -2, "FISTP of a negative half"),
        (3.5, 4, "FISTP rounds up to even"),
    ] {
        c.double(value);
        c.integer_store(rounded, what);
    }
    c.double(-2.9);
    c.a.fisttp(qword_ptr(c.out())).unwrap();
    c.expected
        .push((u128::from(-2i64 as u64), "FISTTP truncates"));
    c.status(PE, PE, "and is inexact");
    c.double(40000.0);
    c.a.fistp(word_ptr(c.out())).unwrap();
    c.expected.push((0x8000, "FISTP m16 out of range"));
    c.status(IE, IE, "raises invalid");

    c.integer(3);
    c.integer(10);
    c.a.fprem().unwrap();
    c.status(C0 | C1 | C3 | 1 << 10, C1 | C3, "FPREM's quotient bits");
    c.integer_store(1, "FPREM's remainder");
    c.a.fstp(st0).unwrap();
    c.integer(3);
    c.integer(11);
    c.a.fprem1().unwrap();
    c.status(C0 | C1 | C3, C0, "FPREM1's quotient bits");
    c.integer_store(-1, "FPREM1's remainder");
    c.a.fstp(st0).unwrap();
    c.control(0x77f);
    c.double(-0.5);
    c.a.frndint().unwrap();
    c.integer_store(-1, "FRNDINT down");
    c.control(0x37f);
    c.double(2.5);
    c.a.frndint().unwrap();
    c.integer_store(2, "FRNDINT to even");
    c.integer(3);
    c.double(1.5);
    c.a.fscale().unwrap();
    c.store_double(12.0, "FSCALE");
    c.a.fstp(st0).unwrap();
    c.integer(12);
    c.a.fxtract().unwrap();
    c.store_double(1.5, "FXTRACT's significand");
    c.store_double(3.0, "and exponent");
}

fn comparisons(c: &mut Checks) {
    c.integer(2);
    c.integer(1);
    c.a.fcom_2(st0, st1).unwrap();
    c.status(C0 | C3 | 1 << 10, C0, "FCOM of a lesser value");
    c.a.xor(eax, eax).unwrap();
    c.a.fcomi(st0, st1).unwrap();
    c.a.pushfq().unwrap();
    c.a.pop(rax).unwrap();
    c.a.and(eax, (ZF | PF | CF) as i32).unwrap();
    c.gpr(rax, CF, "FCOMI's EFLAGS");
    c.a.fcomi(st0, st1).unwrap();
    c.a.fcmovb(st0, st1).unwrap();
    c.integer_store(2, "FCMOVB taken");
    c.a.fstp(st0).unwrap();
    let nan = c.constant(f64::NAN.to_bits());
    c.a.fld(qword_ptr(nan)).unwrap();
    c.a.fld1().unwrap();
    c.a.fucomip(st0, st1).unwrap();
    c.a.setp(al).unwrap();
    c.a.setz(ah).unwrap();
    c.a.movzx(eax, ax).unwrap();
    c.gpr(rax, 0x0101, "FUCOMIP with a NaN");
    c.a.fstp(st0).unwrap();
    c.double(-0.0);
    c.a.fxam().unwrap();
    c.status(C0 | C1 | C3 | 1 << 10, C3 | C1, "FXAM of negative zero");
    c.a.fstp(st0).unwrap();
    c.a.fxam().unwrap();
    c.status(C0 | C3 | 1 << 10, C3 | C0, "FXAM of an empty register");
}

fn exceptions(c: &mut Checks) {
    c.a.fninit().unwrap();
    for _ in 0..9 {
        c.a.fld1().unwrap();
    }
    c.status(IE | SF | C1, IE | SF | C1, "a stack overflow");
    c.store_extended(0xc000_0000_0000_0000, 0xffff, "loads the indefinite");
    c.a.fninit().unwrap();
    c.double(1e300);
    c.a.fstp(dword_ptr(c.out())).unwrap();
    c.expected
        .push((f32::INFINITY.to_bits().into(), "FSTP m32 of an overflow"));
    c.status(OE | PE, OE | PE, "raises overflow");
    c.double(f64::from(f32::MIN_POSITIVE).next_down());
    c.a.fstp(dword_ptr(c.out())).unwrap();
    c.expected.push((
        f32::MIN_POSITIVE.to_bits().into(),
        "FSTP m32 up to a normal",
    ));
    c.status(UE | PE, PE, "raises no underflow");
    let signaling = c.constant(0x7ff0_0000_0000_0001);
    c.a.fld(qword_ptr(signaling)).unwrap();
    c.status(IE, IE, "FLD of a signaling NaN");
    c.store_double(f64::from_bits(0x7ff8_0000_0000_0001), "quietens it");
    let denormal = c.constant(1);
    c.a.fld(qword_ptr(denormal)).unwrap();
    c.status(DE, DE, "FLD of a denormal");
    c.store_double(f64::from_bits(1), "keeps its value");
}

fn transcendental(c: &mut Checks) {
    c.double(0.5);
    c.a.fsin().unwrap();
    c.store_double(0.5f64.sin(), "FSIN");
    c.double(0.5);
    c.a.fptan().unwrap();
    c.store_double(1.0, "FPTAN's one");
    c.store_double(0.5f64.tan(), "and tangent");
    c.integer(1);
    c.integer(1);
    c.a.fpatan().unwrap();
    c.store_double(std::f64::consts::FRAC_PI_4, "FPATAN");
    c.integer(1);
    c.integer(8);
    c.a.fyl2x().unwrap();
    c.store_double(3.0, "FYL2X");
    c.double(0.5);
    c.a.f2xm1().unwrap();
    c.store_double((0.5 * std::f64::consts::LN_2).exp_m1(), "F2XM1");
}

fn environment(c: &mut Checks) {
    c.a.fninit().unwrap();
    c.control(0x0f7a);
    c.a.fnstenv(ptr(SAVE)).unwrap();
    c.a.fnstcw(word_ptr(c.out())).unwrap();
    c.expected.push((0x0f7f, "FNSTENV masks every exception"));
    c.a.fldenv(ptr(SAVE)).unwrap();
    c.a.fnstcw(word_ptr(c.out())).unwrap();
    c.expected
        .push((0x0f7a, "FLDENV restores the control word"));
    c.control(0x37f);
    c.integer(7);
    c.a.fldz().unwrap();
    let mut at = c.a.create_label();
    c.a.set_label(&mut at).unwrap();
    c.a.fadd_2(st0, st1).unwrap();
    c.a.fnsave(ptr(SAVE)).unwrap();
    c.a.lea(rax, ptr(at)).unwrap();
    c.a.sub(eax, dword_ptr(SAVE + 12)).unwrap();
    c.gpr(rax, 0, "FNSAVE's instruction address");
    c.a.movzx(eax, word_ptr(SAVE + 18)).unwrap();
    c.gpr(rax, 0x0c1, "and opcode");
    c.a.fxam().unwrap();
    c.status(C0 | C3 | 1 << 10, C3 | C0, "FNSAVE initializes");
    c.a.frstor(ptr(SAVE)).unwrap();
    c.integer_store(7, "FRSTOR");

    // The 8087's and the 80287's control instructions, which a 387 ignores.
    c.control(0x37f);
    c.a.fneni().unwrap();
    c.a.fdisi().unwrap();
    c.a.fnsetpm().unwrap();
    c.a.fnstcw(word_ptr(c.out())).unwrap();
    c.expected
        .push((0x37f, "FNENI, FDISI and FNSETPM do nothing"));

    // RDTSC counting the machine's clock forward.
    c.a.rdtsc().unwrap();
    c.a.shl(rdx, 32).unwrap();
    c.a.or(rdx, rax).unwrap();
    c.a.mov(rcx, rdx).unwrap();
    c.a.rdtsc().unwrap();
    c.a.shl(rdx, 32).unwrap();
    c.a.or(rdx, rax).unwrap();
    c.a.sub(rdx, rcx).unwrap();
    c.a.test(rcx, rcx).unwrap();
    c.a.setne(al).unwrap();
    c.a.mov(rcx, 1i64 << 40).unwrap();
    c.a.cmp(rdx, rcx).unwrap();
    c.a.setb(ah).unwrap();
    c.a.movzx(eax, ax).unwrap();
    c.gpr(rax, 0x0101, "RDTSC counts the machine's clock forward");
    let mut again = c.a.create_label();
    c.a.xor(ecx, ecx).unwrap();
    c.a.xor(edi, edi).unwrap();
    c.a.mov(esi, 1000).unwrap();
    c.a.set_label(&mut again).unwrap();
    c.a.rdtsc().unwrap();
    c.a.shl(rdx, 32).unwrap();
    c.a.or(rdx, rax).unwrap();
    c.a.cmp(rcx, rdx).unwrap();
    c.a.adc(edi, 0).unwrap();
    c.a.mov(rcx, rdx).unwrap();
    c.a.dec(esi).unwrap();
    c.a.jnz(again).unwrap();
    c.gpr(rdi, 1000, "and never repeats");
}

fn program() -> Result<(Vec<u8>, Checks), IcedError> {
    let mut c = Checks {
        a: CodeAssembler::new(64)?,
        expected: Vec::new(),
        data: Vec::new(),
    };
    c.a.fninit()?;
    arithmetic(&mut c);
    extended(&mut c);
    comparisons(&mut c);
    exceptions(&mut c);
    transcendental(&mut c);
    environment(&mut c);
    c.a.hlt()?;
    let code = c.a.assemble(CODE)?;
    Ok((code, c))
}

fn ram(code: &[u8], data: &[u64]) -> Ram {
    let mut ram = Ram::new(1 << 20).unwrap();
    let memory = ram.as_mut_slice();
    memory[CODE as usize..][..code.len()].copy_from_slice(code);
    for (index, value) in data.iter().enumerate() {
        memory[DATA as usize + 8 * index..][..8].copy_from_slice(&value.to_le_bytes());
    }
    ram
}

#[test]
fn x87_instructions_match_their_references() {
    let (code, checks) = program().unwrap();
    for exact in [false, true] {
        let (_, _, memory) = run_x87(&code, &checks.data, exact);
        let stored = memory.as_chunks().0;
        for (index, &(value, what)) in checks.expected.iter().enumerate() {
            let stored = u128::from_le_bytes(stored[index]);
            assert_eq!(stored, value, "{what}: {stored:#x}, not {value:#x}");
        }
    }
}

/// Runs `code` with `data` at [`DATA`], lowered or with every x87 operation
/// on the helper: the unit, RAX and what the code stored at [`OUT`].
fn run_x87(code: &[u8], data: &[u64], exact: bool) -> (thufur_x86::fpu::Fpu, u64, Vec<u8>) {
    let mut ram = ram(code, data);
    let frontend = X86 {
        exact_x87: exact,
        ..X86::default()
    };
    // Blocks of 64 lowered x87 instructions outgrow a smaller cache's regions.
    let (state, _, _) = common::run(&mut ram, frontend, 16 << 20, |state| {
        (state.rip, state.regs[4]) = (CODE, STACK);
        set_tsc(state, 1_000_000_000);
    });
    let out = ram.as_slice()[OUT as usize..][..0x1000].to_vec();
    (state.fpu, state.regs[0], out)
}

/// Random x87 code over zeros, denormals, infinities, NaNs, values near a
/// rounding's halfway point, integers of 64 bits and every masked control
/// word leaves the same unit, words and stores lowered as on the helper.
#[test]
fn lowered_x87_matches_the_helper() {
    let mut random = XorShift(0x9e37_79b9_7f4a_7c15);
    for program in 0..16 {
        let mut data: Vec<u64> = (0..64)
            .map(|slot| {
                let r = random.next();
                let single = |r: u64| -> u64 {
                    let exponent = match r % 7 {
                        0 => 0,
                        1 => 0xff,
                        2 => 1 + r % 4,
                        _ => 127 - 20 + (r >> 8) % 40,
                    };
                    (r >> 63) << 31 | exponent << 23 | (r >> 20) & 0x7f_ffff
                };
                match slot % 4 {
                    // Two binary32 values.
                    0 | 1 => single(r) | single(random.next()) << 32,
                    // A binary64, often with all 53 bits.
                    2 => {
                        let exponent = match r % 9 {
                            0 => 0,
                            1 => 0x7ff,
                            2 => 1 + r % 4,
                            // Half a unit in the last place of the others,
                            // which rounds sums half way.
                            3 => 1023 - 30 - 53 + (r >> 8) % 60,
                            _ => 1023 - 30 + (r >> 8) % 60,
                        };
                        let mantissa = match (r >> 4) % 3 {
                            _ if r % 9 == 3 => 0,
                            0 => (r >> 12) & 0x7f_ffff << 29 | 1 << 28,
                            _ => random.next() & ((1 << 52) - 1),
                        };
                        (r >> 63) << 63 | exponent << 52 | mantissa
                    }
                    // An integer, or zero.
                    _ if r.is_multiple_of(5) => 0,
                    _ => r >> (r % 50),
                }
            })
            .collect();
        let words = [
            0x23f, 0x23f, 0x23f, 0x27f, 0x37f, 0x03f, 0x63f, 0xa3f, 0xe3f,
        ];
        let controls = data.len();
        data.extend(words.iter().map(|&word| word as u64));
        let mut a = CodeAssembler::new(64).unwrap();
        a.fninit().unwrap();
        a.fldcw(word_ptr(DATA + 8 * controls as u64)).unwrap();
        let mut out = 0;
        for _ in 0..200 {
            let r = random.next();
            let d = DATA + 8 * (r % 64) + 4 * (r >> 6 & 1);
            let q = DATA + 8 * (r % 64);
            let i = (r >> 8) as usize % 8;
            let st = [st0, st1, st2, st3, st4, st5, st6, st7][i];
            let o = OUT + 8 * (out % 500);
            match r >> 16 & 31 {
                0..=3 => a.fld(dword_ptr(d)),
                4 | 5 => a.fld(qword_ptr(q)),
                6 => a.fld(st),
                7 => a.fild(qword_ptr(q)),
                8 => a.fadd(dword_ptr(d)),
                9 => a.fmul(dword_ptr(d)),
                10 => a.fsub(dword_ptr(d)),
                11 => a.fsubr(dword_ptr(d)),
                12 => a.fmul(qword_ptr(q)),
                13 => a.fadd(qword_ptr(q)),
                14 => a.fadd_2(st0, st),
                15 => a.fmul_2(st, st0),
                16 => a.fsubp(st, st0),
                17 => a.fsubrp(st, st0),
                18 => a.fmulp(st, st0),
                19 => a.faddp(st, st0),
                20 => a.fdiv(dword_ptr(d)),
                21 | 22 => {
                    out += 1;
                    match r % 2 {
                        0 => a.fstp(dword_ptr(o)),
                        _ => a.fst(dword_ptr(o)),
                    }
                }
                23 => {
                    out += 1;
                    match r % 2 {
                        0 => a.fstp(qword_ptr(o)),
                        _ => a.fst(qword_ptr(o)),
                    }
                }
                24 => a.fstp(st),
                25 => a.fst(st),
                26 => a.fcom(dword_ptr(d)),
                27 => a.fcomp(qword_ptr(q)),
                28 => a.fcom_2(st0, st),
                29 => a.fcompp(),
                30 => {
                    out += 1;
                    a.fnstsw(ax).unwrap();
                    a.mov(word_ptr(o), ax)
                }
                _ => {
                    let word = r % words.len() as u64;
                    a.fldcw(word_ptr(DATA + 8 * (controls as u64 + word)))
                }
            }
            .unwrap();
        }
        a.fnstsw(ax).unwrap();
        a.hlt().unwrap();
        let code = a.assemble(CODE).unwrap();
        let (lowered, word, stored) = run_x87(&code, &data, false);
        let (exact, exact_word, exact_stored) = run_x87(&code, &data, true);
        let what = format!("program {program}");
        assert_eq!(
            (lowered.fsw, lowered.ftw, lowered.fcw, lowered.st),
            (exact.fsw, exact.ftw, exact.fcw, exact.st),
            "{what}"
        );
        assert_eq!(word, exact_word, "{what}");
        assert!(stored == exact_stored, "{what}: stores differ");
    }
}
