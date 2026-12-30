//! Real mode preserves hidden segment limits set in protected mode (unreal mode).
use crate::{
    State,
    system::{CR0_PE, Raise, Raised, VM, fault, general, read_at, write_at},
};
use serde::{Deserialize, Serialize};
use std::ops::{Index, IndexMut};
use thufur_translator::Memory;

pub const ES: usize = 0;
pub const CS: usize = 1;
pub const SS: usize = 2;
pub const DS: usize = 3;
pub const FS: usize = 4;
pub const GS: usize = 5;

pub const INVALID_TSS: u64 = 10;
pub const NOT_PRESENT: u64 = 11;
pub const STACK_FAULT: u64 = 12;

pub(crate) const ACCESSED: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const CONFORMING: u64 = 1 << 2;
const CODE: u64 = 1 << 3;
pub(crate) const SEGMENT: u64 = 1 << 4;
pub(crate) const PRESENT: u64 = 1 << 7;
pub(crate) const LONG: u64 = 1 << 13;
pub(crate) const BIG: u64 = 1 << 14;
const GRANULAR: u64 = 1 << 15;

/// The offset no access reaches: a signed comparison finds any above it.
const NOTHING: u64 = u64::MAX;

const FLAT_CODE: u64 = 0x00af_9b00_0000_ffff;
const FLAT_DATA: u64 = 0x00cf_9300_0000_ffff;
const FLAT_CODE32: u64 = 0x00cf_9b00_0000_ffff;

const REAL_DATA: u64 = 0x93;
const REAL_CODE: u64 = 0x9b;
const VIRTUAL: u64 = 0xf3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Segment {
    pub selector: u64,
    pub base: u64,
    pub limit: u64,
    pub attributes: u64,
    pub low: u64,
    pub read: u64,
    pub write: u64,
}

pub(crate) const BASE: usize = 1;
pub(crate) const LOW: usize = 4;
pub(crate) const READ: usize = 5;
pub(crate) const WRITE: usize = 6;

impl Segment {
    pub fn new(selector: u64, descriptor: u64) -> Self {
        let limit = (descriptor & 0xffff) | (descriptor >> 32 & 0xf_0000);
        let attributes = descriptor >> 40 & 0xf0ff;
        let mut segment = Self {
            selector,
            base: (descriptor >> 16 & 0xff_ffff) | (descriptor >> 32 & 0xff00_0000),
            limit: match attributes & GRANULAR {
                0 => limit,
                _ => limit << 12 | 0xfff,
            },
            attributes,
            ..Self::default()
        };
        segment.refresh();
        segment
    }

    fn reset(selector: u64, base: u64, attributes: u64) -> Self {
        let mut segment = Self {
            selector,
            base,
            limit: 0xffff,
            attributes,
            ..Self::default()
        };
        segment.refresh();
        segment.open();
        segment
    }

    pub(crate) fn open(&mut self) {
        (self.read, self.write) = (self.limit, self.limit);
    }

    pub(crate) fn refresh(&mut self) {
        let usable = self.is(PRESENT | SEGMENT);
        let (low, high) = if !self.is(CODE) && self.is(CONFORMING) {
            let top = if self.is(BIG) { 0xffff_ffff } else { 0xffff };
            (self.limit.wrapping_add(1), top)
        } else {
            (0, self.limit)
        };
        self.low = low;
        (self.read, self.write) = match (usable, self.is(CODE), self.is(WRITABLE)) {
            (false, ..) => (NOTHING, NOTHING),
            (true, true, true) => (high, NOTHING),
            (true, true, false) => (NOTHING, NOTHING),
            (true, false, true) => (high, high),
            (true, false, false) => (high, NOTHING),
        };
    }

    pub fn dpl(&self) -> u64 {
        self.attributes >> 5 & 3
    }

    pub(crate) fn is(&self, bits: u64) -> bool {
        self.attributes & bits == bits
    }

    pub(crate) fn big(&self) -> bool {
        self.is(BIG)
    }

    pub(crate) fn bounded(&self) -> bool {
        !self.is(CODE) || !self.is(CONFORMING)
    }

    pub(crate) fn is_code(&self) -> bool {
        self.is(SEGMENT | CODE)
    }

    pub(crate) fn system(&self) -> Option<u64> {
        (!self.is(SEGMENT)).then_some(self.attributes & 0xf)
    }

    pub(crate) fn code(&self) -> u64 {
        self.selector & !3
    }

    pub(crate) fn flat(&self) -> bool {
        self.base == 0 && self.low == 0 && self.read == 0xffff_ffff && self.write == self.read
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Segments(pub [Segment; 6]);

impl Default for Segments {
    fn default() -> Self {
        let mut segments = [Segment::reset(0, 0, REAL_DATA); 6];
        segments[CS] = Segment::reset(0xf000, 0xffff_0000, REAL_CODE);
        Self(segments)
    }
}

impl Index<usize> for Segments {
    type Output = Segment;
    fn index(&self, index: usize) -> &Segment {
        &self.0[index]
    }
}

impl IndexMut<usize> for Segments {
    fn index_mut(&mut self, index: usize) -> &mut Segment {
        &mut self.0[index]
    }
}

pub(crate) fn long_segments() -> Segments {
    let mut segments = [Segment::default(); 6];
    for segment in &mut segments {
        segment.refresh();
    }
    segments[CS] = Segment::new(8, FLAT_CODE);
    Segments(segments)
}

pub(crate) fn flat(selector: u64, code: bool, dpl: u64) -> Segment {
    let descriptor = if code { FLAT_CODE } else { FLAT_DATA };
    Segment::new(selector, descriptor | dpl << 45)
}

pub(crate) fn flat32(selector: u64, dpl: u64) -> Segment {
    Segment::new(selector, FLAT_CODE32 | dpl << 45)
}

pub fn cpl(state: &State) -> u64 {
    state.cpl
}

pub(crate) fn protected(state: &State) -> bool {
    state.cr0 & CR0_PE != 0 && state.rflags & VM == 0
}

pub(crate) fn long(state: &State) -> bool {
    state.efer & crate::msr::EFER_LMA != 0 && state.segments[CS].is(LONG)
}

pub(crate) fn not_present(code: u64) -> Raised {
    Raised::Fault(fault(NOT_PRESENT, code), 0)
}

pub(crate) fn stack_fault(code: u64) -> Raised {
    Raised::Fault(fault(STACK_FAULT, code), 0)
}

pub(crate) fn invalid_tss(code: u64) -> Raised {
    Raised::Fault(fault(INVALID_TSS, code), 0)
}

pub(crate) fn linear(
    state: &State,
    register: usize,
    offset: u64,
    size: u64,
    write: bool,
) -> Raise<u64> {
    let segment = &state.segments[register];
    if long(state) {
        return Ok(match register {
            FS | GS => segment.base.wrapping_add(offset),
            _ => offset,
        });
    }
    let end = if write { segment.write } else { segment.read };
    let last = offset.wrapping_add(size - 1);
    if offset < segment.low || last as i64 > end as i64 {
        return Err(match register {
            SS => stack_fault(0),
            _ => general(0),
        });
    }
    Ok(segment.base.wrapping_add(offset) & 0xffff_ffff)
}

pub(crate) fn descriptor(
    state: &State,
    memory: &Memory,
    selector: u64,
    beyond: impl Fn(u64) -> Raised,
) -> Raise<(Segment, u64)> {
    let (base, limit) = match selector & 4 {
        0 => (state.gdt_base, state.gdt_limit),
        _ if state.ldtr.selector & !3 == 0 => return Err(beyond(selector & !3)),
        _ => (state.ldtr.base, state.ldtr.limit),
    };
    let index = selector & !7;
    if index + 7 > limit {
        return Err(beyond(selector & !3));
    }
    let at = base.wrapping_add(index);
    let descriptor = read_at(state, memory, at, 8, false)?;
    Ok((Segment::new(selector, descriptor), at))
}

pub(crate) fn access(state: &State, memory: &Memory, segment: &mut Segment, at: u64) -> Raise<()> {
    if !segment.is(ACCESSED) {
        segment.attributes |= ACCESSED;
        write_at(state, memory, at + 5, segment.attributes & 0xff, 1, false)?;
    }
    Ok(())
}

pub(crate) fn load(
    state: &mut State,
    memory: &Memory,
    register: usize,
    selector: u64,
) -> Raise<()> {
    if !protected(state) {
        load_real(state, register, selector);
        return Ok(());
    }
    let (cpl, rpl) = (cpl(state), selector & 3);
    if selector & !3 == 0 {
        if register == SS && (!long(state) || cpl == 3 || rpl != cpl) {
            return Err(general(0));
        }
        let segment = &mut state.segments[register];
        (segment.selector, segment.attributes) = (selector, 0);
        segment.refresh();
        return Ok(());
    }
    let (segment, at) = descriptor(state, memory, selector, general)?;
    state.segments[register] = checked(state, memory, register, segment, at, cpl, Fault::Load)?;
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Fault {
    Load,
    Task,
}

pub(crate) fn checked(
    state: &State,
    memory: &Memory,
    register: usize,
    mut segment: Segment,
    at: u64,
    cpl: u64,
    fault: Fault,
) -> Raise<Segment> {
    let denied = match fault {
        Fault::Load => general(segment.code()),
        Fault::Task => invalid_tss(segment.code()),
    };
    let rpl = segment.selector & 3;
    let present = segment.is(PRESENT);
    if register == SS {
        let writable = segment.is(SEGMENT | WRITABLE) && !segment.is(CODE);
        if rpl != cpl || segment.dpl() != cpl || !writable {
            return Err(denied);
        }
        if !present {
            return Err(stack_fault(segment.code()));
        }
    } else {
        let readable = segment.is(SEGMENT) && (!segment.is(CODE) || segment.is(WRITABLE));
        if !readable || (segment.bounded() && segment.dpl() < cpl.max(rpl)) {
            return Err(denied);
        }
        if !present {
            return Err(not_present(segment.code()));
        }
    }
    access(state, memory, &mut segment, at)?;
    Ok(segment)
}

pub(crate) fn load_real(state: &mut State, register: usize, selector: u64) {
    let virtual8086 = state.rflags & VM != 0;
    let segment = &mut state.segments[register];
    (segment.selector, segment.base) = (selector, selector << 4);
    if virtual8086 {
        (segment.limit, segment.attributes) = (0xffff, VIRTUAL);
    }
    if segment.attributes & PRESENT == 0 {
        segment.attributes = if register == CS { REAL_CODE } else { REAL_DATA };
    }
    segment.refresh();
    segment.open();
}

pub(crate) fn code(state: &State, memory: &Memory, selector: u64) -> Raise<Segment> {
    if selector & !3 == 0 {
        return Err(general(0));
    }
    let (mut segment, at) = descriptor(state, memory, selector, general)?;
    if !segment.is_code() {
        return Err(general(segment.code()));
    }
    if !segment.is(PRESENT) {
        return Err(not_present(segment.code()));
    }
    access(state, memory, &mut segment, at)?;
    Ok(segment)
}

pub(crate) fn stack(
    state: &State,
    memory: &Memory,
    selector: u64,
    rpl: u64,
    long: bool,
    denied: impl Fn(u64) -> Raised,
) -> Raise<Segment> {
    if selector & !3 == 0 {
        if rpl == 3 || !long {
            return Err(denied(0));
        }
        let mut segment = Segment {
            selector,
            ..Segment::default()
        };
        segment.refresh();
        return Ok(segment);
    }
    let (mut segment, at) = descriptor(state, memory, selector, &denied)?;
    let writable = segment.is(SEGMENT | WRITABLE) && !segment.is(CODE);
    if selector & 3 != rpl || segment.dpl() != rpl || !writable {
        return Err(denied(segment.code()));
    }
    if !segment.is(PRESENT) {
        return Err(stack_fault(segment.code()));
    }
    access(state, memory, &mut segment, at)?;
    Ok(segment)
}

pub(crate) fn returns(segment: &Segment, cpl: u64) -> Raise<u64> {
    let rpl = segment.selector & 3;
    let dpl = segment.dpl();
    let enters = match segment.bounded() {
        true => dpl == rpl,
        false => dpl <= rpl,
    };
    if rpl < cpl || !enters {
        return Err(general(segment.code()));
    }
    Ok(rpl)
}

pub(crate) fn drop_outer(state: &mut State, rpl: u64) {
    for register in [ES, DS, FS, GS] {
        let segment = &mut state.segments[register];
        if segment.attributes != 0 && segment.bounded() && segment.dpl() < rpl {
            (segment.selector, segment.attributes) = (0, 0);
            segment.refresh();
        }
    }
}

pub(crate) fn enter_code(state: &mut State, mut segment: Segment, cpl: u64, offset: u64) {
    segment.selector = segment.selector & !3 | cpl;
    state.segments[CS] = segment;
    state.cpl = cpl;
    set_offset(state, offset);
}

pub(crate) fn set_offset(state: &mut State, offset: u64) {
    state.rip = match long(state) {
        true => offset,
        false => state.segments[CS].base.wrapping_add(offset) & 0xffff_ffff,
    };
}

pub(crate) fn offset_of(state: &State, rip: u64) -> u64 {
    match long(state) {
        true => rip,
        false => rip.wrapping_sub(state.segments[CS].base) & 0xffff_ffff,
    }
}

pub(crate) struct Stack {
    pub segment: Segment,
    pub pointer: u64,
    mask: u64,
    long: bool,
    user: bool,
    code: u64,
}

impl Stack {
    pub(crate) fn current(state: &State) -> Self {
        Self::new(
            state.segments[SS],
            state.regs[4],
            long(state),
            cpl(state) == 3,
            0,
        )
    }

    pub(crate) fn new(segment: Segment, pointer: u64, long: bool, user: bool, code: u64) -> Self {
        let mask = match (long, segment.big()) {
            (true, _) => u64::MAX,
            (false, true) => 0xffff_ffff,
            (false, false) => 0xffff,
        };
        Self {
            segment,
            pointer,
            mask,
            long,
            user,
            code,
        }
    }

    fn address(&self, offset: u64, size: u64, write: bool) -> Raise<u64> {
        if self.long {
            return Ok(offset);
        }
        let end = if write {
            self.segment.write
        } else {
            self.segment.read
        };
        let last = offset.wrapping_add(size - 1);
        if offset < self.segment.low || last as i64 > end as i64 {
            return Err(stack_fault(self.code));
        }
        Ok(self.segment.base.wrapping_add(offset) & 0xffff_ffff)
    }

    pub(crate) fn push(
        &mut self,
        state: &State,
        memory: &Memory,
        value: u64,
        size: u64,
    ) -> Raise<()> {
        let top = self.pointer.wrapping_sub(size) & self.mask;
        let at = self.address(top, size, true)?;
        write_at(state, memory, at, value, size as usize, self.user)?;
        self.pointer = top;
        Ok(())
    }

    pub(crate) fn pop(&mut self, state: &State, memory: &Memory, size: u64) -> Raise<u64> {
        let at = self.address(self.pointer & self.mask, size, false)?;
        let value = read_at(state, memory, at, size as usize, self.user)?;
        self.pointer = self.pointer.wrapping_add(size) & self.mask;
        Ok(value)
    }

    pub(crate) fn skip(&mut self, bytes: u64) {
        self.pointer = self.pointer.wrapping_add(bytes) & self.mask;
    }

    /// 32-bit ESP writes zero the upper 32 bits of RSP so WOW64 transitions
    /// into 64-bit mode see RSP == ESP.
    pub(crate) fn commit(&self, state: &mut State) {
        let kept = match self.mask {
            0xffff => state.regs[4] & !0xffff,
            _ => 0,
        };
        state.regs[4] = kept | self.pointer & self.mask;
    }
}
