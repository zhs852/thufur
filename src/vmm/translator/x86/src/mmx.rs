use crate::{
    Gpr, Lower, State,
    fpu::{SCRATCH, scratch},
    sse::lane_operation,
};
use iced_x86::{Instruction, Mnemonic, OpKind, Register};
use std::mem::offset_of;
use thufur_translator::ir::{Binary, Lanes, Type, Unary, Value, Vector};

const TOP: u64 = 7 << 11;

pub(crate) const fn slot(operand: u32) -> u32 {
    scratch(3 + if operand == 0 { 0 } else { 1 })
}

fn index(register: Register) -> Option<usize> {
    register
        .is_mm()
        .then(|| register as usize - Register::MM0 as usize)
}

const fn register_offset(index: usize) -> u32 {
    (offset_of!(State, fpu.st) + 16 * index) as u32
}

impl Lower<'_> {
    pub(crate) fn is_mmx(&self, instruction: &Instruction) -> bool {
        matches!(
            instruction.mnemonic(),
            Mnemonic::Emms | Mnemonic::Cvtpi2ps | Mnemonic::Cvtpi2pd
        ) || (0..instruction.op_count()).any(|operand| {
            instruction.op_kind(operand) == OpKind::Register
                && instruction.op_register(operand).is_mm()
        })
    }

    fn load_source(&mut self, instruction: &Instruction) -> Option<()> {
        let value = match instruction.op1_kind() {
            OpKind::Memory => {
                let address = self.address(instruction)?;
                let bytes = instruction.memory_size().size().min(8);
                let value = self.block.load(crate::width(bytes)?, address);
                self.block.zext(Type::I64, value)
            }
            OpKind::Register if instruction.op1_register().is_xmm() => {
                let at = self.xmm(instruction, 1)?;
                self.block.get(Type::I64, at)
            }
            _ => return Some(()),
        };
        self.block.set(slot(1), value);
        Some(())
    }

    fn on_slots(instruction: &Instruction, imm: Option<u8>) -> Instruction {
        let mut copy = *instruction;
        copy.set_op1_kind(OpKind::Register);
        copy.set_op1_register(Register::MM1);
        if let Some(imm) = imm {
            copy.set_immediate8(imm);
        }
        copy
    }

    fn gather(&mut self, first: u32, second: u32) {
        let (low, high) = (
            self.block.get(Type::I64, first),
            self.block.get(Type::I64, second),
        );
        self.block.set(slot(0), low);
        self.block.set(slot(0) + 8, high);
    }

    pub(crate) fn mmx(&mut self, instruction: &Instruction) -> Option<()> {
        use Mnemonic as M;
        // A conversion from memory touches no MMX register.
        let transition = (0..instruction.op_count()).any(|operand| {
            instruction.op_kind(operand) == OpKind::Register
                && instruction.op_register(operand).is_mm()
        }) || instruction.mnemonic() == M::Emms;
        if transition {
            self.wait();
        }
        let mnemonic = instruction.mnemonic();
        let zero = self.block.constant(Type::I64, 0);
        for operand in 0..instruction.op_count() {
            if instruction.op_kind(operand) == OpKind::Register
                && let Some(index) = index(instruction.op_register(operand))
            {
                let value = self.block.get(Type::I64, register_offset(index));
                self.block.set(slot(operand), value);
                self.block.set(slot(operand) + 8, zero);
            }
        }
        let tags = offset_of!(State, fpu.ftw) as u32;
        match mnemonic {
            M::Emms => {
                self.block.set(tags, zero);
                return Some(());
            }
            M::Packsswb
            | M::Packssdw
            | M::Packuswb
            | M::Phaddw
            | M::Phaddd
            | M::Phaddsw
            | M::Phsubw
            | M::Phsubd
            | M::Phsubsw => {
                self.load_source(instruction)?;
                self.gather(slot(0), slot(1));
                for half in [0, 8] {
                    let value = self.block.get(Type::I64, slot(0) + half);
                    self.block.set(slot(1) + half, value);
                }
                let copy = Self::on_slots(instruction, None);
                self.simd(&copy, mnemonic)?;
            }
            M::Punpckhbw | M::Punpckhwd | M::Punpckhdq => {
                self.load_source(instruction)?;
                self.gather(slot(0), slot(1));
                let bytes = match mnemonic {
                    M::Punpckhbw => 1,
                    M::Punpckhwd => 2,
                    _ => 4,
                };
                let indices = std::array::from_fn(|at| {
                    let (element, which, byte) = (at / (2 * bytes), at / bytes % 2, at % bytes);
                    (8 * which + 4 + element * bytes + byte) as u8 & 0xf
                });
                self.block.shuffle(slot(0), slot(0), slot(0), indices);
            }
            M::Palignr => {
                self.load_source(instruction)?;
                self.gather(slot(1), slot(0));
                let shift = usize::from(instruction.immediate8());
                let indices = std::array::from_fn(|at| match at + shift < 16 {
                    true => (at + shift) as u8,
                    false => 0xff,
                });
                self.block.shuffle(slot(0), slot(0), slot(0), indices);
            }
            M::Pshufb => {
                self.load_source(instruction)?;
                let bits = self.block.get(Type::I64, slot(1));
                let kept = self.block.constant(Type::I64, 0x8787_8787_8787_8787);
                let bits = self.block.binary(Binary::And, bits, kept);
                self.block.set(slot(1), bits);
                let copy = Self::on_slots(instruction, None);
                self.simd(&copy, mnemonic)?;
            }
            M::Pshufw => {
                self.load_source(instruction)?;
                let imm = usize::from(instruction.immediate8());
                let indices = std::array::from_fn(|at| {
                    let word = imm >> (2 * (at / 2 % 4)) & 3;
                    (2 * word + at % 2) as u8
                });
                self.block.shuffle(slot(0), slot(1), slot(1), indices);
            }
            M::Pextrw => {
                let copy = Self::on_slots(instruction, Some(instruction.immediate8() & 3));
                self.simd(&copy, mnemonic)?;
            }
            M::Pinsrw => {
                let mut copy = *instruction;
                copy.set_immediate8(instruction.immediate8() & 3);
                self.simd(&copy, mnemonic)?;
            }
            M::Movq2dq => {
                let dst = self.xmm(instruction, 0)?;
                let value = self.block.get(Type::I64, slot(1));
                self.zero_extended(dst, value);
            }
            M::Movdq2q => {
                let at = self.xmm(instruction, 1)?;
                let value = self.block.get(Type::I64, at);
                self.block.set(slot(0), value);
            }
            M::Movntq => {
                let address = self.address(instruction)?;
                let value = self.block.get(Type::I64, slot(1));
                self.block.store(address, value);
            }
            M::Maskmovq => self.mask_move(instruction, false)?,
            M::Cvtpi2ps => {
                self.load_source(instruction)?;
                let dst = self.xmm(instruction, 0)?;
                let op = lane_operation(M::Cvtdq2ps)?;
                self.block.vector(op, slot(0), slot(0), slot(1));
                let value = self.block.get(Type::I64, slot(0));
                self.block.set(dst, value);
            }
            M::Cvtpi2pd => {
                self.load_source(instruction)?;
                let dst = self.xmm(instruction, 0)?;
                let op = lane_operation(M::Cvtdq2pd)?;
                self.block.vector(op, dst, dst, slot(1));
            }
            M::Cvtps2pi | M::Cvttps2pi | M::Cvtpd2pi | M::Cvttpd2pi => {
                let op = match mnemonic {
                    M::Cvtps2pi => M::Cvtps2dq,
                    M::Cvttps2pi => M::Cvttps2dq,
                    M::Cvtpd2pi => M::Cvtpd2dq,
                    _ => M::Cvttpd2dq,
                };
                let src = self.source(instruction, 1, false)?;
                // Two singles convert, and the upper lanes raise nothing.
                let mut from = src;
                if matches!(mnemonic, M::Cvtps2pi | M::Cvttps2pi) {
                    let low = self.block.get(Type::I64, src);
                    self.block.set(slot(1), low);
                    self.block.set(slot(1) + 8, zero);
                    from = slot(1);
                }
                self.block
                    .vector(lane_operation(op)?, slot(0), slot(0), from);
            }
            _ => {
                self.simd(instruction, mnemonic)?;
            }
        }
        if instruction.op0_kind() == OpKind::Register
            && let Some(index) = index(instruction.op0_register())
        {
            let value = self.block.get(Type::I64, slot(0));
            let exponent = self.block.constant(Type::I64, 0xffff);
            self.block.set(register_offset(index), value);
            self.block.set(register_offset(index) + 8, exponent);
        }
        if !transition {
            return Some(());
        }
        let valid = self.block.constant(Type::I64, 0xff);
        self.block.set(tags, valid);
        let status = offset_of!(State, fpu.fsw) as u32;
        let word = self.block.get(Type::I64, status);
        let kept = self.block.constant(Type::I64, !TOP);
        let word = self.block.binary(Binary::And, word, kept);
        self.block.set(status, word);
        Some(())
    }

    pub(crate) fn mask_move(&mut self, instruction: &Instruction, wide: bool) -> Option<()> {
        self.store_flags();
        let (data, mask) = (self.xmm(instruction, 1)?, self.xmm(instruction, 2)?);
        let bytes = if wide { 16 } else { 8 };
        let ty = match (0..instruction.op_count())
            .map(|operand| instruction.op_kind(operand))
            .find(|kind| {
                matches!(
                    kind,
                    OpKind::MemorySegDI | OpKind::MemorySegEDI | OpKind::MemorySegRDI
                )
            })? {
            OpKind::MemorySegDI => Type::I16,
            OpKind::MemorySegEDI => Type::I32,
            _ => Type::I64,
        };
        let register = self.get(Gpr::new(7, ty));
        let offset = self.block.zext(Type::I64, register);
        let segment = self.segment_of(instruction);
        let address = self.linear(segment, offset, bytes, true);
        self.block
            .vector(Vector::Negative(Lanes::B), SCRATCH, SCRATCH, mask);
        let mut at = address;
        for half in (0..bytes as u32).step_by(8) {
            let old = self.block.load(Type::I64, at);
            let selected = self.block.get(Type::I64, SCRATCH + half);
            let new = self.block.get(Type::I64, data + half);
            let new = self.block.binary(Binary::And, new, selected);
            let others: Value = self.block.unary(Unary::Not, selected);
            let kept = self.block.binary(Binary::And, old, others);
            let value = self.block.binary(Binary::Or, kept, new);
            self.block.store(at, value);
            let eight = self.block.constant(Type::I64, 8);
            at = self.block.binary(Binary::Add, at, eight);
        }
        Some(())
    }
}
