//! Exception entry, the EL1 register bank and changes to address translation.
use super::*;
use thufur_translator::Signals;

const EL1H: u64 = 5;
const DAIF: u64 = 0x3c0;
const SPSEL: u64 = 1;
const DZE: u64 = 1 << 14;
const ZVA_BYTES: usize = 64;
pub(super) const IL: u64 = 1 << 25;
pub const IRQ: u64 = 1 << 7;
pub const FIQ: u64 = 1 << 6;
pub(super) const USER: u64 = 1;
pub(super) const FP: u64 = 2;
pub(super) const COUNTERS: u64 = 3 << 2;
pub(super) const TRACK_FLUSH: u64 = 1 << 4;
pub(super) const TRACK_INEXACT: u64 = 1 << 5;
pub(super) const FLUSH: u64 = 1 << 6;
pub(super) const DEFAULT_NAN: u64 = 1 << 7;
pub(super) const ALIGN: u64 = 1 << 8;
pub(super) const ALIGN_SP: u64 = 1 << 9;
pub(super) const SP_FAULT: u64 = 0x26 << 26 | IL;
pub(super) const READ_MDCCSR: u32 = 0xd520_001f | (debug::MDCCSR as u32) << 5;
pub(super) const FJCVTZS: u32 = 0x1e7e_0000;
/// The controller has a new deliverable interrupt.
pub const PENDING: u64 = 1;

/// A CPU's interrupt interface. The register encoding is op0:op1:CRn:CRm:op2.
pub trait Interrupts: Send + Sync {
    fn pending(&self, cpu: u32) -> u64;
    fn timer(&self, cpu: u32, virtual_timer: bool, level: bool);
    fn read(&self, cpu: u32, reg: u16) -> Option<u64>;
    fn write(&self, cpu: u32, reg: u16, value: u64) -> bool;
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Registers {
    pstate: u64,
    other_sp: u64,
    mpidr: u64,
    pub(super) sctlr: u64,
    pub(super) ttbr: [u64; 2],
    pub(super) tcr: u64,
    mair: u64,
    cpacr: u64,
    vbar: u64,
    spsr: u64,
    elr: u64,
    esr: u64,
    far: u64,
    par: u64,
    tpidr: u64,
    tpidrro: u64,
    context: u64,
    cntkctl: u64,
    pmu: pmu::Pmu,
    debug: debug::Monitor,
    csselr: u64,
}

impl Registers {
    pub(super) fn user(&self) -> bool {
        self.pstate & 0xc == 0
    }

    fn attributes(&self, entry: u64) -> (u64, u64) {
        if entry == 0 {
            (0, 2) // With translation disabled, data accesses use Device-nGnRnE.
        } else {
            (self.mair >> ((entry >> 2 & 7) * 8) & 0xff, entry >> 8 & 3)
        }
    }

    pub(super) fn mode(&self) -> u64 {
        let fpen = self.cpacr >> 20 & 3;
        let fp = fpen == 3 || (!self.user() && fpen == 1);
        let counters = if self.user() {
            (self.cntkctl << 2) & COUNTERS
        } else {
            COUNTERS
        };
        let mut mode = counters | u64::from(self.user()) | if fp { FP } else { 0 };
        if self.sctlr & (1 << 1) != 0 {
            mode |= ALIGN;
        }
        if self.sctlr & (1 << (3 + u64::from(self.user()))) != 0 {
            mode |= ALIGN_SP;
        }
        mode | self.debug.mode(self.user(), self.pstate)
    }

    pub(super) fn debug_event(&mut self, address: u64, access: u64) -> bool {
        if let Some(esr) =
            self.debug
                .event(self.user(), &mut self.pstate, self.context, address, access)
        {
            self.esr = esr;
            if access != 0 {
                self.far = address;
            }
            return true;
        }
        false
    }

    pub(super) fn watch(
        &mut self,
        address: u64,
        bytes: usize,
        load: bool,
    ) -> Result<(), (u64, u64)> {
        if self.debug.mode(self.user(), self.pstate) & debug::DATA != 0
            && self.debug_event(address, debug::access(bytes as u64, load))
        {
            return Err((self.esr, address));
        }
        Ok(())
    }

    fn allows_el0(&self, reg: u16, read: bool) -> bool {
        match reg {
            0x5ba1 => !read && self.sctlr & DZE != 0,
            0x5ba9 | 0x5bd1 | 0x5bd9 | 0x5bf1 => !read && self.sctlr & (1 << 26) != 0,
            0xd801 => read && self.sctlr & (1 << 15) != 0,
            0xd807 | 0xde83 => read,
            0xda11 => self.sctlr & (1 << 9) != 0,
            0xda20 | 0xda21 => true,
            0xdf00 => read && self.cntkctl & 3 != 0,
            0xdf01 | 0xdf02 => read && self.cntkctl & u64::from(reg & 3) != 0,
            0xdf10..=0xdf12 => self.cntkctl & (1 << 9) != 0,
            0xdf18..=0xdf1a => self.cntkctl & (1 << 8) != 0,
            _ if debug::comms(reg) => self.debug.control & debug::TDCC == 0,
            _ => self.pmu.allows_el0(reg, read),
        }
    }
}

impl State {
    pub fn boot(cpu: u32, affinity: u64, pc: u64, context: u64) -> Self {
        let mut state = State {
            pc,
            cpu,
            regs: Registers {
                pstate: EL1H | DAIF,
                mpidr: affinity | 1 << 31,
                sctlr: 0x30d0_0800,
                ..Default::default()
            },
            ..Default::default()
        };
        state.x[0] = context;
        state
    }

    fn pstate(&mut self, value: u64) {
        if (self.regs.pstate ^ value) & SPSEL != 0 {
            std::mem::swap(&mut self.sp, &mut self.regs.other_sp);
        }
        self.regs.pstate = value & (DAIF | debug::PSTATE_SS | 0xf);
    }

    pub(super) fn enter(&mut self, offset: u64, link: u64) {
        let group = match self.regs.pstate & 0xf {
            0 => 0x400,
            EL1H => 0x200,
            _ => 0,
        };
        self.regs.elr = link;
        self.regs.spsr = self.regs.pstate | u64::from(self.nzcv());
        self.pstate(EL1H | DAIF);
        self.pc = self.regs.vbar + group + offset;
    }

    pub(super) fn fault(&mut self, syndrome: u64, address: u64) {
        self.regs.esr = syndrome;
        self.regs.far = address;
        self.enter(0, self.pc);
    }

    // The ISS reorders the instruction's fields for an EL1 trap.
    fn trap_register(&mut self, i: Insn) {
        // EL0 has no architectural access to privileged registers such as
        // CurrentEL. Without FEAT_IDST this includes the ID registers.
        if i.field(16, 3) != 3 {
            self.fault(IL, 0);
            return;
        }
        let iss = i.field(19, 2) << 20
            | i.field(5, 3) << 17
            | i.field(16, 3) << 14
            | i.field(12, 4) << 10
            | i.rd() << 5
            | i.field(8, 4) << 1
            | i.field(21, 1);
        self.fault(0x18 << 26 | IL | u64::from(iss), 0);
    }

    pub fn complete_mdccsr(&mut self, handled: bool) {
        if !handled && self.regs.user() && !self.regs.allows_el0(debug::MDCCSR, true) {
            self.trap_register(Insn(READ_MDCCSR));
        } else {
            self.pc = self.pc.wrapping_add(4);
        }
    }

    fn zero_block(&mut self, memory: &Memory, va: u64) -> Result<(), (u64, u64)> {
        let user = self.regs.user();
        let base = va & !(ZVA_BYTES as u64 - 1);
        let (mapping, entry) = paging::translate(&self.regs, memory, base, Access::Write, user)
            .map_err(|fault| (fault, va))?;
        // DC ZVA to Device memory raises an alignment fault.
        if self.regs.attributes(entry).0 < 16 {
            return Err((paging::abort(user, Access::Write, 0x21), va));
        }
        self.regs.watch(base, ZVA_BYTES, false)?;
        memory.store(mapping.physical, &[0; ZVA_BYTES]);
        Ok(())
    }

    pub(super) fn read(&self, rt: u32) -> u64 {
        self.x.get(rt as usize).copied().unwrap_or(0)
    }

    pub(super) fn write(&mut self, rt: u32, value: u64) {
        if let Some(x) = self.x.get_mut(rt as usize) {
            *x = value;
        }
    }
}

impl Arm64 {
    pub(super) fn take_interrupt(
        &self,
        state: &mut State,
        signals: &Signals,
        pending: u64,
    ) -> bool {
        let Some(controller) = &self.controller else {
            return false;
        };
        if pending & timer::EXPIRED != 0 {
            self.update_timers(state, signals);
        }
        let lines = controller.pending(state.cpu);
        if lines == 0 {
            // An edge racing the clear must still leave a notification.
            signals.set(PENDING, false);
            if controller.pending(state.cpu) != 0 {
                signals.set(PENDING, true);
            }
            return false;
        }
        let open = lines & !state.regs.pstate;
        if open & FIQ != 0 {
            state.enter(0x100, state.pc);
        } else if open & IRQ != 0 {
            state.enter(0x80, state.pc);
        } else {
            return false;
        }
        true
    }

    pub(super) fn execute(
        &self,
        state: &mut State,
        memory: &Memory,
        i: Insn,
    ) -> Result<bool, Error> {
        let next = state.pc.wrapping_add(4);
        let user = state.regs.user();
        let mut flush = false;
        match i.0 {
            _ if matches!(i.field(25, 4), 6 | 7 | 14 | 15) && state.regs.mode() & FP == 0 => {
                state.fault(7 << 26 | IL, 0);
                return Ok(false);
            }
            word if word & 0xffbe_7c00 == 0x1e28_4000
                || (word & 0x9fbf_ec00 == 0x0e21_e800 && (i.bit(30) || !i.bit(22))) =>
            {
                state.convert(i, true)
            }
            word if word & 0xffff_fc00 == FJCVTZS
                || ((word & 0x8f3f_ec00 == 0x0e21_a800 || word & 0x8fbf_fc00 == 0x0e21_c800)
                    && (i.bit(30) || !(i.bit(28) || i.bit(22))))
                || (word & 0x7fbe_0000 == 0x1e18_0000 && (i.bit(31) || i.bit(15)))
                || (word & 0x8f80_fc00 == 0x0f00_fc00
                    && i.field(21, 2) != 0
                    && (i.bit(30) || !(i.bit(22) || i.bit(28))))
                || (word & 0x7fa0_fc00 == 0x1e20_0000 && matches!(i.rm() & !1, 0 | 4 | 8 | 16)) =>
            {
                state.convert(i, false)
            }
            word if word & 0x3f20_0c00 == 0x3800_0800
                && !matches!((i.field(30, 2), i.field(22, 2)), (3, 2) | (2..=3, 3)) =>
            {
                if let Err((syndrome, address)) = state.unprivileged(memory, i) {
                    state.fault(syndrome, address);
                    return Ok(false);
                }
            }
            word if (word & 0xffa0_0000 == 0xc820_0000 && i.valid_exclusive())
                || (i.bit(30) && i.casp()) =>
            {
                if let Err(fault) = state.exclusive_pair(memory, i) {
                    let address = state.base(i.rn());
                    state.fault(fault, address);
                    return Ok(false);
                }
            }
            0xd503_207f if user => {
                if state.regs.sctlr & (1 << 16) == 0 {
                    state.fault(1 << 26 | IL, 0);
                    return Ok(false);
                }
            }
            0xd69f_03e0 if !user => {
                let saved = state.regs.spsr;
                if !matches!(saved & 0x1f, 0 | 4 | 5) {
                    return Err(Error(format!("illegal A64 exception return to {saved:#x}")));
                }
                state.flags = std::array::from_fn(|n| (saved >> (31 - n) & 1) as u8);
                state.flags[3] ^= state.flags[0];
                state.exclusive_bytes = 0;
                state.pstate(saved);
                state.pc = state.regs.elr;
                return Ok(false);
            }
            word if word & 0xffe0_001f == 0xd400_0001 => {
                state.regs.esr = (0x15 << 26) | IL | u64::from(i.field(5, 16));
                state.enter(0, next);
                return Ok(false);
            }
            word if word & 0xffe0_001f == 0xd420_0000 => {
                state.regs.esr = (0x3c << 26) | IL | u64::from(i.field(5, 16));
                state.enter(0, state.pc);
                return Ok(false);
            }
            word if !user && word & !0xf00 == 0xd503_40df => {
                state.regs.pstate |= u64::from(i.field(8, 4)) << 6
            }
            word if !user && word & !0xf00 == 0xd503_40ff => {
                state.regs.pstate &= !(u64::from(i.field(8, 4)) << 6)
            }
            0xd500_40bf | 0xd500_41bf if !user => {
                state.pstate(4 | (state.regs.pstate & DAIF) | u64::from(i.bit(8)))
            }
            word if word & 0xffc0_0000 == 0xd500_0000 => {
                let reg = i.field(5, 16) as u16;
                if matches!(reg, 0xda20 | 0xda21) && state.regs.mode() & FP == 0 {
                    state.fault(7 << 26 | IL, 0);
                    return Ok(false);
                }
                if user && !state.regs.allows_el0(reg, i.bit(21)) {
                    state.trap_register(i);
                    return Ok(false);
                }
                if reg == debug::MDCCSR && !i.bit(21) {
                    state.fault(IL, 0);
                    return Ok(false);
                }
                if reg == 0x5ba1 && !i.bit(21) {
                    if let Err((fault, address)) = state.zero_block(memory, state.read(i.rd())) {
                        state.fault(fault, address);
                        return Ok(false);
                    }
                } else if i.bit(21) {
                    let Some(value) = self.read_register(state, reg) else {
                        return Err(Error(format!(
                            "unsupported MRS {reg:#x} at {:#x}",
                            state.pc
                        )));
                    };
                    state.write(i.rd(), value);
                } else {
                    let value = state.read(i.rd());
                    flush = self.write_register(state, memory, reg, value)?;
                }
            }
            _ if user || i.0 <= 0xffff => {
                // An unsupported userspace extension must reach the guest's
                // undefined-instruction handler, even when probed speculatively.
                state.fault(IL, 0);
                return Ok(false);
            }
            _ => {
                return Err(Error(format!(
                    "unsupported A64 instruction {:#010x} at {:#x}",
                    i.0, state.pc
                )));
            }
        }
        state.pc = next;
        Ok(flush)
    }

    fn read_register(&self, state: &State, reg: u16) -> Option<u64> {
        let r = &state.regs;
        Some(match reg {
            0xc000 => 0x000f_0000, // MIDR_EL1, software model
            0xc005 => r.mpidr,
            0xc006 => 0,           // REVIDR_EL1
            0xc020 => 0x0100_0011, // ID_AA64PFR0_EL1: GIC, A64 at EL0/1, base FP and SIMD
            0xc028 => 0x10_1106,   // Debugv8, two breakpoints, two watchpoints, PMUv3
            // ID_AA64ISAR0_EL1: FlagM2, DotProd, SM4, SM3, SHA3, RDM, LSE, CRC32, SHA2/512, SHA1, AES/PMULL.
            0xc030 => 0x0020_1111_1021_2120,
            0xc031 => (1 << 52) | (1 << 32) | (2 << 20) | (1 << 12), // I8MM, FRINTTS, RCpc2, JSCVT
            0xc038 => 0x10_0005, // ID_AA64MMFR0_EL1: 48-bit PA, three granules
            0xc008..=0xc01f | 0xc021..=0xc037 | 0xc039..=0xc03f => 0,
            0xc080 => r.sctlr,
            0xc081 => 0, // ACTLR_EL1
            0xc082 => r.cpacr,
            0xc100 | 0xc101 => r.ttbr[usize::from(reg & 1)],
            0xc102 => r.tcr,
            0xc200 => r.spsr,
            0xc201 => r.elr,
            0xc208 if r.pstate & SPSEL != 0 => r.other_sp,
            0xc210 => r.pstate & SPSEL,
            0xc212 => r.pstate & 0xc,
            0xc288 | 0xc289 => 0, // AFSR0_EL1 and AFSR1_EL1
            0xc290 => r.esr,
            0xc300 => r.far,
            0xc3a0 => r.par,
            0xc510 => r.mair,
            0xc518 => 0, // AMAIR_EL1
            0xc600 => r.vbar,
            0xc681 => r.context,
            0xc684 => r.tpidr,
            0xc708 => r.cntkctl,
            // One level of 64 KiB, 4-way instruction and data caches. Windows
            // 10's ReFS stops the system when a processor reports none.
            0xc800 if r.csselr < 2 => 0x001f_e01a,
            0xc801 => 0x0100_0003,
            0xc800 | 0xc807 => 0,
            0xd000 => r.csselr,
            0xd801 => 0xb444_c004, // CTR_EL0, 64-byte lines, coherent I-cache
            0xd807 => {
                u64::from((ZVA_BYTES / 4).ilog2())
                    | (u64::from(r.user() && r.sctlr & DZE == 0) << 4)
            }
            0xda11 => r.pstate & DAIF,
            0xda20 => u64::from(state.fpcr),
            0xda21 => u64::from(state.fpsr),
            0xde83 => r.tpidrro,
            0xdf00 => timer::FREQUENCY,
            0xdf01 | 0xdf02 => state.counter(),
            0xdf10..=0xdf12 | 0xdf18..=0xdf1a => state.read_timer(reg),
            _ if let Some(value) = r.debug.read(reg) => value,
            _ if pmu::Pmu::implements(reg) => r
                .pmu
                .read(reg, pmu::cycles(state.counter(), self.cycle_mhz)),
            _ => self.controller.as_ref()?.read(state.cpu, reg)?,
        })
    }

    fn write_register(
        &self,
        state: &mut State,
        memory: &Memory,
        reg: u16,
        value: u64,
    ) -> Result<bool, Error> {
        let r = &mut state.regs;
        match reg {
            0xc080 => {
                if value & (3 << 24) != 0 {
                    return Err(Error("big-endian A64 memory is unsupported".into()));
                }
                r.sctlr = value;
                return Ok(true);
            }
            0xc082 => r.cpacr = value,
            0xc100 | 0xc101 => {
                r.ttbr[usize::from(reg & 1)] = value;
                memory.switch();
            }
            0xc102 => {
                r.tcr = value;
                return Ok(true);
            }
            0xc200 => r.spsr = value,
            0xc201 => r.elr = value,
            0xc208 if r.pstate & SPSEL != 0 => r.other_sp = value,
            0xc210 => {
                let mode = 4 | (r.pstate & DAIF) | (value & 1);
                state.pstate(mode);
            }
            0xc290 => r.esr = value,
            0xc300 => r.far = value,
            0xc3a0 => r.par = value,
            0xc510 => r.mair = value,
            0xc600 => r.vbar = value & !0x7ff,
            0xc681 => r.context = value,
            0xc684 => r.tpidr = value,
            0xc708 => r.cntkctl = value,
            0xd000 => r.csselr = value,
            0xda11 => r.pstate = (r.pstate & !DAIF) | (value & DAIF),
            0xde83 => r.tpidrro = value,
            0xda20 => state.fpcr = value as u32 & 0x07c0_0000,
            0xda21 => state.fpsr = value as u32 & 0xf800_009f,
            0xdf10..=0xdf12 | 0xdf18..=0xdf1a => {
                state.write_timer(reg, value);
                self.update_timers(state, memory.signals());
            }
            0x43c0..=0x43c3 => {
                let access = if reg & 1 == 0 {
                    Access::Read
                } else {
                    Access::Write
                };
                r.par = match paging::translate(r, memory, value, access, reg & 2 != 0) {
                    Ok((m, entry)) => {
                        let (attr, sh) = r.attributes(entry);
                        (attr << 56) | (m.physical & !0xfff) | (1 << 11) | (1 << 9) | (sh << 7)
                    }
                    Err(fault) => (fault & 63) << 1 | 1,
                };
            }
            0x4418..=0x441f | 0x4438..=0x443f => {
                if reg & 0x20 == 0 {
                    memory.broadcast();
                } else {
                    memory.flush();
                }
            }
            // The translator invalidates translated code on stores. Both
            // caches are coherent and the model has no set/way state.
            0x4388 | 0x43a8 | 0x43b1 | 0x43b2 | 0x43d2 | 0x43f2 | 0x5ba9 | 0x5bd1 | 0x5bd9
            | 0x5bf1 => {}
            0xc081 | 0xc288 | 0xc289 | 0xc518 => {}
            _ if r.debug.write(reg, value) => {}
            _ if pmu::Pmu::implements(reg) => {
                let now = pmu::cycles(state.counter(), self.cycle_mhz);
                state.regs.pmu.write(reg, value, now);
            }
            _ if self
                .controller
                .as_ref()
                .is_some_and(|c| c.write(state.cpu, reg, value)) => {}
            _ => {
                return Err(Error(format!(
                    "unsupported MSR {reg:#x}={value:#x} at {:#x}",
                    state.pc
                )));
            }
        }
        Ok(false)
    }
}
