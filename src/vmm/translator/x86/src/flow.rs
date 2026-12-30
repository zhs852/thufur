use crate::{
    ENTER, FAR, Gpr, INT, IRET, LMSW, LOAD_GDT, LOAD_IDT, LOAD_POINTER, LONG_MODE, Lower,
    POP_SEGMENT, POPF, PROTECTED, RETF, SEGMENT_TABLE, STACK32, STORE_GDT, STORE_IDT, State, TRAP,
    VERIFY, VIRTUAL,
    segment::{self, SS},
    system::{self, BOUND, GENERAL_PROTECTION, IF, INVALID_OPCODE, IOPL, RF, TF, VM},
    width,
};
use iced_x86::{Code, ConditionCode, Instruction, MemorySize, Mnemonic, OpKind, Register};
use std::mem::offset_of;
use thufur_translator::ir::{Binary, Condition, Exit, Type, Value};

extern "C" fn pushed_flags(state: *mut u8, _: u64, _: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    crate::rflags(unsafe { &*state.cast::<State>() }) & !(RF | VM)
}

impl Lower<'_> {
    pub(crate) fn stack_type(&self) -> Type {
        if self.mode & LONG_MODE != 0 {
            Type::I64
        } else if self.mode & STACK32 != 0 {
            Type::I32
        } else {
            Type::I16
        }
    }

    /// Stores before moving SP so a fault leaves SP unchanged.
    pub(crate) fn push(&mut self, value: Value) {
        let bytes = u64::from(self.block.ty(value).bytes());
        let ty = self.stack_type();
        let sp = self.get(Gpr::new(4, ty));
        let size = self.block.constant(ty, bytes);
        let top = self.block.binary(Binary::Sub, sp, size);
        let offset = self.block.zext(Type::I64, top);
        let at = self.linear(SS, offset, bytes, true);
        self.block.store(at, value);
        self.put(Gpr::new(4, ty), top);
    }

    /// Stores all registers before moving SP so a fault leaves SP unchanged.
    fn push_all(&mut self, ty: Type) {
        let bytes = u64::from(ty.bytes());
        let stack = self.stack_type();
        let sp = self.get(Gpr::new(4, stack));
        let values: Vec<Value> = (0..8).map(|index| self.get(Gpr::new(index, ty))).collect();
        for (index, value) in (1..).zip(values) {
            let step = self.block.constant(stack, bytes * index);
            let slot = self.block.binary(Binary::Sub, sp, step);
            let offset = self.block.zext(Type::I64, slot);
            let at = self.linear(SS, offset, bytes, true);
            self.block.store(at, value);
        }
        let step = self.block.constant(stack, 8 * bytes);
        let top = self.block.binary(Binary::Sub, sp, step);
        self.put(Gpr::new(4, stack), top);
    }

    /// Loads every slot before writing any register so a fault leaves state unchanged.
    fn pop_all(&mut self, ty: Type) {
        let stack = self.stack_type();
        let mut pointer = self.get(Gpr::new(4, stack));
        let mut values = Vec::with_capacity(8);
        for _ in 0..8 {
            let (value, rest) = self.top(ty, pointer, 0);
            values.push(value);
            pointer = rest;
        }
        for (index, value) in (0..8).rev().zip(values) {
            if index != 4 {
                self.put(Gpr::new(index, ty), value);
            }
        }
        self.put(Gpr::new(4, stack), pointer);
    }

    fn pop_flags(&mut self, instruction: &Instruction, size: u64, writable: u64) {
        let ty = width(size as usize).expect("a flags width");
        let (writable, kept) = match size {
            2 => (writable & 0xffff, u64::MAX),
            _ => (writable, !RF),
        };
        let stack = self.stack_type();
        let sp = self.get(Gpr::new(4, stack));
        let (value, rest) = self.top(ty, sp, 0);
        let value = self.block.zext(Type::I64, value);
        let trap = self.block.constant(Type::I64, TF);
        let trap = self.block.binary(Binary::And, value, trap);
        let zero = self.block.constant(Type::I64, 0);
        let trapping = self.block.compare(Condition::Ne, trap, zero);
        let operation = POPF | (instruction.len() as u64) << 8 | size << 16;
        self.block
            .check(trapping, crate::CHANGE_TRAP << 32 | operation);
        let field = offset_of!(State, rflags) as u32;
        let old = self.block.get(Type::I64, field);
        let old_mask = self.block.constant(Type::I64, kept & !writable);
        let old = self.block.binary(Binary::And, old, old_mask);
        let new_mask = self
            .block
            .constant(Type::I64, writable & !crate::ARITHMETIC);
        let new = self.block.binary(Binary::And, value, new_mask);
        let rflags = self.block.binary(Binary::Or, old, new);
        self.block.set(field, rflags);
        let arithmetic = self.block.constant(Type::I64, crate::ARITHMETIC);
        let arithmetic = self.block.binary(Binary::And, value, arithmetic);
        self.set_raw(arithmetic);
        self.put(Gpr::new(4, stack), rest);
    }

    fn top(&mut self, value_ty: Type, pointer: Value, extra: u64) -> (Value, Value) {
        let ty = self.block.ty(pointer);
        let bytes = u64::from(value_ty.bytes());
        let offset = self.block.zext(Type::I64, pointer);
        let at = self.linear(SS, offset, bytes, false);
        let value = self.block.load(value_ty, at);
        let step = self.block.constant(ty, bytes + extra);
        (value, self.block.binary(Binary::Add, pointer, step))
    }

    fn near(&self, instruction: &Instruction) -> Option<u64> {
        matches!(
            instruction.op0_kind(),
            OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
        )
        .then(|| self.pc(instruction.near_branch_target()))
    }

    fn computed(&mut self, target: Value) {
        let mut target = self.block.zext(Type::I64, target);
        if self.base != 0 {
            let base = self.block.constant(Type::I64, self.base);
            let linear = self.block.binary(Binary::Add, target, base);
            let linear = self.block.trunc(Type::I32, linear);
            target = self.block.zext(Type::I64, linear);
        }
        self.finish(Exit::Computed(target));
    }

    fn stack_bytes(instruction: &Instruction, extra: i32, items: i32) -> u64 {
        ((instruction.stack_pointer_increment().abs() - extra) / items) as u64
    }

    pub(crate) fn stack(&mut self, instruction: &Instruction) -> Option<()> {
        let next = instruction.next_ip();
        match instruction.mnemonic() {
            Mnemonic::Push => {
                let ty = width(Self::stack_bytes(instruction, 0, 1) as usize)?;
                let register = instruction.op0_register();
                let value = if register.is_segment_register() {
                    let index = register as usize - Register::ES as usize;
                    let selector = self.block.get(Type::I64, crate::segment_offset(index, 0));
                    self.block.trunc(ty, selector)
                } else {
                    self.operand(instruction, 0, ty)?
                };
                self.push(value);
            }
            Mnemonic::Pop if instruction.op0_register().is_segment_register() => {
                let index = instruction.op0_register() as usize - Register::ES as usize;
                let size = Self::stack_bytes(instruction, 0, 1);
                self.system(
                    instruction,
                    POP_SEGMENT | (index as u64) << 16 | size << 24,
                    None,
                );
            }
            Mnemonic::Pop => {
                let ty = width(Self::stack_bytes(instruction, 0, 1) as usize)?;
                let stack = self.stack_type();
                let sp = self.get(Gpr::new(4, stack));
                let (value, rest) = self.top(ty, sp, 0);
                if instruction.op0_kind() == OpKind::Register {
                    let gpr = self.register(instruction.op0_register())?;
                    self.put(Gpr::new(4, stack), rest);
                    self.put(gpr, value);
                } else {
                    // An address through the stack pointer sees it moved.
                    self.moved_stack = Some(rest);
                    let address = self.address(instruction)?;
                    self.moved_stack = None;
                    self.block.store(address, value);
                    self.put(Gpr::new(4, stack), rest);
                }
            }
            Mnemonic::Call => {
                if matches!(
                    instruction.memory_size(),
                    MemorySize::SegPtr16 | MemorySize::SegPtr32 | MemorySize::SegPtr64
                ) && instruction.op0_kind() == OpKind::Memory
                {
                    return self.far(instruction, true);
                }
                if matches!(
                    instruction.op0_kind(),
                    OpKind::FarBranch16 | OpKind::FarBranch32
                ) {
                    return self.far(instruction, true);
                }
                let ty = width(Self::stack_bytes(instruction, 0, 1) as usize)?;
                let return_ip = self.block.constant(ty, next);
                if let Some(target) = self.near(instruction) {
                    self.push(return_ip);
                    self.finish(Exit::Jump(target));
                } else {
                    let target = self.operand(instruction, 0, ty)?;
                    self.push(return_ip);
                    self.computed(target);
                }
            }
            Mnemonic::Ret => {
                let extra = if instruction.op_count() == 1 {
                    i32::from(instruction.immediate16())
                } else {
                    0
                };
                let ty = width(Self::stack_bytes(instruction, extra, 1) as usize)?;
                let stack = self.stack_type();
                let sp = self.get(Gpr::new(4, stack));
                let (target, rest) = self.top(ty, sp, extra as u64);
                self.put(Gpr::new(4, stack), rest);
                self.computed(target);
            }
            Mnemonic::Retf => {
                let extra = if instruction.op_count() == 1 {
                    u64::from(instruction.immediate16())
                } else {
                    0
                };
                let size = Self::stack_bytes(instruction, extra as i32, 2);
                self.system(instruction, RETF | size << 16 | extra << 24, None);
            }
            Mnemonic::Leave => {
                let ty = match instruction.code() {
                    Code::Leavew => Type::I16,
                    Code::Leaved => Type::I32,
                    _ => Type::I64,
                };
                let stack = self.stack_type();
                let bp = self.get(Gpr::new(5, stack));
                let (value, rest) = self.top(ty, bp, 0);
                self.put(Gpr::new(4, stack), rest);
                self.put(Gpr::new(5, ty), value);
            }
            Mnemonic::Pushf | Mnemonic::Pushfd | Mnemonic::Pushfq => {
                if self.virtual_guard(instruction) {
                    return Some(());
                }
                let ty = width(Self::stack_bytes(instruction, 0, 1) as usize)?;
                self.store_flags();
                let unused = self.block.constant(Type::I64, 0);
                let flags = self.block.call(pushed_flags, unused, unused);
                let flags = self.block.trunc(ty, flags);
                self.push(flags);
            }
            _ => return None,
        }
        Some(())
    }

    fn virtual_guard(&mut self, instruction: &Instruction) -> bool {
        let guarded = self.mode & VIRTUAL != 0 && self.iopl != 3;
        if guarded {
            let fault = system::fault(GENERAL_PROTECTION, 0);
            let at = self.ip(instruction);
            self.finish(Exit::Raise(fault, at));
        }
        guarded
    }

    pub(crate) fn needs_protection(&mut self, instruction: &Instruction) -> bool {
        let refused = self.mode & PROTECTED == 0 || self.mode & VIRTUAL != 0;
        if refused {
            self.undefined(instruction);
        }
        refused
    }

    pub(crate) fn undefined(&mut self, instruction: &Instruction) {
        let at = self.ip(instruction);
        self.finish(Exit::Raise(system::exception(INVALID_OPCODE), at));
    }

    pub(crate) fn far(&mut self, instruction: &Instruction, call: bool) -> Option<()> {
        let operand2 = offset_of!(State, operand2) as u32;
        let (size, offset) = match instruction.op0_kind() {
            OpKind::FarBranch16 | OpKind::FarBranch32 => {
                let (size, target) = match instruction.op0_kind() {
                    OpKind::FarBranch16 => (2, u64::from(instruction.far_branch16())),
                    _ => (4, u64::from(instruction.far_branch32())),
                };
                let selector = u64::from(instruction.far_branch_selector());
                let selector = self.block.constant(Type::I64, selector);
                self.block.set(operand2, selector);
                (size, self.block.constant(Type::I64, target))
            }
            OpKind::Memory => {
                let (size, offset, selector) = self.far_pointer(instruction)?;
                self.block.set(operand2, selector);
                (size, offset)
            }
            _ => return None,
        };
        let operation = FAR | size << 16 | u64::from(call) << 24;
        self.system(instruction, operation, Some(offset));
        Some(())
    }

    fn far_pointer(&mut self, instruction: &Instruction) -> Option<(u64, Value, Value)> {
        let (size, ty) = match instruction.memory_size() {
            MemorySize::SegPtr16 => (2, Type::I16),
            MemorySize::SegPtr32 => (4, Type::I32),
            MemorySize::SegPtr64 => (8, Type::I64),
            _ => return None,
        };
        let address = self.address(instruction)?;
        let offset = self.block.load(ty, address);
        let offset = self.block.zext(Type::I64, offset);
        let step = self.block.constant(Type::I64, size);
        let at = self.block.binary(Binary::Add, address, step);
        let selector = self.block.load(Type::I16, at);
        let selector = self.block.zext(Type::I64, selector);
        Some((size, offset, selector))
    }

    fn load_pointer(&mut self, instruction: &Instruction, segment: usize) -> Option<()> {
        let gpr = self.register(instruction.op0_register())?;
        let (size, offset, selector) = self.far_pointer(instruction)?;
        self.block.set(offset_of!(State, operand2) as u32, selector);
        let detail = segment as u64 | (gpr.index as u64) << 4 | size << 8;
        self.system(instruction, LOAD_POINTER | detail << 16, Some(offset));
        Some(())
    }

    fn counted(&mut self, instruction: &Instruction) -> Option<()> {
        let mnemonic = instruction.mnemonic();
        let ty = match mnemonic {
            Mnemonic::Jcxz => Type::I16,
            Mnemonic::Jecxz => Type::I32,
            Mnemonic::Jrcxz => Type::I64,
            _ => {
                let name = format!("{:?}", instruction.code());
                if name.ends_with("_RCX") {
                    Type::I64
                } else if name.ends_with("_ECX") {
                    Type::I32
                } else {
                    Type::I16
                }
            }
        };
        let target = self.near(instruction)?;
        let next = self.next(instruction);
        let counter = Gpr::new(1, ty);
        let zero = self.block.constant(ty, 0);
        if matches!(mnemonic, Mnemonic::Jcxz | Mnemonic::Jecxz | Mnemonic::Jrcxz) {
            let count = self.get(counter);
            let taken = self.block.compare(Condition::Eq, count, zero);
            self.finish(Exit::Branch(taken, target, next));
            return Some(());
        }
        let flag = match mnemonic {
            Mnemonic::Loope => Some(self.condition(ConditionCode::e)),
            Mnemonic::Loopne => Some(self.condition(ConditionCode::ne)),
            _ => None,
        };
        let count = self.get(counter);
        let one = self.block.constant(ty, 1);
        let count = self.block.binary(Binary::Sub, count, one);
        self.put(counter, count);
        let mut taken = self.block.compare(Condition::Ne, count, zero);
        if let Some(flag) = flag {
            taken = self.block.binary(Binary::And, taken, flag);
        }
        self.finish(Exit::Branch(taken, target, next));
        Some(())
    }

    fn bound(&mut self, instruction: &Instruction) -> Option<()> {
        let gpr = self.register(instruction.op0_register())?;
        let index = self.get(gpr);
        let address = self.address(instruction)?;
        let lower = self.block.load(gpr.ty, address);
        let step = self.block.constant(Type::I64, u64::from(gpr.ty.bytes()));
        let at = self.block.binary(Binary::Add, address, step);
        let upper = self.block.load(gpr.ty, at);
        let fault = system::exception(BOUND);
        let below = self.block.compare(Condition::Slt, index, lower);
        self.block.check(below, fault);
        let above = self.block.compare(Condition::Sgt, index, upper);
        self.block.check(above, fault);
        Some(())
    }

    pub(crate) fn flow(&mut self, instruction: &Instruction) -> Option<()> {
        let unused = None;
        let mnemonic = instruction.mnemonic();
        match mnemonic {
            Mnemonic::Jmp => {
                if let Some(target) = self.near(instruction) {
                    self.finish(Exit::Jump(target));
                } else if matches!(
                    instruction.op0_kind(),
                    OpKind::FarBranch16 | OpKind::FarBranch32
                ) || matches!(
                    instruction.memory_size(),
                    MemorySize::SegPtr16 | MemorySize::SegPtr32 | MemorySize::SegPtr64
                ) && instruction.op0_kind() == OpKind::Memory
                {
                    return self.far(instruction, false);
                } else {
                    let ty = self.operand_type(instruction)?;
                    let target = self.operand(instruction, 0, ty)?;
                    self.computed(target);
                }
            }
            Mnemonic::Loop
            | Mnemonic::Loope
            | Mnemonic::Loopne
            | Mnemonic::Jcxz
            | Mnemonic::Jecxz
            | Mnemonic::Jrcxz => return self.counted(instruction),
            Mnemonic::Lds => return self.load_pointer(instruction, segment::DS),
            Mnemonic::Les => return self.load_pointer(instruction, segment::ES),
            Mnemonic::Lfs => return self.load_pointer(instruction, segment::FS),
            Mnemonic::Lgs => return self.load_pointer(instruction, segment::GS),
            Mnemonic::Lss => return self.load_pointer(instruction, SS),
            Mnemonic::Bound => return self.bound(instruction),
            Mnemonic::Int => {
                let detail = u64::from(instruction.immediate8());
                self.system(instruction, INT | detail << 16, unused);
            }
            Mnemonic::Int3 => self.system(instruction, INT | system::BREAKPOINT << 16, unused),
            Mnemonic::Int1 => {
                self.system(instruction, INT | system::DEBUG << 16 | 1 << 24, unused);
            }
            Mnemonic::Into => {
                self.system(instruction, crate::INTO, unused);
            }
            Mnemonic::Iret | Mnemonic::Iretd | Mnemonic::Iretq => {
                let size = match mnemonic {
                    Mnemonic::Iret => 2,
                    Mnemonic::Iretd => 4,
                    _ => 8,
                };
                self.system(instruction, IRET | size << 16, unused);
            }
            Mnemonic::Popf | Mnemonic::Popfd | Mnemonic::Popfq => {
                let size = match mnemonic {
                    Mnemonic::Popf => 2,
                    Mnemonic::Popfd => 4,
                    _ => 8,
                };
                let writable = system::writable_at(self.cpl.into(), self.iopl.into());
                if self.mode & (VIRTUAL | TRAP) != 0 || writable & (IF | IOPL) != 0 {
                    self.system(instruction, POPF | size << 16, unused);
                } else {
                    self.pop_flags(instruction, size, writable);
                }
            }
            Mnemonic::Pusha => self.push_all(Type::I16),
            Mnemonic::Pushad => self.push_all(Type::I32),
            Mnemonic::Popa => self.pop_all(Type::I16),
            Mnemonic::Popad => self.pop_all(Type::I32),
            Mnemonic::Enter => {
                let size = match instruction.code() {
                    Code::Enterw_imm16_imm8 => 2,
                    Code::Enterd_imm16_imm8 => 4,
                    _ => 8,
                };
                let bytes = u64::from(instruction.immediate16());
                let level = u64::from(instruction.immediate8_2nd());
                self.system(
                    instruction,
                    ENTER | size << 16 | bytes << 24 | level << 40,
                    unused,
                );
            }
            Mnemonic::Lgdt | Mnemonic::Lidt | Mnemonic::Sgdt | Mnemonic::Sidt => {
                let loads = matches!(mnemonic, Mnemonic::Lgdt | Mnemonic::Lidt);
                if loads && self.privileged(instruction, 0) {
                    return Some(());
                }
                // The operand size picks the base's width, 24 bits at 16.
                let size = match (instruction.code(), instruction.memory_size().size()) {
                    (
                        Code::Lgdt_m1632_16
                        | Code::Lidt_m1632_16
                        | Code::Sgdt_m1632_16
                        | Code::Sidt_m1632_16,
                        _,
                    ) => 2,
                    (_, 6) => 4,
                    _ => 8,
                };
                let operation = match mnemonic {
                    Mnemonic::Lgdt => LOAD_GDT,
                    Mnemonic::Lidt => LOAD_IDT,
                    Mnemonic::Sgdt => STORE_GDT,
                    _ => STORE_IDT,
                };
                let address = self.address(instruction)?;
                self.system(instruction, operation | size << 16, Some(address));
            }
            Mnemonic::Sldt | Mnemonic::Str => {
                if !self.needs_protection(instruction) {
                    let field = match mnemonic {
                        Mnemonic::Sldt => offset_of!(State, ldtr.selector),
                        _ => offset_of!(State, tr.selector),
                    };
                    let selector = self.block.get(Type::I64, field as u32);
                    if instruction.op0_kind() == OpKind::Memory {
                        let selector = self.block.trunc(Type::I16, selector);
                        return self.set_operand(instruction, selector);
                    }
                    return self.set_operand(instruction, selector);
                }
            }
            Mnemonic::Smsw => {
                let cr0 = self.block.get(Type::I64, offset_of!(State, cr0) as u32);
                if instruction.op0_kind() == OpKind::Memory {
                    let status = self.block.trunc(Type::I16, cr0);
                    return self.set_operand(instruction, status);
                }
                return self.set_operand(instruction, cr0);
            }
            Mnemonic::Lmsw | Mnemonic::Lldt | Mnemonic::Ltr => {
                let protection = mnemonic != Mnemonic::Lmsw;
                if (protection && self.needs_protection(instruction))
                    || self.privileged(instruction, 0)
                {
                    return Some(());
                }
                let value = self.selector(instruction)?;
                let operation = match mnemonic {
                    Mnemonic::Lmsw => LMSW,
                    Mnemonic::Lldt => SEGMENT_TABLE,
                    _ => SEGMENT_TABLE | 1 << 16,
                };
                self.system(instruction, operation, Some(value));
            }
            Mnemonic::Verr | Mnemonic::Verw => {
                if !self.needs_protection(instruction) {
                    let value = self.selector(instruction)?;
                    let write = u64::from(mnemonic == Mnemonic::Verw);
                    self.system(instruction, VERIFY | write << 16, Some(value));
                }
            }
            Mnemonic::Lar | Mnemonic::Lsl => {
                if !self.needs_protection(instruction) {
                    let gpr = self.register(instruction.op0_register())?;
                    let value = match instruction.op1_kind() {
                        OpKind::Memory => {
                            let address = self.address(instruction)?;
                            self.block.load(Type::I16, address)
                        }
                        _ => {
                            let index = instruction.op1_register().full_register() as usize;
                            let index = index.checked_sub(Register::RAX as usize)?;
                            self.get(Gpr::new(index, Type::I16))
                        }
                    };
                    let value = self.block.zext(Type::I64, value);
                    let limit = u64::from(mnemonic == Mnemonic::Lsl);
                    let detail = gpr.index as u64 | u64::from(gpr.ty.bytes()) << 4 | limit << 8;
                    self.system(instruction, crate::INSPECT | detail << 16, Some(value));
                }
            }
            Mnemonic::Arpl => {
                if !self.needs_protection(instruction) {
                    return self.adjust_rpl(instruction);
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn selector(&mut self, instruction: &Instruction) -> Option<Value> {
        let value = self.operand(instruction, 0, Type::I16)?;
        let value = self.block.trunc(Type::I16, value);
        Some(self.block.zext(Type::I64, value))
    }

    fn adjust_rpl(&mut self, instruction: &Instruction) -> Option<()> {
        let destination = self.operand(instruction, 0, Type::I16)?;
        let source = self.operand(instruction, 1, Type::I16)?;
        let three = self.block.constant(Type::I16, 3);
        let (old, new) = (
            self.block.binary(Binary::And, destination, three),
            self.block.binary(Binary::And, source, three),
        );
        let raises = self.block.compare(Condition::Ult, old, new);
        let selector = self.block.constant(Type::I16, !3);
        let kept = self.block.binary(Binary::And, destination, selector);
        let raised = self.block.binary(Binary::Or, kept, new);
        let value = self.block.select(raises, raised, destination);
        self.set_operand(instruction, value)?;
        let flags = self.materialized();
        let others = self.block.constant(Type::I64, !crate::ZF);
        let flags = self.block.binary(Binary::And, flags, others);
        let zero = self.block.zext(Type::I64, raises);
        let six = self.block.constant(Type::I64, 6);
        let zero = self.block.binary(Binary::Shl, zero, six);
        let flags = self.block.binary(Binary::Or, flags, zero);
        self.set_raw(flags);
        Some(())
    }
}
