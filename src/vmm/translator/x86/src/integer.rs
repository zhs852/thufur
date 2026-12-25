//! The general-purpose integer instructions at 8, 16, 32 and 64 bits:
//! moves and extensions, arithmetic and logic with their lazy flags, shifts
//! and rotates, multiplication and division, bit tests and scans,
//! exchanges with CMPXCHG8B and CMPXCHG16B, CMOVcc and SETcc, POPCNT,
//! CRC32, MOVBE, BMI1 and BMI2, and the instructions that set single flags.
//! An instruction that changes only some flags reads the others through a
//! helper and stores all of them. LOCK-prefixed arithmetic, logic, XADD,
//! bit changes and XCHG with memory are one atomic access that yields the
//! old value; the other locked forms load the old value and
//! compare-and-swap the new one, and run again if another vCPU changed it
//! in between. BSF and BSR leave a zero source's destination, and TZCNT and
//! LZCNT run as them on a CPU without BMI1 and LZCNT.
use crate::{
    CF, DIVIDE_ERROR, EXCHANGE16, Gpr, Kind, Lower, OF, SF, State, V3, ZF,
    system::{self, DF},
    width,
};
use iced_x86::{ConditionCode, Instruction, Mnemonic, OpKind, Register};
use std::mem::offset_of;
use thufur_translator::ir::{Atomic, Binary, Condition, Type, Unary, Value};

fn bits(ty: Type) -> u32 {
    8 * u32::from(ty.bytes())
}

fn mask(ty: Type) -> u64 {
    u64::MAX >> (64 - bits(ty))
}

/// RDX:RAX divided by `divisor`, signed where `signed` is nonzero, into RAX
/// and RDX; the quotient fits.
extern "C" fn divide(state: *mut u8, divisor: u64, signed: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    let state = unsafe { &mut *state.cast::<State>() };
    let dividend = u128::from(state.regs[2]) << 64 | u128::from(state.regs[0]);
    let (quotient, remainder) = match signed {
        0 => {
            let divisor = u128::from(divisor);
            ((dividend / divisor) as u64, (dividend % divisor) as u64)
        }
        _ => {
            let (dividend, divisor) = (dividend as i128, i128::from(divisor as i64));
            (
                dividend.wrapping_div(divisor) as u64,
                dividend.wrapping_rem(divisor) as u64,
            )
        }
    };
    (state.regs[0], state.regs[2]) = (quotient, remainder);
    0
}

/// Whether IDIV of RDX:RAX by `divisor` raises #DE.
extern "C" fn overflows(state: *mut u8, divisor: u64, _: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    let state = unsafe { &*state.cast::<State>() };
    let dividend = (u128::from(state.regs[2]) << 64 | u128::from(state.regs[0])) as i128;
    let quotient = dividend.checked_div(i128::from(divisor as i64));
    quotient
        .is_none_or(|quotient| i64::try_from(quotient).is_err())
        .into()
}

/// PDEP.
extern "C" fn deposit(_: *mut u8, value: u64, mut mask: u64) -> u64 {
    let (mut value, mut result) = (value, 0);
    while mask != 0 {
        let lowest = mask.isolate_lowest_one();
        if value & 1 != 0 {
            result |= lowest;
        }
        value >>= 1;
        mask ^= lowest;
    }
    result
}

/// PEXT.
extern "C" fn extract(_: *mut u8, value: u64, mut mask: u64) -> u64 {
    let (mut result, mut to) = (0, 0);
    while mask != 0 {
        let at = mask.trailing_zeros();
        result |= (value >> at & 1) << to;
        to += 1;
        mask &= mask - 1;
    }
    result
}

impl Lower<'_> {
    /// `op` of a locked instruction's memory destination with `b` in one
    /// atomic access, which yields the destination's value before; returns
    /// that and the result.
    fn locked(
        &mut self,
        instruction: &Instruction,
        op: Binary,
        b: Value,
    ) -> Option<(Value, Value)> {
        let (atomic, operand) = match op {
            Binary::Add => (Atomic::Add, b),
            Binary::Sub => (Atomic::Add, self.block.unary(Unary::Neg, b)),
            Binary::And => (Atomic::Clear, self.block.unary(Unary::Not, b)),
            Binary::Or => (Atomic::Set, b),
            Binary::Xor => (Atomic::Xor, b),
            _ => return None,
        };
        let address = self.address(instruction)?;
        let old = self.block.atomic(atomic, address, operand);
        Some((old, self.binary(op, old, b)))
    }

    fn width_of(&self, instruction: &Instruction, operand: u32) -> Option<Type> {
        match instruction.op_kind(operand) {
            OpKind::Register => width(instruction.op_register(operand).size()),
            OpKind::Memory => width(instruction.memory_size().size()),
            _ => None,
        }
    }

    fn constant(&mut self, ty: Type, value: u64) -> Value {
        self.block.constant(ty, value)
    }

    fn binary(&mut self, op: Binary, a: Value, b: Value) -> Value {
        self.block.binary(op, a, b)
    }

    fn extended(&mut self, signed: bool, ty: Type, value: Value) -> Value {
        match signed {
            true => self.block.sext(ty, value),
            false => self.block.zext(ty, value),
        }
    }

    pub(crate) fn integer(&mut self, instruction: &Instruction) -> Option<()> {
        let alu = |mnemonic| match mnemonic {
            Mnemonic::Add => Some((Binary::Add, Kind::Add)),
            Mnemonic::Sub | Mnemonic::Cmp => Some((Binary::Sub, Kind::Sub)),
            Mnemonic::And | Mnemonic::Test => Some((Binary::And, Kind::Logic)),
            Mnemonic::Or => Some((Binary::Or, Kind::Logic)),
            Mnemonic::Xor => Some((Binary::Xor, Kind::Logic)),
            _ => None,
        };
        match instruction.mnemonic() {
            Mnemonic::Mov | Mnemonic::Movnti => {
                let ty = self.operand_type(instruction)?;
                let value = self.operand(instruction, 1, ty)?;
                self.set_operand(instruction, value)?;
            }
            Mnemonic::Lea => {
                let ty = width(instruction.op0_register().size())?;
                // The low bits of a sum do not depend on the high ones, so a
                // 32-bit LEA sums at 32 bits whatever the address size.
                let address = match (ty, Self::address_bytes(instruction)) {
                    (Type::I32, 4 | 8) | (Type::I64, 8) => self.offset(instruction, ty)?,
                    _ => {
                        let address = self.effective(instruction)?;
                        self.block.trunc(ty, address)
                    }
                };
                self.set_operand(instruction, address)?;
            }
            Mnemonic::Movzx | Mnemonic::Movsx | Mnemonic::Movsxd => {
                let signed = instruction.mnemonic() != Mnemonic::Movzx;
                let from = self.width_of(instruction, 1)?;
                let to = self.width_of(instruction, 0)?;
                let value = self.operand(instruction, 1, from)?;
                let value = self.extended(signed, to, value);
                self.set_operand(instruction, value)?;
            }
            mnemonic if alu(mnemonic).is_some() => {
                let (op, kind) = alu(mnemonic)?;
                let ty = self.operand_type(instruction)?;
                let (a, b, result) = if self.atomic {
                    let b = self.operand(instruction, 1, ty)?;
                    let (a, result) = self.locked(instruction, op, b)?;
                    (a, b, result)
                } else {
                    let a = self.operand(instruction, 0, ty)?;
                    let b = self.operand(instruction, 1, ty)?;
                    let result = self.binary(op, a, b);
                    if !matches!(mnemonic, Mnemonic::Cmp | Mnemonic::Test) {
                        self.set_operand(instruction, result)?;
                    }
                    (a, b, result)
                };
                self.set_flags(kind, ty, a, b, result);
            }
            Mnemonic::Adc | Mnemonic::Sbb => {
                let ty = self.operand_type(instruction)?;
                let a = self.operand(instruction, 0, ty)?;
                let b = self.operand(instruction, 1, ty)?;
                let carry = self.condition(ConditionCode::b);
                let carried = self.block.zext(ty, carry);
                let (op, kind) = match instruction.mnemonic() {
                    Mnemonic::Adc => (Binary::Add, Kind::Adc),
                    _ => (Binary::Sub, Kind::Sbb),
                };
                let partial = self.binary(op, a, b);
                let result = self.binary(op, partial, carried);
                self.set_operand(instruction, result)?;
                self.set_flags(kind, ty, a, b, result);
                if let Some(flags) = &mut self.flags {
                    flags.carry = Some(carry);
                }
            }
            Mnemonic::Inc | Mnemonic::Dec => {
                let ty = self.operand_type(instruction)?;
                let one = self.constant(ty, 1);
                let (op, kind) = match instruction.mnemonic() {
                    Mnemonic::Inc => (Binary::Add, Kind::Inc),
                    _ => (Binary::Sub, Kind::Dec),
                };
                let (a, result) = if self.atomic {
                    self.locked(instruction, op, one)?
                } else {
                    let a = self.operand(instruction, 0, ty)?;
                    let result = self.binary(op, a, one);
                    self.set_operand(instruction, result)?;
                    (a, result)
                };
                let (carry, kept) = self.kept_carry();
                self.set_flags(kind, ty, a, one, result);
                if let Some(flags) = &mut self.flags {
                    (flags.carry, flags.kept) = (carry, kept);
                }
            }
            Mnemonic::Neg => {
                let ty = self.width_of(instruction, 0)?;
                let a = self.operand(instruction, 0, ty)?;
                let zero = self.constant(ty, 0);
                let result = self.binary(Binary::Sub, zero, a);
                self.set_operand(instruction, result)?;
                self.set_flags(Kind::Sub, ty, zero, a, result);
            }
            Mnemonic::Not => {
                let ty = self.width_of(instruction, 0)?;
                if self.atomic {
                    let ones = self.constant(ty, mask(ty));
                    self.locked(instruction, Binary::Xor, ones)?;
                } else {
                    let a = self.operand(instruction, 0, ty)?;
                    let result = self.block.unary(Unary::Not, a);
                    self.set_operand(instruction, result)?;
                }
            }
            Mnemonic::Shl | Mnemonic::Sal | Mnemonic::Shr | Mnemonic::Sar => {
                self.shift(instruction)?;
            }
            Mnemonic::Rol | Mnemonic::Ror => self.rotate(instruction)?,
            Mnemonic::Rcl | Mnemonic::Rcr | Mnemonic::Shld | Mnemonic::Shrd => {
                self.bit_shift(instruction)?;
            }
            Mnemonic::Imul if instruction.op_count() >= 2 => {
                let ty = self.operand_type(instruction)?;
                let first = (instruction.op_count() == 3) as u32;
                let a = self.operand(instruction, first, ty)?;
                let b = self.operand(instruction, first + 1, ty)?;
                let result = self.binary(Binary::Mul, a, b);
                self.set_operand(instruction, result)?;
                self.set_flags(Kind::Mul, ty, a, b, result);
            }
            Mnemonic::Mul | Mnemonic::Imul => self.multiply(instruction)?,
            Mnemonic::Div | Mnemonic::Idiv => self.divide(instruction)?,
            Mnemonic::Cbw | Mnemonic::Cwde | Mnemonic::Cdqe => {
                let (from, to) = match instruction.mnemonic() {
                    Mnemonic::Cbw => (Type::I8, Type::I16),
                    Mnemonic::Cwde => (Type::I16, Type::I32),
                    _ => (Type::I32, Type::I64),
                };
                let value = self.get(Gpr::new(0, from));
                let value = self.block.sext(to, value);
                self.put(Gpr::new(0, to), value);
            }
            Mnemonic::Cwd | Mnemonic::Cdq | Mnemonic::Cqo => {
                let ty = match instruction.mnemonic() {
                    Mnemonic::Cwd => Type::I16,
                    Mnemonic::Cdq => Type::I32,
                    _ => Type::I64,
                };
                let value = self.get(Gpr::new(0, ty));
                let sign = self.constant(ty, u64::from(bits(ty) - 1));
                let sign = self.binary(Binary::Sar, value, sign);
                self.put(Gpr::new(2, ty), sign);
            }
            Mnemonic::Bswap => {
                let gpr = self.register(instruction.op0_register())?;
                // The manuals leave a 16-bit swap undefined; CPUs clear it.
                let value = match gpr.ty {
                    Type::I16 => self.constant(Type::I16, 0),
                    _ => {
                        let value = self.get(gpr);
                        self.block.unary(Unary::Swap, value)
                    }
                };
                self.put(gpr, value);
            }
            Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => {
                self.bit_test(instruction)?;
            }
            Mnemonic::Tzcnt | Mnemonic::Lzcnt if self.mode & V3 != 0 => {
                self.count_zeros(instruction)?;
            }
            Mnemonic::Bsf | Mnemonic::Bsr | Mnemonic::Tzcnt | Mnemonic::Lzcnt => {
                self.bit_scan(instruction)?;
            }
            Mnemonic::Movbe if self.mode & V3 != 0 => {
                let ty = self.width_of(instruction, 0)?;
                let value = self.operand(instruction, 1, ty)?;
                let value = match ty {
                    Type::I16 => {
                        let wide = self.block.zext(Type::I32, value);
                        let swapped = self.block.unary(Unary::Swap, wide);
                        let sixteen = self.constant(Type::I32, 16);
                        let swapped = self.binary(Binary::Shr, swapped, sixteen);
                        self.block.trunc(Type::I16, swapped)
                    }
                    _ => self.block.unary(Unary::Swap, value),
                };
                self.set_operand(instruction, value)?;
            }
            // With memory, which the encoding names first.
            Mnemonic::Xchg if self.atomic => {
                let gpr = self.register(instruction.op1_register())?;
                let value = self.get(gpr);
                let address = self.address(instruction)?;
                let old = self.block.atomic(Atomic::Swap, address, value);
                self.put(gpr, old);
            }
            Mnemonic::Xchg => {
                let ty = self.operand_type(instruction)?;
                let a = self.operand(instruction, 0, ty)?;
                let b = self.operand(instruction, 1, ty)?;
                let other = self.register(instruction.op1_register())?;
                self.set_operand(instruction, b)?;
                self.put(other, a);
            }
            Mnemonic::Xadd if self.atomic => {
                let ty = self.width_of(instruction, 0)?;
                let b = self.operand(instruction, 1, ty)?;
                let other = self.register(instruction.op1_register())?;
                let (a, sum) = self.locked(instruction, Binary::Add, b)?;
                self.put(other, a);
                self.set_flags(Kind::Add, ty, a, b, sum);
            }
            Mnemonic::Xadd => {
                let ty = self.width_of(instruction, 0)?;
                let a = self.operand(instruction, 0, ty)?;
                let b = self.operand(instruction, 1, ty)?;
                let other = self.register(instruction.op1_register())?;
                let sum = self.binary(Binary::Add, a, b);
                // Memory first, for its fault; a register takes the sum last,
                // should it be the source too.
                if instruction.op0_kind() == OpKind::Memory {
                    self.set_operand(instruction, sum)?;
                    self.put(other, a);
                } else {
                    self.put(other, a);
                    self.set_operand(instruction, sum)?;
                }
                self.set_flags(Kind::Add, ty, a, b, sum);
            }
            Mnemonic::Cmpxchg => self.compare_exchange(instruction)?,
            Mnemonic::Cmpxchg8b | Mnemonic::Cmpxchg16b => {
                self.compare_exchange_double(instruction)?
            }
            Mnemonic::Popcnt => {
                let ty = self.width_of(instruction, 0)?;
                let value = self.operand(instruction, 1, ty)?;
                let wide = match ty {
                    Type::I64 => value,
                    _ => self.block.zext(Type::I32, value),
                };
                let count = self.block.unary(Unary::PopCount, wide);
                let count = self.block.trunc(ty, count);
                self.set_operand(instruction, count)?;
                let zero = self.constant(ty, 0);
                let empty = self.block.compare(Condition::Eq, value, zero);
                let (zf, none) = (self.constant(Type::I64, ZF), self.constant(Type::I64, 0));
                let flags = self.block.select(empty, zf, none);
                self.set_raw(flags);
            }
            Mnemonic::Crc32 => {
                let gpr = self.register(instruction.op0_register())?;
                let size = self.width_of(instruction, 1)?;
                let data = self.operand(instruction, 1, size)?;
                let crc = self.get(Gpr::new(gpr.index, Type::I32));
                let crc = self.block.crc32c(crc, data);
                self.put(gpr, crc);
            }
            // CMOVcc and SETcc: the conditions besides branches'.
            _ if Self::conditional(instruction) && instruction.op_count() == 2 => {
                let ty = self.width_of(instruction, 0)?;
                let gpr = self.register(instruction.op0_register())?;
                let taken = self.condition(instruction.condition_code());
                let source = self.operand(instruction, 1, ty)?;
                let kept = self.get(gpr);
                let value = self.block.select(taken, source, kept);
                self.put(gpr, value);
            }
            _ if Self::conditional(instruction) && instruction.op_count() == 1 => {
                let taken = self.condition(instruction.condition_code());
                self.set_operand(instruction, taken)?;
            }
            Mnemonic::Clc | Mnemonic::Stc | Mnemonic::Cmc => {
                let flags = self.materialized();
                let op = match instruction.mnemonic() {
                    Mnemonic::Clc => Binary::And,
                    Mnemonic::Stc => Binary::Or,
                    _ => Binary::Xor,
                };
                let bit = match op {
                    Binary::And => !CF,
                    _ => CF,
                };
                let bit = self.constant(Type::I64, bit);
                let flags = self.binary(op, flags, bit);
                self.set_raw(flags);
            }
            Mnemonic::Cld | Mnemonic::Std => {
                self.rflags_bit(DF, instruction.mnemonic() == Mnemonic::Std);
            }
            Mnemonic::Lahf => {
                let flags = self.materialized();
                let low = self.block.trunc(Type::I8, flags);
                let reserved = self.constant(Type::I8, 2);
                let value = self.binary(Binary::Or, low, reserved);
                let ah = Gpr {
                    index: 0,
                    ty: Type::I8,
                    high: true,
                };
                self.put(ah, value);
            }
            Mnemonic::Sahf => {
                const LOW: u64 = 0xd5;
                let flags = self.materialized();
                let ah = self.get(Gpr {
                    index: 0,
                    ty: Type::I8,
                    high: true,
                });
                let ah = self.block.zext(Type::I64, ah);
                let (kept, taken) = (
                    self.constant(Type::I64, !LOW),
                    self.constant(Type::I64, LOW),
                );
                let kept = self.binary(Binary::And, flags, kept);
                let taken = self.binary(Binary::And, ah, taken);
                let flags = self.binary(Binary::Or, kept, taken);
                self.set_raw(flags);
            }
            Mnemonic::Xlatb => {
                let al = self.get(Gpr::new(0, Type::I8));
                let al = self.block.zext(Type::I64, al);
                // The decoder names AL as the index, so an effective address
                // would add all of RAX.
                let gpr = self.register(instruction.memory_base())?;
                let base = self.read(gpr.index, Type::I64);
                let offset = self.binary(Binary::Add, base, al);
                let bytes = instruction.memory_base().size();
                let offset = match bytes {
                    8 => offset,
                    _ => {
                        let narrow = self.block.trunc(width(bytes)?, offset);
                        self.block.zext(Type::I64, narrow)
                    }
                };
                let at = self.segment_of(instruction);
                let at = self.linear(at, offset, 1, false);
                let value = self.block.load(Type::I8, at);
                self.put(Gpr::new(0, Type::I8), value);
            }
            Mnemonic::Salc => {
                let carry = self.condition(ConditionCode::b);
                let (ones, zero) = (self.constant(Type::I8, 0xff), self.constant(Type::I8, 0));
                let value = self.block.select(carry, ones, zero);
                self.put(Gpr::new(0, Type::I8), value);
            }
            Mnemonic::Mfence => self.block.fence(),
            // TSO's acquire loads and release stores order what these do.
            Mnemonic::Lfence | Mnemonic::Sfence | Mnemonic::Pause => {}
            // Caches are coherent, and prefetches are hints.
            Mnemonic::Prefetchnta
            | Mnemonic::Prefetcht0
            | Mnemonic::Prefetcht1
            | Mnemonic::Prefetcht2
            | Mnemonic::Prefetchw
            | Mnemonic::Clflush => {}
            _ if Self::is_string(instruction) => self.string(instruction)?,
            _ => return None,
        }
        Some(())
    }

    fn conditional(instruction: &Instruction) -> bool {
        instruction.condition_code() != ConditionCode::None
            && matches!(instruction.op0_kind(), OpKind::Register | OpKind::Memory)
    }

    /// Sets or clears a bit of RFLAGS outside the arithmetic flags.
    pub(crate) fn rflags_bit(&mut self, bit: u64, set: bool) {
        let field = offset_of!(State, rflags) as u32;
        let rflags = self.block.get(Type::I64, field);
        let rflags = match set {
            true => {
                let bit = self.constant(Type::I64, bit);
                self.binary(Binary::Or, rflags, bit)
            }
            false => {
                let bit = self.constant(Type::I64, !bit);
                self.binary(Binary::And, rflags, bit)
            }
        };
        self.block.set(field, rflags);
    }

    /// The CPU-state fields of the stored flags: kind, operands and result.
    fn flag_fields(&self) -> [u32; 4] {
        [
            offset_of!(State, flags.kind) as u32,
            offset_of!(State, flags.a) as u32,
            offset_of!(State, flags.b) as u32,
            offset_of!(State, flags.result) as u32,
        ]
    }

    /// The count of a shift or rotate: its immediate, or CL, masked to the
    /// operand's limit, at `ty`.
    fn count(&mut self, instruction: &Instruction, ty: Type) -> Option<Count> {
        let limit = if ty == Type::I64 { 63 } else { 31 };
        match instruction.op1_kind() {
            OpKind::Immediate8 => Some(Count::Fixed(u32::from(instruction.immediate8()) & limit)),
            OpKind::Register if instruction.op1_register() == Register::CL => {
                let cl = self.get(Gpr::new(1, Type::I8));
                let cl = self.block.zext(ty, cl);
                let limit = self.constant(ty, u64::from(limit));
                Some(Count::Variable(self.binary(Binary::And, cl, limit)))
            }
            _ => None,
        }
    }

    /// SHL, SHR and SAR by an immediate, 1 or CL. A count of zero changes
    /// neither the operand's flags nor, for CL, the stored ones.
    fn shift(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let (op, kind) = match instruction.mnemonic() {
            Mnemonic::Shl | Mnemonic::Sal => (Binary::Shl, Kind::Shl),
            Mnemonic::Shr => (Binary::Shr, Kind::Shr),
            _ => (Binary::Sar, Kind::Sar),
        };
        // At 32 bits at least, an 8- or 16-bit operand's count stays below
        // the width.
        let wide = if bits(ty) < 32 { Type::I32 } else { ty };
        let count = self.count(instruction, wide)?;
        if let Count::Fixed(0) = count {
            return Some(());
        }
        let a = self.operand(instruction, 0, ty)?;
        let extended = self.extended(matches!(op, Binary::Sar), wide, a);
        let amount = match count {
            Count::Fixed(count) => self.constant(wide, count.into()),
            Count::Variable(count) => count,
        };
        let result = self.binary(op, extended, amount);
        let result = self.block.trunc(ty, result);
        self.set_operand(instruction, result)?;
        match count {
            Count::Fixed(count) => {
                let b = self.constant(ty, count.into());
                self.set_flags(kind, ty, a, b, result);
            }
            Count::Variable(count) => {
                self.store_flags();
                let zero = self.constant(wide, 0);
                let unchanged = self.block.compare(Condition::Eq, count, zero);
                let kind = kind as u64 | u64::from(ty.bytes()) << 8;
                let kind = self.constant(Type::I64, kind);
                for (offset, value) in self.flag_fields().into_iter().zip([kind, a, count, result])
                {
                    let value = self.block.zext(Type::I64, value);
                    let old = self.block.get(Type::I64, offset);
                    let value = self.block.select(unchanged, old, value);
                    self.block.set(offset, value);
                }
                (self.flags, self.flags_dirty) = (None, false);
            }
        }
        Some(())
    }

    /// ROL and ROR, which set CF and OF only; 8- and 16-bit operands by an
    /// immediate or 1 only.
    fn rotate(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let width = bits(ty);
        let right = instruction.mnemonic() == Mnemonic::Ror;
        if matches!(ty, Type::I8 | Type::I16) && instruction.op1_kind() == OpKind::Register {
            return self.bit_shift(instruction);
        }
        let count = self.count(instruction, ty)?;
        if let Count::Fixed(0) = count {
            return Some(());
        }
        let a = self.operand(instruction, 0, ty)?;
        let result = match (count, ty) {
            (Count::Fixed(count), Type::I8 | Type::I16) => match count % width {
                0 => a,
                count => {
                    let left = if right { width - count } else { count };
                    let value = self.block.zext(Type::I32, a);
                    let (up, down) = (
                        self.constant(Type::I32, left.into()),
                        self.constant(Type::I32, (width - left).into()),
                    );
                    let high = self.binary(Binary::Shl, value, up);
                    let low = self.binary(Binary::Shr, value, down);
                    let value = self.binary(Binary::Or, high, low);
                    self.block.trunc(ty, value)
                }
            },
            (Count::Fixed(count), _) => {
                let amount = if right {
                    count
                } else {
                    (width - count) % width
                };
                let amount = self.constant(ty, amount.into());
                self.binary(Binary::Ror, a, amount)
            }
            (Count::Variable(_), Type::I8 | Type::I16) => return None,
            (Count::Variable(count), _) => {
                let amount = match right {
                    true => count,
                    false => {
                        let (width, limit) = (
                            self.constant(ty, width.into()),
                            self.constant(ty, (width - 1).into()),
                        );
                        let amount = self.binary(Binary::Sub, width, count);
                        self.binary(Binary::And, amount, limit)
                    }
                };
                self.binary(Binary::Ror, a, amount)
            }
        };
        self.set_operand(instruction, result)?;
        let bit = |lower: &mut Self, at: u32| {
            let at = lower.constant(ty, at.into());
            let one = lower.constant(ty, 1);
            let shifted = lower.binary(Binary::Shr, result, at);
            let bit = lower.binary(Binary::And, shifted, one);
            lower.block.zext(Type::I64, bit)
        };
        let top = bit(self, width - 1);
        // OF is the top bit against the carry for ROL, and against the next
        // bit down for ROR.
        let (carry, other) = match right {
            true => (top, bit(self, width - 2)),
            false => {
                let carry = bit(self, 0);
                (carry, carry)
            }
        };
        let overflow = self.binary(Binary::Xor, top, other);
        let eleven = self.constant(Type::I64, 11);
        let overflow = self.binary(Binary::Shl, overflow, eleven);
        let old = self.materialized();
        let cleared = self.constant(Type::I64, !(CF | OF));
        let mut flags = self.binary(Binary::And, old, cleared);
        flags = self.binary(Binary::Or, flags, carry);
        flags = self.binary(Binary::Or, flags, overflow);
        if let Count::Variable(count) = count {
            let zero = self.constant(ty, 0);
            let unchanged = self.block.compare(Condition::Eq, count, zero);
            flags = self.block.select(unchanged, old, flags);
        }
        self.set_raw(flags);
        Some(())
    }

    /// MUL and one-operand IMUL into AX, DX:AX, EDX:EAX or RDX:RAX.
    fn multiply(&mut self, instruction: &Instruction) -> Option<()> {
        let signed = instruction.mnemonic() == Mnemonic::Imul;
        let ty = self.width_of(instruction, 0)?;
        let source = self.operand(instruction, 0, ty)?;
        let accumulator = self.get(Gpr::new(0, ty));
        let low = match ty {
            Type::I64 => {
                let low = self.binary(Binary::Mul, accumulator, source);
                let op = match signed {
                    true => Binary::MulHighSigned,
                    false => Binary::MulHighUnsigned,
                };
                let high = self.binary(op, accumulator, source);
                self.put(Gpr::new(0, ty), low);
                self.put(Gpr::new(2, ty), high);
                low
            }
            _ => {
                let wide = if ty == Type::I32 {
                    Type::I64
                } else {
                    Type::I32
                };
                let a = self.extended(signed, wide, accumulator);
                let b = self.extended(signed, wide, source);
                let product = self.binary(Binary::Mul, a, b);
                if ty == Type::I8 {
                    self.put(Gpr::new(0, Type::I16), product);
                } else {
                    let shift = self.constant(wide, bits(ty).into());
                    let high = self.binary(Binary::Shr, product, shift);
                    self.put(Gpr::new(0, ty), product);
                    self.put(Gpr::new(2, ty), high);
                }
                self.block.trunc(ty, product)
            }
        };
        let kind = if signed { Kind::Mul } else { Kind::Umul };
        self.set_flags(kind, ty, accumulator, source, low);
        Some(())
    }

    /// DIV and IDIV of AX, DX:AX, EDX:EAX or RDX:RAX, raising #DE for a zero
    /// divisor or a quotient that does not fit, before anything changes.
    fn divide(&mut self, instruction: &Instruction) -> Option<()> {
        let signed = instruction.mnemonic() == Mnemonic::Idiv;
        let ty = self.width_of(instruction, 0)?;
        let source = self.operand(instruction, 0, ty)?;
        let error = system::exception(DIVIDE_ERROR);
        if ty == Type::I64 {
            let raised = match signed {
                true => {
                    let unused = self.constant(Type::I64, 0);
                    let overflows = self.block.call(overflows, source, unused);
                    let no = self.constant(Type::I64, 0);
                    self.block.compare(Condition::Ne, overflows, no)
                }
                false => {
                    let high = self.get(Gpr::new(2, ty));
                    self.block.compare(Condition::Uge, high, source)
                }
            };
            self.block.check(raised, error);
            let signed = self.constant(Type::I64, signed.into());
            self.block.call(divide, source, signed);
            return Some(());
        }
        let wide = if ty == Type::I32 {
            Type::I64
        } else {
            Type::I32
        };
        let dividend = match ty {
            Type::I8 => {
                let ax = self.get(Gpr::new(0, Type::I16));
                self.extended(signed, wide, ax)
            }
            _ => {
                let (high, low) = (self.get(Gpr::new(2, ty)), self.get(Gpr::new(0, ty)));
                let (high, low) = (self.block.zext(wide, high), self.block.zext(wide, low));
                let shift = self.constant(wide, bits(ty).into());
                let high = self.binary(Binary::Shl, high, shift);
                self.binary(Binary::Or, high, low)
            }
        };
        let divisor = self.extended(signed, wide, source);
        let zero = self.constant(wide, 0);
        let raised = self.block.compare(Condition::Eq, divisor, zero);
        self.block.check(raised, error);
        // A double-width minimum divided by -1 traps in the host IDIV
        // before the guest's narrower quotient can be checked.
        if signed && ty != Type::I8 {
            let minimum = self.constant(wide, 1 << (bits(wide) - 1));
            let minus_one = self.constant(wide, mask(wide));
            let min = self.block.compare(Condition::Eq, dividend, minimum);
            let neg = self.block.compare(Condition::Eq, divisor, minus_one);
            let overflow = self.binary(Binary::And, min, neg);
            self.block.check(overflow, error);
        }
        let div = if signed {
            Binary::DivSigned
        } else {
            Binary::DivUnsigned
        };
        let quotient = self.binary(div, dividend, divisor);
        let product = self.binary(Binary::Mul, quotient, divisor);
        let remainder = self.binary(Binary::Sub, dividend, product);
        let raised = match signed {
            true => {
                let fitted = self.block.trunc(ty, quotient);
                let fitted = self.block.sext(wide, fitted);
                self.block.compare(Condition::Ne, quotient, fitted)
            }
            false => {
                let most = self.constant(wide, mask(ty));
                self.block.compare(Condition::Ugt, quotient, most)
            }
        };
        self.block.check(raised, error);
        if ty == Type::I8 {
            let (quotient, remainder) = (
                self.block.trunc(Type::I8, quotient),
                self.block.trunc(Type::I8, remainder),
            );
            let (quotient, remainder) = (
                self.block.zext(Type::I16, quotient),
                self.block.zext(Type::I16, remainder),
            );
            let eight = self.constant(Type::I16, 8);
            let remainder = self.binary(Binary::Shl, remainder, eight);
            let ax = self.binary(Binary::Or, remainder, quotient);
            self.put(Gpr::new(0, Type::I16), ax);
        } else {
            self.put(Gpr::new(0, ty), quotient);
            self.put(Gpr::new(2, ty), remainder);
        }
        Some(())
    }

    /// BT, BTS, BTR and BTC, which set CF to the bit; a register's bit
    /// offset reaches beyond a memory operand.
    fn bit_test(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let width = bits(ty);
        let offset = match instruction.op1_kind() {
            OpKind::Immediate8 => self.constant(ty, u64::from(instruction.immediate8())),
            OpKind::Register => {
                let gpr = self.register(instruction.op1_register())?;
                self.get(gpr)
            }
            _ => return None,
        };
        let limit = self.constant(ty, (width - 1).into());
        let index = self.binary(Binary::And, offset, limit);
        let one = self.constant(ty, 1);
        let selected = self.binary(Binary::Shl, one, index);
        let change = match instruction.mnemonic() {
            Mnemonic::Bts => Some(Atomic::Set),
            Mnemonic::Btr => Some(Atomic::Clear),
            Mnemonic::Btc => Some(Atomic::Xor),
            _ => None,
        };
        let value = match instruction.op0_kind() {
            OpKind::Register => {
                let gpr = self.register(instruction.op0_register())?;
                let value = self.get(gpr);
                if let Some(change) = change {
                    let changed = self.changed(change, value, selected);
                    self.put(gpr, changed);
                }
                value
            }
            OpKind::Memory => {
                let mut address = self.address(instruction)?;
                if instruction.op1_kind() == OpKind::Register {
                    let offset = self.block.sext(Type::I64, offset);
                    let shift = self.constant(Type::I64, width.trailing_zeros().into());
                    let words = self.binary(Binary::Sar, offset, shift);
                    let shift = self.constant(Type::I64, ty.bytes().trailing_zeros().into());
                    let bytes = self.binary(Binary::Shl, words, shift);
                    address = self.binary(Binary::Add, address, bytes);
                    if self.mode & crate::LONG_MODE == 0 {
                        let narrow = self.block.trunc(Type::I32, address);
                        address = self.block.zext(Type::I64, narrow);
                    }
                }
                match change {
                    Some(change) if self.atomic => self.block.atomic(change, address, selected),
                    Some(change) => {
                        let value = self.block.load(ty, address);
                        let changed = self.changed(change, value, selected);
                        self.block.store(address, changed);
                        value
                    }
                    None => self.block.load(ty, address),
                }
            }
            _ => return None,
        };
        let shifted = self.binary(Binary::Shr, value, index);
        let bit = self.binary(Binary::And, shifted, one);
        let old = self.materialized();
        let cleared = self.constant(Type::I64, !CF);
        let flags = self.binary(Binary::And, old, cleared);
        let bit = self.block.zext(Type::I64, bit);
        let flags = self.binary(Binary::Or, flags, bit);
        self.set_raw(flags);
        Some(())
    }

    /// `value` with the `selected` bits set, cleared or flipped.
    fn changed(&mut self, change: Atomic, value: Value, selected: Value) -> Value {
        match change {
            Atomic::Clear => {
                let others = self.block.unary(Unary::Not, selected);
                self.binary(Binary::And, value, others)
            }
            Atomic::Xor => self.binary(Binary::Xor, value, selected),
            _ => self.binary(Binary::Or, value, selected),
        }
    }

    /// BSF and BSR, setting ZF for a zero source; a 16-bit source scans
    /// within 32 bits.
    fn bit_scan(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let gpr = self.register(instruction.op0_register())?;
        let source = self.operand(instruction, 1, ty)?;
        let kept = self.get(gpr);
        let zero = self.constant(ty, 0);
        let empty = self.block.compare(Condition::Eq, source, zero);
        let wide = if ty == Type::I16 { Type::I32 } else { ty };
        let scanned = self.block.zext(wide, source);
        let index = match instruction.mnemonic() {
            Mnemonic::Bsf | Mnemonic::Tzcnt => self.block.unary(Unary::TrailingZeros, scanned),
            _ => {
                let leading = self.block.unary(Unary::LeadingZeros, scanned);
                let top = self.constant(wide, (bits(wide) - 1).into());
                self.binary(Binary::Sub, top, leading)
            }
        };
        let index = self.block.trunc(ty, index);
        let value = self.block.select(empty, kept, index);
        self.put(gpr, value);
        self.set_flags(Kind::Logic, ty, source, source, source);
        Some(())
    }

    /// TZCNT and LZCNT.
    fn count_zeros(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let source = self.operand(instruction, 1, ty)?;
        let wide = if ty == Type::I16 { Type::I32 } else { ty };
        let extra = u64::from(bits(wide) - bits(ty));
        let mut value = self.block.zext(wide, source);
        let op = match instruction.mnemonic() {
            Mnemonic::Tzcnt => Unary::TrailingZeros,
            _ => Unary::LeadingZeros,
        };
        if extra != 0 {
            // Ones beyond the operand end the count.
            let shift = self.constant(wide, extra);
            if matches!(op, Unary::LeadingZeros) {
                value = self.binary(Binary::Shl, value, shift);
            }
            let ones = match op {
                Unary::LeadingZeros => mask(ty),
                _ => mask(ty) << bits(ty),
            };
            let ones = self.constant(wide, ones);
            value = self.binary(Binary::Or, value, ones);
        }
        let count = self.block.unary(op, value);
        let count = self.block.trunc(ty, count);
        self.set_operand(instruction, count)?;
        let zero = self.constant(ty, 0);
        let empty = self.block.compare(Condition::Eq, source, zero);
        let none = self.block.compare(Condition::Eq, count, zero);
        self.set_bits(&[(CF, empty), (ZF, none)]);
        Some(())
    }

    /// Sets each flag whose `I8` condition holds and clears the others.
    fn set_bits(&mut self, flags: &[(u64, Value)]) {
        let mut raw = self.constant(Type::I64, 0);
        for &(flag, holds) in flags {
            let bit = self.block.zext(Type::I64, holds);
            let shift = self.constant(Type::I64, flag.trailing_zeros().into());
            let bit = self.binary(Binary::Shl, bit, shift);
            raw = self.binary(Binary::Or, raw, bit);
        }
        self.set_raw(raw);
    }

    /// BMI1 and BMI2 but TZCNT.
    pub(crate) fn bit_manipulation(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let width = u64::from(bits(ty));
        let (zero, one) = (self.constant(ty, 0), self.constant(ty, 1));
        match instruction.mnemonic() {
            Mnemonic::Andn => {
                let a = self.operand(instruction, 1, ty)?;
                let b = self.operand(instruction, 2, ty)?;
                let a = self.block.unary(Unary::Not, a);
                let result = self.binary(Binary::And, a, b);
                self.set_operand(instruction, result)?;
                self.set_flags(Kind::Logic, ty, result, result, result);
            }
            Mnemonic::Blsi | Mnemonic::Blsmsk | Mnemonic::Blsr => {
                let source = self.operand(instruction, 1, ty)?;
                let (op, other, carry) = match instruction.mnemonic() {
                    Mnemonic::Blsi => {
                        let negated = self.block.unary(Unary::Neg, source);
                        (Binary::And, negated, Condition::Ne)
                    }
                    Mnemonic::Blsmsk => {
                        let below = self.binary(Binary::Sub, source, one);
                        (Binary::Xor, below, Condition::Eq)
                    }
                    _ => {
                        let below = self.binary(Binary::Sub, source, one);
                        (Binary::And, below, Condition::Eq)
                    }
                };
                let result = self.binary(op, source, other);
                self.set_operand(instruction, result)?;
                let carry = self.block.compare(carry, source, zero);
                self.result_flags(result, carry);
            }
            Mnemonic::Bzhi => {
                let source = self.operand(instruction, 1, ty)?;
                let control = self.operand(instruction, 2, ty)?;
                let index = self.byte(control, 0);
                let kept = self.low_bits(ty, index);
                let result = self.binary(Binary::And, source, kept);
                self.set_operand(instruction, result)?;
                let limit = self.constant(Type::I32, width);
                let beyond = self.block.compare(Condition::Uge, index, limit);
                self.result_flags(result, beyond);
            }
            Mnemonic::Bextr => {
                let source = self.operand(instruction, 1, ty)?;
                let control = self.operand(instruction, 2, ty)?;
                let (start, length) = (self.byte(control, 0), self.byte(control, 8));
                let amount = self.shift_count(ty, start);
                let shifted = self.binary(Binary::Shr, source, amount);
                let limit = self.constant(Type::I32, width);
                let within = self.block.compare(Condition::Ult, start, limit);
                let shifted = self.block.select(within, shifted, zero);
                let kept = self.low_bits(ty, length);
                let result = self.binary(Binary::And, shifted, kept);
                self.set_operand(instruction, result)?;
                self.set_flags(Kind::Logic, ty, result, result, result);
            }
            Mnemonic::Mulx => {
                let (high, low) = (
                    self.register(instruction.op0_register())?,
                    self.register(instruction.op1_register())?,
                );
                let a = self.get(Gpr::new(2, ty));
                let b = self.operand(instruction, 2, ty)?;
                let (lower, upper) = match ty {
                    Type::I64 => (
                        self.binary(Binary::Mul, a, b),
                        self.binary(Binary::MulHighUnsigned, a, b),
                    ),
                    _ => {
                        let a = self.block.zext(Type::I64, a);
                        let b = self.block.zext(Type::I64, b);
                        let product = self.binary(Binary::Mul, a, b);
                        let shift = self.constant(Type::I64, width);
                        (product, self.binary(Binary::Shr, product, shift))
                    }
                };
                // The high half last, which wins where both are one register.
                self.put(low, lower);
                self.put(high, upper);
            }
            Mnemonic::Pdep | Mnemonic::Pext => {
                let value = self.operand(instruction, 1, ty)?;
                let mask = self.operand(instruction, 2, ty)?;
                let value = self.block.zext(Type::I64, value);
                let mask = self.block.zext(Type::I64, mask);
                let result = match instruction.mnemonic() {
                    Mnemonic::Pdep => self.block.read(deposit, value, mask),
                    _ => self.block.read(extract, value, mask),
                };
                self.set_operand(instruction, result)?;
            }
            Mnemonic::Rorx | Mnemonic::Sarx | Mnemonic::Shlx | Mnemonic::Shrx => {
                let source = self.operand(instruction, 1, ty)?;
                let (op, count) = match instruction.mnemonic() {
                    Mnemonic::Rorx => {
                        let count = u64::from(instruction.immediate8()) & (width - 1);
                        (Binary::Ror, self.constant(ty, count))
                    }
                    mnemonic => {
                        let count = self.operand(instruction, 2, ty)?;
                        let op = match mnemonic {
                            Mnemonic::Sarx => Binary::Sar,
                            Mnemonic::Shlx => Binary::Shl,
                            _ => Binary::Shr,
                        };
                        (op, self.shift_count(ty, count))
                    }
                };
                let result = self.binary(op, source, count);
                self.set_operand(instruction, result)?;
            }
            _ => return None,
        }
        Some(())
    }

    /// The byte at bit `at`, an `I32`.
    fn byte(&mut self, value: Value, at: u64) -> Value {
        let value = self.block.trunc(Type::I32, value);
        let at = self.constant(Type::I32, at);
        let value = self.binary(Binary::Shr, value, at);
        let byte = self.constant(Type::I32, 0xff);
        self.binary(Binary::And, value, byte)
    }

    /// `count` modulo the width of `ty`, at that type.
    fn shift_count(&mut self, ty: Type, count: Value) -> Value {
        let count = match self.block.ty(count) {
            from if from == ty => count,
            Type::I64 => self.block.trunc(ty, count),
            _ => self.block.zext(ty, count),
        };
        let within = self.constant(ty, u64::from(bits(ty) - 1));
        self.binary(Binary::And, count, within)
    }

    /// The low `count` bits set, an `I32` that may pass the width.
    fn low_bits(&mut self, ty: Type, count: Value) -> Value {
        let (one, ones) = (self.constant(ty, 1), self.constant(ty, mask(ty)));
        let amount = self.shift_count(ty, count);
        let bit = self.binary(Binary::Shl, one, amount);
        let low = self.binary(Binary::Sub, bit, one);
        let limit = self.constant(Type::I32, bits(ty).into());
        let within = self.block.compare(Condition::Ult, count, limit);
        self.block.select(within, low, ones)
    }

    fn result_flags(&mut self, result: Value, carry: Value) {
        let zero = self.constant(self.block.ty(result), 0);
        let empty = self.block.compare(Condition::Eq, result, zero);
        let negative = self.block.compare(Condition::Slt, result, zero);
        self.set_bits(&[(CF, carry), (ZF, empty), (SF, negative)]);
    }

    /// CMPXCHG: the destination becomes the source where it equals the
    /// accumulator, else the accumulator takes it; a memory destination is
    /// written either way.
    fn compare_exchange(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let destination = self.operand(instruction, 0, ty)?;
        let source = self.operand(instruction, 1, ty)?;
        let accumulator = self.get(Gpr::new(0, ty));
        let equal = self.block.compare(Condition::Eq, accumulator, destination);
        let difference = self.binary(Binary::Sub, accumulator, destination);
        let stored = self.block.select(equal, source, destination);
        match instruction.op0_kind() {
            // A 32-bit register that did not match keeps its upper half.
            OpKind::Register if ty == Type::I32 => {
                let index = self.register(instruction.op0_register())?.index;
                let whole = self.get(Gpr::new(index, Type::I64));
                let taken = self.block.zext(Type::I64, source);
                let value = self.block.select(equal, taken, whole);
                self.put(Gpr::new(index, Type::I64), value);
            }
            _ => self.set_operand(instruction, stored)?,
        }
        // A 32-bit accumulator that matched is not written.
        let (gpr, kept, taken) = match ty {
            Type::I32 => {
                let whole = self.get(Gpr::new(0, Type::I64));
                (
                    Gpr::new(0, Type::I64),
                    whole,
                    self.block.zext(Type::I64, destination),
                )
            }
            // A destination that was the accumulator keeps what it took.
            _ => (Gpr::new(0, ty), self.get(Gpr::new(0, ty)), destination),
        };
        let value = self.block.select(equal, kept, taken);
        self.put(gpr, value);
        self.set_flags(Kind::Sub, ty, accumulator, destination, difference);
        Some(())
    }
}

impl Lower<'_> {
    /// CMPXCHG8B: EDX:EAX against the memory operand, which takes ECX:EBX
    /// where they match and otherwise loads into the first pair; the memory
    /// is written either way, and ZF tells which. CMPXCHG16B, the same at
    /// twice the size on a 16-byte aligned operand, is a system operation.
    fn compare_exchange_double(&mut self, instruction: &Instruction) -> Option<()> {
        let address = self.address(instruction)?;
        if instruction.mnemonic() == Mnemonic::Cmpxchg16b {
            let fifteen = self.constant(Type::I64, 15);
            let low = self.binary(Binary::And, address, fifteen);
            let zero = self.constant(Type::I64, 0);
            let misaligned = self.block.compare(Condition::Ne, low, zero);
            self.block
                .check(misaligned, system::fault(system::GENERAL_PROTECTION, 0));
            self.system(instruction, EXCHANGE16, Some(address));
            return Some(());
        }
        let flags = self.materialized();
        let held = self.block.load(Type::I64, address);
        self.loaded = self.atomic.then_some(held);
        let expected = self.wide(0, 2);
        let new = self.wide(3, 1);
        let equal = self.block.compare(Condition::Eq, held, expected);
        let stored = self.block.select(equal, new, held);
        self.commit(address, stored);
        let thirty_two = self.constant(Type::I64, 32);
        let high = self.binary(Binary::Shr, held, thirty_two);
        for (index, loaded) in [(0, held), (2, high)] {
            let kept = self.get(Gpr::new(index, Type::I64));
            let loaded = self.block.trunc(Type::I32, loaded);
            let loaded = self.block.zext(Type::I64, loaded);
            let value = self.block.select(equal, kept, loaded);
            self.write(index, value);
        }
        let others = self.constant(Type::I64, !ZF);
        let flags = self.binary(Binary::And, flags, others);
        let zf = self.block.zext(Type::I64, equal);
        let six = self.constant(Type::I64, 6);
        let zf = self.binary(Binary::Shl, zf, six);
        let flags = self.binary(Binary::Or, flags, zf);
        self.set_raw(flags);
        Some(())
    }

    fn wide(&mut self, low: usize, high: usize) -> Value {
        let (low, high) = (
            self.get(Gpr::new(low, Type::I32)),
            self.get(Gpr::new(high, Type::I32)),
        );
        let low = self.block.zext(Type::I64, low);
        let high = self.block.zext(Type::I64, high);
        let thirty_two = self.constant(Type::I64, 32);
        let high = self.binary(Binary::Shl, high, thirty_two);
        self.binary(Binary::Or, low, high)
    }
}

/// The result, or where `flags`, the arithmetic flags of RCL, RCR, ROL, ROR,
/// SHLD or SHRD; `packed` holds the operation, the width in bytes, the
/// count and, for the flags, 1 above it, and the state's operand holds the
/// bits a double shift brings in.
extern "C" fn bits_of(state: *mut u8, value: u64, packed: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    let state = unsafe { &*state.cast::<State>() };
    let (operation, bytes, count) = (packed & 7, packed >> 8 & 0xff, packed >> 16 & 0xff);
    let flags = crate::arithmetic(state);
    let width = 8 * bytes as u32;
    let mask = u64::MAX >> (64 - width);
    let value = value & mask;
    let carry = flags & CF != 0;
    let top = |value: u64| value >> (width - 1) & 1 != 0;
    let limit = if bytes == 8 { 63 } else { 31 };
    let masked = count & limit;
    let (result, carry_out, overflow) = match operation {
        RCL | RCR => {
            let span = width + 1;
            let turns = masked as u32 % span;
            if turns == 0 && packed >> 24 & 1 != 0 {
                return flags;
            }
            let mut wide = u128::from(value) | u128::from(carry) << width;
            let all = (1u128 << span) - 1;
            if turns != 0 {
                wide = match operation {
                    RCL => (wide << turns | wide >> (span - turns)) & all,
                    _ => (wide >> turns | wide << (span - turns)) & all,
                };
            }
            let result = wide as u64 & mask;
            let carry_out = wide >> width & 1 != 0;
            let overflow = match operation {
                RCL => top(result) != carry_out,
                _ => top(result) != top(result << 1),
            };
            (result, carry_out, overflow)
        }
        ROL | ROR => {
            let turns = masked as u32 % width;
            let left = if operation == ROL {
                turns
            } else {
                (width - turns) % width
            };
            let result = match left {
                0 => value,
                left => (value << left | value >> (width - left)) & mask,
            };
            match operation {
                ROL => {
                    let carry_out = result & 1 != 0;
                    (result, carry_out, top(result) != carry_out)
                }
                _ => (result, top(result), top(result) != top(result << 1)),
            }
        }
        _ => {
            let other = state.operand & mask;
            let turns = masked as u32;
            // A count beyond a 16-bit operand's width shifts through it as
            // the double-width value does.
            let (result, carry_out) = match operation {
                SHLD => {
                    let wide = u128::from(value) << width | u128::from(other);
                    // The carry from a 64-bit destination falls outside u128.
                    (
                        (wide << turns >> width) as u64 & mask,
                        turns != 0 && wide >> (2 * width - turns) & 1 != 0,
                    )
                }
                _ => {
                    let wide = u128::from(other) << width | u128::from(value);
                    (
                        (wide >> turns) as u64 & mask,
                        turns != 0 && wide >> (turns - 1) & 1 != 0,
                    )
                }
            };
            (result, carry_out, top(result) != top(value))
        }
    };
    if packed >> 24 & 1 == 0 {
        return result;
    }
    if masked == 0 {
        return flags;
    }
    let mut new = flags & !(CF | OF);
    if carry_out {
        new |= CF;
    }
    if overflow {
        new |= OF;
    }
    if matches!(operation, SHLD | SHRD) {
        let parity = (result as u8).count_ones().is_multiple_of(2);
        new &= !(crate::SF | ZF | crate::PF);
        for (set, bit) in [
            (top(result), crate::SF),
            (result == 0, ZF),
            (parity, crate::PF),
        ] {
            if set {
                new |= bit;
            }
        }
    }
    new
}

const ROL: u64 = 0;
const ROR: u64 = 1;
const RCL: u64 = 2;
const RCR: u64 = 3;
const SHLD: u64 = 4;
const SHRD: u64 = 5;

impl Lower<'_> {
    /// RCL, RCR, SHLD, SHRD and 8- and 16-bit ROL and ROR by CL, through a
    /// helper that gives the result, then, after a store that may fault,
    /// the flags.
    fn bit_shift(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = self.width_of(instruction, 0)?;
        let operation = match instruction.mnemonic() {
            Mnemonic::Rol => ROL,
            Mnemonic::Ror => ROR,
            Mnemonic::Rcl => RCL,
            Mnemonic::Rcr => RCR,
            Mnemonic::Shld => SHLD,
            _ => SHRD,
        };
        let double = matches!(operation, SHLD | SHRD);
        let source = if double { 2 } else { 1 };
        let count = match instruction.op_kind(source) {
            OpKind::Register => {
                let cl = self.get(Gpr::new(1, Type::I8));
                self.block.zext(Type::I64, cl)
            }
            _ => self.constant(Type::I64, u64::from(instruction.immediate8())),
        };
        self.store_flags();
        let a = self.operand(instruction, 0, ty)?;
        if double {
            let gpr = self.register(instruction.op1_register())?;
            let other = self.get(gpr);
            let other = self.block.zext(Type::I64, other);
            self.block.set(offset_of!(State, operand) as u32, other);
        }
        let value = self.block.zext(Type::I64, a);
        let sixteen = self.constant(Type::I64, 16);
        let count = self.binary(Binary::Shl, count, sixteen);
        let head = operation | u64::from(ty.bytes()) << 8;
        let head = self.constant(Type::I64, head);
        let packed = self.binary(Binary::Or, head, count);
        let result = self.block.call(bits_of, value, packed);
        let result = self.block.trunc(ty, result);
        self.set_operand(instruction, result)?;
        let flag = self.constant(Type::I64, 1 << 24);
        let packed = self.binary(Binary::Or, packed, flag);
        let flags = self.block.call(bits_of, value, packed);
        self.set_raw(flags);
        Some(())
    }

    /// The carry an INC or DEC keeps: as a value where the flags before it
    /// give one, else as bits of the stored kind that name where it is,
    /// after the operation that set it moved to the state's kept flags.
    fn kept_carry(&mut self) -> (Option<Value>, Option<Value>) {
        if let Some(flags) = self.flags {
            match flags.kind {
                Kind::Inc | Kind::Dec => return (flags.carry, flags.kept),
                // Logical operations always clear CF.
                Kind::Logic => return (None, None),
                Kind::Sub | Kind::Add | Kind::Raw => {
                    return (Some(self.condition(ConditionCode::b)), None);
                }
                _ => {}
            }
        }
        self.store_flags();
        let [kind, a, b, result] = self.flag_fields();
        let old = self.block.get(Type::I64, kind);
        let mask = self.constant(Type::I64, 0xfe);
        let low = self.binary(Binary::And, old, mask);
        let chained = self.constant(Type::I64, Kind::Inc as u64);
        let chained = self.block.compare(Condition::Eq, low, chained);
        let fields = [
            (kind, offset_of!(State, carried.kind)),
            (a, offset_of!(State, carried.a)),
            (b, offset_of!(State, carried.b)),
            (result, offset_of!(State, carried.result)),
        ];
        for (from, to) in fields {
            let to = to as u32;
            let (new, held) = (
                self.block.get(Type::I64, from),
                self.block.get(Type::I64, to),
            );
            let value = self.block.select(chained, held, new);
            self.block.set(to, value);
        }
        // A chained INC or DEC passes on what its predecessor kept.
        let bits = self.constant(Type::I64, 3 << 16);
        let inherited = self.binary(Binary::And, old, bits);
        let carried = self.constant(Type::I64, 1 << 17);
        (None, Some(self.block.select(chained, inherited, carried)))
    }

    pub(crate) fn segment_of(&self, instruction: &Instruction) -> usize {
        match (instruction.memory_segment() as usize).checked_sub(Register::ES as usize) {
            Some(register) if register <= crate::segment::GS => register,
            _ => crate::segment::DS,
        }
    }
}

#[derive(Clone, Copy)]
enum Count {
    Fixed(u32),
    Variable(Value),
}
