use crate::{
    ARITHMETIC, Flags, Kind, State, paging, rflags,
    segment::{Stack, cpl},
};
use thufur_translator::{Access, Error, Mapping, Memory};

pub const CR0_PE: u64 = 1;
pub const CR0_NE: u64 = 1 << 5;
pub const CR0_PG: u64 = 1 << 31;
pub const CR0_WP: u64 = 1 << 16;
pub const DEBUG: u64 = 1;
pub const NMI: u64 = 2;
pub const BREAKPOINT: u64 = 3;
pub const OVERFLOW: u64 = 4;
pub const BOUND: u64 = 5;
pub const INVALID_OPCODE: u64 = 6;
pub const DOUBLE_FAULT: u64 = 8;
pub const GENERAL_PROTECTION: u64 = 13;
pub const PAGE_FAULT: u64 = 14;
pub const SIMD_FAULT: u64 = 19;

pub(crate) const TF: u64 = 1 << 8;
pub(crate) const IF: u64 = 1 << 9;
pub(crate) const DF: u64 = 1 << 10;
pub(crate) const IOPL: u64 = 3 << 12;
pub(crate) const NT: u64 = 1 << 14;
pub(crate) const RF: u64 = 1 << 16;
pub(crate) const VM: u64 = 1 << 17;
pub(crate) const AC: u64 = 1 << 18;
const ID: u64 = 1 << 21;

pub const NO_CODE: u64 = 1 << 31;

pub fn fault(vector: u64, code: u64) -> u64 {
    vector << 32 | code
}

pub fn exception(vector: u64) -> u64 {
    vector << 32 | NO_CODE
}

pub(crate) enum Raised {
    Fault(u64, u64),
    Error(Error),
}

impl From<Error> for Raised {
    fn from(error: Error) -> Self {
        Self::Error(error)
    }
}

pub(crate) type Raise<T> = Result<T, Raised>;

pub(crate) fn general(code: u64) -> Raised {
    Raised::Fault(fault(GENERAL_PROTECTION, code), 0)
}

pub(crate) fn invalid() -> Raised {
    Raised::Fault(exception(INVALID_OPCODE), 0)
}

pub fn walk(state: &State, memory: &Memory, address: u64, access: Access) -> Result<u64, u64> {
    translate(state, memory, address, access).map(|mapping| mapping.physical)
}

pub(crate) fn translate(
    state: &State,
    memory: &Memory,
    address: u64,
    access: Access,
) -> Result<Mapping, u64> {
    paging::walk(state, memory, address, access, cpl(state) == 3).map(|mapping| Mapping {
        physical: mapping.physical & state.a20,
        ..mapping
    })
}

pub(crate) fn exchange16(state: &mut State, memory: &Memory, address: u64) -> Raise<()> {
    let physical =
        walk(state, memory, address, Access::Write).map_err(|f| Raised::Fault(f, address))?;
    let pair = |low: u64, high: u64| u128::from(high) << 64 | u128::from(low);
    let expected = pair(state.regs[0], state.regs[2]);
    let new = pair(state.regs[3], state.regs[1]);
    let held = memory
        .exchange16(physical, expected, new)
        .unwrap_or_else(|| {
            // Outside writable RAM in two halves, as a device takes no
            // access wider than eight bytes.
            let halves = [physical, physical + 8];
            let mut bytes = [0; 16];
            for (at, half) in halves.into_iter().zip(bytes.chunks_mut(8)) {
                memory.load(at, half);
            }
            let held = u128::from_le_bytes(bytes);
            if held == expected {
                for (at, half) in halves.into_iter().zip(new.to_le_bytes().chunks(8)) {
                    memory.store(at, half);
                }
            }
            held
        });
    let mut flags = crate::arithmetic(state) & !crate::ZF;
    if held == expected {
        flags |= crate::ZF;
    } else {
        (state.regs[0], state.regs[2]) = (held as u64, (held >> 64) as u64);
    }
    set_arithmetic(state, flags);
    Ok(())
}

pub(crate) fn set_arithmetic(state: &mut State, flags: u64) {
    state.flags = Flags {
        kind: Kind::Raw as u64 | 8 << 8,
        a: flags,
        b: 0,
        result: 0,
    };
}

/// Walks both pages before any access so a crossing fault leaves memory untouched.
fn pieces(
    state: &State,
    memory: &Memory,
    address: u64,
    len: usize,
    access: Access,
    user: bool,
) -> Raise<[(u64, std::ops::Range<usize>); 2]> {
    let first = (0x1000 - (address & 0xfff) as usize).min(len);
    let mut pieces = [(0, 0..first), (0, first..len)];
    for (physical, range) in &mut pieces {
        if range.start != range.end {
            let at = address.wrapping_add(range.start as u64);
            *physical = paging::walk(state, memory, at, access, user)
                .map(|mapping| mapping.physical)
                .map_err(|fault| Raised::Fault(fault, at))?;
        }
    }
    Ok(pieces)
}

pub(crate) fn read_at(
    state: &State,
    memory: &Memory,
    address: u64,
    size: usize,
    user: bool,
) -> Raise<u64> {
    let mut bytes = [0xff; 8];
    for (physical, range) in pieces(state, memory, address, size, Access::Read, user)? {
        access_read(state, memory, physical, &mut bytes[range]);
    }
    Ok(u64::from_le_bytes(bytes) & (u64::MAX >> (64 - 8 * size)))
}

pub(crate) fn write_at(
    state: &State,
    memory: &Memory,
    address: u64,
    value: u64,
    size: usize,
    user: bool,
) -> Raise<()> {
    let bytes = value.to_le_bytes();
    for (physical, range) in pieces(state, memory, address, size, Access::Write, user)? {
        access_write(state, memory, physical, &bytes[range]);
    }
    Ok(())
}

fn access_read(state: &State, memory: &Memory, address: u64, data: &mut [u8]) {
    if crate::apic::claims(state, address) {
        crate::apic::read(state, address, data);
    } else {
        memory.load(address, data);
    }
}

/// APIC writes are deferred in `memory` because their side effects require `&mut State`.
fn access_write(state: &State, memory: &Memory, address: u64, data: &[u8]) {
    if crate::apic::claims(state, address) {
        memory.defer(address, data);
    } else {
        memory.store(address, data);
    }
}

pub(crate) fn read(state: &State, memory: &Memory, address: u64, size: usize) -> Raise<u64> {
    read_at(state, memory, address, size, cpl(state) == 3)
}

pub(crate) fn write(
    state: &State,
    memory: &Memory,
    address: u64,
    value: u64,
    size: usize,
) -> Raise<()> {
    write_at(state, memory, address, value, size, cpl(state) == 3)
}

#[derive(Default)]
pub(crate) struct Walked {
    read: Option<(u64, u64)>,
    write: Option<(u64, u64)>,
}

impl Walked {
    pub(crate) fn physical(
        &mut self,
        state: &State,
        memory: &Memory,
        address: u64,
        access: Access,
    ) -> Raise<u64> {
        let slot = match access {
            Access::Write => &mut self.write,
            _ => &mut self.read,
        };
        let (page, offset) = (address >> 12, address & 0xfff);
        if let Some((walked, physical)) = *slot
            && walked == page
        {
            return Ok(physical | offset);
        }
        let at =
            walk(state, memory, address, access).map_err(|fault| Raised::Fault(fault, address))?;
        *slot = Some((page, at & !0xfff));
        Ok(at)
    }

    pub(crate) fn read(
        &mut self,
        state: &State,
        memory: &Memory,
        address: u64,
        size: usize,
    ) -> Raise<u64> {
        if (address & 0xfff) as usize + size > 0x1000 {
            return read(state, memory, address, size);
        }
        let physical = self.physical(state, memory, address, Access::Read)?;
        let mut bytes = [0xff; 8];
        access_read(state, memory, physical, &mut bytes[..size]);
        Ok(u64::from_le_bytes(bytes) & (u64::MAX >> (64 - 8 * size)))
    }

    pub(crate) fn write(
        &mut self,
        state: &State,
        memory: &Memory,
        address: u64,
        value: u64,
        size: usize,
    ) -> Raise<()> {
        if (address & 0xfff) as usize + size > 0x1000 {
            return write(state, memory, address, value, size);
        }
        let physical = self.physical(state, memory, address, Access::Write)?;
        access_write(state, memory, physical, &value.to_le_bytes()[..size]);
        Ok(())
    }
}

pub(crate) fn writable(state: &State) -> u64 {
    writable_at(cpl(state), state.rflags >> 12 & 3)
}

pub(crate) fn writable_at(cpl: u64, iopl: u64) -> u64 {
    let mut writable = ARITHMETIC | TF | IF | DF | IOPL | NT | AC | ID;
    if cpl > 0 {
        writable &= !IOPL;
    }
    if cpl > iopl {
        writable &= !IF;
    }
    writable
}

pub(crate) fn set_rflags(state: &mut State, flags: u64) {
    state.rflags = flags & !ARITHMETIC;
    state.flags = Flags {
        kind: Kind::Raw as u64 | 8 << 8,
        a: flags,
        ..Flags::default()
    };
}

pub(crate) fn popf(state: &mut State, memory: &Memory, size: u64) -> Raise<()> {
    if state.rflags & VM != 0 && state.rflags & IOPL != IOPL {
        return Err(general(0));
    }
    let mut stack = Stack::current(state);
    let flags = stack.pop(state, memory, size)?;
    let mut writable = writable(state);
    if size == 2 {
        writable &= 0xffff;
    }
    if state.rflags & VM != 0 {
        writable &= !IOPL;
    }
    let kept = if size == 2 { u64::MAX } else { !RF };
    set_rflags(state, rflags(state) & kept & !writable | flags & writable);
    stack.commit(state);
    Ok(())
}
