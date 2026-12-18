use super::{Partition, Whp, check, ffi};
use crate::{
    Error, Result,
    bus::Io,
    exec::{Stop, Vcpu, arm},
};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::ERROR_HV_ACCESS_DENIED;

const X0: u32 = 0x20000;
const PC: u32 = 0x20022;
const PSTATE: u32 = 0x20023;
const CNTVCT: u32 = 0x58011;
const ACTIVITY: u32 = 4;
const PENDING: [u32; 2] = [0x10004, 0x10005];
pub(super) const GICR_BASE: u32 = 0x63000;

#[derive(Serialize, Deserialize)]
pub struct State {
    registers: Vec<u128>,
    interrupts: Vec<u8>,
}

pub struct Processor<'a> {
    pub(super) vm: &'a Whp,
    pub(super) index: u32,
}

impl Partition {
    fn get(&self, index: u32, names: &[u32], values: &mut [u128]) -> Result<()> {
        assert_eq!(names.len(), values.len());
        // SAFETY: Each register has a 16-byte aligned output slot.
        check("WHvGetVirtualProcessorRegisters", unsafe {
            (self.api.WHvGetVirtualProcessorRegisters)(
                self.raw,
                index,
                names.as_ptr(),
                names.len() as u32,
                values.as_mut_ptr(),
            )
        })
    }

    pub(super) fn set(&self, index: u32, names: &[u32], values: &[u128]) -> Result<()> {
        assert_eq!(names.len(), values.len());
        // SAFETY: Both arrays live through the call and have one entry per register.
        check("WHvSetVirtualProcessorRegisters", unsafe {
            (self.api.WHvSetVirtualProcessorRegisters)(
                self.raw,
                index,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )
        })
    }

    pub(super) fn registers(&self) -> Result<Vec<u32>> {
        let mut names: Vec<_> = (X0..X0 + 31).collect();
        names.extend(0x20020..=PSTATE);
        names.extend(0x30000..=0x3001f);
        names.extend(0x40002..=0x4000e);
        names.extend(0x40010..=0x40015);
        names.extend([0x40035, 0x5004d, 0x58008, 0x5800f, 0x5800e]);
        // Pointer authentication, debug registers and performance counters vary by CPU.
        for group in [
            0x40026..=0x4002f,
            0x50000..=0x5000f,
            0x50010..=0x5001f,
            0x50020..=0x5002f,
            0x50030..=0x5003f,
            0x52000..=0x52001,
            0x52005..=0x52025,
            0x52026..=0x52044,
            0x52046..=0x52046,
            0x52049..=0x5204a,
            0x5204c..=0x5204c,
        ] {
            for name in group {
                match self.get(0, &[name], &mut [0]) {
                    Ok(()) => names.push(name),
                    Err(Error::Hypervisor { code, .. })
                        if code as u32 == ERROR_HV_ACCESS_DENIED =>
                    {
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        names.extend(PENDING);
        names.push(ACTIVITY);
        Ok(names)
    }
}

impl Processor<'_> {
    fn memory(&self, io: &mut Io, exit: &ffi::Exit) -> Result<()> {
        let vm = &self.vm.partition;
        let execute = exit.access == 2;
        if !execute
            && arm::mmio(
                exit.syndrome,
                exit.gpa,
                io,
                |reg| {
                    let mut value = [0];
                    vm.get(self.index, &[X0 + reg], &mut value)?;
                    Ok(value[0] as u64)
                },
                |reg, value| vm.set(self.index, &[X0 + reg], &[value.into()]),
            )?
        {
            let next = exit.pc.wrapping_add(u64::from(exit.length));
            return vm.set(self.index, &[PC], &[next.into()]);
        }
        // A hole in the bus raises a synchronous external abort at the faulting instruction.
        let class = if execute { 0x20 } else { 0x24 } + u64::from(exit.cpsr & 0xc != 0);
        let syndrome = class << 26 | 1 << 25 | 0x10 | (exit.syndrome & (1 << 6));
        vm.set(
            self.index,
            &PENDING,
            &[1 | u128::from(syndrome) << 64, exit.gva.into()],
        )
    }

    fn hypercall(&self, io: &Io, exit: &ffi::Exit) -> Result<()> {
        use arm::psci;
        let vm = &self.vm.partition;
        let names: [u32; 8] = std::array::from_fn(|i| X0 + i as u32);
        let mut values = [0; 8];
        vm.get(self.index, &names, &mut values)?;
        let mut x = values.map(|v| v as u64);
        match exit.detail as u16 {
            // Hyper-V handles HVC zero itself, including the unsupported TRNG calls.
            0x54 => {
                let (status, words) = psci::trng(x[0] & 0xffff_ffff, x[1]);
                x[0] = status;
                if let Some(words) = words {
                    x[1..4].copy_from_slice(&words);
                }
            }
            arm::BACKDOOR_HVC if io.backdoor.as_ref().is_some_and(|call| call(&mut x)) => (),
            _ => x[0] = psci::NOT_SUPPORTED,
        }
        vm.set(self.index, &names, &x.map(u128::from))?;
        vm.set(self.index, &[PC], &[exit.pc.wrapping_add(4).into()])
    }

    fn execute(&self, io: &mut Io) -> Result<Stop> {
        let vm = &self.vm.partition;
        while !self.vm.stopper.requested() {
            let mut exit = ffi::Exit::default();
            // SAFETY: Only this thread runs this processor. The exit buffer has the ARM64 layout.
            check("WHvRunVirtualProcessor", unsafe {
                (vm.api.WHvRunVirtualProcessor)(
                    vm.raw,
                    self.index,
                    &mut exit,
                    size_of::<ffi::Exit>() as u32,
                )
            })?;
            match exit.reason {
                ffi::UNMAPPED | ffi::INTERCEPT => self.memory(io, &exit)?,
                ffi::HYPERCALL => self.hypercall(io, &exit)?,
                ffi::RESET if exit.detail == 0 => return Ok(Stop::PowerOff),
                ffi::RESET if exit.detail == 1 => return Ok(Stop::Reset),
                ffi::CANCELED => (),
                reason => {
                    return Err(Error::Guest(format!(
                        "WHP exit {reason:#x} at {:#x}",
                        exit.pc
                    )));
                }
            }
        }
        Ok(Stop::Requested)
    }
}

impl Vcpu for Processor<'_> {
    type State = State;

    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        self.vm.partition.set(
            self.index,
            &[X0, PC, PSTATE],
            &[context.into(), pc.into(), 0x3c5],
        )
    }

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        let partition = &self.vm.partition;
        {
            let mut running = self.vm.running.lock().unwrap();
            if *running == 0 {
                let now = self.vm.clock.now();
                for index in 0..self.vm.cpus {
                    partition.set(index, &[CNTVCT], &[now.into()])?;
                }
                // SAFETY: All counters are set before the first processor enters.
                check("WHvResumePartitionTime", unsafe {
                    (partition.api.WHvResumePartitionTime)(partition.raw)
                })?;
            }
            *running += 1;
        }
        let result = self.execute(io);
        let mut running = self.vm.running.lock().unwrap();
        *running -= 1;
        if *running == 0 {
            partition.suspend()?;
        }
        result
    }

    fn save(&mut self) -> Result<State> {
        let partition = &self.vm.partition;
        let mut registers = vec![0; self.vm.registers.len()];
        for (names, values) in self.vm.registers.chunks(32).zip(registers.chunks_mut(32)) {
            partition.get(self.index, names, values)?;
        }
        let interrupts = partition.interrupts(self.index, ffi::LOCAL_INTERRUPTS)?;
        Ok(State {
            registers,
            interrupts,
        })
    }

    fn restore(&mut self, state: &State) -> Result<()> {
        if self.vm.registers.len() != state.registers.len() {
            return Err(Error::State("wrong WHP register count".into()));
        }
        let partition = &self.vm.partition;
        for (names, values) in self.vm.registers.chunks(32).zip(state.registers.chunks(32)) {
            partition.set(self.index, names, values)?;
        }
        partition.restore_interrupts(self.index, ffi::LOCAL_INTERRUPTS, &state.interrupts)
    }
}
