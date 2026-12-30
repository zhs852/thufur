use crate::{
    AF, CF, DIVIDE_ERROR, OF, PF, SF, State, ZF, arithmetic,
    segment::{SS, Stack, linear, long},
    system::{Raise, Raised, exception, read, set_arithmetic},
};
use thufur_translator::Memory;

pub(crate) const AAA: u64 = 0;
pub(crate) const AAS: u64 = 1;
pub(crate) const DAA: u64 = 2;
pub(crate) const DAS: u64 = 3;
pub(crate) const AAM: u64 = 4;
pub(crate) const AAD: u64 = 5;

fn register(state: &State, index: usize, size: u64) -> u64 {
    state.regs[index] & (u64::MAX >> (64 - 8 * size))
}

pub(crate) fn set_register(state: &mut State, index: usize, value: u64, size: u64) {
    state.regs[index] = match size {
        8 => value,
        4 => value & 0xffff_ffff,
        _ => {
            let mask = u64::MAX >> (64 - 8 * size);
            state.regs[index] & !mask | value & mask
        }
    };
}

pub(crate) fn enter(
    state: &mut State,
    memory: &Memory,
    size: u64,
    bytes: u64,
    level: u64,
) -> Raise<()> {
    let pointer = match (long(state), state.segments[SS].big()) {
        (true, _) => 8,
        (false, true) => 4,
        (false, false) => 2,
    };
    let mut stack = Stack::current(state);
    stack.push(state, memory, register(state, 5, size), size)?;
    let frame = stack.pointer;
    let level = level % 32;
    if level > 0 {
        let mut outer = register(state, 5, pointer);
        for _ in 1..level {
            outer = outer.wrapping_sub(size) & (u64::MAX >> (64 - 8 * pointer));
            let at = linear(state, SS, outer, size, false)?;
            let value = read(state, memory, at, size as usize)?;
            stack.push(state, memory, value, size)?;
        }
        stack.push(state, memory, frame, size)?;
    }
    stack.skip(bytes.wrapping_neg());
    // The frame's last byte must be writable before the registers change.
    if bytes != 0 {
        linear(state, SS, stack.pointer, 1, true)?;
    }
    set_register(state, 5, frame, size);
    stack.commit(state);
    Ok(())
}

pub(crate) fn decimal(state: &mut State, operation: u64, base: u64) -> Raise<()> {
    let flags = arithmetic(state);
    let (mut al, mut ah) = (state.regs[0] & 0xff, state.regs[0] >> 8 & 0xff);
    let (carry, auxiliary) = (flags & CF != 0, flags & AF != 0);
    let mut new = flags;
    let adjust = al & 0xf > 9 || auxiliary;
    match operation {
        AAA | AAS => {
            let wraps = match operation {
                AAA => al > 0xf9,
                _ => al < 6,
            };
            if adjust {
                if operation == AAA {
                    al = (al + 6) & 0xf;
                    ah = (ah + 1 + u64::from(wraps)) & 0xff;
                } else {
                    al = al.wrapping_sub(6) & 0xf;
                    ah = ah.wrapping_sub(1 + u64::from(wraps)) & 0xff;
                }
                new |= CF | AF;
            } else {
                al &= 0xf;
                new &= !(CF | AF);
            }
        }
        DAA | DAS => {
            let old = al;
            new &= !(CF | AF);
            if adjust {
                al = match operation {
                    DAA => al + 6,
                    _ => al.wrapping_sub(6),
                } & 0xff;
                new |= AF;
                if operation == DAS && (old < 6 || carry) {
                    new |= CF;
                }
            }
            if old > 0x99 || carry {
                al = match operation {
                    DAA => al + 0x60,
                    _ => al.wrapping_sub(0x60),
                } & 0xff;
                new |= CF;
            }
            new = new & !(SF | ZF | PF) | result_flags(al);
        }
        AAM => {
            if base == 0 {
                return Err(Raised::Fault(exception(DIVIDE_ERROR), 0));
            }
            (ah, al) = (al / base, al % base);
            new = result_flags(al);
        }
        _ => {
            al = (al + ah * base) & 0xff;
            ah = 0;
            new = result_flags(al);
        }
    }
    state.regs[0] = state.regs[0] & !0xffff | ah << 8 | al;
    set_arithmetic(
        state,
        new & !OF | if operation <= DAS { flags & OF } else { 0 },
    );
    Ok(())
}

fn result_flags(value: u64) -> u64 {
    let mut flags = 0;
    if value & 0x80 != 0 {
        flags |= SF;
    }
    if value == 0 {
        flags |= ZF;
    }
    if (value as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    flags
}
