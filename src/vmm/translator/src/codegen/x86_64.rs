//! System V x86-64. Callee-saved registers hold the context and pinned
//! fields. RAX, RCX and RDX stay free for implicit operands and R11 for
//! addresses. The TLB fast paths need no fences on a TSO host.
mod fused;
mod vector;
use super::{
    Access, Arg, FAULT, Fix, JUMP_ADDRESS_BITS, JUMP_SETS, LOOKUP, Operand, PAGE_BITS, REQUESTED,
    Reg, Slots, TLB_ENTRIES, TLBS, jump_set,
};
pub use crate::os::counter;
use crate::{
    Entry, FAULTED, Head, Jump, Signals,
    ir::{Array, Atomic, Binary, Condition, CryptoOp, Type, Unary},
};
use std::mem::offset_of;
pub use vector::{control, exceptions, fpcr, set_fpcr};

pub(crate) type Enter = extern "sysv64" fn(*mut Head, *const u8) -> u64;

/// Whether hardware implements FPCR's default NaN and underflow semantics.
pub const NATIVE_FPCR: bool = false;

pub(crate) fn native_aes() -> bool {
    is_x86_feature_detected!("aes")
}

pub(crate) fn native_polynomial() -> bool {
    is_x86_feature_detected!("pclmulqdq")
}

pub fn native_crypto(op: CryptoOp) -> bool {
    use CryptoOp::*;
    matches!(
        op,
        Sha1C | Sha1P | Sha1M | Sha1Su0 | Sha1Su1 | Sha256H | Sha256H2 | Sha256Su0 | Sha256Su1
    ) && is_x86_feature_detected!("sha")
}

const AX: Reg = 0;
const CX: Reg = 1;
const DX: Reg = 2;
const BX: Reg = 3;
const SP: Reg = 4;
const BP: Reg = 5;
const SI: Reg = 6;
const DI: Reg = 7;
const R8: Reg = 8;
const R9: Reg = 9;
const R10: Reg = 10;
/// Addresses: a TLB row, then the host address it gives.
const PTR: Reg = 11;
const R12: Reg = 12;
const R13: Reg = 13;
const R14: Reg = 14;
/// The vCPU context, kept across calls.
const CTX: Reg = 15;

/// STMXCSR fills only the low half. Keep cumulative saturation above it.
const SOFTWARE_FLAGS: u32 = offset_of!(Head, fpsr) as u32 + 4;

enum Address {
    Base(Reg, u32),
    Guest(Reg),
}

pub const S0: Reg = AX;
/// Where a helper's result is left.
pub const RESULT: Reg = R10;
pub const TEMPS: [Reg; 5] = [RESULT, R8, R9, SI, DI];
/// The callee-saved registers besides the context's.
pub const PINNED: [Reg; 5] = [BX, BP, R12, R13, R14];
pub const OFFSETS: usize = i32::MAX as usize;
pub const ARITHMETIC_PRESERVES_FLAGS: bool = false;
pub fn callee_saved(reg: Reg) -> bool {
    PINNED.contains(&reg)
}

pub fn probe() -> Result<(), String> {
    if is_x86_feature_detected!("sse4.2")
        && is_x86_feature_detected!("popcnt")
        && is_x86_feature_detected!("cmpxchg16b")
    {
        Ok(())
    } else {
        Err("the translator needs SSE4.2, POPCNT and CMPXCHG16B".into())
    }
}

pub fn exchange16(at: *mut u8, expected: u128, new: u128) -> u128 {
    use std::sync::atomic::Ordering::SeqCst;
    // SAFETY: The slow path supplies live, aligned guest memory and probe
    // checked CMPXCHG16B before any guest could run.
    unsafe { std::arch::x86_64::cmpxchg16b(at.cast(), expected, new, SeqCst, SeqCst) }
}

pub fn counter_frequency() -> u64 {
    1_000_000_000
}

// Patch only an aligned pointer. An instruction being decoded on a
// different core never needs to be modified or serialized.
pub type Link = u64;
pub fn jump(_: u64, target: u64) -> Option<Link> {
    Some(target)
}
pub fn unlinked(site: u64) -> Link {
    site + 8
}

#[derive(Clone, Copy, Default)]
pub struct Routines {
    leave: u64,
    pc: u32,
    last: u32,
    helpers: [u64; 5],
    search: u64,
}
#[derive(Clone, Copy)]
pub struct Label(usize);

pub struct Asm {
    code: Vec<u8>,
    base: u64,
    tlb: u32,
    jumps: u32,
    mode: u64,
    routines: Routines,
    masks: Vec<(Label, [u8; 16])>,
    labels: Vec<usize>,
    fixups: Vec<(usize, Label)>,
    unused: Vec<(u32, Reg)>,
}

fn condition(cc: Condition) -> u8 {
    use Condition::*;
    match cc {
        Eq => 4,
        Ne => 5,
        Slt => 12,
        Sge => 13,
        Sle => 14,
        Sgt => 15,
        Ult => 2,
        Uge => 3,
        Ule => 6,
        Ugt => 7,
    }
}

impl Asm {
    pub fn new(base: u64, tlb: u32, jumps: u32, mode: u64, routines: Routines) -> Self {
        Self {
            base,
            tlb,
            jumps,
            mode,
            routines,
            code: Vec::new(),
            masks: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
            unused: Vec::new(),
        }
    }
    fn here(&self) -> u64 {
        self.base + self.code.len() as u64
    }
    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes)
    }
    fn word(&mut self, value: u32) {
        self.emit(&value.to_le_bytes())
    }
    fn rex(&mut self, wide: bool, reg: Reg, base: Reg, byte: bool) {
        let rex = 0x40 | u8::from(wide) << 3 | (reg >> 3) << 2 | base >> 3;
        if rex != 0x40 || byte && (reg >= 4 || base >= 4) {
            self.code.push(rex)
        }
    }
    fn rr(&mut self, wide: bool, op: &[u8], reg: Reg, rm: Reg) {
        self.rex(wide, reg, rm, false);
        self.emit(op);
        self.code.push(0xc0 | (reg & 7) << 3 | rm & 7);
    }
    fn mem(&mut self, wide: bool, op: &[u8], reg: Reg, base: Reg, off: u32) {
        self.rex(wide, reg, base, op == [0x88]);
        self.emit(op);
        let base = base & 7;
        let mode = if off == 0 && base != 5 {
            0
        } else if i8::try_from(off as i32).is_ok() {
            1
        } else {
            2
        };
        self.code.push(mode << 6 | (reg & 7) << 3 | base);
        if base == 4 {
            self.code.push(0x24);
        }
        match mode {
            1 => self.code.push(off as u8),
            2 => self.word(off),
            _ => {}
        }
    }
    fn immediate(&mut self, wide: bool, op: u8, reg: Reg, value: u32) {
        if value as i8 as i32 as u32 == value {
            self.rr(wide, &[0x83], op, reg);
            self.code.push(value as u8)
        } else {
            self.rr(wide, &[0x81], op, reg);
            self.word(value)
        }
    }
    fn shift(&mut self, wide: bool, op: u8, reg: Reg, count: u8) {
        self.rr(wide, &[0xc1], op, reg);
        self.code.push(count);
    }
    pub fn label(&mut self) -> Label {
        let label = Label(self.labels.len());
        self.labels.push(usize::MAX);
        label
    }
    pub fn bind(&mut self, label: Label) {
        self.labels[label.0] = self.code.len()
    }
    fn relative(&mut self, label: Label) {
        self.fixups.push((self.code.len(), label));
        self.word(0);
    }
    fn branch(&mut self, label: Label) {
        self.code.push(0xe9);
        self.relative(label)
    }
    fn branch_to(&mut self, target: u64) {
        self.code.push(0xe9);
        self.word(
            i32::try_from(target as i64 - self.here() as i64 - 4).expect("same code span") as u32,
        );
    }
    fn jcc(&mut self, cc: Condition, label: Label) {
        self.emit(&[0x0f, 0x80 + condition(cc)]);
        self.relative(label)
    }
    pub fn finish(mut self) -> Vec<u8> {
        for (label, mask) in std::mem::take(&mut self.masks) {
            self.bind(label);
            self.emit(&mask)
        }
        for (at, label) in self.fixups {
            let target = self.labels[label.0];
            assert!(target <= self.code.len());
            self.code[at..at + 4].copy_from_slice(&((target as i32 - at as i32 - 4).to_le_bytes()));
        }
        self.code
    }
    pub fn always(&mut self) -> Label {
        let l = self.label();
        self.branch(l);
        l
    }
    pub fn branch_if(&mut self, cc: Condition) -> Label {
        let l = self.label();
        self.jcc(cc, l);
        l
    }
    fn test8(&mut self, r: Reg) {
        self.rex(false, r, r, true);
        self.emit(&[0x84, 0xc0 | ((r & 7) * 9)]);
    }
    pub fn branch_zero(&mut self, r: Reg, label: Label) {
        self.test8(r);
        self.jcc(Condition::Eq, label)
    }
    pub fn branch_nonzero(&mut self, r: Reg, mask: u8) -> Label {
        if mask == u8::MAX {
            self.test8(r);
        } else {
            self.rex(false, 0, r, true);
            self.emit(&[0xf6, 0xc0 | (r & 7), mask]);
        }
        self.branch_if(Condition::Ne)
    }
    pub fn mov(&mut self, d: Reg, s: Reg) {
        if d != s {
            self.rr(true, &[0x89], s, d)
        }
    }
    pub fn mov_imm(&mut self, d: Reg, v: u64) {
        let wide = v > u32::MAX as u64;
        if wide && v as i32 as u64 == v {
            self.rr(true, &[0xc7], 0, d);
            self.word(v as u32);
        } else {
            self.rex(wide, 0, d, false);
            self.code.push(0xb8 + (d & 7));
            self.word(v as u32);
            if wide {
                self.word((v >> 32) as u32)
            }
        }
    }
    fn reg(&mut self, operand: Operand, scratch: Reg) -> Reg {
        match operand {
            Operand::Reg(r) => r,
            Operand::Imm(v) => {
                self.mov_imm(scratch, v);
                scratch
            }
        }
    }
    fn memory(&mut self, store: bool, ty: Type, value: Operand, address: Address) {
        let encode = |asm: &mut Self, op: &[u8], reg: Reg| {
            let wide = ty == Type::I64;
            match address {
                Address::Base(base, off) => asm.mem(wide, op, reg, base, off),
                // Fold the TLB addend into the memory operand [R11 + index].
                Address::Guest(index) => {
                    asm.code
                        .push(0x41 | u8::from(wide) << 3 | (reg >> 3) << 2 | (index >> 3) << 1);
                    asm.emit(op);
                    asm.emit(&[(reg & 7) << 3 | 4, (index & 7) << 3 | (PTR & 7)]);
                }
            }
        };
        if store
            && let Operand::Imm(v) = value
            && (ty != Type::I64 || v as i32 as u64 == v)
        {
            if ty == Type::I16 {
                self.code.push(0x66)
            }
            encode(self, &[if ty == Type::I8 { 0xc6 } else { 0xc7 }], 0);
            self.emit(&v.to_le_bytes()[..usize::from(ty.bytes().min(4))]);
            return;
        }
        let r = self.reg(value, DX);
        if store && ty == Type::I16 {
            self.code.push(0x66)
        }
        let op: &[u8] = match (store, ty) {
            (true, Type::I8) => &[0x88],
            (true, _) => &[0x89],
            (false, Type::I8) => &[0x0f, 0xb6],
            (false, Type::I16) => &[0x0f, 0xb7],
            (false, _) => &[0x8b],
        };
        encode(self, op, r)
    }
    pub fn load_context(&mut self, ty: Type, r: Reg, off: u32) {
        self.memory(false, ty, Operand::Reg(r), Address::Base(CTX, off))
    }
    pub fn store_context(&mut self, ty: Type, value: Operand, off: u32) {
        self.memory(true, ty, value, Address::Base(CTX, off))
    }
    pub fn context_at(
        &mut self,
        store: bool,
        ty: Type,
        value: Operand,
        index: Reg,
        array: Array,
        state: u32,
    ) {
        self.mov(PTR, index);
        self.immediate(false, 4, PTR, array.count() - 1);
        self.shift(true, 4, PTR, array.stride_shift() as u8);
        self.rr(true, &[1], CTX, PTR);
        self.memory(store, ty, value, Address::Base(PTR, state + array.offset))
    }
    pub fn extend(&mut self, signed: bool, from: Type, d: Reg, s: Reg) {
        match from {
            Type::I64 => self.mov(d, s),
            Type::I32 if signed => self.rr(true, &[0x63], d, s),
            Type::I32 => self.rr(false, &[0x8b], d, s),
            _ => {
                self.rex(signed, d, s, true);
                self.emit(&[
                    0x0f,
                    0xb6 + u8::from(from == Type::I16) + 8 * u8::from(signed),
                    0xc0 | (d & 7) << 3 | s & 7,
                ]);
            }
        }
    }
    pub fn binary(&mut self, op: Binary, ty: Type, d: Reg, a: Reg, b: Operand) {
        use Binary::*;
        let wide = ty == Type::I64;
        match op {
            MulHighUnsigned | MulHighSigned => {
                self.mov(AX, a);
                let b = self.reg(b, CX);
                self.rr(
                    true,
                    &[0xf7],
                    if matches!(op, MulHighSigned) { 5 } else { 4 },
                    b,
                );
                self.mov(d, DX);
            }
            DivSigned | DivUnsigned => {
                let signed = matches!(op, DivSigned);
                self.extend(signed, ty, AX, a);
                let b = self.reg(b, CX);
                self.extend(signed, ty, CX, b);
                if signed {
                    self.emit(&[0x48, 0x99])
                } else {
                    self.emit(&[0x31, 0xd2])
                }
                self.rr(true, &[0xf7], if signed { 7 } else { 6 }, CX);
                self.mov(d, AX);
            }
            Shl | Shr | Sar | Ror => {
                if let Operand::Reg(r) = b {
                    self.mov(CX, r)
                }
                if matches!(op, Shr | Sar) && ty.bytes() < 4 {
                    self.extend(matches!(op, Sar), ty, d, a)
                } else {
                    self.mov(d, a)
                }
                let ext = match op {
                    Shl => 4,
                    Shr => 5,
                    Sar => 7,
                    _ => 1,
                };
                match b {
                    Operand::Reg(_) => self.rr(wide, &[0xd3], ext, d),
                    Operand::Imm(n) => self.shift(wide, ext, d, n as u8),
                }
            }
            _ => {
                let (a, b) = if let Operand::Reg(r) = b
                    && r == d
                    && d != a
                {
                    if matches!(op, Sub) {
                        self.mov(CX, r);
                        (a, Operand::Reg(CX))
                    } else {
                        (r, Operand::Reg(a))
                    }
                } else {
                    (a, b)
                };
                if let Operand::Imm(v) = b
                    && (!wide || v as i32 as u64 == v)
                {
                    if matches!(op, Mul) {
                        if v as i8 as i32 == v as i32 {
                            self.rr(wide, &[0x6b], d, a);
                            self.code.push(v as u8);
                        } else {
                            self.rr(wide, &[0x69], d, a);
                            self.word(v as u32);
                        }
                        return;
                    }
                    if matches!(op, Add) && d != a {
                        self.mem(wide, &[0x8d], d, a, v as u32);
                        return;
                    }
                }
                self.mov(d, a);
                if matches!(op, Mul) {
                    let b = self.reg(b, AX);
                    self.rr(wide, &[0x0f, 0xaf], d, b);
                    return;
                }
                let ext = match op {
                    Add => 0,
                    Or => 1,
                    And => 4,
                    Sub => 5,
                    Xor => 6,
                    _ => unreachable!(),
                };
                if let Operand::Imm(v) = b
                    && (!wide || v as i32 as u64 == v)
                {
                    self.immediate(wide, ext, d, v as u32);
                } else {
                    let b = self.reg(b, AX);
                    self.rr(wide, &[1 + 8 * ext], b, d);
                }
            }
        }
    }
    pub fn add_shifted(&mut self, ty: Type, d: Reg, a: Reg, b: Reg, amount: u8) {
        let wide = ty == Type::I64;
        if amount <= 3 {
            self.emit(&[
                0x40 | u8::from(wide) << 3 | (d >> 3) << 2 | (b >> 3) << 1 | a >> 3,
                0x8d,
                0x44 | (d & 7) << 3,
                amount << 6 | (b & 7) << 3 | a & 7,
                0,
            ]);
        } else {
            self.mov(AX, b);
            self.shift(wide, 4, AX, amount);
            self.mov(d, a);
            self.rr(wide, &[1], AX, d);
        }
    }
    pub fn unary(&mut self, op: Unary, ty: Type, d: Reg, s: Reg) {
        use Unary::*;
        let wide = ty == Type::I64;
        match op {
            Neg | Not => {
                self.mov(d, s);
                self.rr(wide, &[0xf7], if matches!(op, Neg) { 3 } else { 2 }, d)
            }
            Swap | ReverseBits => {
                if matches!(op, ReverseBits) {
                    self.reverse_in_bytes(wide, d, s);
                } else {
                    self.mov(d, s);
                }
                self.rex(wide, 0, d, false);
                self.emit(&[0x0f, 0xc8 + (d & 7)])
            }
            PopCount => {
                self.code.push(0xf3);
                self.rr(wide, &[0x0f, 0xb8], d, s)
            }
            LeadingZeros | TrailingZeros => {
                let leading = matches!(op, LeadingZeros);
                let opcode = if leading { 0xbd } else { 0xbc };
                if (leading && is_x86_feature_detected!("lzcnt"))
                    || (!leading && is_x86_feature_detected!("bmi1"))
                {
                    self.code.push(0xf3);
                    self.rr(wide, &[0x0f, opcode], d, s);
                    return;
                }
                let bits = u64::from(ty.bytes()) * 8;
                self.mov_imm(AX, if leading { bits * 2 - 1 } else { bits });
                self.rr(wide, &[0x0f, opcode], d, s);
                self.rr(wide, &[0x0f, 0x44], d, AX);
                if leading {
                    self.immediate(wide, 6, d, bits as u32 - 1)
                }
            }
        }
    }
    pub fn insert(&mut self, d: Reg, base: Reg, value: Reg, shift: u8, ty: Type) {
        if shift == 0 && ty.bytes() <= 2 && d != value {
            self.mov(d, base);
            if ty == Type::I16 {
                self.code.push(0x66)
            }
            self.rex(false, value, d, ty == Type::I8);
            self.emit(&[
                if ty == Type::I8 { 0x88 } else { 0x89 },
                0xc0 | (value & 7) << 3 | d & 7,
            ]);
            return;
        }
        self.extend(false, ty, CX, value);
        self.mov(d, base);
        let mask = !(super::mask(ty) << shift);
        self.binary(Binary::And, Type::I64, d, d, Operand::Imm(mask));
        self.shift(true, 4, CX, shift);
        self.rr(true, &[9], CX, d);
    }
    fn set(&mut self, cc: Condition, d: Reg) {
        self.rex(false, 0, d, true);
        self.emit(&[0x0f, 0x90 + condition(cc), 0xc0 | d & 7]);
        self.extend(false, Type::I8, d, d);
    }
    pub fn compare(&mut self, cc: Condition, ty: Type, d: Option<Reg>, a: Reg, b: Operand) {
        let wide = ty == Type::I64;
        if matches!(b, Operand::Imm(0)) {
            if ty == Type::I8 {
                self.test8(a)
            } else {
                if ty == Type::I16 {
                    self.code.push(0x66)
                }
                self.rr(wide, &[0x85], a, a)
            }
        } else if ty.bytes() < 4 {
            let b = self.reg(b, DX);
            if ty == Type::I16 {
                self.code.push(0x66)
            }
            self.rex(false, b, a, true);
            self.emit(&[
                if ty == Type::I8 { 0x38 } else { 0x39 },
                0xc0 | (b & 7) << 3 | a & 7,
            ]);
        } else if let Operand::Imm(v) = b
            && (!wide || v as i32 as u64 == v)
        {
            self.immediate(wide, 7, a, v as u32);
        } else {
            let b = self.reg(b, AX);
            self.rr(wide, &[0x39], b, a);
        }
        if let Some(d) = d {
            self.set(cc, d)
        }
    }
    pub fn select(&mut self, d: Reg, c: Reg, a: Operand, b: Operand) {
        let a = self.reg(a, AX);
        let b = self.reg(b, DX);
        self.test8(c);
        if d == a {
            self.rr(true, &[0x0f, 0x44], d, b)
        } else {
            self.mov(d, b);
            self.rr(true, &[0x0f, 0x45], d, a)
        }
    }
    pub fn crc32c(&mut self, size: Type, d: Reg, crc: Reg, data: Reg) {
        self.mov(AX, crc);
        if size == Type::I16 {
            self.code.push(0x66)
        }
        self.code.push(0xf2);
        self.rex(size == Type::I64, AX, data, true);
        self.emit(&[
            0x0f,
            0x38,
            if size == Type::I8 { 0xf0 } else { 0xf1 },
            0xc0 | data & 7,
        ]);
        self.mov(d, AX);
    }
    pub fn fence(&mut self) {
        self.emit(&[0x0f, 0xae, 0xf0])
    }
    fn lookup(&mut self, ty: Type, address: Reg, write: bool, atomic: bool) -> Label {
        let slow = self.label();
        let last = u32::from(ty.bytes()) - 1;
        if atomic && last != 0 {
            self.rex(false, 0, address, true);
            self.emit(&[0xf6, 0xc0 | address & 7, last as u8]);
            self.jcc(Condition::Ne, slow);
        }
        // Index by the first byte and compare the last byte's tag.
        // Adjacent pages cannot occupy the same row, even at wraparound.
        let stride = size_of::<[Entry; TLBS]>() as u32;
        self.mov(PTR, address);
        self.shift(false, 5, PTR, (PAGE_BITS - stride.trailing_zeros()) as u8);
        self.immediate(false, 4, PTR, (TLB_ENTRIES as u32 - 1) * stride);
        if last == 0 || atomic {
            self.mov(AX, address)
        } else {
            self.mem(true, &[0x8d], AX, address, last)
        }
        self.shift(true, 5, AX, PAGE_BITS as u8);
        let tag = if write {
            offset_of!(Entry, write)
        } else {
            offset_of!(Entry, read)
        };
        // [R15 + R11 + disp32], indexing the context without an extra add.
        self.emit(&[0x4b, 0x3b, 0x84, 0x1f]);
        self.word(self.tlb + tag as u32);
        self.jcc(Condition::Ne, slow);
        self.emit(&[0x4f, 0x8b, 0x9c, 0x1f]);
        self.word(self.tlb + offset_of!(Entry, addend) as u32);
        if atomic {
            self.rr(true, &[1], address, PTR);
        }
        slow
    }
    fn join(&mut self, slow: Label) -> (Label, Label) {
        let join = self.label();
        self.bind(join);
        (slow, join)
    }
    pub fn guest_load(&mut self, ty: Type, d: Reg, address: Reg) -> (Label, Label) {
        let slow = self.lookup(ty, address, false, false);
        self.memory(false, ty, Operand::Reg(d), Address::Guest(address));
        self.join(slow)
    }
    pub fn guest_store(&mut self, ty: Type, address: Reg, value: Operand) -> (Label, Label) {
        let slow = self.lookup(ty, address, true, false);
        self.memory(true, ty, value, Address::Guest(address));
        self.join(slow)
    }
    fn locked(&mut self, ty: Type, op: u8, r: Reg) {
        if ty == Type::I16 {
            self.code.push(0x66)
        }
        if op != 0x86 {
            self.code.push(0xf0)
        }
        self.rex(ty == Type::I64, r, PTR, true);
        if op != 0x86 {
            self.code.push(0x0f)
        }
        self.emit(&[op + u8::from(ty != Type::I8), (r & 7) << 3 | (PTR & 7)]);
    }
    pub fn guest_exchange(
        &mut self,
        ty: Type,
        d: Reg,
        address: Reg,
        expected: Reg,
        new: Reg,
    ) -> (Label, Label) {
        let slow = self.lookup(ty, address, true, true);
        self.mov(AX, expected);
        self.locked(ty, 0xb0, new);
        self.extend(false, ty, d, AX);
        self.join(slow)
    }
    pub fn guest_atomic(
        &mut self,
        op: Atomic,
        ty: Type,
        d: Reg,
        address: Reg,
        operand: Reg,
    ) -> (Label, Label) {
        let slow = self.lookup(ty, address, true, true);
        match op {
            Atomic::Add | Atomic::Swap => {
                self.mov(d, operand);
                self.locked(ty, if op == Atomic::Add { 0xc0 } else { 0x86 }, d);
            }
            _ => {
                self.mov(DX, operand);
                if op == Atomic::Clear {
                    self.rr(true, &[0xf7], 2, DX)
                }
                self.memory(false, ty, Operand::Reg(AX), Address::Base(PTR, 0));
                let retry = self.label();
                self.bind(retry);
                self.mov(CX, AX);
                match op {
                    Atomic::Clear => self.rr(true, &[0x21], DX, CX),
                    Atomic::Set => self.rr(true, &[9], DX, CX),
                    Atomic::Xor => self.rr(true, &[0x31], DX, CX),
                    _ => {
                        let cc = match op {
                            Atomic::MaxSigned => Condition::Slt,
                            Atomic::MinSigned => Condition::Sgt,
                            Atomic::MaxUnsigned => Condition::Ult,
                            Atomic::MinUnsigned => Condition::Ugt,
                            _ => unreachable!(),
                        };
                        self.compare(cc, ty, None, AX, Operand::Reg(DX));
                        self.rr(true, &[0x0f, 0x40 + condition(cc)], CX, DX);
                    }
                }
                self.locked(ty, 0xb0, CX);
                self.jcc(Condition::Ne, retry);
                self.mov(d, AX);
            }
        }
        self.join(slow)
    }
    fn call(&mut self, helper: u64) {
        // The generated code uses System V internally. A Win64 helper
        // takes four registers, 32 bytes of home space and a fifth argument.
        #[cfg(windows)]
        {
            self.immediate(true, 5, SP, 48);
            self.mem(true, &[0x89], R8, SP, 32);
            self.mov(R9, CX);
            self.mov(R8, DX);
            self.mov(DX, SI);
            self.mov(CX, DI);
        }
        self.call_direct(helper);
        #[cfg(windows)]
        self.immediate(true, 0, SP, 48);
    }
    fn call_direct(&mut self, helper: u64) {
        self.mov_imm(PTR, helper);
        self.rr(false, &[0xff], 2, PTR)
    }
    pub fn call_helper(&mut self, helper: u64, offset: u32, args: [Arg; 2]) {
        // RDX is reserved, but the second argument may still be in RSI.
        for (r, arg) in [SI, DX].into_iter().zip(args).rev() {
            match arg {
                Arg::Reg(s) => self.mov(r, s),
                Arg::Imm(v) => self.mov_imm(r, v),
                Arg::Slot(off) => self.load_context(Type::I64, r, off),
            }
        }
        self.mem(true, &[0x8d], DI, CTX, offset);
        self.call(helper);
        self.mov(RESULT, AX);
    }
    pub fn counter(&mut self, d: Reg) {
        let last = offset_of!(Head, counter) as u32;
        let again = self.label();
        self.bind(again);
        self.call_leaf(counter as *const () as usize as u64, |_| {});
        self.mov(d, AX);
        self.load_context(Type::I64, AX, last);
        self.compare(Condition::Ule, Type::I64, None, d, Operand::Reg(AX));
        self.jcc(Condition::Ule, again);
        self.store_context(Type::I64, Operand::Reg(d), last);
    }
    fn call_leaf(&mut self, helper: u64, prepare: impl FnOnce(&mut Self)) {
        for r in TEMPS {
            self.push(r)
        }
        self.push(AX);
        prepare(self);
        self.call_direct(helper);
        self.pop(CX);
        for r in TEMPS.into_iter().rev() {
            self.pop(r)
        }
    }
    pub fn fix(&mut self, fixes: &[(Reg, Fix)]) {
        for &(d, value) in fixes {
            match value {
                Fix::Imm(v) => self.mov_imm(d, v),
                Fix::Reg(s) => self.mov(d, s),
                Fix::Slot(off) => self.load_context(Type::I64, d, off),
            }
        }
    }
    pub fn slow_path(
        &mut self,
        (slow, join): (Label, Label),
        access: Access,
        (held, saves): (Slots, Slots),
        pc: u64,
        fixes: &[(Reg, Fix)],
    ) {
        self.bind(slow);
        for &(r, off) in held {
            self.store_context(Type::I64, Operand::Reg(r), off)
        }
        // Capture all register arguments before assigning the ABI registers.
        let (helper, d) = match access {
            Access::Load(ty, d, address) => {
                self.mov(SI, address);
                self.mov_imm(DX, ty.bytes().into());
                (0, Some(d))
            }
            Access::Store(ty, address, value) => {
                let r = self.reg(value, AX);
                self.mov(DX, r);
                self.mov(SI, address);
                self.mov_imm(CX, ty.bytes().into());
                (1, None)
            }
            Access::Exchange(ty, d, address, expected, new) => {
                self.mov(DX, expected);
                self.mov(CX, new);
                self.mov(SI, address);
                self.mov_imm(R8, ty.bytes().into());
                (2, Some(d))
            }
            Access::Atomic(op, ty, d, address, operand) => {
                self.mov(DX, operand);
                self.mov(SI, address);
                self.mov_imm(CX, ty.bytes().into());
                self.mov_imm(R8, op as u64);
                (3, Some(d))
            }
        };
        self.mov(DI, CTX);
        self.call(self.routines.helpers[helper]);
        self.mem(false, &[0x83], 7, CTX, offset_of!(Head, fault) as u32);
        self.code.push(0);
        let fault = self.branch_if(Condition::Ne);
        if let Some(d) = d {
            self.mov(d, AX)
        }
        for &(r, off) in saves {
            self.load_context(Type::I64, r, off)
        }
        self.branch(join);
        self.bind(fault);
        self.fix(fixes);
        self.stop(FAULT, pc, self.routines.pc);
    }
    pub fn check_exit(&mut self) -> Label {
        self.load_context(Type::I64, AX, offset_of!(Head, signals) as u32);
        self.mem(false, &[0x83], 7, AX, offset_of!(Signals, exit) as u32);
        self.code.push(0);
        self.branch_if(Condition::Ne)
    }
    pub fn take_unused(&mut self, fields: &[(u32, Reg)]) {
        self.unused.extend_from_slice(fields)
    }
    fn reload(&mut self) {
        for i in 0..self.unused.len() {
            let (off, r) = self.unused[i];
            self.load_context(Type::I64, r, off)
        }
    }
    fn leave(&mut self, reason: u64) {
        self.reload();
        self.mov_imm(AX, reason);
        self.branch_to(self.routines.leave);
    }
    pub fn stop(&mut self, reason: u64, address: u64, pc: u32) {
        self.store_context(Type::I64, Operand::Imm(address), pc);
        self.leave(reason)
    }
    pub fn raise(&mut self, fault: u64, address: u64) {
        self.store_context(
            Type::I64,
            Operand::Imm(fault),
            offset_of!(Head, fault_code) as u32,
        );
        self.store_context(
            Type::I32,
            Operand::Imm(FAULTED.into()),
            offset_of!(Head, fault) as u32,
        );
        self.stop(FAULT, address, self.routines.pc)
    }
    pub fn request(&mut self, address: u64) {
        self.stop(REQUESTED, address, self.routines.pc)
    }
    pub fn exit(&mut self, target: u64) {
        let pad = (self.here() + 6).next_multiple_of(8) - self.here() - 6;
        self.emit(&[0xff, 0x25]);
        self.word(pad as u32);
        self.code.resize(self.code.len() + pad as usize, 0);
        let site = self.here();
        self.emit(&unlinked(site).to_le_bytes());
        self.store_context(Type::I64, Operand::Imm(site), self.routines.last);
        self.stop(LOOKUP, target, self.routines.pc)
    }
    pub fn lookup_exit(&mut self, target: Operand, probe: bool) {
        if !probe {
            self.store_context(Type::I64, target, self.routines.pc);
            self.store_context(Type::I64, Operand::Imm(0), self.routines.last);
            self.leave(LOOKUP);
            return;
        }
        self.mov_imm(DX, self.mode);
        let shift = size_of::<[Jump; 2]>().trailing_zeros();
        match target {
            Operand::Imm(pc) => {
                self.mov_imm(SI, pc);
                self.mem(
                    true,
                    &[0x8d],
                    PTR,
                    CTX,
                    self.jumps + ((jump_set(pc) as u32) << shift),
                );
            }
            Operand::Reg(reg) => {
                // The shift that folds the page offset also places the page
                // bits at their final position in the set index.
                const { assert!(PAGE_BITS == 2 * JUMP_ADDRESS_BITS) };
                self.mov(SI, reg);
                self.mov(PTR, SI);
                self.shift(false, 5, PTR, JUMP_ADDRESS_BITS as u8);
                self.mov(AX, SI);
                self.immediate(false, 4, AX, (1 << JUMP_ADDRESS_BITS) - 1);
                self.rr(false, &[0x31], AX, PTR);
                self.immediate(false, 4, PTR, JUMP_SETS as u32 - 1);
                self.shift(true, 4, PTR, shift as u8);
                self.emit(&[0x4f, 0x8d, 0x9c, 0x1f]); // lea r11, [r15 + r11 + disp32]
                self.word(self.jumps);
            }
        }
        self.reload();
        for way in 0..2 {
            let off = (way * size_of::<Jump>()) as u32;
            // Both misses skip at most one comparison and the indirect jump.
            let misses =
                [(SI, offset_of!(Jump, pc)), (DX, offset_of!(Jump, mode))].map(|(r, field)| {
                    self.mem(true, &[0x3b], r, PTR, off + field as u32);
                    self.emit(&[0x75, 0]);
                    self.code.len()
                });
            self.mem(false, &[0xff], 4, PTR, off + offset_of!(Jump, code) as u32);
            for next in misses {
                self.code[next - 1] = i8::try_from(self.code.len() - next).unwrap() as u8;
            }
        }
        self.branch_to(self.routines.search)
    }
    fn push(&mut self, r: Reg) {
        self.rex(false, 0, r, false);
        self.code.push(0x50 + (r & 7))
    }
    fn pop(&mut self, r: Reg) {
        self.rex(false, 0, r, false);
        self.code.push(0x58 + (r & 7))
    }
    pub fn enter(&mut self, pinned: &[(u32, Reg)]) {
        self.push(CTX);
        for r in PINNED {
            self.push(r)
        }
        self.push(AX); // 16-byte call alignment.
        self.mov(CTX, DI);
        for &(off, r) in pinned {
            self.load_context(Type::I64, r, off)
        }
        self.store_context(Type::I32, Operand::Imm(0), SOFTWARE_FLAGS);
        self.mem(false, &[0x0f, 0xae], 2, CTX, offset_of!(Head, fpcr) as u32);
        self.rr(false, &[0xff], 4, SI);
    }
    pub fn routines(
        &mut self,
        pinned: &[(u32, Reg)],
        _clobbered: &[(u32, Reg)],
        (pc, last): (u32, u32),
        helpers: [u64; 5],
    ) -> Routines {
        let leave = self.here();
        for &(off, r) in pinned {
            self.store_context(Type::I64, Operand::Reg(r), off)
        }
        self.mem(false, &[0x0f, 0xae], 3, CTX, offset_of!(Head, fpsr) as u32);
        self.pop(CX);
        for r in PINNED.into_iter().rev() {
            self.pop(r)
        }
        self.pop(CTX);
        self.code.push(0xc3);
        let search = self.here();
        self.store_context(Type::I64, Operand::Reg(SI), pc);
        self.mov(DI, CTX);
        self.call(helpers[4]);
        self.rr(true, &[0x85], AX, AX);
        let miss = self.branch_if(Condition::Eq);
        self.rr(false, &[0xff], 4, AX);
        self.bind(miss);
        self.store_context(Type::I64, Operand::Imm(0), last);
        self.branch_to(leave);
        Routines {
            leave,
            pc,
            last,
            helpers,
            search,
        }
    }
}
