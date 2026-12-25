//! The control registers with the checks that guard paging and long mode,
//! the descriptor-table registers, and the instructions that inspect
//! descriptors at the CPL: LAR, LSL, VERR and VERW.
use crate::{
    CR0_TS, CR4_OSXSAVE, State, ZF, arithmetic,
    msr::{EFER_LMA, EFER_LME},
    paging::{CR4_PAE, CR4_PGE, CR4_PSE},
    segment::{self, CS, LONG, cpl, long},
    system::{CR0_NE, CR0_PE, CR0_PG, CR0_WP, Raise, general, read, set_arithmetic, write},
    task::{BUSY16, BUSY32, LDT, TSS16, TSS32},
};
use thufur_translator::Memory;

/// CR0's monitor, emulation, extension type, alignment mask, write-through
/// and cache disable bits.
const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
pub(crate) const CR0_ET: u64 = 1 << 4;
const CR0_AM: u64 = 1 << 18;
pub(crate) const CR0_NW: u64 = 1 << 29;
pub(crate) const CR0_CD: u64 = 1 << 30;
const CR0_BITS: u64 = CR0_PE
    | CR0_MP
    | CR0_EM
    | CR0_TS
    | CR0_ET
    | CR0_NE
    | CR0_WP
    | CR0_AM
    | CR0_NW
    | CR0_CD
    | CR0_PG;
/// CR4's TSD, DE, PSE, PAE, MCE, PGE, PCE, OSFXSR and OSXMMEXCPT.
const CR4_BITS: u64 = 0x7fc;

/// The CR4 bits the state's processor has.
fn cr4_bits(state: &State) -> u64 {
    match state.extended.v3 {
        true => CR4_BITS | CR4_OSXSAVE,
        false => CR4_BITS,
    }
}

/// MOV to CR0 or CR4; returns whether address translation changed.
pub(crate) fn write_control(state: &mut State, register: u64, value: u64) -> Raise<bool> {
    match register {
        0 => write_cr0(state, value),
        _ => {
            if value & !cr4_bits(state) != 0 {
                return Err(general(0));
            }
            if state.efer & EFER_LMA != 0 && value & CR4_PAE == 0 {
                return Err(general(0));
            }
            let changed = (state.cr4 ^ value) & (CR4_PSE | CR4_PAE | CR4_PGE) != 0;
            state.cr4 = value;
            Ok(changed)
        }
    }
}

/// CR0: paging needs protection, and setting it under EFER.LME activates
/// long mode, which needs PAE and a CS that is not a 64-bit one.
pub(crate) fn write_cr0(state: &mut State, value: u64) -> Raise<bool> {
    if value & !CR0_BITS != 0
        || (value & CR0_PG != 0 && value & CR0_PE == 0)
        || (value & CR0_NW != 0 && value & CR0_CD == 0)
    {
        return Err(general(0));
    }
    let paging = state.cr0 & CR0_PG != 0;
    let enabling = value & CR0_PG != 0;
    if !paging && enabling && state.efer & EFER_LME != 0 {
        if state.cr4 & CR4_PAE == 0 || state.segments[CS].is(LONG) {
            return Err(general(0));
        }
        state.efer |= EFER_LMA;
    }
    if paging && !enabling && state.efer & EFER_LMA != 0 {
        if long(state) {
            return Err(general(0));
        }
        state.efer &= !EFER_LMA;
    }
    // Windows writes CR0 for TS at its context switches.
    let changed = (state.cr0 ^ value) & (CR0_PG | CR0_WP | CR0_PE) != 0;
    state.cr0 = value | CR0_ET;
    if value & CR0_PE == 0 {
        state.cpl = 0;
        state
            .segments
            .0
            .iter_mut()
            .for_each(|segment| segment.open());
    }
    Ok(changed)
}

/// LMSW: CR0's low four bits, which cannot clear PE.
pub(crate) fn load_status(state: &mut State, value: u64) -> Raise<bool> {
    let bits = CR0_PE | CR0_MP | CR0_EM | CR0_TS;
    let kept = state.cr0 & !(bits & !CR0_PE);
    write_cr0(state, kept | value & bits)
}

/// LGDT or LIDT from the operand at `address`: a limit and a base of 24, 32
/// or 64 bits by the operand size.
pub(crate) fn load_table(
    state: &mut State,
    memory: &Memory,
    address: u64,
    size: u64,
    interrupts: bool,
) -> Raise<()> {
    let limit = read(state, memory, address, 2)?;
    let wide = if size == 8 { 8 } else { 4 };
    let mut base = read(state, memory, address.wrapping_add(2), wide)?;
    if size == 2 {
        base &= 0xff_ffff;
    }
    match interrupts {
        false => (state.gdt_base, state.gdt_limit) = (base, limit),
        true => (state.idt_base, state.idt_limit) = (base, limit),
    }
    Ok(())
}

pub(crate) fn store_table(
    state: &State,
    memory: &Memory,
    address: u64,
    size: u64,
    interrupts: bool,
) -> Raise<()> {
    let (base, limit) = match interrupts {
        false => (state.gdt_base, state.gdt_limit),
        true => (state.idt_base, state.idt_limit),
    };
    write(state, memory, address, limit, 2)?;
    let wide = if size == 8 { 8 } else { 4 };
    write(state, memory, address.wrapping_add(2), base, wide)
}

/// The descriptor of `selector` if the CPL may inspect it with a segment of
/// the types `system`, with ZF as the answer; `None` clears ZF.
fn inspected(
    state: &mut State,
    memory: &Memory,
    selector: u64,
    system: &[u64],
) -> Raise<Option<segment::Segment>> {
    let mut found = None;
    // A selector beyond its table is not found, but a fault reading the
    // table, such as on an LDT page the guest maps on demand, is raised.
    let limit = match selector & 4 {
        0 => Some(state.gdt_limit),
        _ if state.ldtr.selector & !3 == 0 => None,
        _ => Some(state.ldtr.limit),
    };
    if selector & !3 != 0 && limit.is_some_and(|limit| (selector & !7) + 7 <= limit) {
        let beyond = |_| segment::not_present(0);
        let (segment, _) = segment::descriptor(state, memory, selector, beyond)?;
        let level = cpl(state).max(selector & 3);
        let allowed = match segment.system() {
            Some(kind) => system.contains(&kind) && segment.dpl() >= level,
            None => !segment.bounded() || segment.dpl() >= level,
        };
        found = allowed.then_some(segment);
    }
    set_zero(state, found.is_some());
    Ok(found)
}

fn set_zero(state: &mut State, zero: bool) {
    let flags = arithmetic(state) & !ZF;
    set_arithmetic(state, if zero { flags | ZF } else { flags });
}

/// LAR's or LSL's value of `selector`, for the register that takes it.
pub(crate) fn inspect(
    state: &mut State,
    memory: &Memory,
    selector: u64,
    limit: bool,
) -> Raise<Option<u64>> {
    let mut types = vec![TSS16, LDT, BUSY16, TSS32, BUSY32];
    if !limit {
        types.extend([4, 5, 0xc]);
    }
    let found = inspected(state, memory, selector, &types)?;
    Ok(found.map(|segment| match limit {
        true => segment.limit,
        false => (segment.attributes & 0xf0ff) << 8,
    }))
}

pub(crate) fn verify(state: &mut State, memory: &Memory, selector: u64, write: bool) -> Raise<()> {
    let found = inspected(state, memory, selector, &[])?;
    let usable = found.is_some_and(|segment| {
        let writable = !segment.is_code() && segment.attributes & 2 != 0;
        let readable = !segment.is_code() || segment.attributes & 2 != 0;
        segment.system().is_none() && if write { writable } else { readable }
    });
    set_zero(state, usable);
    Ok(())
}
