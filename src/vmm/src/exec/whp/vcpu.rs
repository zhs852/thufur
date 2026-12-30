use super::{Partition, VpState, Whp, check, ffi};
use crate::{
    Error, Result,
    bus::Io,
    exec::{Stop, Vcpu},
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct State {
    registers: Vec<u128>,
    interrupts: Vec<u8>,
    #[cfg(target_arch = "x86_64")]
    xsave: Vec<u8>,
    #[cfg(target_arch = "x86_64")]
    ignne: bool,
    #[cfg(target_arch = "x86_64")]
    nested: Vec<u8>,
}

pub struct Processor<'a> {
    pub(super) vm: &'a Whp,
    pub(super) index: u32,
    #[cfg(target_arch = "x86_64")]
    pub(super) ignne: bool,
}

impl Partition {
    pub(super) fn get(
        &self,
        index: u32,
        names: &[ffi::Register],
        values: &mut [u128],
    ) -> Result<()> {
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

    pub(super) fn set(&self, index: u32, names: &[ffi::Register], values: &[u128]) -> Result<()> {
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

    pub(super) fn enter(&self, index: u32) -> Result<ffi::Exit> {
        let mut exit = ffi::Exit::default();
        // SAFETY: One thread runs each processor and the buffer has the native layout.
        check("WHvRunVirtualProcessor", unsafe {
            (self.api.WHvRunVirtualProcessor)(
                self.raw,
                index,
                &mut exit,
                size_of::<ffi::Exit>() as u32,
            )
        })?;
        Ok(exit)
    }
}

impl Vcpu for Processor<'_> {
    type State = State;

    #[cfg(target_arch = "x86_64")]
    fn decode_state(&self, bytes: &[u8]) -> Result<State> {
        let state = crate::snapshot::decode(bytes);
        if state.is_err()
            && self.vm.machine.cpu().nested().is_none()
            && let Ok((registers, interrupts, xsave)) = crate::snapshot::decode(bytes)
        {
            return Ok(State {
                registers,
                interrupts,
                xsave,
                ignne: false,
                nested: Vec::new(),
            });
        }
        state
    }

    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        self.entry(pc, context)
    }

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        let partition = &self.vm.partition;
        {
            let mut running = self.vm.running.lock().unwrap();
            if *running == 0 {
                #[cfg(target_arch = "aarch64")]
                self.vm.sync_time()?;
                // SAFETY: Only the first processor resumes the partition.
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
        Ok(State {
            #[cfg(target_arch = "x86_64")]
            nested: self.save_nested(&mut registers)?,
            #[cfg(target_arch = "x86_64")]
            ignne: self.ignne,
            registers,
            interrupts: partition.state(self.index, VpState::LocalInterrupts)?,
            #[cfg(target_arch = "x86_64")]
            xsave: partition.state(self.index, VpState::Xsave)?,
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
        #[cfg(target_arch = "x86_64")]
        partition.restore_state(self.index, VpState::Xsave, &state.xsave)?;
        partition.restore_state(self.index, VpState::LocalInterrupts, &state.interrupts)?;
        #[cfg(target_arch = "x86_64")]
        {
            self.apic_restored(&state.registers, &state.interrupts)?;
            self.restore_nested(&state.registers, state.ignne, &state.nested)?;
        }
        Ok(())
    }
}
