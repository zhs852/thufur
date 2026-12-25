//! The local APIC in xAPIC mode, at the page IA32_APIC_BASE names while it
//! enables it: the task and processor priorities, the request and service
//! registers with EOI, the spurious vector's software enable, the logical
//! destination, the error status, IPIs through the ICR, the LVT and its
//! timer, one-shot or periodic, counting a 1 GHz bus clock through its
//! divider. Other vCPUs and the machine's interrupt controllers reach it
//! through its [`Inbox`], whose contents its own vCPU takes in before its
//! next block, as it does INIT and the startup IPI that a vCPU waits for.
//! Generated code's accesses reach it; those of system
//! operations reach the machine's devices. CR8 reads and writes the task
//! priority's class. LINT0 passes the machine's INTR in ExtINT mode, as
//! the boot processor's starts, or always while IA32_APIC_BASE disables
//! the APIC; then the APIC's own requests come first, by priority. The
//! timer raises [`TIMER`] through the vCPU's alarm, and a request held in
//! the IRR keeps [`LOCAL`] raised.
use crate::{
    INTR, RUNNING, State, WAITING,
    control::{CR0_CD, CR0_ET, CR0_NW},
    now,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
};
use thufur_translator::Signals;

/// The vCPU's lines of a request in the IRR, of the timer's alarm and of
/// something in its inbox.
pub const LOCAL: u64 = 1 << 1;
pub const TIMER: u64 = 1 << 2;
pub const MESSAGE: u64 = 1 << 3;

/// The delivery modes a message may name.
pub const FIXED: u32 = 0;
pub const LOWEST: u32 = 1;
pub const NMI: u32 = 4;
pub const INIT: u32 = 5;
pub const STARTUP: u32 = 6;

pub const APIC_BASE: u64 = 0x1b;
/// IA32_APIC_BASE's boot-processor flag, global enable and base address.
const BOOT: u64 = 1 << 8;
pub(crate) const ENABLE: u64 = 1 << 11;
const ADDRESS: u64 = 0xff_ffff_f000;
const DEFAULT_BASE: u64 = 0xfee0_0000;

/// Version 0x14 with six LVT entries.
const VERSION: u32 = 0x0005_0014;
const SOFTWARE_ENABLE: u32 = 1 << 8;
const MASKED: u32 = 1 << 16;
const PERIODIC: u32 = 1 << 17;
const DEADLINE: u32 = 1 << 18;
const EXTINT: u32 = 7 << 8;
/// The LVT's entries: the timer, thermal sensor, performance counters,
/// LINT0, LINT1 and error, and the bits each keeps.
const LVT_TIMER: usize = 0;
const LVT_LINT0: usize = 3;
const LVT_BITS: [u32; 6] = [0x7_00ff, 0x1_07ff, 0x1_07ff, 0x1_a7ff, 0x1_a7ff, 0x1_00ff];

#[repr(C)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Apic {
    pub base: u64,
    pub id: u32,
    /// The task priority, which CR8 reads and writes by its class.
    pub tpr: u64,
    pub ldr: u32,
    pub dfr: u32,
    pub svr: u32,
    pub esr: u32,
    pub isr: [u32; 8],
    pub irr: [u32; 8],
    /// The level-triggered requests, whose EOI reaches the I/O APIC.
    pub tmr: [u32; 8],
    /// The ICR, its destination in the high half.
    pub icr: u64,
    pub lvt: [u32; 6],
    pub initial: u32,
    pub divide: u32,
    /// The host's counter when the timer's count was loaded, and when it
    /// next reaches zero, if it will.
    pub start: u64,
    pub expires: Option<u64>,
    /// IA32_TSC_DEADLINE, and whether an NMI waits to enter.
    pub deadline: u64,
    pub nmi: bool,
}

impl Default for Apic {
    /// The boot processor's APIC at reset, its LINT0 in ExtINT mode as a
    /// firmware's virtual wire sets it.
    fn default() -> Self {
        let mut lvt = [MASKED; 6];
        lvt[LVT_LINT0] = EXTINT;
        Self {
            base: DEFAULT_BASE | ENABLE | BOOT,
            id: 0,
            tpr: 0,
            ldr: 0,
            dfr: u32::MAX,
            svr: 0xff,
            esr: 0,
            isr: [0; 8],
            irr: [0; 8],
            tmr: [0; 8],
            icr: 0,
            lvt,
            initial: 0,
            divide: 0,
            start: 0,
            expires: None,
            deadline: 0,
            nmi: false,
        }
    }
}

/// A message to local APICs, from another APIC's ICR or the machine's
/// interrupt controllers.
#[derive(Clone, Copy, Debug)]
pub struct Message {
    /// The destination, logical where `logical`, as the ICR's high byte.
    pub destination: u32,
    pub logical: bool,
    /// [`FIXED`], [`LOWEST`], [`NMI`], [`INIT`] or [`STARTUP`].
    pub mode: u32,
    pub vector: u8,
    /// Whether the source waits for the EOI.
    pub level: bool,
}

#[derive(Default)]
pub struct Inbox {
    /// Requests for the IRR, 32 vectors a word, with which of them are
    /// level-triggered in its upper half: one word, for a request taken
    /// without its level would never tell the source its EOI.
    vectors: [AtomicU64; 8],
    /// The A20 gate's new state, plus one.
    a20: AtomicU32,
    nmi: AtomicBool,
    init: AtomicBool,
    /// A startup IPI's vector plus one.
    startup: AtomicU32,
    /// The logical destination registers, as other APICs compare them.
    ldr: AtomicU32,
    dfr: AtomicU32,
    signals: OnceLock<Arc<Signals>>,
}

impl Inbox {
    pub(crate) fn attach(&self, signals: &Arc<Signals>) {
        // A machine rebuilt after a reset has a new translator.
        let _ = self.signals.set(Arc::clone(signals));
        self.dfr.store(u32::MAX, SeqCst);
    }

    pub(crate) fn restored(&self, apic: &Apic) {
        self.ldr.store(apic.ldr, SeqCst);
        self.dfr.store(apic.dfr, SeqCst);
    }

    fn addressed(&self, id: u32, destination: u32, logical: bool) -> bool {
        addressed(
            id,
            self.ldr.load(SeqCst),
            self.dfr.load(SeqCst),
            destination,
            logical,
        )
    }

    fn post(&self, mode: u32, vector: u8, level: bool) {
        match mode {
            NMI => self.nmi.store(true, SeqCst),
            INIT => self.init.store(true, SeqCst),
            STARTUP => self.startup.store(u32::from(vector) + 1, SeqCst),
            _ if vector >= 16 => {
                let (word, bit) = (usize::from(vector) / 32, 1u64 << (vector % 32));
                let level = if level { bit << 32 } else { 0 };
                self.vectors[word].fetch_or(bit | level, SeqCst);
            }
            _ => return,
        }
        self.notify();
    }

    fn notify(&self) {
        if let Some(signals) = self.signals.get() {
            signals.set(MESSAGE, true);
        }
    }

    pub fn set_a20(&self, enabled: bool) {
        self.a20.store(u32::from(enabled) + 1, SeqCst);
        self.notify();
    }

    /// Takes what arrived into `state`. INIT leaves it waiting for a startup
    /// IPI, which starts it at the vector's page.
    pub(crate) fn receive(&self, state: &mut State, signals: &Signals, model: crate::cpuid::Model) {
        for (index, word) in self.vectors.iter().enumerate() {
            let taken = word.swap(0, SeqCst);
            let (bits, levels) = (taken as u32, (taken >> 32) as u32);
            let apic = &mut state.apic;
            apic.irr[index] |= bits;
            apic.tmr[index] = apic.tmr[index] & !bits | levels & bits;
        }
        match self.a20.swap(0, SeqCst) {
            0 => {}
            value => state.a20 = if value == 2 { u64::MAX } else { !(1 << 20) },
        }
        if self.nmi.swap(false, SeqCst) {
            state.apic.nmi = true;
        }
        if self.init.swap(false, SeqCst) {
            // Of the MSRs, Intel's table of states after INIT clears only EFER.
            let old = std::mem::take(state);
            state.regs[2] = model.signature().into();
            state.cr0 = old.cr0 & (CR0_CD | CR0_NW) | CR0_ET;
            (state.star, state.lstar, state.cstar) = (old.star, old.lstar, old.cstar);
            (state.sfmask, state.kernel_gs_base) = (old.sfmask, old.kernel_gs_base);
            (state.msrs, state.fpu, state.extended) = (old.msrs, old.fpu, old.extended);
            (state.tsc_scale, state.tsc_offset) = (old.tsc_scale, old.tsc_offset);
            (state.clock_offset, state.a20) = (old.clock_offset, old.a20);
            state.apic.identify(old.apic.id);
            state.apic.base = old.apic.base;
            state.activity = WAITING;
        }
        let startup = self.startup.swap(0, SeqCst);
        if startup != 0 && state.activity == WAITING {
            state.start_page(u64::from(startup - 1));
            state.activity = RUNNING;
        }
        update(state, signals);
    }
}

/// Delivers `message` to the APICs of `cpus`, the first that answers to a
/// lowest-priority one.
pub fn deliver(cpus: &[Inbox], message: Message) {
    for (id, cpu) in cpus.iter().enumerate() {
        if cpu.addressed(id as u32, message.destination, message.logical) {
            cpu.post(message.mode, message.vector, message.level);
            if message.mode == LOWEST {
                break;
            }
        }
    }
}

fn addressed(id: u32, ldr: u32, dfr: u32, destination: u32, logical: bool) -> bool {
    if destination == 0xff {
        true
    } else if !logical {
        destination == id
    } else if dfr >> 28 == 0xf {
        ldr >> 24 & destination != 0
    } else {
        destination >> 4 == ldr >> 28 && destination & ldr >> 24 & 0xf != 0
    }
}

pub(crate) fn claims(state: &State, address: u64) -> bool {
    let apic = &state.apic;
    apic.base & ENABLE != 0 && address & !0xfff == apic.base & ADDRESS
}

fn highest(bits: &[u32; 8]) -> Option<u32> {
    (0..8)
        .rev()
        .find(|&word| bits[word] != 0)
        .map(|word| 32 * word as u32 + 31 - bits[word].leading_zeros())
}

fn set(bits: &mut [u32; 8], vector: u32, value: bool) {
    let (word, bit) = (vector as usize / 32, 1 << (vector % 32));
    if value {
        bits[word] |= bit;
    } else {
        bits[word] &= !bit;
    }
}

impl Apic {
    fn ppr(&self) -> u32 {
        let tpr = self.tpr as u32 & 0xff;
        let isr = highest(&self.isr).unwrap_or(0) & 0xf0;
        if tpr & 0xf0 >= isr { tpr } else { isr }
    }

    /// The highest request the priority lets in, if the APIC is enabled.
    fn deliverable(&self) -> Option<u32> {
        let enabled = self.base & ENABLE != 0 && self.svr & SOFTWARE_ENABLE != 0;
        highest(&self.irr).filter(|&vector| enabled && vector & 0xf0 > self.ppr() & 0xf0)
    }

    fn divisor(&self) -> u64 {
        let code = self.divide & 3 | self.divide >> 1 & 4;
        1 << ((code + 1) & 7)
    }

    /// When the timer next reaches zero after `now`, counting from its
    /// load: a periodic count's next period, a one-shot count's only end.
    fn next(&self, now: u64) -> Option<u64> {
        let period = u64::from(self.initial) * self.divisor();
        if period == 0 || self.lvt[LVT_TIMER] & DEADLINE != 0 {
            None
        } else if self.lvt[LVT_TIMER] & PERIODIC != 0 {
            let elapsed = bus(now.saturating_sub(self.start));
            Some(self.start + counter((elapsed / period + 1) * period))
        } else {
            Some(self.start + counter(period))
        }
    }

    fn current(&self, now: u64) -> u32 {
        let (initial, elapsed) = (
            u64::from(self.initial),
            bus(now.saturating_sub(self.start)) / self.divisor(),
        );
        if initial == 0 {
            0
        } else if self.lvt[LVT_TIMER] & PERIODIC != 0 {
            (initial - elapsed % initial) as u32
        } else {
            initial.saturating_sub(elapsed) as u32
        }
    }

    /// Holds `vector` in the IRR; a vector below 16 is illegal and dropped.
    fn request(&mut self, vector: u32) {
        if vector >= 16 {
            set(&mut self.irr, vector, true);
            set(&mut self.tmr, vector, false);
        }
    }

    /// Sets the ID of the vCPU the APIC belongs to, the first being the
    /// boot processor.
    pub(crate) fn identify(&mut self, id: u32) {
        self.id = id;
        if id != 0 {
            self.base &= !BOOT;
            self.lvt[LVT_LINT0] = MASKED;
        }
    }
}

/// The bus clock the timer counts, which OVMF takes for granted
/// rather than measuring it as operating systems do.
pub const BUS_HZ: u64 = 1_000_000_000;

/// The bus clocks in `ticks` of the host's counter.
fn bus(ticks: u64) -> u64 {
    let frequency = thufur_translator::codegen::counter_frequency();
    (u128::from(ticks) * u128::from(BUS_HZ) / u128::from(frequency)).min(u64::MAX.into()) as u64
}

/// The host's counter ticks that `clocks` of the bus take, rounded up so
/// that the timer never ends early.
fn counter(clocks: u64) -> u64 {
    let frequency = thufur_translator::codegen::counter_frequency();
    (u128::from(clocks) * u128::from(frequency))
        .div_ceil(u128::from(BUS_HZ))
        .min(u64::MAX.into()) as u64
}

/// Raises [`LOCAL`] while the IRR holds a request, sends the vCPU to the
/// dispatcher if one is deliverable, and sets the alarm for the timer.
pub(crate) fn update(state: &State, signals: &Signals) {
    let apic = &state.apic;
    signals.set(LOCAL, highest(&apic.irr).is_some());
    if apic.deliverable().is_some() || apic.nmi {
        signals.kick();
    }
    let at = apic.expires.map(|at| at.wrapping_add(state.clock_offset));
    signals.alarm(at, TIMER);
}

/// Requests the timer's interrupt if its count has reached zero, as the
/// alarm on [`TIMER`] tells, and finds its next end.
pub(crate) fn expire(state: &mut State, signals: &Signals) {
    let now = now(state);
    let apic = &mut state.apic;
    if let Some(at) = apic.expires
        && now >= at
    {
        let lvt = apic.lvt[LVT_TIMER];
        if lvt & MASKED == 0 {
            apic.request(lvt & 0xff);
        }
        if lvt & DEADLINE != 0 {
            apic.deadline = 0;
        }
        let next = if lvt & PERIODIC != 0 {
            apic.next(now)
        } else {
            None
        };
        apic.expires = next;
    }
    update(state, signals);
}

/// An interrupt to take where RFLAGS.IF allows one.
pub(crate) enum Interrupt {
    /// The APIC's highest deliverable request, now in service.
    Local(u8),
    /// INTR's, which LINT0 or a disabled APIC passes, for the machine's
    /// controller to name.
    External,
}

/// Whether an interrupt would be taken with the raised lines `pending`.
pub(crate) fn ready(state: &State, pending: u64) -> bool {
    let apic = &state.apic;
    apic.deliverable().is_some() || (pending & INTR != 0 && passes(apic))
}

fn passes(apic: &Apic) -> bool {
    let lint0 = apic.lvt[LVT_LINT0];
    apic.base & ENABLE == 0 || lint0 & MASKED == 0 && lint0 & (7 << 8) == EXTINT
}

pub(crate) fn accept(state: &mut State, signals: &Signals, pending: u64) -> Option<Interrupt> {
    let apic = &mut state.apic;
    if let Some(vector) = apic.deliverable() {
        set(&mut apic.irr, vector, false);
        set(&mut apic.isr, vector, true);
        update(state, signals);
        return Some(Interrupt::Local(vector as u8));
    }
    (pending & INTR != 0 && passes(apic)).then_some(Interrupt::External)
}

pub(crate) fn read(state: &State, address: u64, data: &mut [u8]) {
    let apic = &state.apic;
    let offset = address & 0xff0;
    let index = (offset as usize >> 4) & 7;
    let value = match offset {
        0x20 => apic.id << 24,
        0x30 => VERSION,
        0x80 => apic.tpr as u32,
        0xa0 => apic.ppr(),
        0xd0 => apic.ldr,
        0xe0 => apic.dfr,
        0xf0 => apic.svr,
        0x100..=0x170 => apic.isr[index],
        0x180..=0x1f0 => apic.tmr[index],
        0x200..=0x270 => apic.irr[index],
        0x280 => apic.esr,
        0x300 => apic.icr as u32,
        0x310 => (apic.icr >> 32) as u32,
        0x320..=0x370 => apic.lvt[(offset as usize - 0x320) >> 4],
        0x380 => apic.initial,
        0x390 => apic.current(now(state)),
        0x3e0 => apic.divide,
        _ => 0,
    };
    let bytes = u64::from(value).to_le_bytes();
    let start = (address & 0xf) as usize;
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = bytes.get(start + index).copied().unwrap_or(0);
    }
}

/// Writes the register at guest physical `address` in the APIC's page,
/// with a 32-bit access at its start; others are dropped. Returns the
/// vector of a level-triggered interrupt an EOI ended.
pub(crate) fn write(
    state: &mut State,
    signals: &Signals,
    cpus: &[Inbox],
    address: u64,
    data: &[u8],
) -> Option<u8> {
    if address & 0xf != 0 || data.len() < 4 {
        return None;
    }
    let mut ended = None;
    let value = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let now = now(state);
    let apic = &mut state.apic;
    let enabled = apic.svr & SOFTWARE_ENABLE != 0;
    match address & 0xff0 {
        0x80 => apic.tpr = u64::from(value & 0xff),
        0xb0 => {
            if let Some(vector) = highest(&apic.isr) {
                set(&mut apic.isr, vector, false);
                if apic.tmr[vector as usize / 32] & 1 << (vector % 32) != 0 {
                    set(&mut apic.tmr, vector, false);
                    ended = Some(vector as u8);
                }
            }
        }
        0xd0 => {
            apic.ldr = value & 0xff00_0000;
            if let Some(cpu) = cpus.get(apic.id as usize) {
                cpu.ldr.store(apic.ldr, SeqCst);
            }
        }
        0xe0 => {
            apic.dfr = value | 0x0fff_ffff;
            if let Some(cpu) = cpus.get(apic.id as usize) {
                cpu.dfr.store(apic.dfr, SeqCst);
            }
        }
        0xf0 => {
            apic.svr = value & 0x3ff;
            if value & SOFTWARE_ENABLE == 0 {
                apic.lvt.iter_mut().for_each(|lvt| *lvt |= MASKED);
            }
        }
        0x280 => apic.esr = 0,
        0x300 => {
            apic.icr = apic.icr & !0xffff_ffff | u64::from(value & 0xc_cfff);
            ipi(apic, cpus, value);
        }
        0x310 => apic.icr = apic.icr & 0xffff_ffff | u64::from(value & 0xff00_0000) << 32,
        offset @ 0x320..=0x370 => {
            let entry = (offset as usize - 0x320) >> 4;
            let masked = if enabled { 0 } else { MASKED };
            apic.lvt[entry] = value & LVT_BITS[entry] | masked;
            if entry == LVT_TIMER && apic.expires.is_some() {
                apic.expires = apic.next(now);
            }
        }
        0x380 => {
            (apic.initial, apic.start) = (value, now);
            apic.expires = apic.next(now);
        }
        0x3e0 => {
            apic.divide = value & 0xb;
            if apic.expires.is_some() {
                apic.expires = apic.next(now);
            }
        }
        _ => {}
    }
    update(state, signals);
    ended
}

/// Sends the IPI the ICR's low half `low` names: to this APIC directly, and
/// to the others through their inboxes. An INIT that only deasserts the line
/// reaches nothing, and other delivery modes are dropped.
fn ipi(apic: &mut Apic, cpus: &[Inbox], low: u32) {
    let (mode, vector, id) = (low >> 8 & 7, low as u8, apic.id);
    let deassert = mode == INIT && low & 1 << 14 == 0;
    if !matches!(mode, FIXED | LOWEST | NMI | INIT | STARTUP) || deassert {
        return;
    }
    let (destination, logical) = ((apic.icr >> 56) as u32, low & 1 << 11 != 0);
    let shorthand = low >> 18 & 3;
    let reaches = |target: u32, answers: bool| match shorthand {
        0 => answers,
        1 => target == id,
        2 => true,
        _ => target != id,
    };
    let own = addressed(id, apic.ldr, apic.dfr, destination, logical);
    if reaches(id, own) && mode == NMI {
        apic.nmi = true;
    }
    if reaches(id, own) && matches!(mode, FIXED | LOWEST) {
        apic.request(u32::from(vector));
        if mode == LOWEST {
            return;
        }
    }
    for (target, cpu) in cpus.iter().enumerate() {
        let target = target as u32;
        if target != id && reaches(target, cpu.addressed(target, destination, logical)) {
            cpu.post(mode, vector, false);
            if mode == LOWEST {
                return;
            }
        }
    }
}

/// WRMSR to IA32_TSC_DEADLINE: the timer in TSC-deadline mode fires once
/// the TSC reaches `value`, and zero disarms it.
pub(crate) fn set_deadline(state: &mut State, signals: &Signals, value: u64) {
    let (now, tsc) = (now(state), crate::tsc(state));
    let scale = state.tsc_scale.max(1);
    let apic = &mut state.apic;
    apic.deadline = value;
    if apic.lvt[LVT_TIMER] & DEADLINE != 0 {
        let ticks = u128::from(value.saturating_sub(tsc));
        let wait = ((ticks << 32) / u128::from(scale)).min(u64::MAX.into()) as u64;
        apic.expires = (value != 0).then_some(now.saturating_add(wait));
    }
    update(state, signals);
}

/// WRMSR to IA32_APIC_BASE: its global enable and base, below the 40
/// physical address bits; x2APIC mode and reserved bits raise #GP.
pub(crate) fn set_base(state: &mut State, value: u64) -> bool {
    if value & !(ADDRESS | ENABLE | BOOT) != 0 {
        return false;
    }
    state.apic.base = value & (ADDRESS | ENABLE) | state.apic.base & BOOT;
    true
}
