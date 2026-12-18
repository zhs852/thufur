//! One vCPU of a Hypervisor.framework VM: its run loop, the exceptions it
//! takes for the guest, PSCI, the system registers and MMIO it emulates, and
//! its saved state.
use super::{Cpu, Hvf, Mode, Power, check, ffi, kernel_gic};
use crate::exec::arm::{BACKDOOR_HVC, BACKDOOR_X7};
use crate::report::{self, Severity, Source};
use crate::{
    Error, Result,
    bus::{Backdoor, Io},
    device::system::gic::{self, Gic},
    exec::{Stop, Vcpu},
};
use serde::{Deserialize, Serialize};
use std::ptr;
use thufur_arm64::{debug, pmu};

/// EL1h with DAIF masked, the state firmware entry expects.
const RESET_CPSR: u64 = 0x3c5;
/// EL2h with DAIF masked, where a machine with a virtual EL2 enters.
const RESET_CPSR_EL2: u64 = 0x3c9;
/// What an exception taken to EL1 or EL2 enters: its own stack with DAIF
/// masked.
const EXCEPTION_CPSR: [u64; 2] = [0x3c5, 0x3c9];
/// PSTATE.PAN and PSTATE.SSBS.
const PAN: u64 = 1 << 22;
const SSBS: u64 = 1 << 12;
/// SCTLR_EL1.SPAN and SCTLR_EL1.DSSBS.
const SPAN: u64 = 1 << 23;
const DSSBS: u64 = 1 << 44;
/// An Undefined Instruction exception with a 32-bit instruction.
const UNCATEGORIZED: u64 = 1 << 25;
/// What an exception taken to EL1 or EL2 writes and enters through.
const ELR: [u16; 2] = [0xc201, 0xe201];
const SPSR: [u16; 2] = [0xc200, 0xe200];
const ESR: [u16; 2] = [0xc290, 0xe290];
const FAR: [u16; 2] = [0xc300, 0xe300];
const VBAR: [u16; 2] = [0xc600, 0xe600];
const SCTLR: [u16; 2] = [0xc080, 0xe080];
const HCR_EL2: u16 = 0xe088;
/// HCR_EL2.TGE and HCR_EL2.TEA, which route an external abort from below
/// to EL2.
const TGE: u64 = 1 << 27;
const TEA: u64 = 1 << 37;
/// A synchronous external abort, not on a translation table walk, of a
/// 32-bit instruction: the fault status of data and instruction aborts.
const EXTERNAL_ABORT: u64 = 1 << 25 | 0x10;
/// Write, not read, in a data abort's syndrome.
const WNR: u64 = 1 << 6;
const EC_WFX: u64 = 0x01;
const EC_HVC64: u64 = 0x16;
const EC_SMC64: u64 = 0x17;
const EC_SYSREG: u64 = 0x18;
const EC_INSTRUCTION_ABORT_LOWER: u64 = 0x20;
const EC_DATA_ABORT_LOWER: u64 = 0x24;
/// The physical counter and its self-synchronized view, which trap without
/// the in-kernel GIC.
const CNTPCT_EL0: u16 = 0xdf01;
const CNTPCTSS_EL0: u16 = 0xdf05;

use crate::exec::arm::psci;
/// CNTV_CTL_EL0 ENABLE, IMASK and ISTATUS.
const TIMER_ENABLE: u64 = 1;
const TIMER_ISTATUS: u64 = 0b100;
const TIMER_FIRED: u64 = 0b101;
const TIMER_STATE: u64 = 0b111;
/// ID_AA64PFR1_EL1.SME.
const SME: u64 = 0xf << 24;
/// ID_AA64MMFR1_EL1.LO.
const LIMITED_ORDERING: u64 = 0xf << 16;
/// ID_AA64DFR0_EL1.PMUVer: PMUv3.
const PMU_VERSION: u64 = 0xf << 8;
const PMU_V3: u64 = 1 << 8;

/// EL1 and EL0 system registers that make up a vCPU's architectural context:
/// translation, exception, thread, pointer-authentication and timer state.
const SYS_REGS: [u16; 37] = [
    0xc005, 0xc080, 0xc082, 0xc100, 0xc101, 0xc102, 0xc108, 0xc109, 0xc10a, 0xc10b, 0xc110, 0xc111,
    0xc112, 0xc113, 0xc118, 0xc119, 0xc200, 0xc201, 0xc208, 0xc288, 0xc289, 0xc290, 0xc300, 0xc3a0,
    0xc510, 0xc518, 0xc600, 0xc681, 0xc684, 0xc708, 0xd000, 0xde82, 0xde83, 0xdf19, 0xdf1a, 0xe208,
    0x8012,
];

/// A virtual EL2's system registers, all that a save must keep but the
/// timer value CNTHP_CVAL_EL2 already holds, and the physical timer, which
/// firmware runs on there.
const EL2_REGS: [u16; 26] = [
    0xe708, 0xe711, 0xe712, 0xe703, 0xe08a, 0xe201, 0xe290, 0xe300, 0xe088, 0xe304, 0xe510, 0xe089,
    0xe080, 0xe200, 0xf208, 0xe102, 0xe682, 0xe100, 0xe101, 0xe600, 0xe005, 0xe000, 0xe10a, 0xe108,
    0xdf11, 0xdf12,
];

/// What of `EL2_REGS` configures the levels below and is the same on every
/// processor of a kernel that left EL2: traps, the timer's view,
/// translation, vectors and the processor ID. Each processor's own
/// exception, stack, thread and timer registers are left out.
const EL2_CONFIG: [u16; 14] = [
    0xe708, 0xe703, 0xe08a, 0xe088, 0xe510, 0xe089, 0xe080, 0xe102, 0xe100, 0xe101, 0xe600, 0xe000,
    0xe10a, 0xe108,
];
pub(super) type El2Config = [u64; EL2_CONFIG.len()];
const VMPIDR_EL2: u16 = 0xe005;
/// PSTATE.EL in a program status, and EL1 there.
const EL: u64 = 0b11 << 2;
const EL1: u64 = 0b01 << 2;

const CNTHP_CTL_EL2: u16 = 0xe711;
const CNTHP_CVAL_EL2: u16 = 0xe712;
const CNTP_CTL_EL0: u16 = 0xdf11;
const CNTP_CVAL_EL0: u16 = 0xdf12;

/// The GIC's virtualization control, and the virtual CPU interface of the
/// guest's own guest: ICH_AP0R0, AP1R0, HCR and VMCR, then the list
/// registers, which ICH_VTR_EL2 counts.
const ICH_REGS: [u16; 4] = [0xe640, 0xe648, 0xe658, 0xe65f];
const ICH_VTR: u16 = 0xe659;
const ICH_LR0: u16 = 0xe660;
const ICV_REGS: [u16; 9] = [
    0xc230, 0xc643, 0xc644, 0xc648, 0xc663, 0xc664, 0xc665, 0xc666, 0xc667,
];

/// In-kernel GIC CPU interface registers, which its state blob excludes.
const ICC_REGS: [u16; 9] = [
    0xc230, 0xc643, 0xc644, 0xc648, 0xc663, 0xc664, 0xc665, 0xc666, 0xc667,
];

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VcpuState {
    x: [u64; 31],
    pc: u64,
    cpsr: u64,
    fpcr: u64,
    fpsr: u64,
    q: [u128; 32],
    sys: Vec<u64>,
    /// In-kernel GIC CPU interface; empty with the software GIC.
    icc: Vec<u64>,
    /// The virtual EL2's registers and the GIC's for it; empty without one.
    el2: Vec<u64>,
    power: Power,
    pmu: pmu::Pmu,
    os_lock: debug::OsLock,
}

pub struct HvfVcpu<'a> {
    vm: &'a Hvf,
    index: u32,
    cpu: &'a Cpu,
    id: ffi::hv_vcpu_t,
    exit: *const ffi::hv_vcpu_exit_t,
    /// The software GIC holds the timer interrupt while Hypervisor.framework
    /// keeps the timer masked.
    timer_masked: bool,
    /// SCTLR_EL1 as created, with the MMU and caches off, for CPU_ON.
    reset_sctlr: u64,
    /// SCTLR_EL2 and HCR_EL2 as created, for CPU_ON with a virtual EL2.
    reset_el2: [u64; 2],
    /// The software-GIC path's PMU; the kernel serves it otherwise.
    pmu: pmu::Pmu,
    os_lock: debug::OsLock,
    /// Debug register accesses trap for the backdoor, which keeps the
    /// guest's MDSCR_EL1.TDCC here so that EL0's calls reach it.
    debug_trapped: bool,
    tdcc: bool,
}

impl<'a> HvfVcpu<'a> {
    /// Creates vCPU `index` of `vm` on the calling thread, as it comes out
    /// of reset with what the VM hides of the host's processor.
    pub(super) fn create(vm: &'a Hvf, index: u32, cpu: &'a Cpu) -> Result<Self> {
        let mut recorded = cpu.id.lock().unwrap();
        if recorded.is_some() {
            return Err(Error::Config(format!("vCPU {index} already exists")));
        }
        let (mut id, mut exit) = (0, ptr::null());
        // SAFETY: Both outputs are live locals; a null configuration selects the defaults.
        check("hv_vcpu_create", unsafe {
            ffi::hv_vcpu_create(&mut id, &mut exit, ptr::null_mut())
        })?;
        *recorded = Some(id);
        drop(recorded);
        let mut vcpu = HvfVcpu {
            vm,
            index,
            cpu,
            id,
            exit,
            timer_masked: false,
            reset_sctlr: 0,
            reset_el2: [0; 2],
            pmu: pmu::Pmu::default(),
            os_lock: debug::OsLock::default(),
            debug_trapped: false,
            tdcc: false,
        };
        vcpu.reset_sctlr = vcpu.sys(ffi::HV_SYS_REG_SCTLR_EL1)?;
        if vm.el2 {
            vcpu.reset_el2 = [
                vcpu.sys(ffi::HV_SYS_REG_SCTLR_EL2)?,
                vcpu.sys(ffi::HV_SYS_REG_HCR_EL2)?,
            ];
        }
        // Without a VMM debugger the guest owns the debug registers and
        // exceptions, as Windows Boot Manager's OS Lock reads expect.
        // SAFETY: The vCPU belongs to this thread.
        unsafe {
            check(
                "hv_vcpu_set_trap_debug_exceptions",
                ffi::hv_vcpu_set_trap_debug_exceptions(id, false),
            )?;
            check(
                "hv_vcpu_set_trap_debug_reg_accesses",
                ffi::hv_vcpu_set_trap_debug_reg_accesses(id, false),
            )?;
        }
        vcpu.set_sys(ffi::HV_SYS_REG_MPIDR_EL1, gic::affinity(index))?;
        // Streaming SVE state is outside the saved context, so guests see no SME.
        let features = vcpu.sys(ffi::HV_SYS_REG_ID_AA64PFR1_EL1)?;
        if features & SME != 0 {
            vcpu.set_sys(ffi::HV_SYS_REG_ID_AA64PFR1_EL1, features & !SME)?;
        }
        // Limited ordering regions' registers trap and have no state here, so
        // guests see none; Linux at EL2 writes LORC_EL1 where it finds them.
        let memory = vcpu.sys(ffi::HV_SYS_REG_ID_AA64MMFR1_EL1)?;
        if memory & LIMITED_ORDERING != 0 {
            vcpu.set_sys(ffi::HV_SYS_REG_ID_AA64MMFR1_EL1, memory & !LIMITED_ORDERING)?;
        }
        let debug = vcpu.sys(ffi::HV_SYS_REG_ID_AA64DFR0_EL1)?;
        vcpu.set_sys(
            ffi::HV_SYS_REG_ID_AA64DFR0_EL1,
            debug & !PMU_VERSION | PMU_V3,
        )?;
        Ok(vcpu)
    }
}

impl HvfVcpu<'_> {
    fn reg(&self, reg: u32) -> Result<u64> {
        let mut value = 0;
        // SAFETY: The output is a live local and the vCPU belongs to this thread.
        check("hv_vcpu_get_reg", unsafe {
            ffi::hv_vcpu_get_reg(self.id, reg, &mut value)
        })?;
        Ok(value)
    }

    fn set_reg(&self, reg: u32, value: u64) -> Result<()> {
        // SAFETY: The vCPU belongs to this thread.
        check("hv_vcpu_set_reg", unsafe {
            ffi::hv_vcpu_set_reg(self.id, reg, value)
        })
    }

    fn sys(&self, reg: u16) -> Result<u64> {
        let mut value = 0;
        // SAFETY: The output is a live local and the vCPU belongs to this thread.
        check("hv_vcpu_get_sys_reg", unsafe {
            ffi::hv_vcpu_get_sys_reg(self.id, reg, &mut value)
        })?;
        Ok(value)
    }

    fn set_sys(&self, reg: u16, value: u64) -> Result<()> {
        // SAFETY: The vCPU belongs to this thread.
        check("hv_vcpu_set_sys_reg", unsafe {
            ffi::hv_vcpu_set_sys_reg(self.id, reg, value)
        })
    }

    fn advance(&self) -> Result<()> {
        self.set_reg(ffi::HV_REG_PC, self.reg(ffi::HV_REG_PC)? + 4)
    }

    /// Takes a synchronous exception with `syndrome` at the current
    /// instruction, as the guest's own trap would.
    fn undefined(&self, syndrome: u64) -> Result<()> {
        self.take(self.level(false)?, syndrome, None)
    }

    /// The level that takes a synchronous exception from where the vCPU
    /// runs, EL1 (0) or EL2 (1): a guest hypervisor takes its own, and its
    /// guests' where HCR_EL2 routes them there, as TEA does `external`
    /// aborts.
    fn level(&self, external: bool) -> Result<usize> {
        let current = self.reg(ffi::HV_REG_CPSR)? >> 2 & 3;
        Ok(match current {
            _ if !self.vm.el2 => 0,
            2 => 1,
            _ => {
                let hcr = self.sys(HCR_EL2)?;
                usize::from(external && hcr & TEA != 0 || current == 0 && hcr & TGE != 0)
            }
        })
    }

    /// Takes a synchronous exception with `syndrome`, and the fault address
    /// `far` if it has one, at the current instruction to EL1 (`level` 0)
    /// or EL2 (1), neither below where the vCPU runs.
    fn take(&self, level: usize, syndrome: u64, far: Option<u64>) -> Result<()> {
        let cpsr = self.reg(ffi::HV_REG_CPSR)?;
        // From below, or from this level on SP_EL0 or on its own stack.
        let vector = match (cpsr >> 2 & 3) as usize <= level {
            true => 0x400,
            false if cpsr & 1 == 0 => 0,
            false => 0x200,
        };
        let sctlr = self.sys(SCTLR[level])?;
        let mut entered = EXCEPTION_CPSR[level];
        // EL2 keeps PAN as it was, short of a host running its EL0 there.
        entered |= match level {
            0 if sctlr & SPAN == 0 => PAN,
            0 => 0,
            _ => cpsr & PAN,
        };
        if sctlr & DSSBS != 0 {
            entered |= SSBS;
        }
        self.set_sys(ELR[level], self.reg(ffi::HV_REG_PC)?)?;
        self.set_sys(SPSR[level], cpsr)?;
        self.set_sys(ESR[level], syndrome)?;
        if let Some(far) = far {
            self.set_sys(FAR[level], far)?;
        }
        self.set_reg(ffi::HV_REG_PC, self.sys(VBAR[level])? + vector)?;
        self.set_reg(ffi::HV_REG_CPSR, entered)
    }

    /// Takes a synchronous external abort for an access of exception class
    /// `class`, as taken from below, to guest physical `address`, where the
    /// machine has nothing: what a bus with no device to answer raises. The
    /// guest then reports its own fault instead of the machine ending.
    fn stray(&self, class: u64, syndrome: u64, address: u64, far: u64) -> Result<()> {
        let current = (self.reg(ffi::HV_REG_CPSR)? >> 2 & 3) as usize;
        let level = self.level(true)?;
        let access = match (class, syndrome & WNR != 0) {
            (EC_INSTRUCTION_ABORT_LOWER, _) => "runs",
            (_, true) => "writes",
            (_, false) => "reads",
        };
        let pc = self.reg(ffi::HV_REG_PC)?;
        report::report(
            Source::Vmm,
            Severity::Warning,
            "The guest reached an address where the machine has nothing and took an external abort",
            Some(format!("The guest {access} {address:#x} at {pc:#x}.")),
        );
        // An abort from the level that takes it has the class after the one
        // from below.
        let class = class + u64::from(current == level + 1);
        let write = match class >= EC_DATA_ABORT_LOWER {
            true => syndrome & WNR,
            false => 0,
        };
        self.take(level, class << 26 | EXTERNAL_ABORT | write, Some(far))
    }

    /// Answers a VMware backdoor call in x0–x7; false when it is none.
    fn backdoor(&self, backdoor: &Backdoor) -> Result<bool> {
        let mut registers = [0; 8];
        for (reg, value) in (0..).zip(&mut registers) {
            *value = self.reg(reg)?;
        }
        if !backdoor(&mut registers) {
            return Ok(false);
        }
        for (reg, &value) in (0..).zip(&registers) {
            self.set_reg(reg, value)?;
        }
        Ok(true)
    }

    /// Traps debug register accesses for the backdoor, keeping the guest's
    /// TDCC apart from the hardware's.
    fn trap_debug(&mut self) -> Result<()> {
        // SAFETY: The vCPU belongs to this thread.
        check("hv_vcpu_set_trap_debug_reg_accesses", unsafe {
            ffi::hv_vcpu_set_trap_debug_reg_accesses(self.id, true)
        })?;
        self.debug_trapped = true;
        self.split_tdcc()
    }

    /// Takes TDCC back from the hardware's MDSCR_EL1, where a guest at
    /// virtual EL2 puts it with no trap: its writes to EL1's registers go to
    /// memory, and Hypervisor.framework loads them, after which EL0's
    /// backdoor calls would trap to the guest's kernel instead.
    fn reclaim_tdcc(&mut self) -> Result<()> {
        let mdscr = self.sys(debug::MDSCR)?;
        if mdscr & debug::TDCC != 0 {
            self.tdcc = true;
            self.set_sys(debug::MDSCR, mdscr & !debug::TDCC)?;
        }
        Ok(())
    }

    fn split_tdcc(&mut self) -> Result<()> {
        let mdscr = self.sys(debug::MDSCR)?;
        self.tdcc = mdscr & debug::TDCC != 0;
        self.set_sys(debug::MDSCR, mdscr & !debug::TDCC)
    }

    fn el0(&self) -> Result<bool> {
        Ok(self.reg(ffi::HV_REG_CPSR)? & 0xf == 0)
    }

    /// Before each run with the software GIC: hands it the timer level while
    /// Hypervisor.framework keeps the timer masked, unmasks the timer once the
    /// guest has handled it, and presents the GIC's IRQ and FIQ outputs.
    fn signal(&mut self, gic: &Gic) -> Result<()> {
        if self.timer_masked {
            let fired = self.sys(ffi::HV_SYS_REG_CNTV_CTL_EL0)? & TIMER_STATE == TIMER_FIRED;
            gic.set_private(self.index, gic::VIRTUAL_TIMER, fired);
            if !fired {
                // SAFETY: The vCPU belongs to this thread.
                check("hv_vcpu_set_vtimer_mask", unsafe {
                    ffi::hv_vcpu_set_vtimer_mask(self.id, false)
                })?;
                self.timer_masked = false;
            }
        }
        let signal = gic.signal(self.index);
        for (kind, pending) in [
            (ffi::HV_INTERRUPT_TYPE_IRQ, signal.irq),
            (ffi::HV_INTERRUPT_TYPE_FIQ, signal.fiq),
        ] {
            // SAFETY: The vCPU belongs to this thread.
            check("hv_vcpu_set_pending_interrupt", unsafe {
                ffi::hv_vcpu_set_pending_interrupt(self.id, kind, pending)
            })?;
        }
        Ok(())
    }

    /// Waits in WFI for the software GIC; the in-kernel GIC never traps it.
    fn wait(&self, gic: &Gic) -> Result<()> {
        let timer = self.sys(ffi::HV_SYS_REG_CNTV_CTL_EL0)?;
        let timeout = if timer & 0b11 == TIMER_ENABLE {
            Some(
                self.vm
                    .clock
                    .until(self.sys(ffi::HV_SYS_REG_CNTV_CVAL_EL0)?),
            )
        } else {
            None
        };
        self.cpu.idle(
            || gic.signal(self.index).any() || self.vm.stopper.requested(),
            timeout,
        );
        Ok(())
    }

    /// Waits while the vCPU is off and starts it once CPU_ON arrives; false
    /// when a stop request ends the wait.
    fn power_on(&mut self) -> Result<bool> {
        let mut state = self.cpu.state.lock().unwrap();
        loop {
            match state.power {
                Power::On => return Ok(true),
                Power::Pending { .. } => {
                    drop(state);
                    self.start_pending()?;
                    return Ok(true);
                }
                Power::Off if self.vm.stopper.requested() => return Ok(false),
                Power::Off => state = self.cpu.wake.wait(state).unwrap(),
            }
        }
    }

    /// Starts the vCPU where an accepted CPU_ON or a wake from
    /// SYSTEM_SUSPEND left it pending.
    fn start_pending(&mut self) -> Result<()> {
        let mut state = self.cpu.state.lock().unwrap();
        let Power::Pending { pc, context } = state.power else {
            return Ok(());
        };
        state.power = Power::On;
        let handover = state.handover.take();
        drop(state);
        // PSCI starts the vCPU with the MMU and caches off, at its highest
        // level unless its caller handed EL2's configuration down.
        self.set_sys(ffi::HV_SYS_REG_SCTLR_EL1, self.reset_sctlr)?;
        if self.vm.el2 {
            self.set_sys(ffi::HV_SYS_REG_SCTLR_EL2, self.reset_el2[0])?;
            self.set_sys(ffi::HV_SYS_REG_HCR_EL2, self.reset_el2[1])?;
        }
        self.set_sys(ffi::HV_SYS_REG_CNTV_CTL_EL0, 0)?;
        Vcpu::set_entry(self, pc, context)?;
        if let Some(config) = handover {
            for (&reg, value) in EL2_CONFIG.iter().zip(config) {
                self.set_sys(reg, value)?;
            }
            self.set_sys(VMPIDR_EL2, self.sys(ffi::HV_SYS_REG_MPIDR_EL1)?)?;
            self.set_reg(ffi::HV_REG_CPSR, RESET_CPSR)?;
        }
        Ok(())
    }

    fn cpu_on(&self, affinity: u64, pc: u64, context: u64) -> Result<u64> {
        let Some(cpu) = self.vm.cpu_by_affinity(affinity) else {
            return Ok(psci::INVALID_PARAMETERS);
        };
        let mut state = cpu.state.lock().unwrap();
        Ok(match state.power {
            Power::On => psci::ALREADY_ON,
            Power::Pending { .. } => psci::ON_PENDING,
            Power::Off => {
                state.handover = self.handover()?;
                state.power = Power::Pending { pc, context };
                cpu.wake.notify_one();
                psci::SUCCESS
            }
        })
    }

    /// This vCPU's EL2 configuration when it calls CPU_ON from EL1 on a
    /// machine that starts vCPUs there, for the vCPU it starts to enter EL1
    /// under.
    ///
    /// PSCI 1.0 section 6.4 starts a processor at the highest level whatever
    /// its caller's; this departs from it on purpose. Windows without its
    /// hypervisor leaves EL2 for good and brings such a processor down
    /// through boot loader code its hibernation image leaves out, so resumed
    /// it cannot use a processor that starts at EL2. Its hypervisor calls
    /// from EL2 and gets EL2. Linux calls from EL1 with its own code at EL2
    /// and gives up KVM unless every processor starts there, so the machine
    /// chooses.
    fn handover(&self) -> Result<Option<El2Config>> {
        if !self.vm.el1_start || self.reg(ffi::HV_REG_CPSR)? & EL != EL1 {
            return Ok(None);
        }
        let mut config = [0; EL2_CONFIG.len()];
        for (value, &reg) in config.iter_mut().zip(&EL2_CONFIG) {
            *value = self.sys(reg)?;
        }
        Ok(Some(config))
    }

    /// SYSTEM_SUSPEND from the last vCPU on: the machine sleeps until the
    /// host wakes it, or an interrupt the guest left enabled does on the
    /// software GIC, and this vCPU then starts at `pc` as from CPU_ON. A stop
    /// while asleep leaves the call to be made again, so a paused, saved or
    /// restored machine sleeps on.
    fn system_suspend(&mut self, pc: u64, context: u64) -> Result<Option<Stop>> {
        let alone = self.vm.cpus.0.iter().enumerate().all(|(index, cpu)| {
            index == self.index as usize || cpu.state.lock().unwrap().power == Power::Off
        });
        if !alone {
            self.set_reg(0, psci::DENIED)?;
            return Ok(None);
        }
        let (sleep, stopper) = (&self.vm.sleep, &self.vm.stopper);
        let interrupt = || match &self.vm.mode {
            Mode::Emulated(gic) => gic.signal(self.index).any(),
            Mode::Kernel(_) => false,
        };
        let ready = || !sleep.asleep() || stopper.requested() || interrupt();
        sleep.set(true);
        while !ready() {
            self.cpu.idle(ready, None);
        }
        sleep.set(false);
        if stopper.requested() {
            // HVC and SMC both stop past the call.
            let pc = self.reg(ffi::HV_REG_PC)?;
            self.set_reg(ffi::HV_REG_PC, pc - 4)?;
        } else {
            self.cpu.state.lock().unwrap().power = Power::Pending { pc, context };
        }
        Ok(None)
    }

    /// Handles a PSCI or SMCCC call; returns a stop for SYSTEM_OFF and
    /// SYSTEM_RESET.
    fn psci(&mut self) -> Result<Option<Stop>> {
        let function = self.reg(0)? & 0xffff_ffff;
        let wide = function & psci::SMC64 != 0;
        let arg = |vcpu: &Self, reg| {
            vcpu.reg(reg)
                .map(|value| if wide { value } else { value & 0xffff_ffff })
        };
        let result = match function & !psci::SMC64 {
            psci::SMCCC_VERSION | psci::VERSION if !wide => psci::VERSION_1_1,
            psci::FEATURES if !wide => psci::features(arg(self, 1)?, true),
            psci::TRNG_VERSION..=psci::TRNG_RND => {
                let (status, words) = psci::trng(function, self.reg(1)?);
                if let Some(words) = words {
                    for (reg, word) in (1..).zip(words) {
                        self.set_reg(reg, word)?;
                    }
                }
                status
            }
            psci::MIGRATE_INFO_TYPE if !wide => psci::NO_TRUSTED_OS,
            psci::SYSTEM_OFF if !wide => return Ok(Some(Stop::PowerOff)),
            psci::SYSTEM_RESET if !wide => return Ok(Some(Stop::Reset)),
            psci::SYSTEM_SUSPEND => return self.system_suspend(arg(self, 1)?, arg(self, 2)?),
            // A standby or power-down request may return at once, as from standby.
            psci::CPU_SUSPEND => {
                if let Mode::Emulated(gic) = &self.vm.mode {
                    self.wait(gic)?;
                }
                psci::SUCCESS
            }
            psci::CPU_OFF if !wide => {
                self.cpu.state.lock().unwrap().power = Power::Off;
                return Ok(None);
            }
            psci::CPU_ON => self.cpu_on(arg(self, 1)?, arg(self, 2)?, arg(self, 3)?)?,
            psci::AFFINITY_INFO if arg(self, 2)? != 0 => psci::INVALID_PARAMETERS,
            psci::AFFINITY_INFO => match self.vm.cpu_by_affinity(arg(self, 1)?) {
                Some(cpu) => match cpu.state.lock().unwrap().power {
                    Power::On => 0,
                    Power::Off => 1,
                    Power::Pending { .. } => 2,
                },
                None => psci::INVALID_PARAMETERS,
            },
            _ => psci::NOT_SUPPORTED,
        };
        self.set_reg(0, result)?;
        Ok(None)
    }

    /// Returns a stop for exceptions that end the run.
    fn exception(
        &mut self,
        exception: &ffi::hv_vcpu_exit_exception_t,
        io: &mut Io,
    ) -> Result<Option<Stop>> {
        let (syndrome, address) = (exception.syndrome, exception.physical_address);
        match syndrome >> 26 {
            // A write to mapped memory retries.
            EC_DATA_ABORT_LOWER if self.vm.mapped_write(syndrome, address)? => {}
            EC_DATA_ABORT_LOWER
                if crate::exec::arm::mmio(
                    syndrome,
                    address,
                    io,
                    |reg| self.reg(reg),
                    |reg, value| self.set_reg(reg, value),
                )? =>
            {
                self.advance()?
            }
            class @ (EC_DATA_ABORT_LOWER | EC_INSTRUCTION_ABORT_LOWER) => {
                self.stray(class, syndrome, address, exception.virtual_address)?;
            }
            EC_SYSREG => {
                if self.system_register(syndrome, io)? {
                    self.advance()?;
                }
            }
            EC_WFX => {
                self.advance()?;
                // WFE only yields.
                if syndrome & 1 == 0
                    && let Mode::Emulated(gic) = &self.vm.mode
                {
                    self.wait(gic)?;
                }
            }
            // HVC returns to the next instruction; PSCI uses the SMC calling convention.
            EC_HVC64
                if syndrome & 0xffff == u64::from(BACKDOOR_HVC)
                    && let Some(backdoor) = &io.backdoor
                    && self.backdoor(backdoor)? => {}
            EC_HVC64 => return self.psci(),
            // With a virtual EL2 its HVC is the guest's own, and the conduit is SMC,
            // which stops at itself.
            EC_SMC64 if self.vm.el2 => {
                self.advance()?;
                return self.psci();
            }
            // The conduit is HVC; an SMC reaches no firmware and returns past itself.
            EC_SMC64 => {
                self.set_reg(0, psci::NOT_SUPPORTED)?;
                self.advance()?;
            }
            class => {
                return Err(Error::Guest(format!(
                    "unhandled exception class {class:#x}, syndrome {syndrome:#x}"
                )));
            }
        }
        Ok(None)
    }

    /// Emulates a trapped MSR or MRS: the software GIC's CPU interface, the
    /// debug registers the backend owns and, with the backdoor, every debug
    /// register. Returns false when it took an exception to the guest
    /// instead.
    fn system_register(&mut self, syndrome: u64, io: &Io) -> Result<bool> {
        let field = |shift: u32, mask: u64| (syndrome >> shift & mask) as u16;
        let reg = field(20, 3) << 14
            | field(14, 7) << 11
            | field(10, 0xf) << 7
            | field(1, 0xf) << 3
            | field(17, 7);
        let rt = (syndrome >> 5 & 0x1f) as u32;
        let read = syndrome & 1 != 0;
        if let Some(backdoor) = &io.backdoor {
            // A call reads MDCCSR_EL0 into XZR with x7 naming the backdoor,
            // from EL0 too although the guest set TDCC.
            if read
                && rt == 31
                && reg == debug::MDCCSR
                && self.reg(7)? == BACKDOOR_X7
                && self.backdoor(backdoor)?
            {
                return Ok(true);
            }
            if !read && reg == debug::MDCCSR {
                self.undefined(UNCATEGORIZED)?;
                return Ok(false);
            }
            if debug::comms(reg) && self.tdcc && self.el0()? {
                self.undefined(syndrome)?;
                return Ok(false);
            }
            if reg == debug::MDSCR {
                if read {
                    let tdcc = if self.tdcc { debug::TDCC } else { 0 };
                    let value = self.sys(reg)? & !debug::TDCC | tdcc;
                    if rt != 31 {
                        self.set_reg(rt, value)?;
                    }
                } else {
                    let value = if rt == 31 { 0 } else { self.reg(rt)? };
                    self.tdcc = value & debug::TDCC != 0;
                    self.set_sys(reg, value & !debug::TDCC)?;
                }
                return Ok(true);
            }
        }
        let handled = match &self.vm.mode {
            _ if read && let Some(value) = self.os_lock.read(reg) => {
                if rt != 31 {
                    self.set_reg(rt, value)?;
                }
                true
            }
            _ if !read
                && self
                    .os_lock
                    .write(reg, if rt == 31 { 0 } else { self.reg(rt)? }) =>
            {
                true
            }
            // A guest hypervisor switches MDCCINT_EL1 even without the
            // backdoor. Like the EL2 registers, it traps but lives in HVF.
            _ if debug::native(reg) || self.vm.el2 && EL2_REGS.contains(&reg) => {
                if !read {
                    self.set_sys(reg, if rt == 31 { 0 } else { self.reg(rt)? })?;
                } else if rt != 31 {
                    self.set_reg(rt, self.sys(reg)?)?;
                }
                true
            }
            // The guest sees no counter offset: physical equals virtual.
            _ if read && matches!(reg, CNTPCT_EL0 | CNTPCTSS_EL0) => {
                if rt != 31 {
                    self.set_reg(rt, self.vm.clock.now())?;
                }
                true
            }
            _ if pmu::Pmu::implements(reg) => {
                let now = pmu::cycles(self.vm.clock.nanoseconds(), self.vm.cycle_mhz);
                if read {
                    if rt != 31 {
                        self.set_reg(rt, self.pmu.read(reg, now))?;
                    }
                } else {
                    let value = if rt == 31 { 0 } else { self.reg(rt)? };
                    self.pmu.write(reg, value, now);
                }
                true
            }
            Mode::Emulated(gic) if read => match gic.read_register(self.index, reg) {
                Some(value) if rt != 31 => self.set_reg(rt, value).map(|()| true)?,
                Some(_) => true,
                None => false,
            },
            Mode::Emulated(gic) => {
                let value = if rt == 31 { 0 } else { self.reg(rt)? };
                gic.write_register(self.index, reg, value)
            }
            Mode::Kernel(_) => false,
        };
        if handled {
            return Ok(true);
        }
        // The backdoor also traps the remaining debug registers, which
        // read as zero and ignore writes.
        if io.backdoor.is_some() && reg >> 14 == 2 {
            if read && rt != 31 {
                self.set_reg(rt, 0)?;
            }
            return Ok(true);
        }
        // A register the machine lacks is undefined, as on a processor
        // without it.
        let (access, pc) = (
            if read { "reads" } else { "writes" },
            self.reg(ffi::HV_REG_PC)?,
        );
        report::report(
            Source::Vmm,
            Severity::Warning,
            "The guest used a system register the machine lacks and took an undefined instruction exception",
            Some(format!(
                "The guest {access} system register {reg:#06x} at {pc:#x}."
            )),
        );
        self.undefined(UNCATEGORIZED)?;
        Ok(false)
    }

    fn list_registers(&self) -> Result<u16> {
        let mut vtr = 0;
        // SAFETY: The output is a live local and the vCPU belongs to this thread.
        check("hv_gic_get_ich_reg", unsafe {
            (kernel_gic().get_ich_reg)(self.id, ICH_VTR, &mut vtr)
        })?;
        Ok((vtr & 0x1f) as u16 + 1)
    }

    fn save_el2(&self) -> Result<Vec<u64>> {
        if !self.vm.el2 {
            return Ok(Vec::new());
        }
        let api = kernel_gic();
        // A timer's ISTATUS follows from its compare value.
        let mut state = EL2_REGS
            .iter()
            .map(|&reg| match reg {
                CNTHP_CTL_EL2 | CNTP_CTL_EL0 => self.sys(reg).map(|value| value & !TIMER_ISTATUS),
                reg => self.sys(reg),
            })
            .collect::<Result<Vec<_>>>()?;
        let lists = ICH_LR0..ICH_LR0 + self.list_registers()?;
        for reg in ICH_REGS.into_iter().chain(lists) {
            let mut value = 0;
            // SAFETY: The output is a live local and the vCPU belongs to this thread.
            check("hv_gic_get_ich_reg", unsafe {
                (api.get_ich_reg)(self.id, reg, &mut value)
            })?;
            state.push(value);
        }
        for reg in ICV_REGS {
            let mut value = 0;
            // SAFETY: The output is a live local and the vCPU belongs to this thread.
            check("hv_gic_get_icv_reg", unsafe {
                (api.get_icv_reg)(self.id, reg, &mut value)
            })?;
            state.push(value);
        }
        Ok(state)
    }

    fn restore_el2(&self, state: &[u64]) -> Result<()> {
        if !self.vm.el2 {
            return if state.is_empty() {
                Ok(())
            } else {
                Err(Error::State("vCPU state from another configuration".into()))
            };
        }
        let api = kernel_gic();
        let lists = ICH_LR0..ICH_LR0 + self.list_registers()?;
        let ich = ICH_REGS.len() + lists.len();
        if state.len() != EL2_REGS.len() + ich + ICV_REGS.len() {
            return Err(Error::State("vCPU state from another configuration".into()));
        }
        // Enter EL2 before restoring the saved PSTATE. Otherwise HVF can
        // consume an EL1 hypercall (including Linux's nVHE calls) itself.
        self.set_reg(ffi::HV_REG_CPSR, RESET_CPSR_EL2)?;
        let (sys, gic) = state.split_at(EL2_REGS.len());
        let (ich_state, icv_state) = gic.split_at(ich);
        for (&reg, &value) in EL2_REGS.iter().zip(sys) {
            self.set_sys(reg, value)?;
        }
        for (reg, &value) in ICH_REGS.into_iter().chain(lists).zip(ich_state) {
            // SAFETY: The vCPU belongs to this thread.
            check("hv_gic_set_ich_reg", unsafe {
                (api.set_ich_reg)(self.id, reg, value)
            })?;
        }
        for (&reg, &value) in ICV_REGS.iter().zip(icv_state) {
            // SAFETY: The vCPU belongs to this thread.
            check("hv_gic_set_icv_reg", unsafe {
                (api.set_icv_reg)(self.id, reg, value)
            })?;
        }
        Ok(())
    }

    fn kernel_gic(&self) -> Option<&'static ffi::Gic> {
        matches!(self.vm.mode, Mode::Kernel(_)).then(kernel_gic)
    }
}

impl Vcpu for HvfVcpu<'_> {
    type State = VcpuState;

    /// Starts execution at the highest level with interrupts masked and
    /// `context` in x0.
    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        self.set_reg(0, context)?;
        self.set_reg(ffi::HV_REG_PC, pc)?;
        self.set_reg(
            ffi::HV_REG_CPSR,
            if self.vm.el2 {
                RESET_CPSR_EL2
            } else {
                RESET_CPSR
            },
        )
    }

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        // SAFETY: The vCPU belongs to this thread.
        check("hv_vcpu_set_vtimer_offset", unsafe {
            ffi::hv_vcpu_set_vtimer_offset(self.id, self.vm.clock.offset())
        })?;
        // A sleeping EL2 wakes at the deadline these set under the old offset.
        if self.vm.el2 {
            for reg in [CNTHP_CVAL_EL2, CNTP_CVAL_EL0] {
                self.set_sys(reg, self.sys(reg)?)?;
            }
        }
        if io.backdoor.is_some() && !self.debug_trapped {
            self.trap_debug()?;
        }
        loop {
            if self.vm.stopper.requested() || !self.power_on()? {
                return Ok(Stop::Requested);
            }
            if let Mode::Emulated(gic) = &self.vm.mode {
                self.signal(gic)?;
            }
            if self.debug_trapped && self.vm.el2 {
                self.reclaim_tdcc()?;
            }
            // SAFETY: The vCPU belongs to this thread.
            check("hv_vcpu_run", unsafe { ffi::hv_vcpu_run(self.id) })?;
            // SAFETY: Hypervisor.framework owns the exit record for the vCPU's lifetime
            // and has filled it in for the run that just returned.
            let exit = unsafe { &*self.exit };
            match (exit.reason, &self.vm.mode) {
                (ffi::HV_EXIT_REASON_CANCELED, _) => {}
                (ffi::HV_EXIT_REASON_EXCEPTION, _) => {
                    if let Some(stop) = self.exception(&exit.exception, io)? {
                        return Ok(stop);
                    }
                }
                // Hypervisor.framework masks the timer until it is unmasked again;
                // the next signal hands its level to the GIC.
                (ffi::HV_EXIT_REASON_VTIMER_ACTIVATED, Mode::Emulated(_)) => {
                    self.timer_masked = true;
                }
                (reason, _) => {
                    return Err(Error::Guest(format!("unhandled exit reason {reason}")));
                }
            }
        }
    }

    fn save(&mut self) -> Result<VcpuState> {
        self.start_pending()?;
        let mut x = [0; 31];
        for (reg, value) in (0..).zip(&mut x) {
            *value = self.reg(reg)?;
        }
        let mut q = [0; 32];
        for (reg, value) in (0..).zip(&mut q) {
            let mut bytes = [0; 16];
            // SAFETY: The output is a live local and the vCPU belongs to this thread.
            check("hv_vcpu_get_simd_fp_reg", unsafe {
                ffi::hv_vcpu_get_simd_fp_reg(self.id, reg, &mut bytes)
            })?;
            *value = u128::from_le_bytes(bytes);
        }
        let mut icc = Vec::new();
        if let Some(api) = self.kernel_gic() {
            for reg in ICC_REGS {
                let mut value = 0;
                // SAFETY: The output is a live local and the vCPU belongs to this thread.
                check("hv_gic_get_icc_reg", unsafe {
                    (api.get_icc_reg)(self.id, reg, &mut value)
                })?;
                icc.push(value);
            }
        }
        Ok(VcpuState {
            x,
            pc: self.reg(ffi::HV_REG_PC)?,
            cpsr: self.reg(ffi::HV_REG_CPSR)?,
            fpcr: self.reg(ffi::HV_REG_FPCR)?,
            fpsr: self.reg(ffi::HV_REG_FPSR)?,
            q,
            // MDSCR_EL1 as the guest sees it.
            sys: SYS_REGS
                .iter()
                .map(|&reg| match reg {
                    debug::MDSCR if self.tdcc => self.sys(reg).map(|value| value | debug::TDCC),
                    reg => self.sys(reg),
                })
                .collect::<Result<_>>()?,
            icc,
            el2: self.save_el2()?,
            power: self.cpu.state.lock().unwrap().power,
            pmu: self.pmu.clone(),
            os_lock: self.os_lock.clone(),
        })
    }

    fn restore(&mut self, state: &VcpuState) -> Result<()> {
        let api = self.kernel_gic();
        let icc = if api.is_some() { ICC_REGS.len() } else { 0 };
        if state.sys.len() != SYS_REGS.len() || state.icc.len() != icc {
            return Err(Error::State("vCPU state from another configuration".into()));
        }
        for (&reg, &value) in SYS_REGS.iter().zip(&state.sys) {
            self.set_sys(reg, value)?;
        }
        self.restore_el2(&state.el2)?;
        for (reg, &value) in (0..).zip(&state.x) {
            self.set_reg(reg, value)?;
        }
        for (reg, value) in [
            (ffi::HV_REG_PC, state.pc),
            (ffi::HV_REG_CPSR, state.cpsr),
            (ffi::HV_REG_FPCR, state.fpcr),
            (ffi::HV_REG_FPSR, state.fpsr),
        ] {
            self.set_reg(reg, value)?;
        }
        for (reg, &value) in (0..).zip(&state.q) {
            // SAFETY: The vCPU belongs to this thread.
            check("hv_vcpu_set_simd_fp_reg", unsafe {
                ffi::set_simd_fp_reg(self.id, reg, value.to_le_bytes())
            })?;
        }
        let mut cpu = self.cpu.state.lock().unwrap();
        cpu.power = state.power;
        cpu.handover = None;
        drop(cpu);
        self.pmu = state.pmu.clone();
        self.os_lock = state.os_lock.clone();
        if self.debug_trapped {
            self.split_tdcc()?;
        }
        if let Some(api) = api {
            for (&reg, &value) in ICC_REGS.iter().zip(&state.icc) {
                // SAFETY: The vCPU belongs to this thread.
                check("hv_gic_set_icc_reg", unsafe {
                    (api.set_icc_reg)(self.id, reg, value)
                })?;
            }
        } else {
            // The saved GIC may hold the timer's level from a masked timer;
            // the next signal reads the timer again and unmasks it if idle.
            // SAFETY: The vCPU belongs to this thread.
            check("hv_vcpu_set_vtimer_mask", unsafe {
                ffi::hv_vcpu_set_vtimer_mask(self.id, true)
            })?;
            self.timer_masked = true;
        }
        Ok(())
    }
}

impl Drop for HvfVcpu<'_> {
    fn drop(&mut self) {
        *self.cpu.id.lock().unwrap() = None;
        // SAFETY: The vCPU is not Send, so this runs on its creating thread.
        let code = unsafe { ffi::hv_vcpu_destroy(self.id) };
        debug_assert_eq!(code, 0, "hv_vcpu_destroy failed");
    }
}
