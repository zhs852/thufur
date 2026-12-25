//! Lowering a block: the general registers, operands and addresses, the lazy
//! flags and conditions the instruction modules share, and the dispatch that
//! sends each instruction to its module.
use crate::{
    CF, CPUID, CR0_TS, DECIMAL, FETCH, FLAT, HALT, Kind, LOAD_SEGMENT, LONG_MODE, OF, PF, RDPMC,
    READ_MSR, RETRY, SF, SIMD_TRAPS, SYSCALL, SYSENTER, SYSEXIT, SYSRET, State, TIME_STAMP_DISABLE,
    WRITE_CONTROL, WRITE_MSR, ZF, arithmetic_flags, condition, fpu, legacy, reg_offset,
    segment::{self, CS, FS, GS, SS},
    segment_offset,
    sse::vector_index,
    system::{self, IF},
};
use iced_x86::{
    ConditionCode, EncodingKind, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, OpKind,
    Register,
};
use std::mem::offset_of;
use thufur_translator::ir::{Binary, Block, Condition, Exit, Type, Value};

#[derive(Clone, Copy)]
pub(crate) struct Lazy {
    pub(crate) kind: Kind,
    ty: Type,
    a: Value,
    b: Value,
    result: Value,
    /// An ADC's or SBB's carry in, or the one an INC or DEC keeps, an `I8`.
    pub(crate) carry: Option<Value>,
    /// Where an INC or DEC found no carry to keep, the bits of the stored
    /// kind that say where it is, an `I64`.
    pub(crate) kept: Option<Value>,
}

pub(crate) struct Lower<'a> {
    pub(crate) block: &'a mut Block,
    pub(crate) flags: Option<Lazy>,
    pub(crate) flags_dirty: bool,
    /// A fault would find them.
    pub(crate) flags_kept: bool,
    /// Whether the next instruction is in STI's shadow, and whether this one
    /// is, which ends the block after it through the dispatcher.
    pub(crate) shadow: bool,
    pub(crate) shielded: bool,
    pub(crate) code: &'a [u8],
    pub(crate) start: u64,
    /// Whether the instruction is atomic, and the value of its memory
    /// operand once loaded, which its store must still find there.
    pub(crate) atomic: bool,
    pub(crate) loaded: Option<Value>,
    pub(crate) mode: u64,
    pub(crate) cpl: u32,
    pub(crate) iopl: u32,
    /// CS's base, and the bits of an instruction pointer.
    pub(crate) base: u64,
    pub(crate) wrap: u64,
    /// The stack pointer a POP to memory's address sees.
    pub(crate) moved_stack: Option<Value>,
    pub(crate) info: InstructionInfoFactory,
    /// Whether x87 operations all run the helper.
    pub(crate) exact_x87: bool,
    /// A bit for each YMM register whose upper half the block has cleared.
    pub(crate) cleared: u16,
    pub(crate) ends: bool,
}

pub(crate) fn width(bytes: usize) -> Option<Type> {
    match bytes {
        8 => Some(Type::I64),
        4 => Some(Type::I32),
        2 => Some(Type::I16),
        1 => Some(Type::I8),
        _ => None,
    }
}

/// A general register as an operand: RAX to R15 by index, at a width, or
/// AH, CH, DH or BH.
#[derive(Clone, Copy)]
pub(crate) struct Gpr {
    pub(crate) index: usize,
    pub(crate) ty: Type,
    pub(crate) high: bool,
}

impl Gpr {
    pub(crate) fn new(index: usize, ty: Type) -> Self {
        Self {
            index,
            ty,
            high: false,
        }
    }
}

impl Lower<'_> {
    pub(crate) fn register(&self, register: Register) -> Option<Gpr> {
        let index = (register.full_register() as usize).checked_sub(Register::RAX as usize)?;
        (index < 16).then_some(())?;
        let high = matches!(
            register,
            Register::AH | Register::CH | Register::DH | Register::BH
        );
        Some(Gpr {
            index,
            ty: width(register.size())?,
            high,
        })
    }

    pub(crate) fn get(&mut self, gpr: Gpr) -> Value {
        let mut value = self.block.get(Type::I64, reg_offset(gpr.index));
        if gpr.high {
            let eight = self.block.constant(Type::I64, 8);
            value = self.block.binary(Binary::Shr, value, eight);
        }
        self.block.trunc(gpr.ty, value)
    }

    /// Writes a general register at its width: a 32-bit write clears the
    /// upper half, and an 8- or 16-bit one keeps the other bits.
    pub(crate) fn put(&mut self, gpr: Gpr, value: Value) {
        let value = self.block.trunc(gpr.ty, value);
        if matches!(gpr.ty, Type::I32 | Type::I64) {
            return self.write(gpr.index, value);
        }
        let shift = if gpr.high { 8 } else { 0 };
        let old = self.block.get(Type::I64, reg_offset(gpr.index));
        let merged = self.block.insert(old, value, shift);
        self.write(gpr.index, merged);
    }

    /// The state field of a control register this frontend models.
    fn control(register: Register) -> Option<u32> {
        Some(match register {
            Register::CR0 => offset_of!(State, cr0),
            Register::CR2 => offset_of!(State, cr2),
            Register::CR3 => offset_of!(State, cr3),
            Register::CR4 => offset_of!(State, cr4),
            Register::CR8 => offset_of!(State, apic.tpr),
            _ => return None,
        } as u32)
    }

    /// The field of debug register `register`, if it is one: DR4 and DR5
    /// are DR6 and DR7.
    fn debug_register(register: Register) -> Option<u32> {
        let index = (register as usize).checked_sub(Register::DR0 as usize)?;
        let index = match index {
            4 | 5 => index + 2,
            0..=7 => index,
            _ => return None,
        };
        Some((offset_of!(State, dr) + 8 * index) as u32)
    }

    /// MOV to or from a debug register, which keeps its value.
    fn debug_move(&mut self, instruction: &Instruction) -> Option<()> {
        let (to, from) = (instruction.op0_register(), instruction.op1_register());
        if let Some(field) = Self::debug_register(from) {
            let gpr = self.register(to)?;
            let value = self.block.get(Type::I64, field);
            self.put(gpr, value);
        } else {
            let field = Self::debug_register(to)?;
            let gpr = self.register(from)?;
            let value = self.get(gpr);
            let value = self.block.zext(Type::I64, value);
            self.block.set(field, value);
        }
        Some(())
    }

    /// MOV to or from a control register. A write to CR2 stores it, one to
    /// CR8 may let a held request in, and the others are system operations.
    fn control_move(&mut self, instruction: &Instruction) -> Option<()> {
        let (to, from) = (instruction.op0_register(), instruction.op1_register());
        let tpr = offset_of!(State, apic.tpr) as u32;
        if from == Register::CR8 {
            let gpr = self.register(to)?;
            let value = self.block.get(Type::I64, tpr);
            let four = self.block.constant(Type::I64, 4);
            let class = self.block.binary(Binary::Shr, value, four);
            let low = self.block.constant(Type::I64, 0xf);
            let class = self.block.binary(Binary::And, class, low);
            self.put(gpr, class);
            return Some(());
        }
        if to == Register::CR8 {
            let gpr = self.register(from)?;
            let value = self.get(gpr);
            let reserved = self.block.constant(Type::I64, !0xf);
            let reserved = self.block.binary(Binary::And, value, reserved);
            let zero = self.block.constant(Type::I64, 0);
            let faults = self.block.compare(Condition::Ne, reserved, zero);
            self.block
                .check(faults, system::fault(system::GENERAL_PROTECTION, 0));
            let four = self.block.constant(Type::I64, 4);
            let priority = self.block.binary(Binary::Shl, value, four);
            self.block.set(tpr, priority);
            let next = self.next(instruction);
            let next = self.block.constant(Type::I64, next);
            self.finish(Exit::Dispatch(next));
            return Some(());
        }
        if let Some(field) = Self::control(from) {
            let gpr = self.register(to)?;
            let value = self.block.get(Type::I64, field);
            self.put(gpr, value);
            return Some(());
        }
        let field = Self::control(to)?;
        let gpr = self.register(from)?;
        let value = self.get(gpr);
        let value = self.block.zext(Type::I64, value);
        if to == Register::CR2 {
            self.block.set(field, value);
            return Some(());
        }
        let register = to as u64 - Register::CR0 as u64;
        self.system(instruction, WRITE_CONTROL | register << 16, Some(value));
        Some(())
    }

    /// Raises #GP(0) at the instruction if the CPL is above `level`, ending
    /// the block; returns whether it did.
    pub(crate) fn privileged(&mut self, instruction: &Instruction, level: u32) -> bool {
        if self.cpl > level {
            let fault = system::fault(system::GENERAL_PROTECTION, 0);
            let at = self.ip(instruction);
            self.finish(Exit::Raise(fault, at));
        }
        self.cpl > level
    }

    /// Ends the block with system `operation` of the instruction, with
    /// `operand` for it.
    pub(crate) fn system(
        &mut self,
        instruction: &Instruction,
        operation: u64,
        operand: Option<Value>,
    ) {
        if let Some(operand) = operand {
            self.block.set(offset_of!(State, operand) as u32, operand);
        }
        let operation = operation | (instruction.len() as u64) << 8;
        let at = self.ip(instruction);
        self.finish(Exit::System(operation, at));
    }

    /// MOV to a segment register, a system operation, or from one.
    fn segment_move(&mut self, instruction: &Instruction) -> Option<()> {
        let segment = |register: Register| {
            register
                .is_segment_register()
                .then(|| register as usize - Register::ES as usize)
        };
        if let Some(register) = segment(instruction.op1_register()) {
            let selector = self.block.get(Type::I64, segment_offset(register, 0));
            if instruction.op0_kind() == OpKind::Memory {
                let selector = self.block.trunc(Type::I16, selector);
                return self.set_operand(instruction, selector);
            }
            self.register(instruction.op0_register())?;
            return self.set_operand(instruction, selector);
        }
        let register = segment(instruction.op0_register()).filter(|&register| register != CS)?;
        let selector = match instruction.op1_kind() {
            OpKind::Register => {
                let gpr = self.register(instruction.op1_register())?;
                let value = self.get(gpr);
                self.block.zext(Type::I64, value)
            }
            OpKind::Memory => {
                let address = self.address(instruction)?;
                let selector = self.block.load(Type::I16, address);
                self.block.zext(Type::I64, selector)
            }
            _ => return None,
        };
        self.system(
            instruction,
            LOAD_SEGMENT | (register as u64) << 16,
            Some(selector),
        );
        Some(())
    }

    /// The linear address of a guest offset of the code segment.
    pub(crate) fn pc(&self, offset: u64) -> u64 {
        match self.mode & LONG_MODE {
            0 => self.base.wrapping_add(offset & self.wrap) & 0xffff_ffff,
            _ => offset,
        }
    }

    /// The instruction's linear address, and the next one's.
    pub(crate) fn ip(&self, instruction: &Instruction) -> u64 {
        self.pc(instruction.ip())
    }

    pub(crate) fn next(&self, instruction: &Instruction) -> u64 {
        self.pc(instruction.next_ip())
    }

    /// RDTSC: the TSC in EDX:EAX.
    fn time_stamp(&mut self) {
        let counter = self.block.counter();
        let clock = offset_of!(State, clock_offset) as u32;
        let clock = self.block.get(Type::I64, clock);
        let counter = self.block.binary(Binary::Sub, counter, clock);
        let scale = self
            .block
            .get(Type::I64, offset_of!(State, tsc_scale) as u32);
        let low = self.block.binary(Binary::Mul, counter, scale);
        let high = self.block.binary(Binary::MulHighUnsigned, counter, scale);
        let shift = self.block.constant(Type::I64, 32);
        let low = self.block.binary(Binary::Shr, low, shift);
        let high = self.block.binary(Binary::Shl, high, shift);
        let scaled = self.block.binary(Binary::Or, low, high);
        let offset = self
            .block
            .get(Type::I64, offset_of!(State, tsc_offset) as u32);
        let tsc = self.block.binary(Binary::Add, scaled, offset);
        let eax = self.block.trunc(Type::I32, tsc);
        self.write(0, eax);
        let edx = self.block.binary(Binary::Shr, tsc, shift);
        self.write(2, edx);
    }

    /// SWAPGS: exchanges GS's base with the kernel's.
    fn swap_gs(&mut self) {
        let base = segment_offset(GS, 1);
        let kernel = offset_of!(State, kernel_gs_base) as u32;
        let (user, other) = (
            self.block.get(Type::I64, base),
            self.block.get(Type::I64, kernel),
        );
        self.block.set(base, other);
        self.block.set(kernel, user);
    }

    pub(crate) fn read(&mut self, index: usize, ty: Type) -> Value {
        let value = self.block.get(Type::I64, reg_offset(index));
        self.block.trunc(ty, value)
    }

    /// Writes a register; a 32-bit write clears the upper half.
    pub(crate) fn write(&mut self, index: usize, value: Value) {
        let value = self.block.zext(Type::I64, value);
        self.block.set(reg_offset(index), value);
    }

    /// The offset of the memory operand within its segment, an `I64` that
    /// holds no more than the address size.
    pub(crate) fn effective(&mut self, instruction: &Instruction) -> Option<Value> {
        Some(match Self::address_bytes(instruction) {
            2 => {
                let offset = self.offset(instruction, Type::I64)?;
                let narrow = self.block.trunc(Type::I16, offset);
                self.block.zext(Type::I64, narrow)
            }
            4 => {
                let offset = self.offset(instruction, Type::I32)?;
                self.block.zext(Type::I64, offset)
            }
            _ => self.offset(instruction, Type::I64)?,
        })
    }

    pub(crate) fn address_bytes(instruction: &Instruction) -> usize {
        let (base, index) = (instruction.memory_base(), instruction.memory_index());
        if instruction.is_ip_rel_memory_operand() {
            8
        } else if base != Register::None {
            base.size()
        } else if index != Register::None {
            index.size()
        } else {
            instruction.memory_displ_size() as usize
        }
    }

    /// The memory operand's base, scaled index and displacement summed at
    /// `ty`, an `I32` or `I64`, wrapping there: the offset's low bits, which
    /// a 32-bit address or a narrower LEA keeps.
    pub(crate) fn offset(&mut self, instruction: &Instruction, ty: Type) -> Option<Value> {
        if instruction.is_ip_rel_memory_operand() {
            let target = instruction.ip_rel_memory_address();
            let target = self.block.constant(Type::I64, target);
            return Some(self.block.trunc(ty, target));
        }
        let mut address = None;
        let base = instruction.memory_base();
        let index = instruction.memory_index();
        if base != Register::None {
            let gpr = self.register(base)?;
            let value = match self.moved_stack.filter(|_| gpr.index == 4) {
                Some(moved) if self.block.ty(moved).bytes() > ty.bytes() => {
                    self.block.trunc(ty, moved)
                }
                Some(moved) => self.block.zext(ty, moved),
                None => self.read(gpr.index, ty),
            };
            address = Some(value);
        }
        if index != Register::None {
            let gpr = self.register(index)?;
            let mut value = self.read(gpr.index, ty);
            let scale = instruction.memory_index_scale().trailing_zeros();
            if scale != 0 {
                let shift = self.block.constant(ty, u64::from(scale));
                value = self.block.binary(Binary::Shl, value, shift);
            }
            address = Some(self.sum(address, value));
        }
        let displacement = instruction.memory_displacement64();
        if displacement != 0 || address.is_none() {
            let mask = u64::MAX >> (64 - 8 * u32::from(ty.bytes()));
            let displacement = self.block.constant(ty, displacement & mask);
            address = Some(self.sum(address, displacement));
        }
        address
    }

    /// The linear address of the memory operand, after the checks of its
    /// segment.
    pub(crate) fn address(&mut self, instruction: &Instruction) -> Option<Value> {
        let offset = self.effective(instruction)?;
        let register = self.segment_of(instruction);
        let flat = self.mode & FLAT != 0 && !matches!(register, CS | FS | GS);
        if flat || self.mode & LONG_MODE != 0 {
            return Some(self.linear(register, offset, 1, false));
        }
        let size = instruction.memory_size().size().max(1) as u64;
        let write = self.writes_memory(instruction);
        Some(self.linear(register, offset, size, write))
    }

    /// Whether the instruction writes the memory it names, as opposed to
    /// the stack it may also use.
    fn writes_memory(&mut self, instruction: &Instruction) -> bool {
        let info = self.info.info(instruction);
        (0..instruction.op_count()).any(|operand| {
            instruction.op_kind(operand) == OpKind::Memory
                && matches!(
                    info.op_access(operand),
                    OpAccess::Write
                        | OpAccess::ReadWrite
                        | OpAccess::CondWrite
                        | OpAccess::ReadCondWrite
                )
        })
    }

    /// The linear address of `offset` in segment `register`, an `I64`,
    /// raising #GP or #SS unless the segment lets `size` bytes through.
    pub(crate) fn linear(
        &mut self,
        register: usize,
        offset: Value,
        size: u64,
        write: bool,
    ) -> Value {
        if self.mode & LONG_MODE != 0 {
            return match register {
                FS | GS => {
                    let base = segment_offset(register, segment::BASE);
                    let base = self.block.get(Type::I64, base);
                    self.block.binary(Binary::Add, base, offset)
                }
                _ => offset,
            };
        }
        if self.mode & FLAT != 0 && !matches!(register, CS | FS | GS) {
            return offset;
        }
        let vector = match register {
            SS => segment::STACK_FAULT,
            _ => system::GENERAL_PROTECTION,
        };
        let fault = system::fault(vector, 0);
        let low = self
            .block
            .get(Type::I64, segment_offset(register, segment::LOW));
        let below = self.block.compare(Condition::Ult, offset, low);
        self.block.check(below, fault);
        let field = if write { segment::WRITE } else { segment::READ };
        let end = self.block.get(Type::I64, segment_offset(register, field));
        let extent = self.block.constant(Type::I64, size - 1);
        let last = self.block.binary(Binary::Add, offset, extent);
        let beyond = self.block.compare(Condition::Sgt, last, end);
        self.block.check(beyond, fault);
        let base = self
            .block
            .get(Type::I64, segment_offset(register, segment::BASE));
        let linear = self.block.binary(Binary::Add, base, offset);
        let linear = self.block.trunc(Type::I32, linear);
        self.block.zext(Type::I64, linear)
    }

    fn sum(&mut self, address: Option<Value>, value: Value) -> Value {
        match address {
            Some(address) => self.block.binary(Binary::Add, address, value),
            None => value,
        }
    }

    /// The operation's width: its first register operand's, else its
    /// memory operand's.
    pub(crate) fn operand_type(&self, instruction: &Instruction) -> Option<Type> {
        for operand in 0..instruction.op_count() {
            if instruction.op_kind(operand) == OpKind::Register {
                return width(instruction.op_register(operand).size());
            }
        }
        width(instruction.memory_size().size())
    }

    pub(crate) fn operand(
        &mut self,
        instruction: &Instruction,
        operand: u32,
        ty: Type,
    ) -> Option<Value> {
        match instruction.op_kind(operand) {
            OpKind::Register => {
                let gpr = self.register(instruction.op_register(operand))?;
                Some(self.get(gpr))
            }
            OpKind::Memory => {
                let address = self.address(instruction)?;
                let value = self.block.load(ty, address);
                self.loaded = self.atomic.then_some(value);
                Some(value)
            }
            OpKind::Immediate8
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => {
                // The IR keeps a constant's bits within its type.
                Some(self.block.constant(ty, instruction.immediate(operand)))
            }
            _ => None,
        }
    }

    pub(crate) fn set_operand(&mut self, instruction: &Instruction, value: Value) -> Option<()> {
        match instruction.op0_kind() {
            OpKind::Register => {
                let gpr = self.register(instruction.op0_register())?;
                self.put(gpr, value);
            }
            OpKind::Memory => {
                let address = self.address(instruction)?;
                self.commit(address, value);
            }
            _ => return None,
        }
        Some(())
    }

    /// Stores `value` at `address`; an atomic instruction's store runs the
    /// instruction again, before it has changed anything, if its operand no
    /// longer holds what it loaded.
    pub(crate) fn commit(&mut self, address: Value, value: Value) {
        match self.loaded.take() {
            Some(expected) => {
                let held = self.block.exchange(address, expected, value);
                let changed = self.block.compare(Condition::Ne, held, expected);
                self.block.check(changed, system::exception(RETRY));
            }
            None => self.block.store(address, value),
        }
    }

    pub(crate) fn set_flags(&mut self, kind: Kind, ty: Type, a: Value, b: Value, result: Value) {
        self.flags = Some(Lazy {
            kind,
            ty,
            a,
            b,
            result,
            carry: None,
            kept: None,
        });
        self.flags_dirty = true;
        self.flags_kept = false;
    }

    /// The arithmetic flags in RFLAGS's layout, an `I64`, for an
    /// instruction that changes only some of them. Where nothing reads the
    /// flags it makes of them, as after a rotate in a hash's round, the
    /// helper is never called.
    pub(crate) fn materialized(&mut self) -> Value {
        if let Some(Lazy {
            kind: Kind::Raw, a, ..
        }) = self.flags
        {
            return a;
        }
        self.store_flags();
        let unused = self.block.constant(Type::I64, 0);
        self.block.read(arithmetic_flags, unused, unused)
    }

    /// Sets the arithmetic flags to `flags`, an `I64` in RFLAGS's layout,
    /// which conditions then test directly; lazily, like any others.
    pub(crate) fn set_raw(&mut self, flags: Value) {
        self.set_flags(Kind::Raw, Type::I64, flags, flags, flags);
    }

    /// Condition `cc` of raw flags `flags` where one flag or two decide it.
    fn raw_condition(&mut self, flags: Value, cc: ConditionCode) -> Option<Value> {
        use ConditionCode as C;
        let (bits, set) = match cc {
            C::o | C::no => (OF, cc == C::o),
            C::b | C::ae => (CF, cc == C::b),
            C::e | C::ne => (ZF, cc == C::e),
            C::be | C::a => (CF | ZF, cc == C::be),
            C::s | C::ns => (SF, cc == C::s),
            C::p | C::np => (PF, cc == C::p),
            _ => return None,
        };
        let bits = self.block.constant(Type::I64, bits);
        let tested = self.block.binary(Binary::And, flags, bits);
        let zero = self.block.constant(Type::I64, 0);
        let condition = if set { Condition::Ne } else { Condition::Eq };
        Some(self.block.compare(condition, tested, zero))
    }

    /// Tells a fault what the lazy flags are, which only it needs before
    /// they change or the block ends.
    fn keep_flags(&mut self) {
        let Some(flags) = self.flags.filter(|_| self.flags_dirty && !self.flags_kept) else {
            return;
        };
        if flags.carry.is_some() || flags.kept.is_some() {
            return self.store_flags();
        }
        let kind = flags.kind as u64 | u64::from(flags.ty.bytes()) << 8;
        let kind = self.block.constant(Type::I64, kind);
        self.block.keep(offset_of!(State, flags.kind) as u32, kind);
        for (value, offset) in [
            (flags.a, offset_of!(State, flags.a)),
            (flags.b, offset_of!(State, flags.b)),
            (flags.result, offset_of!(State, flags.result)),
        ] {
            let value = self.block.widen(value);
            self.block.keep(offset as u32, value);
        }
        self.flags_kept = true;
    }

    pub(crate) fn store_flags(&mut self) {
        let Some(flags) = self.flags.filter(|_| self.flags_dirty) else {
            return;
        };
        let kind = flags.kind as u64 | u64::from(flags.ty.bytes()) << 8;
        let mut kind = self.block.constant(Type::I64, kind);
        if let Some(carry) = flags.carry {
            let carry = self.block.zext(Type::I64, carry);
            let sixteen = self.block.constant(Type::I64, 16);
            let carry = self.block.binary(Binary::Shl, carry, sixteen);
            kind = self.block.binary(Binary::Or, kind, carry);
        }
        if let Some(kept) = flags.kept {
            kind = self.block.binary(Binary::Or, kind, kept);
        }
        self.block.set(offset_of!(State, flags.kind) as u32, kind);
        for (value, offset) in [
            (flags.a, offset_of!(State, flags.a)),
            (flags.b, offset_of!(State, flags.b)),
            (flags.result, offset_of!(State, flags.result)),
        ] {
            let value = self.block.widen(value);
            self.block.set(offset as u32, value);
        }
        self.flags_dirty = false;
    }

    /// Condition `cc` as an `I8`, compared directly from the lazy flags
    /// where they give it, else through the helper.
    pub(crate) fn condition(&mut self, cc: ConditionCode) -> Value {
        use ConditionCode as C;
        if let Some(flags) = self.flags.filter(|flags| flags.kind == Kind::Raw)
            && let Some(value) = self.raw_condition(flags.a, cc)
        {
            return value;
        }
        if let Some(flags) = self
            .flags
            .filter(|flags| matches!(flags.kind, Kind::Inc | Kind::Dec))
            && let Some(carry) = flags.carry
            && matches!(cc, C::b | C::ae)
        {
            let zero = self.block.constant(Type::I8, 0);
            let relation = if cc == C::b {
                Condition::Ne
            } else {
                Condition::Eq
            };
            return self.block.compare(relation, carry, zero);
        }
        if let Some(flags) = self.flags.filter(|flags| flags.kind != Kind::Raw) {
            let zero = self.block.constant(flags.ty, 0);
            let (a, b, r) = (flags.a, flags.b, flags.result);
            let direct = match (flags.kind, cc) {
                (Kind::Mul, _) => None,
                (_, C::e) => Some((Condition::Eq, r, zero)),
                (_, C::ne) => Some((Condition::Ne, r, zero)),
                (_, C::s) => Some((Condition::Slt, r, zero)),
                (_, C::ns) => Some((Condition::Sge, r, zero)),
                (Kind::Sub, C::b) => Some((Condition::Ult, a, b)),
                (Kind::Sub, C::ae) => Some((Condition::Uge, a, b)),
                (Kind::Sub, C::be) => Some((Condition::Ule, a, b)),
                (Kind::Sub, C::a) => Some((Condition::Ugt, a, b)),
                (Kind::Sub | Kind::Dec, C::l) => Some((Condition::Slt, a, b)),
                (Kind::Sub | Kind::Dec, C::ge) => Some((Condition::Sge, a, b)),
                (Kind::Sub | Kind::Dec, C::le) => Some((Condition::Sle, a, b)),
                (Kind::Sub | Kind::Dec, C::g) => Some((Condition::Sgt, a, b)),
                (Kind::Logic, C::l) => Some((Condition::Slt, r, zero)),
                (Kind::Logic, C::ge) => Some((Condition::Sge, r, zero)),
                (Kind::Logic, C::le) => Some((Condition::Sle, r, zero)),
                (Kind::Logic, C::g) => Some((Condition::Sgt, r, zero)),
                (Kind::Logic, C::be) => Some((Condition::Eq, r, zero)),
                (Kind::Logic, C::a) => Some((Condition::Ne, r, zero)),
                (Kind::Logic, C::b) => Some((Condition::Ne, zero, zero)),
                (Kind::Logic, C::ae) => Some((Condition::Eq, zero, zero)),
                (Kind::Add, C::b) => Some((Condition::Ult, r, a)),
                (Kind::Add, C::ae) => Some((Condition::Uge, r, a)),
                _ => None,
            };
            if let Some((condition, a, b)) = direct {
                return self.block.compare(condition, a, b);
            }
        }
        self.store_flags();
        let cc = self.block.constant(Type::I64, cc as u64);
        let unused = self.block.constant(Type::I64, 0);
        let value = self.block.call(condition, cc, unused);
        self.block.trunc(Type::I8, value)
    }

    /// Stores the lazy flags and ends the block; in STI's shadow, through
    /// the dispatcher.
    pub(crate) fn finish(&mut self, exit: Exit) {
        self.store_flags();
        let at = |block: &mut Block, target| block.constant(Type::I64, target);
        let exit = match exit {
            Exit::Jump(target) | Exit::Lookup(target) if self.shielded => {
                Exit::Dispatch(at(self.block, target))
            }
            Exit::Branch(taken, target, next) if self.shielded => {
                let (target, next) = (at(self.block, target), at(self.block, next));
                Exit::Dispatch(self.block.select(taken, target, next))
            }
            Exit::Computed(target) if self.shielded => Exit::Dispatch(target),
            exit => exit,
        };
        self.block.exit(exit);
    }

    /// Whether LOCK may prefix the instruction: it must change a memory
    /// operand, atomically.
    fn lockable(instruction: &Instruction) -> bool {
        instruction.op0_kind() == OpKind::Memory
            && matches!(
                instruction.mnemonic(),
                Mnemonic::Add
                    | Mnemonic::Adc
                    | Mnemonic::And
                    | Mnemonic::Btc
                    | Mnemonic::Btr
                    | Mnemonic::Bts
                    | Mnemonic::Cmpxchg
                    | Mnemonic::Cmpxchg8b
                    | Mnemonic::Cmpxchg16b
                    | Mnemonic::Dec
                    | Mnemonic::Inc
                    | Mnemonic::Neg
                    | Mnemonic::Not
                    | Mnemonic::Or
                    | Mnemonic::Sbb
                    | Mnemonic::Sub
                    | Mnemonic::Xadd
                    | Mnemonic::Xchg
                    | Mnemonic::Xor
            )
    }

    /// Lowers one instruction; `None` if the frontend lacks it.
    pub(crate) fn instruction(&mut self, instruction: &Instruction) -> Option<()> {
        let vex = match instruction.encoding() {
            EncodingKind::Legacy => false,
            EncodingKind::VEX => true,
            _ => return None,
        };
        if instruction.has_lock_prefix() && !Self::lockable(instruction) {
            return None;
        }
        // A fault leaves the flags of the instructions before this one.
        let memory = (0..instruction.op_count())
            .any(|operand| instruction.op_kind(operand) == OpKind::Memory);
        self.atomic =
            instruction.has_lock_prefix() || (memory && instruction.mnemonic() == Mnemonic::Xchg);
        self.loaded = None;
        if (memory && instruction.mnemonic() != Mnemonic::Lea)
            || instruction.is_stack_instruction()
            || Self::is_string(instruction)
        {
            self.keep_flags();
        }
        if vex {
            return self.vex(instruction);
        }
        let next = self.next(instruction);
        match instruction.mnemonic() {
            Mnemonic::Nop | Mnemonic::Reservednop | Mnemonic::Endbr32 | Mnemonic::Endbr64 => {}
            // Hints in the no-operation space, which do nothing on a
            // processor without them: RDSSP leaves its register as it was,
            // which is how glibc's setjmp learns there is no shadow stack.
            Mnemonic::Rdsspd
            | Mnemonic::Rdsspq
            | Mnemonic::Cldemote
            | Mnemonic::Prefetchwt1
            | Mnemonic::Prefetchit0
            | Mnemonic::Prefetchit1 => {}
            Mnemonic::Mov
                if Self::control(instruction.op0_register()).is_some()
                    || Self::control(instruction.op1_register()).is_some() =>
            {
                if !self.privileged(instruction, 0) {
                    self.control_move(instruction)?;
                }
            }
            Mnemonic::Mov
                if Self::debug_register(instruction.op0_register()).is_some()
                    || Self::debug_register(instruction.op1_register()).is_some() =>
            {
                if !self.privileged(instruction, 0) {
                    self.debug_move(instruction)?;
                }
            }
            Mnemonic::Clts => {
                if !self.privileged(instruction, 0) {
                    let cr0 = offset_of!(State, cr0) as u32;
                    let value = self.block.get(Type::I64, cr0);
                    let kept = self.block.constant(Type::I64, !CR0_TS);
                    let value = self.block.binary(Binary::And, value, kept);
                    self.block.set(cr0, value);
                    let next = self.block.constant(Type::I64, next);
                    self.finish(Exit::Dispatch(next));
                }
            }
            Mnemonic::Invlpg => {
                if !self.privileged(instruction, 0) {
                    let address = self.address(instruction)?;
                    self.block.flush(address);
                    self.finish(Exit::Lookup(next));
                }
            }
            Mnemonic::Invd | Mnemonic::Wbinvd => {
                self.privileged(instruction, 0);
            }
            Mnemonic::Mov
                if instruction.op0_register().is_segment_register()
                    || instruction.op1_register().is_segment_register() =>
            {
                self.segment_move(instruction)?;
            }
            Mnemonic::Rdmsr | Mnemonic::Wrmsr => {
                if !self.privileged(instruction, 0) {
                    let operation = match instruction.mnemonic() {
                        Mnemonic::Rdmsr => READ_MSR,
                        _ => WRITE_MSR,
                    };
                    self.system(instruction, operation, None);
                }
            }
            Mnemonic::Swapgs => {
                if self.mode & LONG_MODE == 0 {
                    return None;
                }
                if !self.privileged(instruction, 0) {
                    self.swap_gs();
                }
            }
            Mnemonic::Syscall => self.system(instruction, SYSCALL, None),
            Mnemonic::Sysret | Mnemonic::Sysretq => {
                let narrow = u64::from(instruction.mnemonic() == Mnemonic::Sysret);
                self.system(instruction, SYSRET | narrow << 16, None);
            }
            Mnemonic::Sysenter => self.system(instruction, SYSENTER, None),
            Mnemonic::Sysexit | Mnemonic::Sysexitq => {
                let wide = u64::from(instruction.mnemonic() == Mnemonic::Sysexitq);
                self.system(instruction, SYSEXIT | wide << 16, None);
            }
            Mnemonic::Ud2 => return None,
            Mnemonic::Push
            | Mnemonic::Pop
            | Mnemonic::Call
            | Mnemonic::Ret
            | Mnemonic::Retf
            | Mnemonic::Leave
            | Mnemonic::Pushf
            | Mnemonic::Pushfd
            | Mnemonic::Pushfq => self.stack(instruction)?,
            Mnemonic::Sti => {
                if !self.privileged(instruction, self.iopl) {
                    self.rflags_bit(IF, true);
                    self.shadow = true;
                }
            }
            Mnemonic::Cli => {
                if !self.privileged(instruction, self.iopl) {
                    self.rflags_bit(IF, false);
                }
            }
            _ if instruction.condition_code() != ConditionCode::None
                && matches!(
                    instruction.op0_kind(),
                    OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
                )
                && !matches!(
                    instruction.mnemonic(),
                    Mnemonic::Loop | Mnemonic::Loope | Mnemonic::Loopne
                ) =>
            {
                let taken = self.condition(instruction.condition_code());
                let target = self.pc(instruction.near_branch_target());
                self.finish(Exit::Branch(taken, target, next));
            }
            Mnemonic::Hlt => {
                if !self.privileged(instruction, 0) {
                    self.finish(Exit::Stop(HALT, next));
                }
            }
            Mnemonic::Mfence
            | Mnemonic::Lfence
            | Mnemonic::Sfence
            | Mnemonic::Pause
            | Mnemonic::Movnti
            | Mnemonic::Prefetchnta
            | Mnemonic::Prefetcht0
            | Mnemonic::Prefetcht1
            | Mnemonic::Prefetcht2
            | Mnemonic::Prefetchw
            | Mnemonic::Clflush
            | Mnemonic::Popcnt
            | Mnemonic::Crc32 => self.integer(instruction)?,
            Mnemonic::Cpuid => self.system(instruction, CPUID, None),
            Mnemonic::In
            | Mnemonic::Out
            | Mnemonic::Insb
            | Mnemonic::Insw
            | Mnemonic::Insd
            | Mnemonic::Outsb
            | Mnemonic::Outsw
            | Mnemonic::Outsd => self.port(instruction)?,
            Mnemonic::Rdtsc => {
                let level = if self.mode & TIME_STAMP_DISABLE != 0 {
                    0
                } else {
                    3
                };
                if !self.privileged(instruction, level) {
                    self.time_stamp();
                }
            }
            Mnemonic::Rdpmc => self.system(instruction, RDPMC, None),
            Mnemonic::Aaa | Mnemonic::Aas | Mnemonic::Daa | Mnemonic::Das => {
                let operation = match instruction.mnemonic() {
                    Mnemonic::Aaa => legacy::AAA,
                    Mnemonic::Aas => legacy::AAS,
                    Mnemonic::Daa => legacy::DAA,
                    _ => legacy::DAS,
                };
                self.system(instruction, DECIMAL | operation << 16, None);
            }
            Mnemonic::Aam | Mnemonic::Aad => {
                let operation = match instruction.mnemonic() {
                    Mnemonic::Aam => legacy::AAM,
                    _ => legacy::AAD,
                };
                let base = u64::from(instruction.immediate8());
                self.system(instruction, DECIMAL | operation << 16 | base << 24, None);
            }
            Mnemonic::Xgetbv
            | Mnemonic::Xsetbv
            | Mnemonic::Xsave
            | Mnemonic::Xsave64
            | Mnemonic::Xrstor
            | Mnemonic::Xrstor64 => self.extended_state(instruction)?,
            _ if fpu::uses(instruction) => {
                if self.available(instruction) {
                    if self.is_mmx(instruction) {
                        self.mmx(instruction)?;
                    } else {
                        self.guard_simd(instruction);
                        self.simd(instruction, instruction.mnemonic())
                            .or_else(|| self.x87(instruction))?;
                    }
                }
            }
            _ => self
                .flow(instruction)
                .or_else(|| self.integer(instruction))?,
        }
        Some(())
    }
}

impl Lower<'_> {
    /// In the mode that traps SIMD exceptions, keeps the register an
    /// instruction is about to write and ends the block, for the dispatcher.
    pub(crate) fn guard_simd(&mut self, instruction: &Instruction) {
        if self.mode & SIMD_TRAPS == 0 || instruction.op0_kind() != OpKind::Register {
            return;
        }
        let Some(register) = vector_index(instruction.op0_register()) else {
            return;
        };
        let field = fpu::xmm_offset(register);
        for (from, to) in [
            (field, fpu::UNDO),
            (fpu::upper(field), fpu::upper(fpu::UNDO)),
        ] {
            for half in [0, 8] {
                let value = self.block.get(Type::I64, from + half);
                self.block.set(to + half, value);
            }
        }
        let guarded = self.block.constant(Type::I64, register as u64 + 1);
        self.block.set(offset_of!(State, simd_undo) as u32, guarded);
        let at = self.ip(instruction);
        let at = self.block.constant(Type::I64, at);
        self.block.set(offset_of!(State, simd_ip) as u32, at);
        self.ends = true;
    }

    /// Ends the block at linear `at`, where the instruction reaches past the
    /// code at hand, which ends at the page boundary `end`: the block that
    /// starts there, or else a fetch from the next page, which another vCPU
    /// may have mapped since, raises its fault or runs the instruction again.
    pub(crate) fn fetch_beyond(&mut self, at: u64, end: u64) {
        if self.block.guest_instructions != 0 {
            self.finish(Exit::Jump(at));
            return;
        }
        self.block.begin(at);
        self.block.transient = true;
        let next = self.block.constant(Type::I64, end);
        self.block.set(offset_of!(State, operand) as u32, next);
        self.finish(Exit::System(FETCH, at));
        self.block.guest_instructions += 1;
    }
}
