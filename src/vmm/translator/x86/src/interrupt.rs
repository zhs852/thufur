use crate::{
    SHUTDOWN, State,
    msr::EFER_LMA,
    rflags,
    segment::{
        self, CS, DS, ES, FS, GS, LONG, SS, Segment, Stack, cpl, drop_outer, enter_code, load_real,
        long, not_present, offset_of, returns, set_offset,
    },
    system::{
        AC, CR0_PE, DOUBLE_FAULT, IF, IOPL, NMI, NO_CODE, NT, PAGE_FAULT, RF, Raise, Raised, TF,
        VM, general, read_at, set_rflags, writable,
    },
    task,
};
use thufur_translator::{Error, Memory};

const TASK_GATE: u64 = 5;
const INTERRUPT_GATE: u64 = 0xe;
const DIVIDE: u64 = 0;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Event {
    Exception,
    External,
    Software,
}

fn contributory(vector: u64) -> bool {
    matches!(vector, DIVIDE | 10..=13)
}

pub fn enter(
    state: &mut State,
    memory: &Memory,
    vector: u64,
    code: Option<u64>,
) -> Result<(), Error> {
    raise(state, memory, vector, code, Event::Exception)
}

pub(crate) fn raise(
    state: &mut State,
    memory: &Memory,
    vector: u64,
    code: Option<u64>,
    event: Event,
) -> Result<(), Error> {
    raise_from(state, memory, (vector, code), event, None)
}

fn raise_from(
    state: &mut State,
    memory: &Memory,
    (mut vector, mut code): (u64, Option<u64>),
    mut event: Event,
    restart: Option<u64>,
) -> Result<(), Error> {
    state.trap = 0;
    let at = restart.unwrap_or(state.rip);
    loop {
        let raised = match deliver(state, memory, vector, code, event) {
            Ok(()) => return Ok(()),
            Err(Raised::Error(error)) => return Err(error),
            Err(Raised::Fault(fault, address)) => (fault, address),
        };
        let (fault, address) = raised;
        state.rip = at;
        let second = fault >> 32;
        let serious = contributory(second) || second == PAGE_FAULT;
        if vector == DOUBLE_FAULT && serious {
            state.activity = SHUTDOWN;
            return Ok(());
        }
        let double =
            (contributory(vector) && contributory(second)) || (vector == PAGE_FAULT && serious);
        if second == PAGE_FAULT && !double {
            state.cr2 = address;
        }
        // A selector's error code tells that an event outside the program
        // led to it.
        let external = event != Event::Software && (10..=13).contains(&second);
        (vector, code, event) = if double {
            (DOUBLE_FAULT, Some(0), Event::Exception)
        } else {
            let value = fault & 0xffff_ffff;
            let value = value | u64::from(external);
            (
                second,
                (value & NO_CODE == 0).then_some(value),
                Event::Exception,
            )
        };
    }
}

fn deliver(
    state: &mut State,
    memory: &Memory,
    vector: u64,
    code: Option<u64>,
    event: Event,
) -> Raise<()> {
    if state.efer & EFER_LMA != 0 {
        enter_long(state, memory, vector, code, event)
    } else if state.cr0 & CR0_PE != 0 {
        enter_protected(state, memory, vector, code, event)
    } else {
        enter_real(state, memory, vector)
    }
}

fn enter_real(state: &mut State, memory: &Memory, vector: u64) -> Raise<()> {
    if 4 * vector + 3 > state.idt_limit {
        return Err(general(0));
    }
    let entry = read_at(state, memory, state.idt_base + 4 * vector, 4, false)?;
    let mut stack = Stack::current(state);
    let ip = offset_of(state, state.rip);
    for value in [rflags(state), state.segments[CS].selector, ip] {
        stack.push(state, memory, value & 0xffff, 2)?;
    }
    stack.commit(state);
    load_real(state, CS, entry >> 16);
    set_offset(state, entry & 0xffff);
    state.rflags &= !(IF | TF | AC | RF);
    Ok(())
}

fn enter_protected(
    state: &mut State,
    memory: &Memory,
    vector: u64,
    code: Option<u64>,
    event: Event,
) -> Raise<()> {
    let external = u64::from(event != Event::Software);
    let entry = (8 * vector) | 2 | external;
    if 8 * vector + 7 > state.idt_limit {
        return Err(general(entry));
    }
    let gate = read_at(state, memory, state.idt_base + 8 * vector, 8, false)?;
    let kind = gate >> 40 & 0xf;
    if !matches!(kind, TASK_GATE | 6 | 7 | 0xe | 0xf) {
        return Err(general(entry));
    }
    if event == Event::Software && gate >> 45 & 3 < cpl(state) {
        return Err(general(entry));
    }
    if gate >> 47 & 1 == 0 {
        return Err(not_present(entry));
    }
    let selector = gate >> 16 & 0xffff;
    if kind == TASK_GATE {
        task::switch(state, memory, selector, task::Cause::Interrupt, state.rip)?;
        if let Some(code) = code {
            let size = if state.tr.attributes & 8 != 0 { 4 } else { 2 };
            let mut stack = Stack::current(state);
            stack.push(state, memory, code, size)?;
            stack.commit(state);
        }
        return Ok(());
    }
    let size = if kind & 8 != 0 { 4 } else { 2 };
    let offset = match size {
        4 => gate & 0xffff | gate >> 32 & 0xffff_0000,
        _ => gate & 0xffff,
    };
    if selector & !3 == 0 {
        return Err(general(external));
    }
    let denied = |code: u64| general(code | external);
    let (mut cs, at) = segment::descriptor(state, memory, selector, denied)?;
    let level = cpl(state);
    if !cs.is_code() || cs.dpl() > level {
        return Err(general(cs.code() | external));
    }
    if !cs.is(segment::PRESENT) {
        return Err(not_present(cs.code() | external));
    }
    segment::access(state, memory, &mut cs, at)?;
    let virtual8086 = state.rflags & VM != 0;
    let inner = cs.bounded() && cs.dpl() < level;
    if virtual8086 && !(inner && cs.dpl() == 0) {
        return Err(general(cs.code() | external));
    }
    let privilege = if inner { cs.dpl() } else { level };
    let (mut stack, ss) = match inner {
        true => {
            let (selector, pointer) = task::inner_stack(state, memory, privilege)?;
            let ss = segment::stack(state, memory, selector, privilege, false, |code| {
                segment::invalid_tss(code | external)
            })?;
            let code = ss.code() | external;
            (Stack::new(ss, pointer, false, privilege == 3, code), ss)
        }
        false => (Stack::current(state), state.segments[SS]),
    };
    if virtual8086 {
        for register in [GS, FS, DS, ES] {
            stack.push(state, memory, state.segments[register].selector, size)?;
        }
    }
    if inner {
        stack.push(state, memory, state.segments[SS].selector, size)?;
        stack.push(state, memory, state.regs[4], size)?;
    }
    let ip = offset_of(state, state.rip);
    for value in [rflags(state), state.segments[CS].selector, ip]
        .into_iter()
        .chain(code)
    {
        stack.push(state, memory, value, size)?;
    }
    if virtual8086 {
        for register in [ES, DS, FS, GS] {
            let segment = &mut state.segments[register];
            (segment.selector, segment.attributes) = (0, 0);
            segment.refresh();
        }
    }
    if inner {
        state.segments[SS] = ss;
        state.regs[4] = 0;
    }
    stack.commit(state);
    state.rflags &= !(TF | NT | RF | VM);
    if kind & 1 == 0 {
        state.rflags &= !IF;
    }
    enter_code(state, cs, privilege, offset);
    Ok(())
}

fn enter_long(
    state: &mut State,
    memory: &Memory,
    vector: u64,
    code: Option<u64>,
    event: Event,
) -> Raise<()> {
    let external = u64::from(event != Event::Software);
    let entry = (8 * vector) | 2 | external;
    if 16 * vector + 15 > state.idt_limit {
        return Err(general(entry));
    }
    let gate = state.idt_base.wrapping_add(16 * vector);
    let (low, high) = (
        read_at(state, memory, gate, 8, false)?,
        read_at(state, memory, gate.wrapping_add(8), 8, false)?,
    );
    let kind = low >> 40 & 0xf;
    if kind != INTERRUPT_GATE && kind != 0xf {
        return Err(general(entry));
    }
    if event == Event::Software && low >> 45 & 3 < cpl(state) {
        return Err(general(entry));
    }
    if low >> 47 & 1 == 0 {
        return Err(not_present(entry));
    }
    let target = (low & 0xffff) | (low >> 32 & 0xffff_0000) | (high & 0xffff_ffff) << 32;
    let cs = segment::code(state, memory, low >> 16 & 0xffff)?;
    let level = cpl(state);
    let privilege = if cs.bounded() { cs.dpl() } else { level };
    if privilege > level || !cs.is(LONG) {
        return Err(general(cs.code() | external));
    }
    let frame = [
        state.segments[SS].selector,
        state.regs[4],
        rflags(state),
        state.segments[CS].selector,
        offset_of(state, state.rip),
    ];
    let mut rsp = state.regs[4];
    let mut ss = state.segments[SS];
    if privilege < level {
        rsp = read_at(state, memory, state.tr.base + 4 + 8 * privilege, 8, false)?;
        ss = Segment {
            selector: privilege,
            ..Segment::default()
        };
        ss.refresh();
    }
    let ist = low >> 32 & 7;
    if ist != 0 {
        rsp = read_at(
            state,
            memory,
            state.tr.base + 0x24 + 8 * (ist - 1),
            8,
            false,
        )?;
    }
    rsp &= !0xf;
    let mut stack = Stack::new(ss, rsp, true, privilege == 3, 0);
    for value in frame.into_iter().chain(code) {
        stack.push(state, memory, value, 8)?;
    }
    state.regs[4] = stack.pointer;
    state.segments[SS] = ss;
    state.rflags &= !(TF | NT | RF);
    if kind == INTERRUPT_GATE {
        state.rflags &= !IF;
    }
    state.segments[CS] = cs;
    enter_code(state, cs, privilege, target);
    Ok(())
}

pub(crate) fn software(
    state: &mut State,
    memory: &Memory,
    vector: u64,
    next: u64,
    trapped: bool,
) -> Raise<()> {
    if state.rflags & VM != 0 && state.rflags & IOPL != IOPL && !trapped {
        return Err(general(0));
    }
    let at = state.rip;
    state.rip = next;
    let event = if trapped {
        Event::Exception
    } else {
        Event::Software
    };
    raise_from(state, memory, (vector, None), event, Some(at)).map_err(Raised::Error)
}

pub(crate) fn iret(state: &mut State, memory: &Memory, size: u64, next: u64) -> Raise<bool> {
    state.nmi_blocked = 0;
    if state.cr0 & CR0_PE == 0 {
        iret_real(state, memory, size)?;
        return Ok(false);
    }
    if state.rflags & VM != 0 {
        if state.rflags & IOPL != IOPL {
            return Err(general(0));
        }
        iret_real(state, memory, size)?;
        return Ok(false);
    }
    if state.rflags & NT != 0 {
        if state.efer & EFER_LMA != 0 {
            return Err(general(0));
        }
        return task::back(state, memory, next).map(|()| true);
    }
    iret_protected(state, memory, size)?;
    Ok(false)
}

fn iret_real(state: &mut State, memory: &Memory, size: u64) -> Raise<()> {
    let mut stack = Stack::current(state);
    let ip = stack.pop(state, memory, size)?;
    let selector = stack.pop(state, memory, size)? & 0xffff;
    let flags = stack.pop(state, memory, size)?;
    let mut writable = writable(state) | RF;
    if state.rflags & VM != 0 {
        writable &= !IOPL;
    }
    if size == 2 {
        writable &= 0xffff;
    }
    stack.commit(state);
    set_rflags(state, rflags(state) & !writable | flags & writable);
    load_real(state, CS, selector);
    set_offset(state, ip);
    Ok(())
}

fn iret_protected(state: &mut State, memory: &Memory, size: u64) -> Raise<()> {
    let wide = long(state);
    let mut stack = Stack::current(state);
    let ip = stack.pop(state, memory, size)?;
    let selector = stack.pop(state, memory, size)? & 0xffff;
    let flags = stack.pop(state, memory, size)?;
    let level = cpl(state);
    if size == 4 && flags & VM != 0 && level == 0 && state.efer & EFER_LMA == 0 {
        return iret_virtual(state, memory, stack, ip, selector, flags);
    }
    let cs = segment::code(state, memory, selector)?;
    let rpl = returns(&cs, level)?;
    let to_long = state.efer & EFER_LMA != 0 && cs.is(LONG);
    if to_long && (ip as i64) << 16 >> 16 != ip as i64 {
        return Err(general(0));
    }
    if !to_long && ip > cs.limit {
        return Err(general(0));
    }
    let outer = rpl > level;
    let mut ss = state.segments[SS];
    let mut pointer = None;
    if outer || wide {
        let rsp = stack.pop(state, memory, size)?;
        let selector = stack.pop(state, memory, size)? & 0xffff;
        pointer = Some(rsp);
        ss = segment::stack(state, memory, selector, rpl, to_long, general)?;
    }
    let mut writable = writable(state) | RF;
    if size == 2 {
        writable &= 0xffff;
    }
    set_rflags(state, rflags(state) & !writable | flags & writable);
    match pointer {
        Some(rsp) => {
            state.segments[SS] = ss;
            Stack::new(ss, rsp, to_long, rpl == 3, 0).commit(state);
        }
        None => stack.commit(state),
    }
    state.segments[CS] = cs;
    enter_code(state, cs, rpl, ip);
    if outer {
        drop_outer(state, rpl);
    }
    Ok(())
}

fn iret_virtual(
    state: &mut State,
    memory: &Memory,
    mut stack: Stack,
    ip: u64,
    selector: u64,
    flags: u64,
) -> Raise<()> {
    let esp = stack.pop(state, memory, 4)?;
    let mut selectors = [0; 5];
    for value in &mut selectors {
        *value = stack.pop(state, memory, 4)? & 0xffff;
    }
    let [ss, es, ds, fs, gs] = selectors;
    let writable = writable(state) | RF | VM;
    set_rflags(state, rflags(state) & !writable | flags & writable);
    for (register, selector) in [
        (SS, ss),
        (ES, es),
        (DS, ds),
        (FS, fs),
        (GS, gs),
        (CS, selector),
    ] {
        load_real(state, register, selector);
    }
    state.regs[4] = esp & 0xffff_ffff;
    state.cpl = 3;
    state.segments[CS].selector = selector;
    set_offset(state, ip & 0xffff);
    Ok(())
}

pub(crate) fn nmi(state: &mut State, memory: &Memory) -> Result<(), Error> {
    state.nmi_blocked = 1;
    raise(state, memory, NMI, None, Event::External)
}
