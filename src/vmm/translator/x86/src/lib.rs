//! `State::rip` is linear (`CS.base + offset`) so translation PCs match fetch
//! addresses; the mode key carries `CS.base` for segment-relative offsets.
pub mod apic;
mod avx;
mod control;
pub mod cpuid;
mod extended;
mod far;
mod flow;
pub mod fpu;
mod frontend;
mod integer;
pub mod interrupt;
mod legacy;
mod lower;
mod mmx;
pub mod msr;
mod paging;
pub mod ports;
pub mod segment;
mod sse;
mod sse4;
mod string;
pub mod system;
mod task;
pub mod x87;

use apic::Inbox;
use lower::{Gpr, Lower, width};
pub use ports::PORTS;
use segment::{CS, Segment, Segments};
use serde::{Deserialize, Serialize};
use std::{mem::offset_of, sync::Arc};
use system::IF;
use thufur_translator::{Signals, codegen::STOPS};

pub const HALT: u64 = STOPS;
pub const SHUTDOWN_STOP: u64 = STOPS + 1;
/// What runs an atomic instruction again, as a fault that enters no handler.
pub(crate) const RETRY: u64 = 1 << 16;
/// What loads the operand into MXCSR and runs LDMXCSR again.
pub(crate) const CHANGE_MXCSR: u64 = RETRY + 1;
/// What runs a POPF that changes TF as a system operation, whose word the
/// fault's code is.
pub(crate) const CHANGE_TRAP: u64 = RETRY + 2;
pub const INTR: u64 = 1;
const USER_TLB: usize = 0;
const SUPERVISOR_TLB: usize = 1;
const LONG_MODE: u64 = 1 << 4;
const EMULATION: u64 = 1 << 5;
const TASK_SWITCHED: u64 = 1 << 6;
const MONITOR: u64 = 1 << 7;
const FXSR: u64 = 1 << 8;
const TIME_STAMP_DISABLE: u64 = 1 << 9;
const CODE32: u64 = 1 << 10;
const STACK32: u64 = 1 << 11;
const PROTECTED: u64 = 1 << 12;
const VIRTUAL: u64 = 1 << 13;
const FLAT: u64 = 1 << 14;
const TRAP: u64 = 1 << 15;
const SHADOW: u64 = 1 << 16;
const SIMD_TRAPS: u64 = 1 << 17;
const V3: u64 = 1 << 18;
const AVX: u64 = 1 << 19;
const BASE_SHIFT: u32 = 32;
const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
pub(crate) const CR0_TS: u64 = 1 << 3;
const CR4_TSD: u64 = 1 << 2;
const CR4_PCE: u64 = 1 << 8;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXSAVE: u64 = 1 << 18;
pub(crate) const DIVIDE_ERROR: u64 = 0;
/// Packed as `op | (len << 8) | (detail << 16)`.
const LOAD_SEGMENT: u64 = 1;
const LOAD_GDT: u64 = 2;
const LOAD_IDT: u64 = 3;
const IRET: u64 = 4;
const POPF: u64 = 5;
const READ_MSR: u64 = 6;
const WRITE_MSR: u64 = 7;
const SYSCALL: u64 = 8;
const SYSRET: u64 = 9;
const REPEAT: u64 = 10;
const FETCH: u64 = 11;
const XSAVE: u64 = 12;
const FXSAVE: u64 = 13;
const FXRSTOR: u64 = 14;
const CPUID: u64 = 15;
const X87_ENVIRONMENT: u64 = 16;
const PORT: u64 = 17;
const EXCHANGE16: u64 = 18;
const WRITE_CONTROL: u64 = 19;
const STORE_GDT: u64 = 20;
const STORE_IDT: u64 = 21;
const LMSW: u64 = 22;
const SEGMENT_TABLE: u64 = 23;
const INSPECT: u64 = 24;
const VERIFY: u64 = 25;
const FAR: u64 = 26;
const RETF: u64 = 27;
const INT: u64 = 28;
const INTO: u64 = 29;
const LOAD_POINTER: u64 = 30;
const POP_SEGMENT: u64 = 31;
const XRSTOR: u64 = 32;
const EXTENDED_CONTROL: u64 = 33;
const ENTER: u64 = 34;
const DECIMAL: u64 = 35;
const RDPMC: u64 = 36;
const SYSENTER: u64 = 37;
const SYSEXIT: u64 = 38;
const ELEMENTS: u64 = 39;
const LIMIT: u32 = 64;
const PAGE: u64 = 0x1000;
const SINGLE_STEP: u64 = 1 << 14;

#[repr(C)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct State {
    pub regs: [u64; 16],
    pub rip: u64,
    pub flags: Flags,
    pub carried: Flags,
    /// RFLAGS but for the arithmetic flags, which `flags` keeps.
    pub rflags: u64,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub dr: [u64; 8],
    pub gdt_base: u64,
    pub gdt_limit: u64,
    pub idt_base: u64,
    pub idt_limit: u64,
    pub ldtr: Segment,
    pub tr: Segment,
    pub segments: Segments,
    pub cpl: u64,
    pub efer: u64,
    pub star: u64,
    pub lstar: u64,
    pub cstar: u64,
    pub sfmask: u64,
    pub kernel_gs_base: u64,
    pub msrs: msr::Stored,
    pub operand: u64,
    pub operand2: u64,
    pub fpu: fpu::Fpu,
    /// 32.32 fixed-point multiplier from host counter to guest TSC.
    pub tsc_scale: u64,
    pub tsc_offset: u64,
    pub apic: apic::Apic,
    pub clock_offset: u64,
    pub activity: u64,
    pub shadow: u64,
    pub trap: u64,
    pub nmi_blocked: u64,
    /// `reg + 1` of the XMM register backed up in `fpu::UNDO` (0 when inactive).
    pub simd_undo: u64,
    pub simd_raised: u64,
    pub simd_ip: u64,
    pub a20: u64,
    #[serde(skip, default = "Extended::released")]
    pub extended: Extended,
}

/// What older saved states lack, saved beside the state.
#[repr(C)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Extended {
    pub upper: [fpu::Xmm; fpu::REGISTERS],
    pub xcr0: u64,
    /// Whether the processor has x86-64-v3, AES-NI and PCLMULQDQ, which a
    /// machine saved before them goes on without.
    pub v3: bool,
}

impl Extended {
    fn new(v3: bool) -> Self {
        Self {
            upper: [fpu::Xmm::default(); fpu::REGISTERS],
            xcr0: fpu::XCR0_X87,
            v3,
        }
    }

    /// For a state saved without it.
    pub fn released() -> Self {
        Self::new(false)
    }
}

impl Default for State {
    fn default() -> Self {
        let mut dr = [0; 8];
        (dr[6], dr[7]) = (0xffff_0ff0, 0x400);
        let mut regs = [0; 16];
        regs[2] = cpuid::Model::default().signature().into();
        Self {
            regs,
            rip: 0xffff_fff0,
            flags: Flags::default(),
            carried: Flags::default(),
            rflags: 0,
            cr0: 0x6000_0010,
            cr2: 0,
            cr3: 0,
            cr4: 0,
            dr,
            gdt_base: 0,
            gdt_limit: 0xffff,
            idt_base: 0,
            idt_limit: 0xffff,
            ldtr: Segment::default(),
            tr: Segment {
                limit: 0xffff,
                attributes: 0x8b,
                ..Segment::default()
            },
            segments: Segments::default(),
            cpl: 0,
            efer: 0,
            star: 0,
            lstar: 0,
            cstar: 0,
            sfmask: 0,
            kernel_gs_base: 0,
            msrs: msr::Stored::default(),
            operand: 0,
            operand2: 0,
            fpu: fpu::Fpu::default(),
            tsc_scale: 0,
            tsc_offset: 0,
            apic: apic::Apic::default(),
            clock_offset: 0,
            activity: RUNNING,
            shadow: 0,
            trap: 0,
            nmi_blocked: 0,
            simd_undo: 0,
            simd_raised: 0,
            simd_ip: 0,
            a20: u64::MAX,
            extended: Extended::new(true),
        }
    }
}

impl State {
    pub fn long() -> Self {
        Self {
            rip: 0,
            cr0: system::CR0_PE | 1 << 4,
            cr4: paging::CR4_PAE,
            efer: msr::EFER_LME | msr::EFER_LMA,
            segments: segment::long_segments(),
            ..Self::default()
        }
    }

    pub(crate) fn start_page(&mut self, page: u64) {
        segment::load_real(self, CS, page << 8);
        self.rip = page << 12;
    }

    pub fn start_at(&mut self, address: u64) {
        segment::load_real(self, CS, address >> 4 & 0xf000);
        self.rip = address;
    }
}

pub const RUNNING: u64 = 0;
pub const HALTED: u64 = 1;
pub const WAITING: u64 = 2;
pub const SHUTDOWN: u64 = 3;

impl thufur_translator::Pc for State {
    fn pc(&self) -> u64 {
        self.rip
    }
}

pub(crate) fn now(state: &State) -> u64 {
    thufur_translator::codegen::counter().wrapping_sub(state.clock_offset)
}

pub fn resume(state: &mut State, signals: &Signals, offset: u64) {
    state.clock_offset = offset;
    apic::update(state, signals);
}

pub fn tsc(state: &State) -> u64 {
    tsc_at(state, now(state))
}

fn tsc_at(state: &State, ticks: u64) -> u64 {
    let product = u128::from(ticks) * u128::from(state.tsc_scale);
    ((product >> 32) as u64).wrapping_add(state.tsc_offset)
}

pub fn rebase_clock(state: &mut State, ticks: u64, from: u64, to: u64) -> Option<u64> {
    fn scale(value: u64, numerator: u64, denominator: u64) -> Option<u64> {
        let scaled = u128::from(value) * u128::from(numerator);
        (scaled + u128::from(denominator / 2))
            .checked_div(u128::from(denominator))?
            .try_into()
            .ok()
    }
    let clock = scale(ticks, to, from)?;
    let tsc = tsc_at(state, ticks);
    state.tsc_scale = scale(state.tsc_scale, from, to)?;
    state.tsc_offset = 0;
    state.tsc_offset = tsc.wrapping_sub(tsc_at(state, clock));
    state.apic.start = scale(state.apic.start, to, from)?;
    if let Some(at) = state.apic.expires {
        state.apic.expires = Some(scale(at, to, from)?);
    }
    Some(clock)
}

/// Sets all vCPUs' TSCs to the same origin; Linux rejects TSCs skewed by
/// even a few microseconds and falls back to a slower clock.
pub fn set_tsc(state: &mut State, hz: u64) {
    let frequency = thufur_translator::codegen::counter_frequency();
    state.tsc_scale = ((u128::from(hz) << 32) / u128::from(frequency)) as u64;
    state.tsc_offset = 0;
}

/// `kind` packs `Kind | (width_bytes << 8) | (carry_in << 16) | (from_carried << 17)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Flags {
    pub kind: u64,
    pub a: u64,
    pub b: u64,
    pub result: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum Kind {
    Add = 1,
    Sub,
    Logic,
    Inc,
    Dec,
    Shl,
    Shr,
    Sar,
    Mul,
    Raw,
    Adc,
    Sbb,
    Umul,
}

impl Kind {
    fn from(kind: u64) -> Option<Self> {
        Some(match kind {
            1 => Self::Add,
            2 => Self::Sub,
            3 => Self::Logic,
            4 => Self::Inc,
            5 => Self::Dec,
            6 => Self::Shl,
            7 => Self::Shr,
            8 => Self::Sar,
            9 => Self::Mul,
            10 => Self::Raw,
            11 => Self::Adc,
            12 => Self::Sbb,
            13 => Self::Umul,
            _ => return None,
        })
    }
}

pub(crate) const CF: u64 = 1;
pub(crate) const PF: u64 = 1 << 2;
pub(crate) const AF: u64 = 1 << 4;
pub(crate) const ZF: u64 = 1 << 6;
pub(crate) const SF: u64 = 1 << 7;
pub(crate) const OF: u64 = 1 << 11;
const ARITHMETIC: u64 = CF | PF | AF | ZF | SF | OF;

pub(crate) fn arithmetic(state: &State) -> u64 {
    let carried = state.flags.kind >> 17 & 1 != 0;
    let carry = carried && evaluate(state.carried, false) & CF != 0;
    evaluate(state.flags, carry)
}

fn evaluate(flags: Flags, kept: bool) -> u64 {
    let kind = Kind::from(flags.kind & 0xff);
    if kind == Some(Kind::Raw) {
        return flags.a & ARITHMETIC;
    }
    let bits = 8 * (flags.kind >> 8 & 0xff).clamp(1, 8) as u32;
    let carry_in = flags.kind >> 16 & 1 != 0;
    let mask = u64::MAX >> (64 - bits);
    let sign = 1u64 << (bits - 1);
    let (a, b, r) = (flags.a & mask, flags.b & mask, flags.result & mask);
    let signed = |value: u64| ((value << (64 - bits)) as i64) >> (64 - bits);
    let shifted_out = b != 0 && b <= u64::from(bits) && (a >> (u64::from(bits) - b)) & 1 != 0;
    let (carry, overflow) = match kind {
        Some(Kind::Add) => (r < a, (a ^ r) & (b ^ r) & sign != 0),
        Some(Kind::Adc) => (r < a || (carry_in && r == a), (a ^ r) & (b ^ r) & sign != 0),
        Some(Kind::Sub) => (a < b, (a ^ b) & (a ^ r) & sign != 0),
        Some(Kind::Sbb) => (a < b || (carry_in && a == b), (a ^ b) & (a ^ r) & sign != 0),
        Some(Kind::Inc) => (carry_in || kept, r == sign),
        Some(Kind::Dec) => (carry_in || kept, a == sign),
        Some(Kind::Shl) => (shifted_out, (r & sign != 0) != shifted_out),
        Some(Kind::Shr) => (b != 0 && (a >> (b - 1)) & 1 != 0, a & sign != 0),
        Some(Kind::Sar) => (b != 0 && (signed(a) >> (b - 1)) & 1 != 0, false),
        Some(Kind::Mul) => {
            let wide = i128::from(signed(a)) * i128::from(signed(b));
            let fits = wide == i128::from(signed(r));
            (!fits, !fits)
        }
        Some(Kind::Umul) => {
            let high = (u128::from(a) * u128::from(b)) >> bits != 0;
            (high, high)
        }
        Some(Kind::Logic | Kind::Raw) | None => (false, false),
    };
    let auxiliary = matches!(
        kind,
        Some(Kind::Add | Kind::Adc | Kind::Sub | Kind::Sbb | Kind::Inc | Kind::Dec)
    ) && (a ^ b ^ r) & 0x10 != 0;
    let parity = (r as u8).count_ones().is_multiple_of(2);
    [
        (carry, CF),
        (parity, PF),
        (auxiliary, AF),
        (r == 0, ZF),
        (r & sign != 0, SF),
        (overflow, OF),
    ]
    .into_iter()
    .filter(|&(set, _)| set)
    .fold(0, |flags, (_, bit)| flags | bit)
}

pub fn rflags(state: &State) -> u64 {
    state.rflags | 1 << 1 | arithmetic(state)
}

pub fn set_rflags(state: &mut State, value: u64) {
    state.rflags = value & !ARITHMETIC;
    state.flags = Flags {
        kind: Kind::Raw as u64 | 8 << 8,
        a: value & ARITHMETIC,
        b: 0,
        result: 0,
    };
}

extern "C" fn condition(state: *mut u8, cc: u64, _: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    let flags = arithmetic(unsafe { &*state.cast::<State>() });
    let set = |bit: u64| flags & bit != 0;
    let (carry, zero, negative, overflow) = (set(CF), set(ZF), set(SF), set(OF));
    let value = match cc {
        1 => overflow,
        2 => !overflow,
        3 => carry,
        4 => !carry,
        5 => zero,
        6 => !zero,
        7 => carry || zero,
        8 => !carry && !zero,
        9 => negative,
        10 => !negative,
        11 => set(PF),
        12 => !set(PF),
        13 => negative != overflow,
        14 => negative == overflow,
        15 => zero || negative != overflow,
        16 => !zero && negative == overflow,
        _ => false,
    };
    value.into()
}

extern "C" fn arithmetic_flags(state: *mut u8, _: u64, _: u64) -> u64 {
    // SAFETY: Generated code passes the vCPU's state.
    arithmetic(unsafe { &*state.cast::<State>() })
}

const fn reg_offset(index: usize) -> u32 {
    (offset_of!(State, regs) + 8 * index) as u32
}

const fn segment_offset(register: usize, field: usize) -> u32 {
    (offset_of!(State, segments) + size_of::<Segment>() * register + 8 * field) as u32
}

#[derive(Default)]
pub struct X86 {
    pub model: cpuid::Model,
    pub ferr: Option<Box<dyn Fn() + Send + Sync>>,
    pub acknowledge: Option<Box<dyn Fn() -> u8 + Send + Sync>>,
    pub backdoor: Option<ports::Backdoor>,
    pub eoi: Option<Box<dyn Fn(u8) + Send + Sync>>,
    pub brand: String,
    pub cpus: Vec<Inbox>,
    pub exact_x87: bool,
}

impl X86 {
    pub fn attach(&self, state: &mut State, index: u32, signals: &Arc<Signals>) {
        self.cpus[index as usize].attach(signals);
        state.regs[2] = self.model.signature().into();
        state.extended.v3 = self.model == cpuid::Model::X86_64;
        state.apic.identify(index);
        if index != 0 {
            state.activity = WAITING;
        }
    }

    pub fn restored(&self, state: &State) {
        if let Some(cpu) = self.cpus.get(state.apic.id as usize) {
            cpu.restored(&state.apic);
        }
    }

    pub fn wakes(&self, state: &mut State, signals: &Signals) -> bool {
        let pending = signals.pending();
        self.receive(state, signals, pending);
        match state.activity {
            RUNNING => true,
            HALTED
                if (state.rflags & IF != 0 && apic::ready(state, pending))
                    || (state.apic.nmi && state.nmi_blocked == 0) =>
            {
                state.activity = RUNNING;
                true
            }
            _ => false,
        }
    }

    /// Takes in what reached a stopped vCPU, which saved state would lose:
    /// a device's edge lost in the inbox never comes again.
    pub fn settle(&self, state: &mut State, signals: &Signals) {
        self.receive(state, signals, signals.pending());
    }

    fn receive(&self, state: &mut State, signals: &Signals, pending: u64) {
        if pending & apic::TIMER != 0 {
            signals.set(apic::TIMER, false);
            apic::expire(state, signals);
        }
        if pending & apic::MESSAGE != 0 {
            signals.set(apic::MESSAGE, false);
            let id = state.apic.id as usize;
            if let Some(inbox) = self.cpus.get(id) {
                inbox.receive(state, signals, self.model);
            }
        }
    }

    fn write_apic(&self, state: &mut State, signals: &Signals, address: u64, data: &[u8]) {
        let ended = apic::write(state, signals, &self.cpus, address, data);
        if let (Some(vector), Some(eoi)) = (ended, &self.eoi) {
            eoi(vector);
        }
    }
}
