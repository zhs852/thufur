//! Atomic accesses and the local exclusive monitor. Only the
//! doubleword pair needs the dispatcher's 16-byte compare-and-exchange.
use super::*;
use thufur_translator::ir::{Atomic, Condition};

const ADDRESS: u32 = offset_of!(State, exclusive_address) as u32;
const BYTES: u32 = offset_of!(State, exclusive_bytes) as u32;
const EXPECTED: u32 = offset_of!(State, exclusive_value) as u32;
pub(super) const MISSED: u64 = 1 << 63;

impl Insn {
    pub(super) fn casp(self) -> bool {
        // Both register pairs must start at an even register.
        self.0 & 0xbfa1_7c01 == 0x0820_7c00
    }

    pub(super) fn valid_exclusive(self) -> bool {
        let (load, pair, ordered) = (self.bit(22), self.bit(21), self.bit(23));
        let (rt, rt2, status) = (self.rd(), self.field(10, 5), self.rm());
        if ordered && (!self.bit(15) || pair) {
            return false;
        }
        if pair {
            if !self.bit(31) || (load && rt == rt2) {
                return false;
            }
        } else if rt2 != 31 {
            return false;
        }
        // Windows 10 stores with the base as the status register, which the
        // architecture leaves open. The store uses the base's old value.
        status == 31 || (!load && !ordered)
    }
}

impl Lower<'_> {
    fn atomic_access(&mut self, address: Value, scale: u32, load: bool, rmw: bool) {
        self.aligned(address, scale, load && !rmw);
        if self.mode & debug::DATA != 0 {
            let access = if rmw {
                (1 << (scale + 2)) | 3
            } else {
                debug::access(1 << scale, load)
            };
            self.debug_check(address, access);
        }
    }

    pub(super) fn atomic(&mut self, i: Insn, scale: u32) -> Option<()> {
        let op = *Atomic::ALL.get(i.field(12, 4) as usize)?;
        let address = self.base(i.rn());
        self.atomic_access(address, scale, false, true);
        let operand = self.read(memory::size(scale), i.rm());
        let old = self.block.atomic(op, address, operand);
        self.write(i.rd(), old);
        Some(())
    }

    fn read_words(&mut self, lo: u32, hi: u32) -> Value {
        let lo = self.read(Type::I32, lo);
        let lo = self.block.zext(Type::I64, lo);
        let hi = self.read(Type::I64, hi);
        let hi = self.shift(Binary::Shl, hi, 32);
        self.block.binary(Binary::Or, lo, hi)
    }

    fn write_words(&mut self, lo: u32, hi: u32, value: Value) {
        let low = self.block.trunc(Type::I32, value);
        let high = self.shift(Binary::Shr, value, 32);
        self.write(lo, low);
        self.write(hi, high);
    }

    pub(super) fn clrex(&mut self) {
        let zero = self.block.constant(Type::I64, 0);
        self.block.set(BYTES, zero);
    }

    pub(super) fn exclusive(&mut self, i: Insn, scale: u32, pc: u64) -> Option<()> {
        let (load, pair, ordered) = (i.bit(22), i.bit(21), i.bit(23));
        let (rt, rn, rt2, rs) = (i.rd(), i.rn(), i.field(10, 5), i.rm());
        let cas = i.0 & 0x3fa0_7c00 == 0x08a0_7c00;
        let casp = i.casp();
        if !cas && !casp && !i.valid_exclusive() {
            return None;
        }
        let address = self.base(rn);
        let scale = if casp {
            scale + 3
        } else {
            scale + u32::from(pair && !cas)
        };
        self.atomic_access(address, scale, load, cas || casp);
        if scale == 4 {
            self.block.exit(Exit::System(u64::from(i.0), pc));
            return Some(());
        }
        let ty = memory::size(scale);
        if cas || casp {
            let [expected, new] = [rs, rt].map(|r| {
                if casp {
                    self.read_words(r, r + 1)
                } else {
                    self.read(ty, r)
                }
            });
            let old = self.block.exchange(address, expected, new);
            if casp {
                self.write_words(rs, rs + 1, old);
            } else {
                self.write(rs, old);
            }
            return Some(());
        }
        let bytes = self.block.constant(Type::I64, 1 << scale);
        if load {
            let value = self.block.load(ty, address);
            if !ordered {
                self.block.set(ADDRESS, address);
                self.block.set(BYTES, bytes);
                self.block.set(EXPECTED, value);
            }
            if pair {
                self.write_words(rt, rt2, value);
            } else {
                self.write(rt, value);
            }
        } else if ordered {
            let value = self.read(ty, rt);
            self.block.store(address, value);
            // A later acquire must also observe this release on TSO.
            self.block.fence();
        } else {
            let reserved = self.block.get(Type::I64, ADDRESS);
            let length = self.block.get(Type::I64, BYTES);
            let different = self.block.compare(Condition::Ne, address, reserved);
            let resized = self.block.compare(Condition::Ne, bytes, length);
            let miss = self.block.binary(Binary::Or, different, resized);
            // A failed reservation must not even touch the destination.
            self.block.check(miss, MISSED | u64::from(i.0));
            let new = if pair {
                self.read_words(rt, rt2)
            } else {
                self.read(ty, rt)
            };
            let expected = self.block.get(ty, EXPECTED);
            let held = self.block.exchange(address, expected, new);
            let failed = self.block.compare(Condition::Ne, held, expected);
            self.clrex();
            self.write(rs, failed);
        }
        Some(())
    }
}

impl State {
    pub(super) fn missed(&mut self, i: Insn) {
        let address = self.base(i.rn());
        let bytes = 1 << (i.field(30, 2) + u32::from(i.bit(21)));
        let offset = address.wrapping_sub(self.exclusive_address);
        if offset < self.exclusive_bytes && bytes < self.exclusive_bytes {
            // Processors accept a store to part of what the load reserved, and
            // Windows' x86 emulation relies on it. Narrow the reservation and
            // run the store again.
            self.exclusive_address = address;
            self.exclusive_bytes = bytes;
            self.exclusive_value >>= 8 * offset;
            return;
        }
        self.exclusive_bytes = 0;
        self.write(i.rm(), 1);
        self.pc = self.pc.wrapping_add(4);
    }

    pub(super) fn exclusive_pair(&mut self, memory: &Memory, i: Insn) -> Result<(), u64> {
        let address = self.base(i.rn());
        let (rt, rt2) = (i.rd(), i.field(10, 5));
        let casp = i.casp();
        let load = i.bit(22) && !casp;
        if !load && !casp && (self.exclusive_address != address || self.exclusive_bytes != 16) {
            self.exclusive_bytes = 0;
            self.write(i.rm(), 1);
            return Ok(());
        }
        let access = if load { Access::Read } else { Access::Write };
        let physical = paging::walk(&self.regs, memory, address, access)?.physical;
        let abort = paging::abort(self.regs.user(), access, 0x10);
        if load {
            let lo = memory.read(physical).ok_or(abort)?;
            let hi = memory.read(physical + 8).ok_or(abort)?;
            self.exclusive_address = address;
            self.exclusive_bytes = 16;
            self.exclusive_value = u128::from(lo) | (u128::from(hi) << 64);
            self.write(rt, lo);
            self.write(rt2, hi);
        } else {
            let pair = |lo, hi| u128::from(self.read(lo)) | (u128::from(self.read(hi)) << 64);
            let rs = i.rm();
            let (expected, new) = if casp {
                (pair(rs, rs + 1), pair(rt, rt + 1))
            } else {
                (self.exclusive_value, pair(rt, rt2))
            };
            let held = memory.exchange16(physical, expected, new).ok_or(abort)?;
            if casp {
                self.write(rs, held as u64);
                self.write(rs + 1, (held >> 64) as u64);
            } else {
                self.exclusive_bytes = 0;
                self.write(rs, u64::from(held != expected));
            }
        }
        Ok(())
    }
}
