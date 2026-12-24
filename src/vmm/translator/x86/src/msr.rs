//! Model-specific registers and the fast system calls they configure:
//! EFER with long mode's enable, SYSCALL's and SYSENTER's targets, FS's,
//! GS's and the kernel's GS bases, the TSC and its deadline, IA32_APIC_BASE,
//! the memory-type registers, which the translator keeps but ignores, and
//! the signature and miscellaneous enables firmware reads, at CPL 0;
//! SYSCALL and SYSRET between 64-bit or compatibility code at CPL 0 and 3
//! and SYSENTER and SYSEXIT in protected mode, through the flat segments
//! their MSRs select. Any other MSR raises #GP.
use crate::{
    State,
    apic::{self, APIC_BASE},
    rflags,
    segment::{FS, GS, SS, cpl, enter_code, flat, flat32, long, offset_of},
    system::{CR0_PE, IF, RF, Raise, VM, general, invalid, set_rflags},
};
use serde::{Deserialize, Serialize};

pub const TIME_STAMP_COUNTER: u64 = 0x10;
pub const PLATFORM_ID: u64 = 0x17;
const FEATURE_CONTROL: u64 = 0x3a;
const SIGNATURE_ID: u64 = 0x8b;
const MTRR_CAPABILITIES: u64 = 0xfe;
const ARCH_CAPABILITIES: u64 = 0x10a;
/// No rogue data cache loads, speculative store bypass, microarchitectural
/// data sampling, page-size change machine checks, TSX aborts, stale MMIO
/// data, branch history injection, gather data sampling or register file
/// sampling: the translator runs one instruction after another.
const UNAFFECTED: u64 = 1
    | 1 << 4
    | 1 << 5
    | 1 << 6
    | 1 << 8
    | 1 << 13
    | 1 << 14
    | 1 << 15
    | 1 << 20
    | 1 << 26
    | 1 << 27;
pub const SYSENTER_CS: u64 = 0x174;
pub const SYSENTER_EIP: u64 = 0x176;
const UPDATE_TRIGGER: u64 = 0x79;
const MISC_ENABLE: u64 = 0x1a0;
/// Machine check capabilities, with no banks, and status.
const MCG_CAP: u64 = 0x179;
const MCG_STATUS: u64 = 0x17a;
const MTRR_VARIABLE: u64 = 0x200;
const MTRR_FIXED64K: u64 = 0x250;
const MTRR_FIXED16K: u64 = 0x258;
const MTRR_FIXED4K: u64 = 0x268;
const PAT: u64 = 0x277;
const MTRR_DEFAULT: u64 = 0x2ff;
pub const TSC_DEADLINE: u64 = 0x6e0;
pub const EFER: u64 = 0xc000_0080;
pub const STAR: u64 = 0xc000_0081;
pub const LSTAR: u64 = 0xc000_0082;
pub const CSTAR: u64 = 0xc000_0083;
pub const SFMASK: u64 = 0xc000_0084;
pub const FS_BASE: u64 = 0xc000_0100;
pub const GS_BASE: u64 = 0xc000_0101;
pub const KERNEL_GS_BASE: u64 = 0xc000_0102;

/// EFER's SYSCALL enable, long mode enable and active, and no-execute
/// enable.
pub const EFER_SCE: u64 = 1;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_NXE: u64 = 1 << 11;

/// The RFLAGS bits SYSRET restores from R11.
const RESTORED: u64 = 0x3c_7fd7;
/// Eight variable ranges, fixed ranges and write combining.
const MTRRS: u64 = 8 | 1 << 8 | 1 << 10;
const PAT_RESET: u64 = 0x0007_0406_0007_0406;
const MISC_RESET: u64 = 1;

/// The registers firmware and kernels write back as they found them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Stored {
    pub sysenter: [u64; 3],
    pub pat: u64,
    pub misc: u64,
    pub mtrr_default: u64,
    pub mtrr_fixed: [u64; 11],
    pub mtrr_variable: [u64; 16],
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            sysenter: [0; 3],
            pat: PAT_RESET,
            misc: MISC_RESET,
            mtrr_default: 0,
            mtrr_fixed: [0; 11],
            mtrr_variable: [0; 16],
        }
    }
}

pub(crate) fn canonical(address: u64) -> bool {
    (address as i64) << 16 >> 16 == address as i64
}

fn stored(state: &mut State, index: u64) -> Option<&mut u64> {
    let msrs = &mut state.msrs;
    Some(match index {
        SYSENTER_CS..=SYSENTER_EIP => &mut msrs.sysenter[(index - SYSENTER_CS) as usize],
        PAT => &mut msrs.pat,
        MISC_ENABLE => &mut msrs.misc,
        MTRR_DEFAULT => &mut msrs.mtrr_default,
        MTRR_FIXED64K => &mut msrs.mtrr_fixed[0],
        MTRR_FIXED16K | 0x259 => &mut msrs.mtrr_fixed[(index - MTRR_FIXED16K + 1) as usize],
        MTRR_FIXED4K..=0x26f => &mut msrs.mtrr_fixed[(index - MTRR_FIXED4K + 3) as usize],
        MTRR_VARIABLE..=0x20f => &mut msrs.mtrr_variable[(index - MTRR_VARIABLE) as usize],
        _ => return None,
    })
}

/// RDMSR: the MSR ECX names into EDX:EAX.
pub(crate) fn read(state: &mut State) -> Raise<()> {
    let index = state.regs[1] & 0xffff_ffff;
    let value = match index {
        TIME_STAMP_COUNTER => crate::tsc(state),
        PLATFORM_ID | SIGNATURE_ID | MCG_CAP | MCG_STATUS => 0,
        // Windows probes this before installing its exception handlers.
        // The translator has no VMX or SMX, and the register is locked.
        FEATURE_CONTROL => 1,
        MTRR_CAPABILITIES => MTRRS,
        ARCH_CAPABILITIES => UNAFFECTED,
        APIC_BASE => state.apic.base,
        TSC_DEADLINE => state.apic.deadline,
        EFER => state.efer,
        STAR => state.star,
        LSTAR => state.lstar,
        CSTAR => state.cstar,
        SFMASK => state.sfmask,
        FS_BASE => state.segments[FS].base,
        GS_BASE => state.segments[GS].base,
        KERNEL_GS_BASE => state.kernel_gs_base,
        _ => *stored(state, index).ok_or_else(|| general(0))?,
    };
    (state.regs[0], state.regs[2]) = (value & 0xffff_ffff, value >> 32);
    Ok(())
}

/// WRMSR: EDX:EAX into the MSR ECX names; returns whether address
/// translation changed. Long mode's enable changes only while paging is
/// off, and EFER.LMA follows CR0.
pub(crate) fn write(state: &mut State, signals: &thufur_translator::Signals) -> Raise<bool> {
    let value = state.regs[2] << 32 | state.regs[0] & 0xffff_ffff;
    let address = |value: u64| canonical(value).then_some(value).ok_or_else(|| general(0));
    let index = state.regs[1] & 0xffff_ffff;
    match index {
        EFER => {
            if value & !(EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE) != 0 {
                return Err(general(0));
            }
            let paging = state.cr0 & crate::system::CR0_PG != 0;
            if paging && (state.efer ^ value) & EFER_LME != 0 {
                return Err(general(0));
            }
            let changed = (state.efer ^ value) & EFER_NXE != 0;
            state.efer = value & !EFER_LMA | state.efer & EFER_LMA;
            return Ok(changed);
        }
        TIME_STAMP_COUNTER => {
            state.tsc_offset = 0;
            state.tsc_offset = value.wrapping_sub(crate::tsc(state));
        }
        // A microcode update has nothing to change.
        PLATFORM_ID | SIGNATURE_ID | UPDATE_TRIGGER | MCG_STATUS => {}
        APIC_BASE if !apic::set_base(state, value) => return Err(general(0)),
        APIC_BASE => return Ok(true),
        TSC_DEADLINE => apic::set_deadline(state, signals, value),
        STAR => state.star = value,
        LSTAR => state.lstar = address(value)?,
        CSTAR => state.cstar = address(value)?,
        SFMASK => state.sfmask = value & 0xffff_ffff,
        FS_BASE => state.segments[FS].base = address(value)?,
        GS_BASE => state.segments[GS].base = address(value)?,
        KERNEL_GS_BASE => state.kernel_gs_base = address(value)?,
        _ => *stored(state, index).ok_or_else(|| general(0))? = value,
    }
    Ok(false)
}

/// SYSCALL from 64-bit or compatibility code: RCX and R11 keep `next` and
/// RFLAGS, SFMASK's flags clear, and CS and SS become STAR's flat segments
/// at CPL 0 before LSTAR or CSTAR.
pub(crate) fn syscall(state: &mut State, next: u64) -> Raise<()> {
    if state.efer & EFER_SCE == 0 || state.efer & EFER_LMA == 0 {
        return Err(invalid());
    }
    let target = if long(state) {
        state.lstar
    } else {
        state.cstar
    };
    let flags = rflags(state) & !RF;
    (state.regs[1], state.regs[11]) = (offset_of(state, next), flags);
    set_rflags(state, flags & !state.sfmask);
    let selector = state.star >> 32 & 0xfffc;
    state.segments[SS] = flat(selector + 8, false, 0);
    enter_code(state, flat(selector, true, 0), 0, target);
    Ok(())
}

/// SYSRET from CPL 0 to 64-bit code or, where `narrow`, compatibility code
/// at CPL 3: RIP and RFLAGS from RCX and R11, and STAR's flat segments.
pub(crate) fn sysret(state: &mut State, narrow: bool) -> Raise<()> {
    if state.efer & EFER_SCE == 0 {
        return Err(invalid());
    }
    if cpl(state) != 0 || !long(state) || (!narrow && !canonical(state.regs[1])) {
        return Err(general(0));
    }
    set_rflags(state, state.regs[11] & RESTORED | 2);
    let selector = state.star >> 48 & 0xffff;
    state.segments[SS] = flat((selector + 8) | 3, false, 3);
    let (code, target) = match narrow {
        true => (flat32(selector | 3, 3), state.regs[1] & 0xffff_ffff),
        false => (flat((selector + 16) | 3, true, 3), state.regs[1]),
    };
    enter_code(state, code, 3, target);
    Ok(())
}

/// SYSENTER: CPL 0 at the MSRs' CS, ESP and EIP, with IF and VM clear.
pub(crate) fn sysenter(state: &mut State) -> Raise<()> {
    let [selector, stack, target] = state.msrs.sysenter;
    let selector = selector & 0xfffc;
    if state.cr0 & CR0_PE == 0 || selector == 0 {
        return Err(general(0));
    }
    state.rflags &= !(IF | RF | VM);
    let wide = state.efer & EFER_LMA != 0;
    state.segments[SS] = flat(selector + 8, false, 0);
    let code = match wide {
        true => flat(selector, true, 0),
        false => flat32(selector, 0),
    };
    state.regs[4] = stack;
    enter_code(state, code, 0, target);
    Ok(())
}

/// SYSEXIT to CPL 3, at ECX's stack and EDX's target; `wide` is the 64-bit
/// form.
pub(crate) fn sysexit(state: &mut State, wide: bool) -> Raise<()> {
    let selector = state.msrs.sysenter[0] & 0xfffc;
    if state.cr0 & CR0_PE == 0 || selector == 0 || cpl(state) != 0 {
        return Err(general(0));
    }
    let (code, ss) = match wide {
        true => (flat((selector + 32) | 3, true, 3), (selector + 40) | 3),
        false => (flat32((selector + 16) | 3, 3), (selector + 24) | 3),
    };
    state.segments[SS] = flat(ss, false, 3);
    state.regs[4] = state.regs[1];
    let target = state.regs[2];
    enter_code(state, code, 3, target);
    Ok(())
}
