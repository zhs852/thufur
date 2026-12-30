use super::{Emulator, Partition};
use crate::{
    Error, Result,
    bus::Io,
    device::vmport,
    exec::{Stop, whp::vcpu::Processor, x86},
};
use std::sync::atomic::Ordering;
use thufur_x86::msr::PLATFORM_ID;
use windows_sys::Win32::{
    Foundation::{ERROR_HV_INVALID_PARAMETER, WHV_E_INVALID_VP_REGISTER_NAME},
    System::Hypervisor::*,
};

const IN32: u32 = 4 << 1;
const DIRECTION_SIZE_STRING: u32 = 0x1f;

pub(super) fn real_mode_cs(base: u32, selector: u16) -> u128 {
    u128::from(base) | 0xffff << 64 | u128::from(selector) << 96 | 0x9b << 112
}

impl Partition {
    pub(in crate::exec::whp) fn registers(&self) -> Result<Vec<WHV_REGISTER_NAME>> {
        let mut names = vec![WHvX64RegisterEfer];
        names.extend(WHvX64RegisterCr0..=WHvX64RegisterXCr0);
        names.extend(WHvX64RegisterRax..=WHvX64RegisterGdtr);
        names.extend(WHvX64RegisterKernelGsBase..=WHvX64RegisterSfmask);
        let mut cap = [0];
        self.get(0, &[WHvX64RegisterMsrMtrrCap], &mut cap)?;
        let count = i32::from(cap[0] as u8);
        names.push(WHvX64RegisterMsrMtrrDefType);
        for first in [
            WHvX64RegisterMsrMtrrPhysBase0,
            WHvX64RegisterMsrMtrrPhysMask0,
        ] {
            names.extend(first..first + count);
        }
        if cap[0] & (1 << 8) != 0 {
            names.extend(WHvX64RegisterMsrMtrrFix64k00000..=WHvX64RegisterMsrMtrrFix4kF8000);
        }
        for name in [
            WHvX64RegisterTscAux,
            WHvX64RegisterTscAdjust,
            WHvX64RegisterTscDeadline,
            WHvX64RegisterBndcfgs,
            WHvX64RegisterSpecCtrl,
            WHvX64RegisterTsxCtrl,
            WHvX64RegisterUmwaitControl,
            WHvX64RegisterXfd,
            WHvX64RegisterXfdErr,
        ]
        .into_iter()
        .chain(WHvX64RegisterXss..=WHvX64RegisterInterruptSspTableAddr)
        {
            match self.get(0, &[name], &mut [0]) {
                Ok(()) => names.push(name),
                Err(Error::Hypervisor { code, .. })
                    if code as u32 == ERROR_HV_INVALID_PARAMETER
                        || code == WHV_E_INVALID_VP_REGISTER_NAME => {}
                Err(error) => return Err(error),
            }
        }
        names.extend([
            WHvX64RegisterTsc,
            WHvRegisterPendingInterruption,
            WHvRegisterInterruptState,
            WHvRegisterPendingEvent,
            WHvX64RegisterDeliverabilityNotifications,
            WHvRegisterInternalActivityState,
        ]);
        Ok(names)
    }
}

impl Processor<'_> {
    pub(in crate::exec::whp) fn entry(&mut self, pc: u64, context: u64) -> Result<()> {
        if pc >= 1 << 20 {
            return Err(Error::Config("entry is beyond real mode memory".into()));
        }
        let base = pc as u32 & !0xffff;
        let cs = real_mode_cs(base, (base >> 4) as u16);
        self.vm.partition.set(
            self.index,
            &[
                WHvX64RegisterCs,
                WHvX64RegisterRip,
                WHvX64RegisterRflags,
                WHvX64RegisterRdi,
            ],
            &[cs, (pc & 0xffff).into(), 2, context.into()],
        )
    }

    pub(super) fn restore_register(
        &self,
        registers: &[u128],
        name: WHV_REGISTER_NAME,
    ) -> Result<()> {
        let names = &self.vm.registers;
        if let Some(at) = names.iter().position(|&n| n == name) {
            self.vm
                .partition
                .set(self.index, &[name], &[registers[at]])?;
        }
        Ok(())
    }

    pub(in crate::exec::whp) fn apic_restored(
        &self,
        registers: &[u128],
        state: &[u8],
    ) -> Result<()> {
        // The deadline arms the timer only in the mode the APIC just took.
        self.restore_register(registers, WHvX64RegisterTscDeadline)?;
        // InterruptControllerState2 uses the register layout of the local APIC page.
        let page = state
            .first_chunk::<1024>()
            .ok_or_else(|| Error::State("truncated local APIC state".into()))?;
        let tmr = std::array::from_fn(|i| {
            let at = 0x180 + i * 0x10;
            u32::from_le_bytes(page[at..at + 4].try_into().unwrap())
        });
        self.vm
            .machine
            .board
            .apic_restored(&tmr, self.vm.partition.cpus as usize);
        Ok(())
    }

    fn cpuid(&self, exit: WHV_X64_CPUID_ACCESS_CONTEXT, next: u64) -> Result<()> {
        let pc = &self.vm.machine;
        let leaf = exit.Rax as u32;
        let mut values = pc.cpu().leaf(
            leaf,
            exit.Rcx as u32,
            super::cpuid_defaults(&exit),
            pc.brand.as_bytes(),
            self.vm.partition.cpus,
            self.index,
        );
        // WHP intercepts the OSVW MSRs, but saved CPU features include the bit.
        if leaf == 0x8000_0001 {
            const OSVW: u32 = 1 << 9;
            values[2] &= !OSVW;
        }
        let [a, b, c, d] = values.map(u128::from);
        self.vm.partition.set(
            self.index,
            &[
                WHvX64RegisterRax,
                WHvX64RegisterRbx,
                WHvX64RegisterRcx,
                WHvX64RegisterRdx,
                WHvX64RegisterRip,
            ],
            &[a, b, c, d, next.into()],
        )
    }

    fn msr(&mut self, access: &WHV_X64_MSR_ACCESS_CONTEXT, next: u64) -> Result<()> {
        const HWCR: u32 = 0xc001_0015;
        const VM_IGNNE: u32 = 0xc001_0115;
        const TSC_FREQ_SEL: u64 = 1 << 24;
        const IGNNE: u64 = 1 << 8;
        // SAFETY: AccessInfo has a 32-bit integer representation.
        let write = unsafe { access.AccessInfo.AsUINT32 } & 1 != 0;
        let vm = &self.vm.partition;
        let cpu = self.vm.machine.cpu();
        // Windows clears all four AMD event selectors even without a virtual PMU.
        let selector =
            (0xc001_0000..=0xc001_0003).contains(&access.MsrNumber) && super::amd(cpu.leaves[0]);
        let value = access.Rdx << 32 | u64::from(access.Rax as u32);
        let read = |low| {
            let names = [WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip];
            vm.set(self.index, &names, &[low, 0, next.into()])
        };
        match (access.MsrNumber, write) {
            (HWCR, false) if cpu.svm() => {
                return read((TSC_FREQ_SEL | if self.ignne { IGNNE } else { 0 }).into());
            }
            (HWCR, true) if cpu.svm() && value & !IGNNE == TSC_FREQ_SEL => {
                self.ignne = value & IGNNE != 0
            }
            (VM_IGNNE, false) if self.ignne => return read(0),
            (VM_IGNNE, true) if self.ignne && value == 0 => {}
            // Windows 10 intercepts the firmware's read of IA32_PLATFORM_ID.
            (index, false) if selector || u64::from(index) == PLATFORM_ID => return read(0),
            (_, true) if selector && value == 0 => {}
            _ => {
                const GENERAL_PROTECTION: u128 = 1 | 1 << 8 | 13 << 16;
                return vm.set(
                    self.index,
                    &[WHvRegisterPendingEvent],
                    &[GENERAL_PROTECTION],
                );
            }
        }
        vm.set(self.index, &[WHvX64RegisterRip], &[next.into()])
    }

    fn backdoor(&self, vp: &WHV_VP_EXIT_CONTEXT, next: u64) -> Result<()> {
        let names = [
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRsi,
            WHvX64RegisterRdi,
            WHvX64RegisterRbp,
            WHvX64RegisterRip,
        ];
        let mut values = [0; 8];
        let vm = &self.vm.partition;
        vm.get(self.index, &names[..7], &mut values[..7])?;
        let mut args = values.map(|v| v as u64);
        let pc = &self.vm.machine;
        // SAFETY: ExecutionState is the packed x64 state at the intercepted IN.
        let cpl = unsafe { vp.ExecutionState.AsUINT16 } & 3;
        x86::backdoor(
            pc.board.as_ref(),
            &mut args,
            Some((pc.host.tsc, pc.host.apic)),
            || Ok(cpl == 0),
        )?;
        args[7] = next;
        vm.set(self.index, &names, &args.map(u128::from))
    }

    // Windows 10 reports no interrupt window to a halted processor.
    fn external(&self, window_open: bool) -> Result<bool> {
        const HALT_SUSPEND: u128 = 1 << 1;
        const INTERRUPT_FLAG: u128 = 1 << 9;
        let vm = &self.vm.partition;
        let mut state = [0; 2];
        let names = [WHvRegisterInternalActivityState, WHvX64RegisterRflags];
        vm.get(0, &names, &mut state)?;
        let [activity, flags] = state;
        if !window_open && (activity & HALT_SUSPEND == 0 || flags & INTERRUPT_FLAG == 0) {
            return Ok(false);
        }
        let vector = self.vm.machine.board.acknowledge();
        let event = 1 | (WHvX64PendingEventExtInt as u128) << 1 | u128::from(vector) << 8;
        // The event alone leaves a halted processor asleep.
        vm.set(
            0,
            &[WHvRegisterInternalActivityState, WHvRegisterPendingEvent],
            &[activity & !HALT_SUSPEND, event],
        )?;
        Ok(true)
    }

    #[allow(non_upper_case_globals)]
    pub(in crate::exec::whp) fn execute(&mut self, io: &mut Io) -> Result<Stop> {
        let vm = &self.vm.partition;
        let pc = &self.vm.machine;
        let emulator = Emulator::new()?;
        let mut window = false;
        while !self.vm.stopper.requested() {
            let external = self.index == 0 && !window && pc.intr.load(Ordering::Acquire);
            if external && !self.external(false)? {
                vm.set(0, &[WHvX64RegisterDeliverabilityNotifications], &[1 << 1])?;
                window = true;
                // The processor may halt before the window opens.
                let _ = pc.recheck.try_send(());
            }
            let exit = vm.enter(self.index)?.0;
            let vp = &exit.VpContext;
            let next = vp.Rip.wrapping_add(u64::from(vp._bitfield & 15));
            match exit.ExitReason {
                WHvRunVpExitReasonCanceled => window = false,
                WHvRunVpExitReasonX64InterruptWindow => {
                    window = false;
                    if self.index == 0 && pc.intr.load(Ordering::Acquire) {
                        self.external(true)?;
                    }
                }
                WHvRunVpExitReasonX64ApicEoi => {
                    // SAFETY: The exit reason selects the EOI context.
                    pc.board
                        .eoi(unsafe { exit.Anonymous.ApicEoi.InterruptVector } as u8);
                }
                WHvRunVpExitReasonX64Cpuid => {
                    // SAFETY: The exit reason selects the CPUID context.
                    self.cpuid(unsafe { exit.Anonymous.CpuidAccess }, next)?;
                }
                WHvRunVpExitReasonX64MsrAccess => {
                    // SAFETY: The exit reason selects the MSR context.
                    self.msr(unsafe { &exit.Anonymous.MsrAccess }, next)?;
                }
                WHvRunVpExitReasonX64IoPortAccess => {
                    // SAFETY: The exit reason selects the port context and its access flags.
                    let port = unsafe { exit.Anonymous.IoPortAccess };
                    // SAFETY: AccessInfo has a 32-bit integer representation.
                    let flags = unsafe { port.AccessInfo.AsUINT32 };
                    if u64::from(port.PortNumber) == vmport::PORT
                        && flags & DIRECTION_SIZE_STRING == IN32
                    {
                        self.backdoor(vp, next)?;
                    } else {
                        emulator.run(self, io, &exit)?;
                    }
                }
                WHvRunVpExitReasonMemoryAccess => emulator.run(self, io, &exit)?,
                WHvRunVpExitReasonUnrecoverableException => return Ok(Stop::Reset),
                reason => {
                    return Err(Error::Guest(format!(
                        "WHP exit {reason:#x} at {:#x}",
                        vp.Rip
                    )));
                }
            }
        }
        pc.stop
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Ok(Stop::Requested))
    }
}
