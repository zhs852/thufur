use crate::{
    State,
    msr::{EFER_LMA, canonical},
    segment::{
        self, CS, LONG, PRESENT, SS, Segment, Stack, cpl, descriptor, drop_outer, enter_code,
        load_real, not_present, offset_of, protected, returns, set_offset,
    },
    system::{Raise, general, read_at},
    task::{self, Cause, TSS16, TSS32},
};
use thufur_translator::Memory;

const TASK_GATE: u64 = 5;
const CALL_GATE16: u64 = 4;
const CALL_GATE: u64 = 0xc;

fn push_return(state: &mut State, memory: &Memory, next: u64, size: u64) -> Raise<()> {
    let return_ip = offset_of(state, next);
    let mut stack = Stack::current(state);
    stack.push(state, memory, state.segments[CS].selector, size)?;
    stack.push(state, memory, return_ip, size)?;
    stack.commit(state);
    Ok(())
}

pub(crate) fn transfer(
    state: &mut State,
    memory: &Memory,
    (selector, offset): (u64, u64),
    size: u64,
    next: u64,
    call: bool,
) -> Raise<bool> {
    if !protected(state) {
        if call {
            push_return(state, memory, next, size)?;
        }
        load_real(state, CS, selector);
        set_offset(state, offset);
        return Ok(false);
    }
    if selector & !3 == 0 {
        return Err(general(0));
    }
    let (mut target, at) = descriptor(state, memory, selector, general)?;
    let level = cpl(state);
    let rpl = selector & 3;
    if target.is_code() {
        let allowed = match target.bounded() {
            true => rpl <= level && target.dpl() == level,
            false => target.dpl() <= level,
        };
        if !allowed {
            return Err(general(target.code()));
        }
        if !target.is(PRESENT) {
            return Err(not_present(target.code()));
        }
        reachable(state, &target, offset)?;
        segment::access(state, memory, &mut target, at)?;
        if call {
            push_return(state, memory, next, size)?;
        }
        enter_code(state, target, level, offset);
        return Ok(false);
    }
    let kind = target.system().unwrap_or(0);
    let cause = if call { Cause::Call } else { Cause::Jump };
    match kind {
        TSS16 | TSS32 | TASK_GATE if state.efer & EFER_LMA == 0 => {
            if target.dpl() < level.max(rpl) {
                return Err(general(target.code()));
            }
            if !target.is(PRESENT) {
                return Err(not_present(target.code()));
            }
            let task = match kind {
                TASK_GATE => read_at(state, memory, at + 2, 2, false)?,
                _ => selector,
            };
            task::switch(state, memory, task, cause, next)?;
            Ok(true)
        }
        CALL_GATE16 | CALL_GATE => {
            if target.dpl() < level.max(rpl) {
                return Err(general(target.code()));
            }
            if !target.is(PRESENT) {
                return Err(not_present(target.code()));
            }
            gate(state, memory, at, kind, next, call)?;
            Ok(false)
        }
        _ => Err(general(target.code())),
    }
}

fn reachable(state: &State, target: &Segment, offset: u64) -> Raise<()> {
    let wide = state.efer & EFER_LMA != 0 && target.is(LONG);
    let inside = if wide {
        canonical(offset)
    } else {
        offset <= target.limit
    };
    inside.then_some(()).ok_or_else(|| general(0))
}

fn gate(
    state: &mut State,
    memory: &Memory,
    at: u64,
    kind: u64,
    next: u64,
    call: bool,
) -> Raise<()> {
    let low = read_at(state, memory, at, 8, false)?;
    let wide = state.efer & EFER_LMA != 0;
    let mut offset = low & 0xffff;
    if kind == CALL_GATE {
        offset |= low >> 32 & 0xffff_0000;
    }
    if wide {
        offset |= read_at(state, memory, at + 8, 4, false)? << 32;
    }
    let size = match (wide, kind) {
        (true, _) => 8,
        (false, CALL_GATE) => 4,
        _ => 2,
    };
    let count = low >> 32 & 0x1f;
    let target = segment::code(state, memory, low >> 16 & 0xffff)?;
    let level = cpl(state);
    if target.dpl() > level || (wide && !target.is(LONG)) {
        return Err(general(target.code()));
    }
    reachable(state, &target, offset)?;
    if !call {
        if target.bounded() && target.dpl() != level {
            return Err(general(target.code()));
        }
        enter_code(state, target, level, offset);
        return Ok(());
    }
    let return_ip = offset_of(state, next);
    let selector = state.segments[CS].selector;
    if !(target.bounded() && target.dpl() < level) {
        let mut stack = Stack::current(state);
        stack.push(state, memory, selector, size)?;
        stack.push(state, memory, return_ip, size)?;
        stack.commit(state);
        enter_code(state, target, level, offset);
        return Ok(());
    }
    let privilege = target.dpl();
    let (ss_selector, pointer) = match wide {
        true => {
            let at = state.tr.base + 4 + 8 * privilege;
            (privilege, read_at(state, memory, at, 8, false)?)
        }
        false => task::inner_stack(state, memory, privilege)?,
    };
    let ss = segment::stack(
        state,
        memory,
        ss_selector,
        privilege,
        wide,
        segment::invalid_tss,
    )?;
    let code = ss.code();
    let mut inner = Stack::new(ss, pointer, wide, privilege == 3, code);
    inner.push(state, memory, state.segments[SS].selector, size)?;
    inner.push(state, memory, state.regs[4], size)?;
    if !wide {
        for index in (0..count).rev() {
            let mut outer = Stack::current(state);
            outer.skip(size * index);
            let value = outer.pop(state, memory, size)?;
            inner.push(state, memory, value, size)?;
        }
    }
    inner.push(state, memory, selector, size)?;
    inner.push(state, memory, return_ip, size)?;
    state.segments[SS] = ss;
    state.regs[4] = 0;
    inner.commit(state);
    enter_code(state, target, privilege, offset);
    Ok(())
}

pub(crate) fn far_return(state: &mut State, memory: &Memory, size: u64, extra: u64) -> Raise<()> {
    let mut stack = Stack::current(state);
    let ip = stack.pop(state, memory, size)?;
    let selector = stack.pop(state, memory, size)? & 0xffff;
    if !protected(state) {
        stack.skip(extra);
        stack.commit(state);
        load_real(state, CS, selector);
        set_offset(state, ip & (u64::MAX >> (64 - 8 * size)));
        return Ok(());
    }
    let level = cpl(state);
    let cs = segment::code(state, memory, selector)?;
    let rpl = returns(&cs, level)?;
    reachable(state, &cs, ip)?;
    stack.skip(extra);
    if rpl == level {
        stack.commit(state);
        enter_code(state, cs, level, ip);
        return Ok(());
    }
    let pointer = stack.pop(state, memory, size)?;
    let selector = stack.pop(state, memory, size)? & 0xffff;
    let to_long = state.efer & EFER_LMA != 0 && cs.is(LONG);
    let ss = segment::stack(state, memory, selector, rpl, to_long, general)?;
    state.segments[SS] = ss;
    let mut outer = Stack::new(ss, pointer, to_long, rpl == 3, 0);
    outer.skip(extra);
    state.regs[4] = 0;
    outer.commit(state);
    enter_code(state, cs, rpl, ip);
    drop_outer(state, rpl);
    Ok(())
}
