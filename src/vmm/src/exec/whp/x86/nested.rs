use super::{Nested, Partition, ffi};
use crate::{
    Error, Result,
    exec::whp::{check, vcpu::Processor},
};
use windows_sys::Win32::System::Hypervisor::{
    WHvRegisterInterruptState, WHvX64RegisterRflags, WHvX64RegisterRip, WHvX64RegisterRsp,
    WHvX64RegisterTsc,
};

// windows-sys lacks the nested state identifiers from WinHvPlatformDefs.h.
const GUEST_STATE: ffi::Register = 0x5050;
const NESTED_STATE: u32 = 0x1002;
const SIZE: usize = 8192;

#[repr(align(4096))]
struct Buffer([u8; SIZE]);

impl Nested {
    fn tsc_offset(self, state: &[u8]) -> Result<u64> {
        if state.len() != SIZE || state[..4] != (self as u32).to_le_bytes() {
            return Err(Error::State("invalid WHP nested state".into()));
        }
        if state[4] & 1 == 0 {
            return Ok(0);
        }
        // The second page holds the VMCB or Hyper-V's enlightened VMCS.
        let read64 = |at| u64::from_le_bytes(state[at..at + 8].try_into().unwrap());
        let (offset, scaled) = match self {
            Self::Svm => {
                let ratio = read64(32);
                (read64(0x1050), ratio != 0 && ratio != 1 << 32)
            }
            Self::Vmx => {
                let primary = u32::from_le_bytes(state[0x1314..0x1318].try_into().unwrap());
                let secondary = u32::from_le_bytes(state[0x1064..0x1068].try_into().unwrap());
                let scaled = primary & (1 << 31) != 0 && secondary & (1 << 25) != 0;
                let offset = if primary & (1 << 3) != 0 {
                    read64(0x1190)
                } else {
                    0
                };
                (offset, scaled)
            }
        };
        if scaled {
            return Err(Error::State("nested TSC scaling is unsupported".into()));
        }
        Ok(offset)
    }
}

impl Partition {
    pub(super) fn nested_active(&self, index: u32) -> Result<bool> {
        let mut flags = [0];
        self.get(index, &[GUEST_STATE], &mut flags)?;
        Ok(flags[0] & 1 != 0)
    }

    pub(super) fn nested_state(&self, index: u32, kind: Nested) -> Result<(Vec<u8>, u64)> {
        let mut state = Buffer([0; SIZE]);
        let mut len = 0;
        // SAFETY: WHV_X64_NESTED_STATE occupies two page-aligned pages.
        check("WHvGetVirtualProcessorState(nested)", unsafe {
            (ffi::nested().unwrap().WHvGetVirtualProcessorState)(
                self.raw,
                index,
                NESTED_STATE,
                state.0.as_mut_ptr(),
                SIZE as u32,
                &mut len,
            )
        })?;
        if len != SIZE as u32 {
            return Err(Error::State("unexpected WHP nested state".into()));
        }
        Ok((state.0.to_vec(), kind.tsc_offset(&state.0)?))
    }
}

impl Processor<'_> {
    pub(in crate::exec::whp) fn save_nested(&self, registers: &mut [u128]) -> Result<Vec<u8>> {
        let vm = &self.vm.partition;
        let Some(kind) = self.vm.machine.cpu().nested() else {
            return Ok(Vec::new());
        };
        // WHP can read inactive state but cannot restore it.
        if !vm.nested_active(self.index)? {
            return Ok(Vec::new());
        }
        let (state, offset) = vm.nested_state(self.index, kind)?;
        // WHP reads L2's TSC but reapplies its offset when restoring the nested state.
        let names = &self.vm.registers;
        let tsc = names.iter().position(|&r| r == WHvX64RegisterTsc).unwrap();
        registers[tsc] = u128::from((registers[tsc] as u64).wrapping_sub(offset));
        Ok(state)
    }

    pub(in crate::exec::whp) fn restore_nested(
        &mut self,
        registers: &[u128],
        ignne: bool,
        bytes: &[u8],
    ) -> Result<()> {
        let cpu = self.vm.machine.cpu();
        if ignne && !cpu.svm() {
            return Err(Error::State("the saved processor requires SVM".into()));
        }
        self.ignne = ignne;
        if bytes.is_empty() {
            return Ok(());
        }
        let kind = cpu
            .nested()
            .ok_or_else(|| Error::State("unexpected WHP nested state".into()))?;
        kind.tsc_offset(bytes)?;
        let state = Buffer(bytes.try_into().unwrap());
        // SAFETY: The aligned buffer contains one complete WHV_X64_NESTED_STATE.
        check("WHvSetVirtualProcessorState(nested)", unsafe {
            (ffi::nested().unwrap().WHvSetVirtualProcessorState)(
                self.vm.partition.raw,
                self.index,
                NESTED_STATE,
                state.0.as_ptr(),
                SIZE as u32,
            )
        })?;
        match kind {
            // Restoring a VMCB can mask interrupts on the running processor.
            Nested::Svm => self.restore_register(registers, WHvRegisterInterruptState),
            // The VMCS can still hold L2's registers from before instruction emulation.
            Nested::Vmx if bytes[4] & 1 != 0 => {
                self.restore_register(registers, WHvX64RegisterRip)?;
                self.restore_register(registers, WHvX64RegisterRsp)?;
                self.restore_register(registers, WHvX64RegisterRflags)
            }
            Nested::Vmx => Ok(()),
        }
    }
}

#[test]
fn only_a_running_nested_guest_offsets_the_tsc() {
    let mut state = [0; SIZE];
    state[0] = 1;
    state[4] = 4;
    state[32..40].copy_from_slice(&(1u64 << 32).to_le_bytes());
    state[0x1050..0x1058].copy_from_slice(&(-500i64).to_le_bytes());
    assert_eq!(Nested::Svm.tsc_offset(&state).unwrap(), 0);
    state[4] = 13;
    assert_eq!(Nested::Svm.tsc_offset(&state).unwrap() as i64, -500);
    state[36] = 2;
    assert!(Nested::Svm.tsc_offset(&state).is_err());

    state[0] = 0;
    state[4] = 7;
    state[0x1190..0x1198].copy_from_slice(&500u64.to_le_bytes());
    assert_eq!(Nested::Vmx.tsc_offset(&state).unwrap(), 0);
    state[0x1314] = 8;
    assert_eq!(Nested::Vmx.tsc_offset(&state).unwrap(), 500);
    state[0x1317] = 0x80;
    state[0x1067] = 2;
    assert!(Nested::Vmx.tsc_offset(&state).is_err());
}
