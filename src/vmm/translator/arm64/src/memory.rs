use super::*;
use simd::{SCRATCH, consecutive, vreg};
use thufur_translator::ir::Indices;

pub(super) fn size(scale: u32) -> Type {
    [Type::I8, Type::I16, Type::I32, Type::I64][scale as usize]
}

impl Lower<'_> {
    /// SP is checked before adding an offset, once until the next SP write.
    pub(super) fn base(&mut self, rn: u32) -> Value {
        let base = self.block.get(Type::I64, reg(rn));
        if rn == 31 && self.mode & system::ALIGN_SP != 0 && !self.checked_sp {
            self.block.aligned(base, 16, system::SP_FAULT);
            self.checked_sp = true;
        }
        base
    }

    pub(super) fn aligned(&mut self, address: Value, scale: u32, load: bool) {
        let access = if load { Access::Read } else { Access::Write };
        self.block.aligned(
            address,
            1 << scale,
            paging::abort(self.user(), access, 0x21),
        );
    }

    fn check_data(&mut self, address: Value, scale: u32, load: bool) {
        if self.mode & system::ALIGN != 0 {
            self.aligned(address, scale, load);
        }
    }

    pub(super) fn memory(&mut self, i: Insn, pc: u64) -> Option<()> {
        let vector = i.bit(26);
        let scale = i.field(30, 2);
        let ty = size(scale);
        match i.0 & 0x3b00_0000 {
            0x1800_0000 => {
                if scale == 3 {
                    return (!vector).then_some(());
                } // PRFM
                let target = pc.wrapping_add(i.signed(5, 19) << 2);
                let address = self.block.constant(Type::I64, target);
                let width = if vector { scale + 2 } else { 2 + (scale & 1) };
                self.check_data(address, width, true);
                self.watch(address, 1 << width, true);
                if vector {
                    self.vectors(address, scale + 2, &[vreg(i.rd())], true);
                    return Some(());
                }
                let ty = if scale == 1 { Type::I64 } else { Type::I32 };
                let mut value = self.block.load(ty, address);
                if scale == 2 {
                    value = self.block.sext(Type::I64, value);
                }
                self.write(i.rd(), value);
            }
            0x2800_0000 | 0x2900_0000 => self.pair(i, scale)?,
            0x3800_0000 if i.0 & 0x3fff_fc00 == 0x38bf_c000 => {
                let address = self.base(i.rn());
                self.aligned(address, scale, true);
                self.watch(address, 1 << scale, true);
                // Ordinary translator loads already provide RCpc acquire ordering.
                let value = self.block.load(ty, address);
                self.write(i.rd(), value);
            }
            0x3800_0000 if i.0 & 0x0420_0c00 == 0x0020_0000 => self.atomic(i, scale)?,
            0x1900_0000 | 0x3800_0000 | 0x3900_0000 => {
                let ordered = !i.bit(29);
                let op = i.field(22, 2);
                if (vector && op >= 2 && scale != 0)
                    || (!vector && op == 3 && scale >= 2)
                    || (ordered
                        && (vector || i.bit(21) || i.field(10, 2) != 0 || (op == 2 && scale == 3)))
                {
                    return None;
                }
                let scale = if vector && op >= 2 { 4 } else { scale };
                let base = self.base(i.rn());
                let (address, update) = if i.bit(24) && !ordered {
                    let delta = u64::from(i.field(10, 12)) << scale;
                    (self.imm(Binary::Add, base, delta), None)
                } else if i.bit(21) {
                    if i.field(10, 2) != 2 || !i.bit(14) {
                        return None;
                    }
                    let offset = self.extended(i, Type::I64, if i.bit(12) { scale } else { 0 });
                    (self.block.binary(Binary::Add, base, offset), None)
                } else {
                    let mode = i.field(10, 2);
                    // Windows 10's NTFS writes back to the register it stores,
                    // which the architecture leaves open. The old value goes out.
                    let loaded = !vector && op != 0 && i.rn() == i.rd() && i.rn() != 31;
                    if mode == 2 || (mode != 0 && loaded) {
                        return None;
                    }
                    let adjusted = self.imm(Binary::Add, base, i.signed(12, 9));
                    (
                        if mode == 1 { base } else { adjusted },
                        (mode != 0).then_some(adjusted),
                    )
                };
                if !vector && op == 2 && scale == 3 {
                    return update.is_none().then_some(()); // PRFM or PRFUM
                }
                let load = if vector { op & 1 != 0 } else { op != 0 };
                if ordered || self.mode & system::ALIGN != 0 {
                    self.aligned(address, scale, load);
                }
                self.watch(address, 1 << scale, load);
                if vector {
                    self.vectors(address, scale, &[vreg(i.rd())], load);
                } else if op == 0 {
                    let value = self.read(ty, i.rd());
                    self.block.store(address, value);
                    if ordered {
                        self.block.fence();
                    }
                } else {
                    let mut value = self.block.load(ty, address);
                    if op >= 2 {
                        value = self
                            .block
                            .sext(if op == 2 { Type::I64 } else { Type::I32 }, value);
                    }
                    self.write(i.rd(), value);
                }
                if let Some(value) = update {
                    self.write_sp(i.rn(), value);
                }
            }
            0x0800_0000 | 0x0900_0000 if vector && !i.bit(31) => self.structure(i)?,
            0x0800_0000 if !vector => self.exclusive(i, scale, pc)?,
            _ => return None,
        }
        Some(())
    }

    fn structure(&mut self, i: Insn) -> Option<()> {
        if !i.bit(23) && i.rm() != 0 {
            return None;
        }
        let load = i.bit(22);
        let base = self.base(i.rn());
        let regs = consecutive(i.rd());
        let bytes = if !i.bit(24) {
            if i.bit(21) {
                return None;
            }
            let op = i.field(12, 4);
            let count = match op {
                7 => 1,
                8 | 10 => 2,
                4 | 6 => 3,
                0 | 2 => 4,
                _ => return None,
            };
            let scale = 3 + i.field(30, 1);
            self.check_data(base, i.field(10, 2), load);
            self.watch(base, (count as u64) << scale, load);
            let regs = &regs[..count];
            if op & 2 != 0 {
                self.vectors(base, scale, regs, load);
            } else {
                let stride = 1 << i.field(10, 2);
                if stride == 8 && !i.bit(30) {
                    return None;
                }
                // Keep the packed data separate from the register list.
                // LD2/3/4 and ST2/3/4 use inverse constant permutations.
                let tmp = [SCRATCH, SCRATCH + 16, SCRATCH + 32, SCRATCH + 48];
                let tmp = &tmp[..count];
                if load {
                    self.vectors(base, scale, tmp, true);
                }
                let (from, to) = if load { (tmp, regs) } else { (regs, tmp) };
                let lanes = (1 << scale) / stride;
                for (row, &at) in to.iter().enumerate() {
                    let indices = std::array::from_fn(|n| {
                        let lane = n / stride;
                        if lane >= lanes {
                            return u8::MAX;
                        }
                        let (src, pos) = if load {
                            let index = lane * count + row;
                            (index / lanes, index % lanes)
                        } else {
                            let index = row * lanes + lane;
                            (index % count, index / count)
                        };
                        (16 * src + stride * pos + n % stride) as u8
                    });
                    self.block.table(at, from, Indices::Constant(indices));
                }
                if !load {
                    self.vectors(base, scale, tmp, false);
                }
            }
            (count as u64) << scale
        } else {
            let count = 1 + i.field(21, 1) + 2 * i.field(13, 1);
            let size_field = i.field(10, 2);
            let replicate = i.field(14, 2) == 3;
            let scale = match i.field(14, 2) {
                0 => 0,
                1 if !i.bit(10) => 1,
                2 if size_field == 0 => 2,
                2 if size_field == 1 && !i.bit(12) => 3,
                3 if load && !i.bit(12) => size_field,
                _ => return None,
            };
            self.check_data(base, scale, load);
            self.watch(base, u64::from(count) << scale, load);
            let offset = (i.field(30, 1) * 8 + i.field(10, 3)) & (16 - (1 << scale));
            let mut values = [None; 4];
            for (n, &rt) in regs[..count as usize].iter().enumerate() {
                let address = self.imm(Binary::Add, base, (n as u64) << scale);
                if load {
                    values[n] = Some((rt, self.block.load(size(scale), address)));
                } else {
                    let value = self.block.get(size(scale), rt + offset);
                    self.block.store(address, value);
                }
            }
            for (at, value) in values.into_iter().flatten() {
                if replicate {
                    self.replicate(at, value, i.bit(30));
                } else {
                    self.block.set(at + offset, value);
                }
            }
            u64::from(count) << scale
        };
        if i.bit(23) {
            let step = if i.rm() == 31 {
                self.block.constant(Type::I64, bytes)
            } else {
                self.read(Type::I64, i.rm())
            };
            let end = self.block.binary(Binary::Add, base, step);
            self.write_sp(i.rn(), end);
        }
        Some(())
    }

    fn vectors(&mut self, base: Value, scale: u32, regs: &[u32], load: bool) {
        let ty = size(scale.min(3));
        let mut values = [None; 8];
        let halves = if scale == 4 { 2 } else { 1 };
        for (n, &rt) in regs.iter().enumerate() {
            for part in 0..halves {
                let index = n * halves + part;
                let address = self.imm(Binary::Add, base, index as u64 * u64::from(ty.bytes()));
                let at = rt + 8 * part as u32;
                if load {
                    let value = self.block.load(ty, address);
                    values[index] = Some((at, self.block.zext(Type::I64, value)));
                } else {
                    let value = self.block.get(ty, at);
                    self.block.store(address, value);
                }
            }
        }
        // Commit all destinations together, after the last possible fault.
        for (at, value) in values.into_iter().flatten() {
            self.block.set(at, value);
            if halves == 1 {
                self.clear_high(at);
            }
        }
    }

    fn pair(&mut self, i: Insn, scale: u32) -> Option<()> {
        let mode = i.field(23, 2);
        let load = i.bit(22);
        let (rn, rt, rt2) = (i.rn(), i.rd(), i.field(10, 5));
        let update = mode & 1 != 0;
        let vector = i.bit(26);
        if scale == 3
            || (!vector && scale == 1 && (!load || mode == 0))
            || (load && rt == rt2)
            || (!vector && load && update && rn != 31 && (rn == rt || rn == rt2))
        {
            return None;
        }
        let ty = if scale == 2 { Type::I64 } else { Type::I32 };
        let stride = if vector {
            4 << scale
        } else {
            u64::from(ty.bytes())
        };
        let base = self.base(rn);
        let adjusted = self.imm(Binary::Add, base, i.signed(15, 7).wrapping_mul(stride));
        let first = if mode == 1 { base } else { adjusted };
        self.check_data(first, stride.trailing_zeros(), load);
        self.watch(first, stride * 2, load);
        if vector {
            self.vectors(first, scale + 2, &[vreg(rt), vreg(rt2)], load);
            if update {
                self.write_sp(rn, adjusted);
            }
            return Some(());
        }
        let second = self.imm(Binary::Add, first, stride);
        if load {
            // Neither register changes if the second load faults.
            let values = [first, second].map(|addr| self.block.load(ty, addr));
            for (dest, mut value) in [rt, rt2].into_iter().zip(values) {
                if scale == 1 {
                    value = self.block.sext(Type::I64, value);
                }
                self.write(dest, value);
            }
        } else {
            for (src, addr) in [(rt, first), (rt2, second)] {
                let value = self.read(ty, src);
                self.block.store(addr, value);
            }
        }
        if update {
            self.write_sp(rn, adjusted);
        }
        Some(())
    }
}

impl State {
    /// LDTR and STTR use EL0 permissions even when the fault is taken
    /// from EL1. A cross-page store checks both mappings before writing.
    pub(super) fn unprivileged(&mut self, memory: &Memory, i: Insn) -> Result<(), (u64, u64)> {
        let base = self.base(i.rn());
        let address = base.wrapping_add(i.signed(12, 9));
        let len = 1 << i.field(30, 2);
        let op = i.field(22, 2);
        let access = if op == 0 { Access::Write } else { Access::Read };
        let mode = self.regs.mode();
        if i.rn() == 31 && mode & system::ALIGN_SP != 0 && base & 15 != 0 {
            return Err((system::SP_FAULT, base));
        }
        if mode & system::ALIGN != 0 && address & (len as u64 - 1) != 0 {
            return Err((paging::abort(self.regs.user(), access, 0x21), address));
        }
        let physical = |va| {
            paging::translate(&self.regs, memory, va, access, true)
                .map(|(m, _)| m.physical)
                .map_err(|fault| (fault, va))
        };
        let first = physical(address)?;
        let page = 1 << PAGE_BITS;
        let split = len.min(page - (address as usize & (page - 1)));
        let second = if split < len {
            physical(address.wrapping_add(split as u64))?
        } else {
            0
        };
        self.regs.watch(address, len, op != 0)?;
        if op == 0 {
            let data = self.read(i.rd()).to_le_bytes();
            memory.store(first, &data[..split]);
            memory.store(second, &data[split..len]);
        } else {
            let mut data = [0; 8];
            memory.load(first, &mut data[..split]);
            memory.load(second, &mut data[split..len]);
            let mut value = u64::from_le_bytes(data);
            if op > 1 {
                let shift = 64 - len * 8;
                value = (((value << shift) as i64) >> shift) as u64;
                if op == 3 {
                    value &= u64::from(u32::MAX);
                }
            }
            self.write(i.rd(), value);
        }
        Ok(())
    }
}
