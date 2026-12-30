//! Values live in 64-bit registers with upper bits undefined, so patterns
//! extend narrow values only where upper bits matter.
mod vector;

use super::{
    Access, Arg, FAULT, Fix, JUMP_ADDRESS_BITS, JUMP_PAGE_BITS, LOOKUP, Operand, PAGE_BITS,
    REQUESTED, Reg, Slots, TLB_ENTRIES, TLBS, jump_set,
};
use crate::{
    Entry, FAULTED, Head, Jump, Signals,
    ir::{Array, Atomic, Binary, Condition, CryptoOp, Type, Unary},
    os::{self, Feature},
};
use std::{mem::offset_of, sync::LazyLock};
pub use vector::{control, exceptions};

pub(crate) type Enter = extern "C" fn(*mut Head, *const u8) -> u64;

/// Whether hardware implements FPCR's default NaN and underflow semantics.
pub const NATIVE_FPCR: bool = true;

pub(crate) fn native_aes() -> bool {
    std::arch::is_aarch64_feature_detected!("aes")
}

pub(crate) fn native_polynomial() -> bool {
    std::arch::is_aarch64_feature_detected!("pmull")
}

pub fn native_crypto(op: CryptoOp) -> bool {
    use CryptoOp::*;
    match op {
        Sm3PartW1 | Sm3PartW2 | Sm3Tt { .. } | Sm4E | Sm4EKey => {
            std::arch::is_aarch64_feature_detected!("sm4")
        }
        Sha512H | Sha512H2 | Sha512Su0 | Sha512Su1 => {
            std::arch::is_aarch64_feature_detected!("sha3")
        }
        _ => std::arch::is_aarch64_feature_detected!("sha2"),
    }
}

pub type Link = u32;
pub fn unlinked(_: u64) -> Link {
    UNLINKED
}
pub const ARITHMETIC_PRESERVES_FLAGS: bool = true;

pub const CONTEXT: Reg = 19;
/// Registers for pinned CPU-state fields, the callee-saved ones first.
pub const PINNED: [Reg; 20] = [
    20, 21, 22, 23, 24, 25, 26, 27, 28, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];
pub const TEMPS: [Reg; 5] = [0, 1, 2, 3, 4];
pub const RESULT: Reg = 0;
/// Scratch registers within one pattern; x18 is the platform's.
pub(crate) const S0: Reg = 16;
const S1: Reg = 17;
const S2: Reg = 30;
const ZR: Reg = 31;
const SP: Reg = 31;
const NE: u32 = 1;
const LS: u32 = 9;
const FRAME: i32 = 14;
const MRS_FPCR: u32 = 0xd53b_4400;
const MSR_FPCR: u32 = 0xd51b_4400;
const MRS_FPSR: u32 = 0xd53b_4420;
const MSR_FPSR: u32 = 0xd51b_4420;
/// How far into the context a load reaches without an address computation,
/// which bounds where its tables lie.
pub const OFFSETS: usize = 4095 * 8;
const REACH: usize = 128 << 20;
/// An exit not linked yet: a B to the next instruction.
pub const UNLINKED: u32 = 0x1400_0001;

pub fn exchange16(at: *mut u8, expected: u128, new: u128) -> u128 {
    let (mut low, mut high) = (expected as u64, (expected >> 64) as u64);
    // SAFETY: The caller names aligned guest memory, which outlives this
    // access; CASPAL reaches nothing else.
    unsafe {
        std::arch::asm!(
            // Like the code it emits, the translator needs FEAT_LSE, which
            // a Linux target's baseline lacks.
            ".arch_extension lse",
            "caspal x0, x1, x2, x3, [{at}]",
            at = in(reg) at,
            inout("x0") low,
            inout("x1") high,
            in("x2") new as u64,
            in("x3") (new >> 64) as u64,
            options(nostack),
        );
    }
    u128::from(high) << 64 | u128::from(low)
}

pub fn fpcr() -> u64 {
    let value: u64;
    // SAFETY: Reading FPCR changes nothing.
    unsafe { std::arch::asm!("mrs {}, fpcr", out(reg) value, options(nomem, nostack)) };
    value
}

pub fn set_fpcr(value: u64) {
    // SAFETY: Only floating-point results depend on it, and the caller's
    // value is one this thread held.
    unsafe { std::arch::asm!("msr fpcr, {}", in(reg) value, options(nomem, nostack)) };
}

pub fn counter() -> u64 {
    let value: u64;
    // SAFETY: CNTVCT_EL0 is readable at EL0 and changes nothing.
    unsafe { std::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nostack)) };
    value
}

pub fn counter_frequency() -> u64 {
    let value: u64;
    // SAFETY: CNTFRQ_EL0 is readable at EL0 and changes nothing.
    unsafe { std::arch::asm!("mrs {}, cntfrq_el0", out(reg) value, options(nomem, nostack)) };
    value
}

pub fn callee_saved(reg: Reg) -> bool {
    (19..=28).contains(&reg)
}

pub fn probe() -> Result<(), String> {
    for feature in [Feature::Lrcpc, Feature::Lse] {
        if !os::has(feature) {
            return Err(format!("TSO ordering needs {}", feature.name()));
        }
    }
    Ok(())
}

pub fn jump(site: u64, target: u64) -> Option<u32> {
    let displacement = target.wrapping_sub(site) as i64;
    (displacement.unsigned_abs() < REACH as u64 && displacement & 3 == 0)
        .then_some(0x1400_0000 | ((displacement >> 2) as u32 & 0x3ff_ffff))
}

/// Where a span's routines are, each reached with a branch. Leaving: with
/// the reason in x0. The others: for a lookup of the address in S0, from
/// the exit in S1 for `exit`; a search for that address's translation in
/// the mode key in S1; a return for the vCPU's signals or a fault's, at the
/// address in S0; a raise of the fault in S0 at the address in S1; and the
/// slow paths.
#[derive(Clone, Copy, Debug, Default)]
pub struct Routines {
    pub leave: u64,
    pub lookup: u64,
    pub search: u64,
    pub exit: u64,
    pub request: u64,
    pub fault: u64,
    pub raise: u64,
    pub load: u64,
    pub store: u64,
    pub exchange: u64,
    pub atomic: u64,
}

#[derive(Clone, Copy)]
pub struct Label(usize);

pub struct Asm {
    code: Vec<u32>,
    base: u64,
    tlb: u32,
    jumps: u32,
    mode: u64,
    routines: Routines,
    /// The pinned registers the block holds values in, with the context
    /// offsets of their fields, which routines that store the pinned
    /// registers must find holding those fields again.
    unused: Vec<(u32, Reg)>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, Label, bool)>,
    pool: Vec<(u128, Label)>,
}

fn sf(wide: bool) -> u32 {
    u32::from(wide) << 31
}

fn log2(ty: Type) -> u32 {
    ty.bytes().trailing_zeros()
}

fn condition(condition: Condition) -> u32 {
    match condition {
        Condition::Eq => 0,
        Condition::Ne => 1,
        Condition::Uge => 2,
        Condition::Ult => 3,
        Condition::Ugt => 8,
        Condition::Ule => 9,
        Condition::Sge => 10,
        Condition::Slt => 11,
        Condition::Sgt => 12,
        Condition::Sle => 13,
    }
}

/// `value` as a logical instruction's N, immr and imms, where they can hold
/// it: a rotated run of ones in an element repeated across the register. A
/// narrow one's upper bits do not matter.
fn logical(value: u64, wide: bool) -> Option<u32> {
    let value = if wide {
        value
    } else {
        (value & 0xffff_ffff) | value << 32
    };
    if value == 0 || value == u64::MAX {
        return None;
    }
    let mut size = 64;
    while size > 2 {
        let half = size / 2;
        let mask = (1u64 << half) - 1;
        if value & mask != value >> half & mask {
            break;
        }
        size = half;
    }
    let mask = u64::MAX >> (64 - size);
    let element = value & mask;
    let ones = element.count_ones();
    let run = (1u64 << ones) - 1;
    let rotation = (0..size).find(|&by| {
        let rotated = (element >> by | element << ((size - by) % size)) & mask;
        rotated == run
    })?;
    let immr = (size - rotation) % size;
    let imms = (!(2 * size - 1) & 0x3f) | (ones - 1);
    Some(u32::from(size == 64) << 12 | immr << 6 | imms)
}

fn sign(value: u64, bits: u32) -> i64 {
    ((value << (64 - bits)) as i64) >> (64 - bits)
}

fn r(reg: Reg) -> u32 {
    u32::from(reg)
}

impl Asm {
    pub fn new(base: u64, tlb: u32, jumps: u32, mode: u64, routines: Routines) -> Self {
        Self {
            code: Vec::new(),
            base,
            tlb,
            jumps,
            mode,
            routines,
            unused: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
            pool: Vec::new(),
        }
    }

    fn emit(&mut self, word: u32) {
        self.code.push(word);
    }

    pub fn take_unused(&mut self, unused: &[(u32, Reg)]) {
        self.unused = unused.to_vec();
    }

    /// Branches, or with `call` branches with link, to a routine that may
    /// store the pinned registers: the unused ones first hold their fields
    /// again. It touches no register a routine takes its arguments in.
    fn enter_routine(&mut self, routine: u64, call: bool) {
        for index in 0..self.unused.len() {
            let (offset, reg) = self.unused[index];
            self.memory(false, 3, reg, CONTEXT, offset);
        }
        match call {
            true => self.call_routine(routine),
            false => self.branch_to(routine),
        }
    }

    fn here(&self) -> u64 {
        self.base + 4 * self.code.len() as u64
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    pub fn bind(&mut self, label: Label) {
        self.labels[label.0] = Some(self.code.len());
    }

    fn branch(&mut self, label: Label) {
        self.fixups.push((self.code.len(), label, false));
        self.emit(0x1400_0000);
    }

    fn branch_short(&mut self, word: u32, label: Label) {
        self.fixups.push((self.code.len(), label, true));
        self.emit(word);
    }

    fn branch_to(&mut self, target: u64) {
        if let Some(word) = jump(self.here(), target) {
            self.emit(word);
        } else {
            self.mov_imm(S0, target);
            self.emit(0xd61f_0000 | r(S0) << 5);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.place_pool();
        for &(at, label, short) in &self.fixups {
            let to = self.labels[label.0].expect("a bound label");
            let offset = to as i64 - at as i64;
            self.code[at] |= match short {
                false => offset as u32 & 0x3ff_ffff,
                true => {
                    assert!(offset.unsigned_abs() < 1 << 18, "a short branch's reach");
                    (offset as u32 & 0x7_ffff) << 5
                }
            };
        }
        self.code
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect()
    }

    pub fn mov(&mut self, rd: Reg, rn: Reg) {
        if rd != rn {
            self.emit(0xaa00_03e0 | r(rn) << 16 | r(rd));
        }
    }

    fn mov_w(&mut self, rd: Reg, rn: Reg) {
        self.emit(0x2a00_03e0 | r(rn) << 16 | r(rd));
    }

    pub fn mov_imm(&mut self, rd: Reg, value: u64) {
        let half = |i: u32| (value >> (16 * i)) & 0xffff;
        let ones = (0..4).filter(|&i| half(i) == 0xffff).count();
        let zeros = (0..4).filter(|&i| half(i) == 0).count();
        // MOVN when more halves are all ones than zero, else MOVZ, then MOVK.
        let (fill, first) = match ones > zeros {
            true => (0xffff, 0x9280_0000),
            false => (0, 0xd280_0000),
        };
        let mut started = false;
        for i in 0..4 {
            let h = half(i);
            if h == fill {
                continue;
            }
            let (op, imm) = match started {
                false if fill != 0 => (first, !h & 0xffff),
                false => (first, h),
                true => (0xf280_0000, h),
            };
            self.emit(op | i << 21 | (imm as u32) << 5 | r(rd));
            started = true;
        }
        if !started {
            self.emit(first | r(rd));
        }
    }

    fn add_imm(&mut self, rd: Reg, rn: Reg, value: u64) {
        assert!(value < 1 << 24, "an immediate below 2^24");
        let (low, high) = ((value & 0xfff) as u32, (value >> 12) as u32);
        let mut source = rn;
        if high != 0 {
            self.emit(0x9140_0000 | high << 10 | r(source) << 5 | r(rd));
            source = rd;
        }
        if low != 0 || high == 0 {
            self.emit(0x9100_0000 | low << 10 | r(source) << 5 | r(rd));
        }
    }

    fn memory(&mut self, store: bool, size: u32, rt: Reg, base: Reg, offset: u32) {
        let op = if store { 0x3900_0000 } else { 0x3940_0000 } | size << 30;
        let scaled = offset >> size;
        if offset & ((1 << size) - 1) == 0 && scaled < 4096 {
            self.emit(op | scaled << 10 | r(base) << 5 | r(rt));
        } else {
            self.add_imm(S1, base, u64::from(offset));
            self.emit(op | r(S1) << 5 | r(rt));
        }
    }

    pub fn context_at(
        &mut self,
        store: bool,
        ty: Type,
        rt: Operand,
        index: Reg,
        array: Array,
        state: u32,
    ) {
        let rt = self.register(rt, S0);
        let mask = logical(u64::from(array.count() - 1), true).expect("an array's index mask");
        // AND S1, index, #(count - 1); ADD S1, CONTEXT, S1, LSL #shift.
        self.emit(0x9200_0000 | mask << 10 | r(index) << 5 | r(S1));
        let shift = array.stride_shift();
        self.emit(0x8b00_0000 | r(S1) << 16 | shift << 10 | r(CONTEXT) << 5 | r(S1));
        self.memory(store, log2(ty), rt, S1, state + array.offset);
    }

    pub fn branch_zero(&mut self, reg: Reg, label: Label) {
        self.branch_short(0xb400_0000 | r(reg), label);
    }

    pub fn load_context(&mut self, ty: Type, rd: Reg, offset: u32) {
        self.memory(false, log2(ty), rd, CONTEXT, offset);
    }

    pub fn store_context(&mut self, ty: Type, value: Operand, offset: u32) {
        let value = self.register(value, S0);
        self.memory(true, log2(ty), value, CONTEXT, offset);
    }

    fn register(&mut self, operand: Operand, scratch: Reg) -> Reg {
        match operand {
            Operand::Reg(reg) => reg,
            Operand::Imm(value) => {
                self.mov_imm(scratch, value);
                scratch
            }
        }
    }

    fn bitfield(&mut self, signed: bool, wide: bool, rd: Reg, rn: Reg, immr: u32, imms: u32) {
        let base = match (signed, wide) {
            (false, false) => 0x5300_0000,
            (false, true) => 0xd340_0000,
            (true, false) => 0x1300_0000,
            (true, true) => 0x9340_0000,
        };
        self.emit(base | immr << 16 | imms << 10 | r(rn) << 5 | r(rd));
    }

    pub fn extend(&mut self, signed: bool, from: Type, rd: Reg, rn: Reg) {
        let bits = 8 * u32::from(from.bytes());
        match (signed, from) {
            (_, Type::I64) => self.mov(rd, rn),
            (false, Type::I32) => self.mov_w(rd, rn),
            (false, _) => self.bitfield(false, false, rd, rn, 0, bits - 1),
            (true, _) => self.bitfield(true, true, rd, rn, 0, bits - 1),
        }
    }

    fn widened(&mut self, signed: bool, ty: Type, a: Reg, scratch: Reg) -> Reg {
        match ty {
            Type::I8 | Type::I16 => {
                self.extend(signed, ty, scratch, a);
                scratch
            }
            Type::I32 | Type::I64 => a,
        }
    }

    pub fn binary(&mut self, op: Binary, ty: Type, rd: Reg, a: Reg, b: Operand) {
        let wide = ty == Type::I64;
        let bits = 8 * u32::from(ty.bytes());
        let b = match b {
            Operand::Reg(b) => b,
            Operand::Imm(imm) => {
                let signed = sign(imm, bits);
                match op {
                    Binary::Add | Binary::Sub if signed.unsigned_abs() < 4096 => {
                        let subtract = matches!(op, Binary::Sub) != (signed < 0);
                        let base = if subtract { 0x5100_0000 } else { 0x1100_0000 };
                        let imm = signed.unsigned_abs() as u32;
                        return self.emit(base | sf(wide) | imm << 10 | r(a) << 5 | r(rd));
                    }
                    Binary::Shl | Binary::Shr | Binary::Sar => {
                        return self.shift(op, ty, rd, a, imm as u32 & (bits - 1));
                    }
                    Binary::And | Binary::Or | Binary::Xor if logical(imm, wide).is_some() => {
                        let base = match op {
                            Binary::And => 0x1200_0000,
                            Binary::Or => 0x3200_0000,
                            _ => 0x5200_0000,
                        };
                        let encoded = logical(imm, wide).unwrap_or(0);
                        return self.emit(base | sf(wide) | encoded << 10 | r(a) << 5 | r(rd));
                    }
                    Binary::Ror => {
                        // EXTR of the value with itself.
                        let base = if wide { 0x93c0_0000 } else { 0x1380_0000 };
                        let count = imm as u32 & (bits - 1);
                        return self.emit(base | r(a) << 16 | count << 10 | r(a) << 5 | r(rd));
                    }
                    _ => {
                        self.mov_imm(S0, imm);
                        S0
                    }
                }
            }
        };
        let base = match op {
            Binary::Add => 0x0b00_0000,
            Binary::Sub => 0x4b00_0000,
            Binary::And => 0x0a00_0000,
            Binary::Or => 0x2a00_0000,
            Binary::Xor => 0x4a00_0000,
            Binary::Mul => 0x1b00_7c00,
            Binary::Shl => 0x1ac0_2000,
            Binary::Shr => 0x1ac0_2400,
            Binary::Sar => 0x1ac0_2800,
            Binary::Ror => 0x1ac0_2c00,
            Binary::MulHighUnsigned => {
                return self.emit(0x9bc0_7c00 | r(b) << 16 | r(a) << 5 | r(rd));
            }
            Binary::MulHighSigned => {
                return self.emit(0x9b40_7c00 | r(b) << 16 | r(a) << 5 | r(rd));
            }
            Binary::DivUnsigned => 0x1ac0_0800,
            Binary::DivSigned => 0x1ac0_0c00,
        };
        let signed = matches!(op, Binary::Sar | Binary::DivSigned);
        let (a, b) = match op {
            Binary::Shr | Binary::Sar => (self.widened(signed, ty, a, S1), b),
            Binary::DivUnsigned | Binary::DivSigned => (
                self.widened(signed, ty, a, S1),
                self.widened(signed, ty, b, S0),
            ),
            _ => (a, b),
        };
        self.emit(base | sf(wide) | r(b) << 16 | r(a) << 5 | r(rd));
    }

    pub fn add_shifted(&mut self, ty: Type, rd: Reg, a: Reg, b: Reg, amount: u8) {
        let amount = u32::from(amount);
        self.emit(
            0x0b00_0000 | sf(ty == Type::I64) | r(b) << 16 | amount << 10 | r(a) << 5 | r(rd),
        );
    }

    pub fn unary(&mut self, op: Unary, ty: Type, rd: Reg, rn: Reg) {
        let wide = sf(ty == Type::I64);
        match op {
            Unary::Neg => self.emit(0x4b00_03e0 | wide | r(rn) << 16 | r(rd)),
            Unary::Not => self.emit(0x2a20_03e0 | wide | r(rn) << 16 | r(rd)),
            Unary::ReverseBits => self.emit(0x5ac0_0000 | wide | r(rn) << 5 | r(rd)),
            Unary::LeadingZeros => self.emit(0x5ac0_1000 | wide | r(rn) << 5 | r(rd)),
            Unary::TrailingZeros => {
                self.unary(Unary::ReverseBits, ty, S0, rn);
                self.unary(Unary::LeadingZeros, ty, rd, S0);
            }
            Unary::Swap => {
                let rev = if ty == Type::I64 {
                    0xdac0_0c00
                } else {
                    0x5ac0_0800
                };
                self.emit(rev | r(rn) << 5 | r(rd));
            }
            Unary::PopCount => {
                // FMOV to v0, CNT of its bytes, ADDV and FMOV back.
                let fmov = if ty == Type::I64 {
                    0x9e67_0000
                } else {
                    0x1e27_0000
                };
                self.emit(fmov | r(rn) << 5);
                self.emit(0x0e20_5800);
                self.emit(0x0e31_b800);
                self.emit(0x1e26_0000 | r(rd));
            }
        }
    }

    pub fn counter(&mut self, rd: Reg) {
        let last = offset_of!(Head, counter) as u32;
        self.memory(false, 3, S0, CONTEXT, last);
        // ISB keeps the counter read after a guest lock acquisition.
        self.emit(0xd503_3fdf);
        let again = self.label();
        self.bind(again);
        self.emit(0xd53b_e040 | r(rd));
        // CMP, then B.LS.
        self.emit(0xeb00_001f | r(S0) << 16 | r(rd) << 5);
        self.branch_short(0x5400_0009, again);
        self.memory(true, 3, rd, CONTEXT, last);
    }

    pub fn crc32c(&mut self, size: Type, rd: Reg, crc: Reg, data: Reg) {
        let wide = sf(size == Type::I64);
        self.emit(0x1ac0_5000 | wide | log2(size) << 10 | r(data) << 16 | r(crc) << 5 | r(rd));
    }

    pub fn raised(&mut self, rd: Reg) {
        self.emit(MRS_FPSR | r(rd));
        self.mov_imm(S0, 0x9f);
        self.emit(0x0a00_0000 | r(S0) << 16 | r(rd) << 5 | r(rd));
    }

    /// DMB ISH.
    pub fn fence(&mut self) {
        self.emit(0xd503_3bbf);
    }

    pub fn always(&mut self) -> Label {
        let label = self.label();
        self.branch(label);
        label
    }

    fn shift(&mut self, op: Binary, ty: Type, rd: Reg, a: Reg, count: u32) {
        let wide = ty == Type::I64;
        let width = if wide { 64 } else { 32 };
        match op {
            Binary::Shl => self.bitfield(
                false,
                wide,
                rd,
                a,
                (width - count) % width,
                width - 1 - count,
            ),
            _ => {
                let signed = matches!(op, Binary::Sar);
                let a = self.widened(signed, ty, a, S1);
                self.bitfield(signed, wide, rd, a, count, width - 1);
            }
        }
    }

    pub fn compare(&mut self, cc: Condition, ty: Type, rd: Option<Reg>, a: Reg, b: Operand) {
        let signed = matches!(
            cc,
            Condition::Slt | Condition::Sle | Condition::Sgt | Condition::Sge
        );
        let wide = ty == Type::I64;
        let bits = 8 * u32::from(ty.bytes());
        let a = self.widened(signed, ty, a, S1);
        let b = match b {
            Operand::Imm(imm) => {
                let value = match (ty, signed) {
                    (Type::I64, _) => imm,
                    (Type::I32, _) => imm & 0xffff_ffff,
                    (_, true) => sign(imm, bits) as u64 & 0xffff_ffff,
                    (_, false) => imm & ((1 << bits) - 1),
                };
                if value < 4096 {
                    let value = value as u32;
                    self.emit(0x7100_0000 | sf(wide) | value << 10 | r(a) << 5 | r(ZR));
                    None
                } else {
                    self.mov_imm(S0, value);
                    Some(S0)
                }
            }
            Operand::Reg(b) => Some(self.widened(signed, ty, b, S0)),
        };
        if let Some(b) = b {
            self.emit(0x6b00_0000 | sf(wide) | r(b) << 16 | r(a) << 5 | r(ZR));
        }
        if let Some(rd) = rd {
            self.emit(0x1a9f_07e0 | (condition(cc) ^ 1) << 12 | r(rd));
        }
    }

    pub fn branch_if(&mut self, cc: Condition) -> Label {
        let label = self.label();
        self.branch_short(0x5400_0000 | condition(cc), label);
        label
    }

    fn test8(&mut self, reg: Reg) {
        self.emit(0x7200_1c00 | r(reg) << 5 | r(ZR));
    }

    pub fn insert(&mut self, rd: Reg, base: Reg, value: Reg, shift: u8, ty: Type) {
        let value = if rd == value && rd != base {
            self.mov(S0, value);
            S0
        } else {
            value
        };
        self.mov(rd, base);
        let (shift, bits) = (u32::from(shift), 8 * u32::from(ty.bytes()));
        // BFM with the rotation that places the low bits.
        let immr = (64 - shift) % 64;
        self.emit(0xb340_0000 | immr << 16 | (bits - 1) << 10 | r(value) << 5 | r(rd));
    }

    pub fn select(&mut self, rd: Reg, c: Reg, a: Operand, b: Operand) {
        let a = self.register(a, S0);
        let b = self.register(b, S1);
        self.test8(c);
        self.emit(0x9a80_0000 | r(b) << 16 | NE << 12 | r(a) << 5 | r(rd));
    }

    /// The TLB entry of the access of `size` bytes at `address`, with the
    /// branch to the slow path on a miss; leaves the entry's addend in S1.
    /// The next page's tag never matches an entry indexed by this one, so a
    /// page-crossing access misses; with `granule`, an access that LDAPR and
    /// STLR cannot make takes the slow path too: with FEAT_LSE2 one that
    /// crosses 16 bytes, else any unaligned one.
    fn lookup(&mut self, address: Reg, size: u8, write: bool, granule: bool) -> Label {
        let tlb = self.tlb;
        let tag = match write {
            true => offset_of!(Entry, write),
            false => offset_of!(Entry, read),
        } as u32;
        let index = TLB_ENTRIES.trailing_zeros();
        let shift = size_of::<[Entry; TLBS]>().trailing_zeros();
        let granule = granule && size > 1;
        if granule {
            static LSE2: LazyLock<bool> = LazyLock::new(|| os::has(Feature::Lse2));
            // Whether the access stays within its 16 bytes or its own size,
            // which the tag's comparison below joins; it then stays within
            // the page.
            let bytes = if *LSE2 { 16 } else { u32::from(size) };
            let bits = bytes.trailing_zeros();
            self.emit(0x9240_0000 | (bits - 1) << 10 | r(address) << 5 | r(S2));
            self.emit(0xf100_0000 | (bytes - u32::from(size)) << 10 | r(S2) << 5 | r(ZR));
            self.bitfield(false, true, S0, address, PAGE_BITS, 63);
        } else if size > 1 {
            self.add_imm(S0, address, u64::from(size) - 1);
            self.bitfield(false, true, S0, S0, PAGE_BITS, 63);
        } else {
            self.bitfield(false, true, S0, address, PAGE_BITS, 63);
        }
        self.bitfield(false, true, S1, address, PAGE_BITS, PAGE_BITS + index - 1);
        self.emit(0x8b00_0000 | r(S1) << 16 | shift << 10 | r(CONTEXT) << 5 | r(S1));
        self.memory(false, 3, S2, S1, tlb + tag);
        match granule {
            // CCMP where it stays within them, else NE.
            true => self.emit(0xfa40_0000 | r(S0) << 16 | LS << 12 | r(S2) << 5),
            false => self.emit(0xeb00_0000 | r(S0) << 16 | r(S2) << 5 | r(ZR)),
        }
        let slow = self.label();
        self.branch_short(0x5400_0000 | NE, slow);
        self.memory(false, 3, S1, S1, tlb + offset_of!(Entry, addend) as u32);
        slow
    }

    pub fn guest_load(&mut self, ty: Type, rd: Reg, address: Reg) -> (Label, Label) {
        let slow = self.lookup(address, ty.bytes(), false, true);
        self.emit(0x8b00_0000 | r(S1) << 16 | r(address) << 5 | r(S1));
        self.emit(0x38bf_c000 | log2(ty) << 30 | r(S1) << 5 | r(rd));
        let join = self.label();
        self.bind(join);
        (slow, join)
    }

    pub fn guest_store(&mut self, ty: Type, address: Reg, value: Operand) -> (Label, Label) {
        let slow = self.lookup(address, ty.bytes(), true, true);
        let value = self.register(value, S0);
        self.emit(0x8b00_0000 | r(S1) << 16 | r(address) << 5 | r(S1));
        self.emit(0x089f_fc00 | log2(ty) << 30 | r(S1) << 5 | r(value));
        let join = self.label();
        self.bind(join);
        (slow, join)
    }

    fn atomic_lookup(&mut self, ty: Type, address: Reg) -> Label {
        let slow = self.lookup(address, ty.bytes(), true, false);
        let size = log2(ty);
        if size != 0 {
            // TST of the address's low bits.
            self.emit(0xf240_0000 | (size - 1) << 10 | r(address) << 5 | r(ZR));
            self.branch_short(0x5400_0000 | NE, slow);
        }
        self.emit(0x8b00_0000 | r(S1) << 16 | r(address) << 5 | r(S1));
        slow
    }

    /// `rd` must not alias any operand.
    pub fn guest_exchange(
        &mut self,
        ty: Type,
        rd: Reg,
        address: Reg,
        expected: Reg,
        new: Reg,
    ) -> (Label, Label) {
        let slow = self.atomic_lookup(ty, address);
        self.mov(rd, expected);
        self.emit(0x08e0_fc00 | log2(ty) << 30 | r(rd) << 16 | r(S1) << 5 | r(new));
        let join = self.label();
        self.bind(join);
        (slow, join)
    }

    /// An acquiring and releasing LSE operation into `rd`, which holds none
    /// of the operands. The opcodes follow the order of `Atomic::ALL`.
    pub fn guest_atomic(
        &mut self,
        op: Atomic,
        ty: Type,
        rd: Reg,
        address: Reg,
        operand: Reg,
    ) -> (Label, Label) {
        let slow = self.atomic_lookup(ty, address);
        let op = (op as u32) << 12;
        self.emit(0x38e0_0000 | log2(ty) << 30 | r(operand) << 16 | op | r(S1) << 5 | r(rd));
        let join = self.label();
        self.bind(join);
        (slow, join)
    }

    /// A load's result is written only after the fault branch, since `rd` may
    /// be a pinned register needed on retry.
    pub fn slow_path(
        &mut self,
        (slow, join): (Label, Label),
        access: Access,
        (held, saves): (Slots, Slots),
        pc: u64,
        fixes: &[(Reg, Fix)],
    ) {
        self.bind(slow);
        for &(reg, offset) in held {
            self.memory(true, 3, reg, CONTEXT, offset);
        }
        let routine = match access {
            Access::Load(ty, _, address) => {
                self.mov(1, address);
                self.mov_imm(2, u64::from(ty.bytes()));
                self.routines.load
            }
            Access::Store(ty, address, value) => {
                self.mov(S0, address);
                let value = self.register(value, S1);
                self.mov(S1, value);
                self.mov(1, S0);
                self.mov(2, S1);
                self.mov_imm(3, u64::from(ty.bytes()));
                self.routines.store
            }
            Access::Exchange(ty, _, address, expected, new) => {
                self.mov(S0, address);
                self.mov(S1, expected);
                self.mov(S2, new);
                self.mov(1, S0);
                self.mov(2, S1);
                self.mov(3, S2);
                self.mov_imm(4, u64::from(ty.bytes()));
                self.routines.exchange
            }
            Access::Atomic(op, ty, _, address, operand) => {
                self.mov(S0, address);
                self.mov(S1, operand);
                self.mov(1, S0);
                self.mov(2, S1);
                self.mov_imm(3, u64::from(ty.bytes()));
                self.mov_imm(4, op as u64);
                self.routines.atomic
            }
        };
        self.enter_routine(routine, true);
        let fault = self.label();
        self.branch(fault);
        if let Access::Load(_, rd, _) | Access::Exchange(_, rd, ..) | Access::Atomic(_, _, rd, ..) =
            access
        {
            self.mov(rd, RESULT);
        }
        for &(reg, offset) in saves {
            self.memory(false, 3, reg, CONTEXT, offset);
        }
        self.branch(join);
        self.bind(fault);
        self.fix(fixes);
        self.mov_imm(S0, pc);
        self.enter_routine(self.routines.fault, false);
    }

    fn call_routine(&mut self, routine: u64) {
        let word = jump(self.here(), routine).expect("a routine of the span");
        self.emit(word | 1 << 31);
    }

    /// Slow-path routines skip the fault branch at the call site on success, or
    /// return directly to it on fault.
    pub fn routines(
        &mut self,
        pinned: &[(u32, Reg)],
        clobbered: &[(u32, Reg)],
        (pc, last): (u32, u32),
        [load, store, exchange, atomic, find]: [u64; 5],
    ) -> Routines {
        let leave = self.here();
        self.leave(pinned);
        self.routines.leave = leave;
        let lookup = self.here();
        self.memory(true, 3, S0, CONTEXT, pc);
        self.memory(true, 3, ZR, CONTEXT, last);
        self.mov_imm(0, LOOKUP);
        self.branch_to(leave);
        let exit = self.here();
        self.memory(true, 3, S0, CONTEXT, pc);
        self.memory(true, 3, S1, CONTEXT, last);
        self.mov_imm(0, LOOKUP);
        self.branch_to(leave);
        let request = self.here();
        self.memory(true, 3, S0, CONTEXT, pc);
        self.mov_imm(0, REQUESTED);
        self.branch_to(leave);
        let fault = self.here();
        self.memory(true, 3, S0, CONTEXT, pc);
        self.mov_imm(0, FAULT);
        self.branch_to(leave);
        let raise = self.here();
        self.memory(true, 3, S0, CONTEXT, offset_of!(Head, fault_code) as u32);
        self.memory(true, 3, S1, CONTEXT, pc);
        self.mov_imm(S0, FAULTED.into());
        self.memory(true, 2, S0, CONTEXT, offset_of!(Head, fault) as u32);
        self.mov_imm(0, FAULT);
        self.branch_to(leave);
        let [load, store, exchange, atomic] =
            [load, store, exchange, atomic].map(|helper| self.slow_routine(clobbered, helper));
        let search = self.here();
        self.memory(true, 3, S0, CONTEXT, pc);
        for &(offset, reg) in clobbered {
            self.memory(true, 3, reg, CONTEXT, offset);
        }
        self.mov(1, S0);
        self.mov(2, S1);
        self.mov(0, CONTEXT);
        self.call(find);
        for &(offset, reg) in clobbered {
            self.memory(false, 3, reg, CONTEXT, offset);
        }
        let missed = self.label();
        self.branch_short(0xb400_0000 | r(RESULT), missed);
        self.emit(0xd61f_0000 | r(RESULT) << 5);
        self.bind(missed);
        self.memory(true, 3, ZR, CONTEXT, last);
        self.mov_imm(0, LOOKUP);
        self.branch_to(leave);
        Routines {
            leave,
            lookup,
            search,
            exit,
            request,
            fault,
            raise,
            load,
            store,
            exchange,
            atomic,
        }
    }

    fn slow_routine(&mut self, pinned: &[(u32, Reg)], helper: u64) -> u64 {
        let start = self.here();
        let link = offset_of!(Head, link) as u32;
        self.memory(true, 3, S2, CONTEXT, link);
        for &(offset, reg) in pinned {
            self.memory(true, 3, reg, CONTEXT, offset);
        }
        self.mov(0, CONTEXT);
        self.call(helper);
        for &(offset, reg) in pinned {
            self.memory(false, 3, reg, CONTEXT, offset);
        }
        self.memory(false, 3, S2, CONTEXT, link);
        let fault = self.check(offset_of!(Head, fault) as u32);
        self.add_imm(S2, S2, 4);
        self.bind(fault);
        self.emit(0xd65f_03c0);
        start
    }

    pub fn fix(&mut self, fixes: &[(Reg, Fix)]) {
        for &(pinned, fix) in fixes {
            match fix {
                Fix::Imm(value) => self.mov_imm(pinned, value),
                Fix::Reg(reg) => self.mov(pinned, reg),
                Fix::Slot(offset) => self.memory(false, 3, pinned, CONTEXT, offset),
            }
        }
    }

    fn call(&mut self, helper: u64) {
        self.mov_imm(S0, helper);
        self.emit(0xd63f_0000 | r(S0) << 5);
    }

    /// Calls a helper with the context at `offset` and `args`; no argument
    /// may be in a register the call takes.
    pub fn call_helper(&mut self, helper: u64, offset: u32, args: [Arg; 2]) {
        for (index, arg) in args.into_iter().enumerate() {
            let rd = 1 + index as Reg;
            match arg {
                Arg::Reg(reg) => self.mov(rd, reg),
                Arg::Imm(value) => self.mov_imm(rd, value),
                Arg::Slot(offset) => self.memory(false, 3, rd, CONTEXT, offset),
            }
        }
        self.add_imm(0, CONTEXT, u64::from(offset));
        self.call(helper);
    }

    pub fn check_exit(&mut self) -> Label {
        self.memory(false, 3, S0, CONTEXT, offset_of!(Head, signals) as u32);
        self.memory(false, 2, S0, S0, offset_of!(Signals, exit) as u32);
        let label = self.label();
        self.branch_short(0x3500_0000 | r(S0), label);
        label
    }

    fn check(&mut self, offset: u32) -> Label {
        self.memory(false, 2, S0, CONTEXT, offset);
        let label = self.label();
        self.branch_short(0x3500_0000 | r(S0), label);
        label
    }

    fn jump_set(&mut self, target: Reg, constant: Option<u64>) {
        let shift = size_of::<[Jump; 2]>().trailing_zeros();
        if let Some(constant) = constant {
            let set = (jump_set(constant) as u64) << shift;
            return self.add_imm(S1, CONTEXT, u64::from(self.jumps) + set);
        }
        // The page's low bits above the address's, folded.
        self.emit(0xca40_0000 | r(target) << 16 | JUMP_ADDRESS_BITS << 10 | r(target) << 5 | r(S1));
        self.emit(0x9240_0000 | (JUMP_ADDRESS_BITS - 1) << 10 | r(S1) << 5 | r(S1));
        self.bitfield(
            false,
            true,
            S2,
            target,
            PAGE_BITS,
            PAGE_BITS + JUMP_PAGE_BITS - 1,
        );
        self.emit(0xaa00_0000 | r(S2) << 16 | JUMP_ADDRESS_BITS << 10 | r(S1) << 5 | r(S1));
        self.emit(0x8b00_0000 | r(S1) << 16 | shift << 10 | r(CONTEXT) << 5 | r(S1));
        self.add_imm(S1, S1, u64::from(self.jumps));
    }

    pub fn lookup_exit(&mut self, target: Operand, probe: bool) {
        let constant = match target {
            Operand::Imm(constant) => Some(constant),
            Operand::Reg(_) => None,
        };
        let target = self.register(target, S0);
        if probe {
            self.jump_set(target, constant);
            self.probe_jumps(target);
        }
        self.mov(S0, target);
        if probe {
            self.mov_imm(S1, self.mode);
            self.enter_routine(self.routines.search, false);
        } else {
            self.enter_routine(self.routines.lookup, false);
        }
    }

    fn probe_jumps(&mut self, target: Reg) {
        for way in 0..2 {
            let at = (size_of::<Jump>() * way) as u32;
            let miss = self.label();
            self.memory(false, 3, S2, S1, at + offset_of!(Jump, pc) as u32);
            self.emit(0xeb00_0000 | r(target) << 16 | r(S2) << 5 | r(ZR));
            self.branch_short(0x5400_0000 | NE, miss);
            self.memory(false, 3, S2, S1, at + offset_of!(Jump, mode) as u32);
            if self.mode < 1 << 12 {
                self.emit(0xf100_001f | (self.mode as u32) << 10 | r(S2) << 5);
            } else {
                // The temporaries are dead at an exit but for its target.
                let key = if target == TEMPS[0] {
                    TEMPS[1]
                } else {
                    TEMPS[0]
                };
                self.mov_imm(key, self.mode);
                self.emit(0xeb00_0000 | r(key) << 16 | r(S2) << 5 | r(ZR));
            }
            self.branch_short(0x5400_0000 | NE, miss);
            self.memory(false, 3, S2, S1, at + offset_of!(Jump, code) as u32);
            self.emit(0xd61f_0000 | r(S2) << 5);
            self.bind(miss);
        }
    }

    pub fn raise(&mut self, fault: u64, address: u64) {
        self.mov_imm(S0, fault);
        self.mov_imm(S1, address);
        self.enter_routine(self.routines.raise, false);
    }

    pub fn request(&mut self, address: u64) {
        self.mov_imm(S0, address);
        self.enter_routine(self.routines.request, false);
    }

    pub fn branch_nonzero(&mut self, reg: Reg, mask: u8) -> Label {
        self.emit(0x7200_0000 | (mask.trailing_ones() - 1) << 10 | r(reg) << 5 | r(ZR));
        self.branch_if(Condition::Ne)
    }

    pub fn stop(&mut self, reason: u64, address: u64, pc: u32) {
        self.mov_imm(S0, address);
        self.memory(true, 3, S0, CONTEXT, pc);
        self.mov_imm(0, reason);
        self.enter_routine(self.routines.leave, false);
    }

    pub fn exit(&mut self, target: u64) {
        let site = self.code.len();
        self.emit(UNLINKED);
        self.mov_imm(S0, target);
        let back = 4 * (site as i64 - self.code.len() as i64);
        let back = back as u32;
        self.emit(0x1000_0000 | (back & 3) << 29 | ((back >> 2) & 0x7_ffff) << 5 | r(S1));
        self.enter_routine(self.routines.exit, false);
    }

    pub fn enter(&mut self, pinned: &[(u32, Reg)]) {
        self.emit(0xa980_0000 | (-FRAME as u32 & 0x7f) << 15 | 30 << 10 | r(SP) << 5 | 29);
        self.add_imm(29, SP, 0);
        for (index, pair) in [19, 21, 23, 25, 27].into_iter().enumerate() {
            let offset = 2 * (index as u32 + 1);
            self.emit(0xa900_0000 | offset << 15 | (pair + 1) << 10 | r(SP) << 5 | pair);
        }
        self.mov(CONTEXT, 0);
        for &(offset, reg) in pinned {
            self.memory(false, 3, reg, CONTEXT, offset);
        }
        self.memory(false, 3, S0, CONTEXT, offset_of!(Head, fpcr) as u32);
        self.emit(MRS_FPCR | r(S1));
        self.emit(0xeb00_0000 | r(S1) << 16 | r(S0) << 5 | r(ZR));
        let same = self.label();
        self.branch_short(0x5400_0000, same);
        self.emit(MSR_FPCR | r(S0));
        self.bind(same);
        // The dispatcher or a device may have raised its own exceptions.
        self.emit(MSR_FPSR | r(ZR));
        self.emit(0xd61f_0000 | 1 << 5);
    }

    pub fn leave(&mut self, pinned: &[(u32, Reg)]) {
        for &(offset, reg) in pinned {
            self.memory(true, 3, reg, CONTEXT, offset);
        }
        self.emit(MRS_FPSR | r(S0));
        self.memory(true, 3, S0, CONTEXT, offset_of!(Head, fpsr) as u32);
        for (index, pair) in [19, 21, 23, 25, 27].into_iter().enumerate() {
            let offset = 2 * (index as u32 + 1);
            self.emit(0xa940_0000 | offset << 15 | (pair + 1) << 10 | r(SP) << 5 | pair);
        }
        self.emit(0xa8c0_0000 | (FRAME as u32) << 15 | 30 << 10 | r(SP) << 5 | 29);
        self.emit(0xd65f_03c0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_immediates_take_rotated_runs() {
        assert_eq!(logical(0xff, false), Some(0b0_000000_000111));
        assert_eq!(logical(0xffff_0000, false), Some(0b0_010000_001111));
        assert_eq!(logical(!0xfff, true), Some(0b1_110100_110011));
        assert_eq!(
            logical(0x5555_5555_5555_5555, true),
            Some(0b0_000000_111100)
        );
        assert_eq!(logical(0x1234, true), None);
        assert_eq!(logical(0, true), None);
    }

    #[test]
    fn a_stop_past_a_branchs_reach_goes_through_a_register() {
        let routines = Routines {
            leave: 0x1000,
            ..Routines::default()
        };
        let mut asm = Asm::new(2 * REACH as u64, 0, 0, 0, routines);
        asm.stop(1, 2, 0);
        let code = asm.finish();
        let last: [u8; 4] = code[code.len() - 4..].try_into().unwrap();
        assert_eq!(u32::from_le_bytes(last), 0xd61f_0000 | r(S0) << 5);
    }
}
