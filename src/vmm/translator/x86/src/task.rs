use crate::{
    State, rflags,
    segment::{
        self, CS, DS, ES, FS, Fault, GS, PRESENT, SS, Segment, cpl, descriptor, invalid_tss,
        load_real, not_present, offset_of, stack_fault,
    },
    system::{IOPL, NT, RF, Raise, VM, general, read_at, set_rflags, write_at},
};
use thufur_translator::Memory;

pub(crate) const TSS16: u64 = 1;
pub(crate) const BUSY16: u64 = 3;
pub(crate) const TSS32: u64 = 9;
pub(crate) const BUSY32: u64 = 0xb;
pub(crate) const LDT: u64 = 2;
const BUSY: u64 = 2;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Cause {
    Jump,
    Call,
    Interrupt,
    Return,
}

struct Layout {
    size: usize,
    ip: u64,
    registers: u64,
    segments: u64,
    stride: u64,
    ldt: u64,
    minimum: u64,
}

const WIDE: Layout = Layout {
    size: 4,
    ip: 0x20,
    registers: 0x28,
    segments: 0x48,
    stride: 4,
    ldt: 0x60,
    minimum: 0x67,
};
const NARROW: Layout = Layout {
    size: 2,
    ip: 0x0e,
    registers: 0x12,
    segments: 0x22,
    stride: 2,
    ldt: 0x2a,
    minimum: 0x2b,
};

fn layout(segment: &Segment) -> &'static Layout {
    match segment.attributes & 8 {
        0 => &NARROW,
        _ => &WIDE,
    }
}

fn extended(state: &State, memory: &Memory, segment: &mut Segment, at: u64) -> Raise<()> {
    if state.efer & crate::msr::EFER_LMA != 0 {
        let high = read_at(state, memory, at + 8, 4, false)?;
        segment.base |= high << 32;
    }
    Ok(())
}

pub(crate) fn load_task(state: &mut State, memory: &Memory, selector: u64) -> Raise<()> {
    if selector & !3 == 0 || selector & 4 != 0 {
        return Err(general(selector & !3));
    }
    let (mut segment, at) = descriptor(state, memory, selector, general)?;
    if !matches!(segment.system(), Some(TSS16 | TSS32)) {
        return Err(general(selector & !3));
    }
    if !segment.is(PRESENT) {
        return Err(not_present(selector & !3));
    }
    extended(state, memory, &mut segment, at)?;
    segment.attributes |= BUSY;
    write_at(state, memory, at + 5, segment.attributes & 0xff, 1, false)?;
    state.tr = segment;
    Ok(())
}

pub(crate) fn load_ldt(state: &mut State, memory: &Memory, selector: u64) -> Raise<()> {
    if selector & !3 == 0 {
        state.ldtr = Segment::default();
        return Ok(());
    }
    if selector & 4 != 0 {
        return Err(general(selector & !3));
    }
    let (mut segment, at) = descriptor(state, memory, selector, general)?;
    if segment.system() != Some(LDT) {
        return Err(general(selector & !3));
    }
    if !segment.is(PRESENT) {
        return Err(not_present(selector & !3));
    }
    extended(state, memory, &mut segment, at)?;
    state.ldtr = segment;
    Ok(())
}

pub(crate) fn inner_stack(state: &State, memory: &Memory, level: u64) -> Raise<(u64, u64)> {
    let tss = &state.tr;
    let (at, size) = match layout(tss).size {
        4 => (4 + 8 * level, 4),
        _ => (2 + 4 * level, 2),
    };
    if at + 2 * size - 1 > tss.limit {
        return Err(invalid_tss(tss.code()));
    }
    let pointer = read_at(state, memory, tss.base + at, size as usize, false)?;
    let selector = read_at(state, memory, tss.base + at + size, 2, false)?;
    Ok((selector, pointer))
}

pub(crate) fn port_allowed(state: &State, memory: &Memory, port: u64, size: u64) -> Raise<bool> {
    let tss = &state.tr;
    if tss.attributes & 8 == 0 || tss.limit < 0x67 {
        return Ok(false);
    }
    let map = read_at(state, memory, tss.base + 0x66, 2, false)?;
    let at = map + port / 8;
    if at + 1 > tss.limit {
        return Ok(false);
    }
    let bits = read_at(state, memory, tss.base + at, 2, false)?;
    let mask = ((1 << size) - 1) << (port % 8);
    Ok(bits & mask == 0)
}

pub(crate) fn port_guarded(state: &State) -> bool {
    state.cr0 & crate::system::CR0_PE != 0
        && (state.rflags & VM != 0 || cpl(state) > (state.rflags & IOPL) >> 12)
}

pub(crate) fn back(state: &mut State, memory: &Memory, resume: u64) -> Raise<()> {
    let selector = read_at(state, memory, state.tr.base, 2, false)?;
    switch(state, memory, selector, Cause::Return, resume)
}

pub(crate) fn switch(
    state: &mut State,
    memory: &Memory,
    selector: u64,
    cause: Cause,
    resume: u64,
) -> Raise<()> {
    if selector & 4 != 0 || selector & !3 == 0 {
        return Err(general(selector & !3));
    }
    let (mut target, at) = descriptor(state, memory, selector, general)?;
    let busy = matches!(target.system(), Some(BUSY16 | BUSY32));
    let idle = matches!(target.system(), Some(TSS16 | TSS32));
    if !(idle && cause != Cause::Return || busy && cause == Cause::Return) {
        return Err(general(selector & !3));
    }
    if !target.is(PRESENT) {
        return Err(not_present(selector & !3));
    }
    let new = layout(&target);
    if target.limit < new.minimum {
        return Err(invalid_tss(selector & !3));
    }
    let old = layout(&state.tr);
    let (outgoing, tss) = (state.tr, state.tr.base);
    let mut flags = rflags(state) & !RF;
    if cause == Cause::Return {
        flags &= !NT;
    }
    let size = old.size;
    let ip = offset_of(state, resume);
    write_at(state, memory, tss + old.ip, ip, size, false)?;
    write_at(
        state,
        memory,
        tss + old.ip + size as u64,
        flags,
        size,
        false,
    )?;
    for index in 0..8 {
        let at = tss + old.registers + size as u64 * index;
        write_at(state, memory, at, state.regs[index as usize], size, false)?;
    }
    for (index, register) in [ES, CS, SS, DS, FS, GS].into_iter().enumerate() {
        if size == 2 && index >= 4 {
            break;
        }
        let at = tss + old.segments + old.stride * index as u64;
        let selector = state.segments[register].selector;
        write_at(state, memory, at, selector, 2, false)?;
    }
    if matches!(cause, Cause::Jump | Cause::Return) {
        let (_, at) = descriptor(state, memory, outgoing.selector, general)?;
        let byte = read_at(state, memory, at + 5, 1, false)?;
        write_at(state, memory, at + 5, byte & !BUSY, 1, false)?;
    }
    if cause != Cause::Return {
        target.attributes |= BUSY;
        write_at(state, memory, at + 5, target.attributes & 0xff, 1, false)?;
    }
    if matches!(cause, Cause::Call | Cause::Interrupt) {
        write_at(state, memory, target.base, outgoing.selector, 2, false)?;
    }
    state.tr = target;
    state.cr0 |= crate::CR0_TS;
    load(state, memory, new, cause)
}

fn load(state: &mut State, memory: &Memory, new: &Layout, cause: Cause) -> Raise<()> {
    let tss = state.tr.base;
    let size = new.size;
    let wide = u64::from(size == 4);
    if wide != 0 && state.cr0 & crate::system::CR0_PG != 0 {
        state.cr3 = read_at(state, memory, tss + 0x1c, 4, false)?;
        memory.flush();
    }
    let ip = read_at(state, memory, tss + new.ip, size, false)?;
    let mut flags = read_at(state, memory, tss + new.ip + size as u64, size, false)?;
    if matches!(cause, Cause::Call | Cause::Interrupt) {
        flags |= NT;
    }
    let mut registers = [0; 8];
    for (index, value) in registers.iter_mut().enumerate() {
        let at = tss + new.registers + size as u64 * index as u64;
        *value = read_at(state, memory, at, size, false)?;
    }
    let mut selectors = [0; 6];
    for (index, value) in selectors.iter_mut().enumerate() {
        if size == 2 && index >= 4 {
            break;
        }
        let at = tss + new.segments + new.stride * index as u64;
        *value = read_at(state, memory, at, 2, false)?;
    }
    let ldt = read_at(state, memory, tss + new.ldt, 2, false)?;
    for (index, value) in registers.into_iter().enumerate() {
        state.regs[index] = match size {
            4 => value,
            _ => state.regs[index] & !0xffff | value,
        };
    }
    let flags = match size {
        4 => flags,
        _ => rflags(state) & !0xffff | flags & 0xffff,
    };
    set_rflags(state, flags | 2);
    state.ldtr = Segment::default();
    if ldt & !3 != 0 {
        let (segment, _) = descriptor(state, memory, ldt & !4, invalid_tss)?;
        if ldt & 4 != 0 || segment.system() != Some(LDT) {
            return Err(invalid_tss(ldt & !3));
        }
        if !segment.is(PRESENT) {
            return Err(invalid_tss(ldt & !3));
        }
        state.ldtr = segment;
    }
    let [es, cs, ss, ds, fs, gs] = selectors;
    if flags & VM != 0 {
        state.cpl = 3;
        for (register, selector) in [(ES, es), (CS, cs), (SS, ss), (DS, ds), (FS, fs), (GS, gs)] {
            load_real(state, register, selector);
        }
        segment::set_offset(state, ip);
        return Ok(());
    }
    let level = cs & 3;
    let (mut code, at) = descriptor_or_invalid(state, memory, cs)?;
    if !code.is_code() || (code.bounded() && code.dpl() != level) {
        return Err(invalid_tss(cs & !3));
    }
    if !code.is(PRESENT) {
        return Err(not_present(cs & !3));
    }
    segment::access(state, memory, &mut code, at)?;
    let (stack, at) = descriptor_or_invalid(state, memory, ss)?;
    if !stack.is(PRESENT) {
        return Err(stack_fault(ss & !3));
    }
    state.segments[SS] = segment::checked(state, memory, SS, stack, at, level, Fault::Task)?;
    for (register, selector) in [(ES, es), (DS, ds), (FS, fs), (GS, gs)] {
        if selector & !3 == 0 {
            let segment = &mut state.segments[register];
            (segment.selector, segment.attributes) = (selector, 0);
            segment.refresh();
            continue;
        }
        let (data, at) = descriptor_or_invalid(state, memory, selector)?;
        state.segments[register] =
            segment::checked(state, memory, register, data, at, level, Fault::Task)?;
    }
    segment::enter_code(state, code, level, ip);
    Ok(())
}

fn descriptor_or_invalid(state: &State, memory: &Memory, selector: u64) -> Raise<(Segment, u64)> {
    if selector & !3 == 0 {
        return Err(invalid_tss(0));
    }
    descriptor(state, memory, selector, invalid_tss)
}
