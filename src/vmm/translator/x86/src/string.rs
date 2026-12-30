use crate::{
    Flags, Gpr, Kind, Lower, REPEAT, State,
    segment::{ES, linear},
    system::{DF, Raise, Walked},
};
use iced_x86::{Instruction, Mnemonic, OpKind};
use std::mem::offset_of;
use thufur_translator::{
    Access, Memory,
    ir::{Binary, Condition, Type, Value},
};

const MOVS: u64 = 0;
const STOS: u64 = 1;
const LODS: u64 = 2;
const CMPS: u64 = 3;
const SCAS: u64 = 4;

/// Max bytes per system operation before yielding to the dispatcher for interrupts.
const BUDGET: u64 = 1 << 16;
const PAGE: u64 = 0x1000;
const CHUNK: usize = 256;

impl Lower<'_> {
    pub(crate) fn is_string(instruction: &Instruction) -> bool {
        (0..instruction.op_count()).any(|operand| {
            matches!(
                instruction.op_kind(operand),
                OpKind::MemorySegRSI
                    | OpKind::MemoryESRDI
                    | OpKind::MemorySegESI
                    | OpKind::MemoryESEDI
                    | OpKind::MemorySegSI
                    | OpKind::MemoryESDI
            )
        })
    }

    pub(crate) fn string_address(instruction: &Instruction) -> Type {
        (0..instruction.op_count())
            .find_map(|operand| match instruction.op_kind(operand) {
                OpKind::MemorySegRSI | OpKind::MemoryESRDI => Some(Type::I64),
                OpKind::MemorySegESI | OpKind::MemoryESEDI => Some(Type::I32),
                OpKind::MemorySegSI | OpKind::MemoryESDI => Some(Type::I16),
                _ => None,
            })
            .unwrap_or(Type::I64)
    }

    pub(crate) fn string(&mut self, instruction: &Instruction) -> Option<()> {
        let ty = crate::width(instruction.memory_size().size())?;
        let kind = match instruction.mnemonic() {
            Mnemonic::Movsb | Mnemonic::Movsw | Mnemonic::Movsd | Mnemonic::Movsq => MOVS,
            Mnemonic::Stosb | Mnemonic::Stosw | Mnemonic::Stosd | Mnemonic::Stosq => STOS,
            Mnemonic::Lodsb | Mnemonic::Lodsw | Mnemonic::Lodsd | Mnemonic::Lodsq => LODS,
            Mnemonic::Cmpsb | Mnemonic::Cmpsw | Mnemonic::Cmpsd | Mnemonic::Cmpsq => CMPS,
            Mnemonic::Scasb | Mnemonic::Scasw | Mnemonic::Scasd | Mnemonic::Scasq => SCAS,
            _ => return None,
        };
        let segment = self.segment_of(instruction);
        let address = Self::string_address(instruction);
        if instruction.has_rep_prefix() || instruction.has_repne_prefix() {
            let detail = kind
                | u64::from(ty.bytes().trailing_zeros()) << 3
                | u64::from(instruction.has_repne_prefix()) << 5
                | (segment as u64) << 6
                | u64::from(address.bytes().trailing_zeros()) << 9;
            self.system(instruction, REPEAT | detail << 16, None);
            return Some(());
        }
        let bytes = u64::from(ty.bytes());
        let step = self.step(ty, address);
        let (si, di) = (Gpr::new(6, address), Gpr::new(7, address));
        let source = |lower: &mut Self| {
            let value = lower.get(si);
            let offset = lower.block.zext(Type::I64, value);
            lower.linear(segment, offset, bytes, false)
        };
        let target = |lower: &mut Self, write: bool| {
            let value = lower.get(di);
            let offset = lower.block.zext(Type::I64, value);
            lower.linear(ES, offset, bytes, write)
        };
        let accumulator = Gpr::new(0, ty);
        let advance = |lower: &mut Self, register: Gpr| {
            let value = lower.get(register);
            let next = lower.block.binary(Binary::Add, value, step);
            lower.put(register, next);
        };
        match kind {
            MOVS => {
                let from = source(self);
                let value = self.block.load(ty, from);
                let to = target(self, true);
                self.block.store(to, value);
                advance(self, si);
                advance(self, di);
            }
            STOS => {
                let value = self.get(accumulator);
                let to = target(self, true);
                self.block.store(to, value);
                advance(self, di);
            }
            LODS => {
                let from = source(self);
                let value = self.block.load(ty, from);
                self.put(accumulator, value);
                advance(self, si);
            }
            _ => {
                let a = match kind {
                    CMPS => {
                        let from = source(self);
                        self.block.load(ty, from)
                    }
                    _ => self.get(accumulator),
                };
                let at = target(self, false);
                let b = self.block.load(ty, at);
                let difference = self.block.binary(Binary::Sub, a, b);
                if kind == CMPS {
                    advance(self, si);
                }
                advance(self, di);
                self.set_flags(Kind::Sub, ty, a, b, difference);
            }
        }
        Some(())
    }

    fn step(&mut self, ty: Type, address: Type) -> Value {
        let rflags = self.block.get(Type::I64, offset_of!(State, rflags) as u32);
        let df = self.block.constant(Type::I64, DF);
        let df = self.block.binary(Binary::And, rflags, df);
        let zero = self.block.constant(Type::I64, 0);
        let down = self.block.compare(Condition::Ne, df, zero);
        let bytes = u64::from(ty.bytes());
        let (back, forth) = (
            self.block.constant(address, bytes.wrapping_neg()),
            self.block.constant(address, bytes),
        );
        self.block.select(down, back, forth)
    }
}

pub(crate) fn repeat(state: &mut State, memory: &Memory, detail: u64, next: u64) -> Raise<()> {
    let kind = detail & 7;
    let size = 1u64 << (detail >> 3 & 3);
    let mask = u64::MAX >> (64 - 8 * size);
    let repne = detail >> 5 & 1 != 0;
    let segment = (detail >> 6 & 7) as usize;
    let wide = u64::MAX >> (64 - (8 << (detail >> 9 & 3)));
    let down = state.rflags & DF != 0;
    let step = if down { size.wrapping_neg() } else { size };
    let mut budget = BUDGET;
    let mut walked = Walked::default();
    loop {
        let count = state.regs[1] & wide;
        if count == 0 {
            state.rip = next;
            return Ok(());
        }
        if budget == 0 {
            return Ok(());
        }
        let (si, di) = (state.regs[6] & wide, state.regs[7] & wide);
        if !down && (kind == MOVS || kind == STOS) {
            let to = linear(state, ES, di, size, true)?;
            let from = match kind {
                MOVS => linear(state, segment, si, size, false)?,
                _ => 0,
            };
            // Bound the last offset before adding one. At address zero a
            // 64-bit address space's full length would wrap to zero.
            let mut last = (!to & (PAGE - 1)).min(wide - di);
            if kind == MOVS {
                last = last.min(!from & (PAGE - 1)).min(wide - si);
            }
            let bytes = count.saturating_mul(size).min(last + 1).min(budget) / size * size;
            let fits = bytes >= size
                && linear(state, ES, di, bytes, true).is_ok()
                && (kind != MOVS || linear(state, segment, si, bytes, false).is_ok());
            if fits && run(state, memory, &mut walked, kind, (from, to), bytes, size)? {
                set_index(state, 1, count - bytes / size, wide);
                if kind == MOVS {
                    set_index(state, 6, si.wrapping_add(bytes), wide);
                }
                set_index(state, 7, di.wrapping_add(bytes), wide);
                budget -= bytes;
                continue;
            }
        }
        let accumulator = state.regs[0] & mask;
        let mut compared = None;
        match kind {
            MOVS => {
                let from = linear(state, segment, si, size, false)?;
                let value = walked.read(state, memory, from, size as usize)?;
                let to = linear(state, ES, di, size, true)?;
                walked.write(state, memory, to, value, size as usize)?;
            }
            STOS => {
                let to = linear(state, ES, di, size, true)?;
                walked.write(state, memory, to, accumulator, size as usize)?;
            }
            LODS => {
                let from = linear(state, segment, si, size, false)?;
                let value = walked.read(state, memory, from, size as usize)?;
                let kept = if size >= 4 { 0 } else { state.regs[0] & !mask };
                state.regs[0] = kept | value;
            }
            CMPS => {
                let from = linear(state, segment, si, size, false)?;
                let a = walked.read(state, memory, from, size as usize)?;
                let at = linear(state, ES, di, size, false)?;
                compared = Some((a, walked.read(state, memory, at, size as usize)?));
            }
            _ => {
                let at = linear(state, ES, di, size, false)?;
                compared = Some((accumulator, walked.read(state, memory, at, size as usize)?));
            }
        }
        if matches!(kind, MOVS | LODS | CMPS) {
            set_index(state, 6, si.wrapping_add(step), wide);
        }
        if kind != LODS {
            set_index(state, 7, di.wrapping_add(step), wide);
        }
        set_index(state, 1, count - 1, wide);
        budget = budget.saturating_sub(size);
        if let Some((a, b)) = compared {
            let result = a.wrapping_sub(b);
            state.flags = Flags {
                kind: Kind::Sub as u64 | size << 8,
                a,
                b,
                result,
            };
            if result & mask == 0 && repne || result & mask != 0 && !repne {
                state.rip = next;
                return Ok(());
            }
        }
    }
}

pub(crate) fn set_index(state: &mut State, index: usize, value: u64, wide: u64) {
    state.regs[index] = match wide {
        0xffff => state.regs[index] & !wide | value & wide,
        _ => value & wide,
    };
}

fn run(
    state: &State,
    memory: &Memory,
    walked: &mut Walked,
    kind: u64,
    (source, destination): (u64, u64),
    bytes: u64,
    size: u64,
) -> Raise<bool> {
    let mut at = |address: u64, access| walked.physical(state, memory, address, access);
    let mut buffer = [0; CHUNK];
    let len = bytes as usize;
    if kind == MOVS {
        let from = at(source, Access::Read)?;
        let to = at(destination, Access::Write)?;
        let ram = memory.holds(from, len, false) && memory.holds(to, len, true);
        if !ram || to > from && to - from < bytes {
            return Ok(false);
        }
        for start in (0..len).step_by(CHUNK) {
            let chunk = &mut buffer[..(len - start).min(CHUNK)];
            memory.load(from + start as u64, chunk);
            memory.store(to + start as u64, chunk);
        }
    } else {
        let to = at(destination, Access::Write)?;
        if !memory.holds(to, len, true) {
            return Ok(false);
        }
        let pattern = state.regs[0].to_le_bytes();
        for (index, byte) in buffer.iter_mut().enumerate() {
            *byte = pattern[index % size as usize];
        }
        for start in (0..len).step_by(CHUNK) {
            memory.store(to + start as u64, &buffer[..(len - start).min(CHUNK)]);
        }
    }
    Ok(true)
}
