#[cfg(target_arch = "aarch64")]
mod arm;
mod vcpu;
#[cfg(target_arch = "x86_64")]
mod x86;

use super::{Access, Log, Sleep, Stopper, Vm};
use crate::{
    Error, Result,
    memory::{self, Memory},
};
#[cfg(target_arch = "aarch64")]
use arm as arch;
use ffi::{Api, Handle, Register, VpState};
use serde::{Deserialize, Serialize};
use std::{
    ptr,
    sync::{Arc, Mutex},
};
use thufur_platform::hypervisor::whp as ffi;
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
#[cfg(target_arch = "x86_64")]
use x86 as arch;

fn check(call: &'static str, code: i32) -> Result<()> {
    if code < 0 {
        return Err(Error::Hypervisor { call, code });
    }
    Ok(())
}

struct Mapping {
    memory: Memory,
    #[cfg(target_arch = "x86_64")]
    writable: bool,
    log: Option<Arc<Log>>,
    // A view of a PC's RAM or ROM must keep the original pages alive.
    owner: Option<Memory>,
}

struct Partition {
    api: &'static Api,
    raw: Handle,
    cpus: u32,
    mappings: Mutex<Vec<Mapping>>,
}

// SAFETY: Partition handles belong to the process and support concurrent calls.
unsafe impl Send for Partition {}
// SAFETY: The handle stays live until the last user drops it.
unsafe impl Sync for Partition {}

impl Drop for Partition {
    fn drop(&mut self) {
        // SAFETY: No processor can still be running and all mapped memory is live.
        unsafe { (self.api.WHvDeletePartition)(self.raw) };
    }
}

#[derive(Serialize, Deserialize)]
pub struct State {
    registers: Vec<Register>,
    machine: arch::Saved,
}

pub struct Whp {
    registers: Vec<Register>,
    partition: Arc<Partition>,
    machine: arch::Machine,
    running: Mutex<u32>,
    stopper: Stopper,
    sleep: Sleep,
}

impl Whp {
    fn from_partition(partition: Arc<Partition>, machine: arch::Machine) -> Result<Self> {
        partition.suspend()?;
        let partition_ref = Arc::downgrade(&partition);
        let stopper = Stopper::new(move || {
            if let Some(vm) = partition_ref.upgrade() {
                for index in 0..vm.cpus {
                    vm.cancel(index);
                }
            }
        });
        Ok(Self {
            registers: partition.registers()?,
            partition,
            machine,
            running: Mutex::default(),
            stopper,
            sleep: Sleep::new(|| {}),
        })
    }
}

impl Partition {
    fn new(cpus: u32) -> Result<Arc<Self>> {
        let api = ffi::api().map_err(|reason| Error::Config(reason.to_string()))?;
        let mut raw = ptr::null_mut();
        // SAFETY: The new handle passes directly to its owner.
        check("WHvCreatePartition", unsafe {
            (api.WHvCreatePartition)(&mut raw)
        })?;
        let partition = Arc::new(Self {
            api,
            raw,
            cpus,
            mappings: Mutex::default(),
        });
        partition.property(
            "WHvSetPartitionProperty(processors)",
            ffi::PROCESSORS,
            &cpus,
        )?;
        Ok(partition)
    }

    fn property<T>(&self, call: &'static str, code: u32, value: &T) -> Result<()> {
        // SAFETY: The typed property buffer lives through the call.
        check(call, unsafe {
            (self.api.WHvSetPartitionProperty)(
                self.raw,
                code,
                ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        })
    }

    fn setup(&self) -> Result<()> {
        // SAFETY: All partition properties have been set before setup.
        check("WHvSetupPartition", unsafe {
            (self.api.WHvSetupPartition)(self.raw)
        })?;
        for index in 0..self.cpus {
            // SAFETY: Each index is in the configured range and is created once.
            check("WHvCreateVirtualProcessor", unsafe {
                (self.api.WHvCreateVirtualProcessor)(self.raw, index, 0)
            })?;
        }
        Ok(())
    }

    fn cancel(&self, index: u32) {
        // SAFETY: Cancellation can race with a processor entering or leaving WHP.
        unsafe { (self.api.WHvCancelRunVirtualProcessor)(self.raw, index, 0) };
    }

    fn interrupt(&self, request: &ffi::Interrupt) -> Result<()> {
        // SAFETY: The request has the native interrupt layout.
        check("WHvRequestInterrupt", unsafe {
            (self.api.WHvRequestInterrupt)(self.raw, request, size_of_val(request) as u32)
        })
    }

    fn suspend(&self) -> Result<()> {
        // SAFETY: No processor is running when the last one leaves.
        check("WHvSuspendPartitionTime", unsafe {
            (self.api.WHvSuspendPartitionTime)(self.raw)
        })
    }

    fn map(
        self: &Arc<Self>,
        memory: &Memory,
        flags: u32,
        log: Option<Arc<Log>>,
        owner: Option<Memory>,
    ) -> Result<()> {
        let mut mappings = self.mappings.lock().unwrap();
        for region in memory.iter() {
            let (start, len) = (region.start_addr().0, region.len());
            if (start | len | region.as_ptr() as u64) & 4095 != 0
                || mappings.iter().any(|m| {
                    m.memory.iter().any(|r| {
                        let at = r.start_addr().0;
                        start < at + r.len() && at < start + len
                    })
                })
            {
                return Err(Error::Config(format!(
                    "invalid or overlapping mapping {start:#x}+{len:#x}"
                )));
            }
        }
        // WHP replaces any mapping it overlaps. Retain the memory even if a later region fails.
        mappings.push(Mapping {
            memory: memory.clone(),
            #[cfg(target_arch = "x86_64")]
            writable: flags & ffi::WRITE != 0,
            log: log.clone(),
            owner,
        });
        for (index, region) in memory.iter().enumerate() {
            // SAFETY: The partition retains every region until unmap or destruction.
            let result = check("WHvMapGpaRange", unsafe {
                (self.api.WHvMapGpaRange)(
                    self.raw,
                    region.as_ptr().cast(),
                    region.start_addr().0,
                    region.len(),
                    flags,
                )
            });
            if index == 0 && result.is_err() {
                mappings.pop();
            }
            result?;
        }
        if let Some(log) = log {
            let region = memory.iter().next().unwrap();
            let (base, len) = (region.start_addr().0, region.len());
            let partition = Arc::downgrade(self);
            let bytes_per_word = 64 * log.page();
            let mut words = vec![0; log.bits.len()];
            log.harvest_with(Some(Box::new(move |log, range| {
                let Some(vm) = partition.upgrade() else {
                    return Ok(());
                };
                let first = range.start;
                let offset = first as u64 * bytes_per_word;
                let end = (range.end as u64 * bytes_per_word).min(len);
                let dirty = &mut words[range];
                // SAFETY: Each page has a bit in the writable bitmap.
                check("WHvQueryGpaRangeDirtyBitmap", unsafe {
                    (vm.api.WHvQueryGpaRangeDirtyBitmap)(
                        vm.raw,
                        base + offset,
                        end - offset,
                        dirty.as_mut_ptr(),
                        size_of_val(dirty) as u32,
                    )
                })?;
                log.merge(first, dirty);
                Ok(())
            })));
        }
        Ok(())
    }

    fn unmap(&self, matches: impl Fn(&Mapping) -> bool) -> Result<()> {
        let mut mappings = self.mappings.lock().unwrap();
        let index = mappings
            .iter()
            .position(matches)
            .ok_or_else(|| Error::Config("memory is not mapped".into()))?;
        for region in mappings[index].memory.iter() {
            // SAFETY: The mapping is retained and the lock prevents replacement.
            check("WHvUnmapGpaRange", unsafe {
                (self.api.WHvUnmapGpaRange)(self.raw, region.start_addr().0, region.len())
            })?;
        }
        if let Some(log) = mappings.swap_remove(index).log {
            log.harvest_with(None);
        }
        Ok(())
    }

    fn state(&self, cpu: u32, kind: VpState) -> Result<Vec<u8>> {
        // Windows 10 exposes only the per-component calls.
        #[cfg(target_arch = "x86_64")]
        let (call, get) = match kind {
            VpState::LocalInterrupts => (
                "WHvGetVirtualProcessorInterruptControllerState2",
                self.api.WHvGetVirtualProcessorInterruptControllerState2,
            ),
            VpState::Xsave => (
                "WHvGetVirtualProcessorXsaveState",
                self.api.WHvGetVirtualProcessorXsaveState,
            ),
        };
        #[cfg(target_arch = "aarch64")]
        let call = "WHvGetVirtualProcessorState";
        // SAFETY: The query passes null and zero, then a buffer of the returned size.
        let read = |to, n: &mut u32| unsafe {
            #[cfg(target_arch = "x86_64")]
            {
                get(self.raw, cpu, to, *n, n)
            }
            #[cfg(target_arch = "aarch64")]
            {
                (self.api.WHvGetVirtualProcessorState)(self.raw, cpu, kind as u32, to, *n, n)
            }
        };
        let mut size = 0;
        let code = read(ptr::null_mut(), &mut size);
        if code != windows_sys::Win32::Foundation::WHV_E_INSUFFICIENT_BUFFER {
            check(call, code)?;
        }
        let mut state = vec![0; size as usize];
        check(call, read(state.as_mut_ptr(), &mut size))?;
        state.truncate(size as usize);
        Ok(state)
    }

    fn restore_state(&self, cpu: u32, kind: VpState, state: &[u8]) -> Result<()> {
        let len = u32::try_from(state.len())
            .map_err(|_| Error::State("WHP state is too large".into()))?;
        #[cfg(target_arch = "x86_64")]
        let (call, set) = match kind {
            VpState::LocalInterrupts => (
                "WHvSetVirtualProcessorInterruptControllerState2",
                self.api.WHvSetVirtualProcessorInterruptControllerState2,
            ),
            VpState::Xsave => (
                "WHvSetVirtualProcessorXsaveState",
                self.api.WHvSetVirtualProcessorXsaveState,
            ),
        };
        #[cfg(target_arch = "aarch64")]
        let call = "WHvSetVirtualProcessorState";
        let data = state.as_ptr();
        // SAFETY: WHP validates the state against the configured processor.
        check(call, unsafe {
            #[cfg(target_arch = "x86_64")]
            {
                set(self.raw, cpu, data, len)
            }
            #[cfg(target_arch = "aarch64")]
            {
                (self.api.WHvSetVirtualProcessorState)(self.raw, cpu, kind as u32, data, len)
            }
        })
    }
}

impl Vm for Whp {
    const HYPERVISOR: Option<&'static str> = Some("whp");
    type Vcpu<'a> = vcpu::Processor<'a>;
    type State = State;
    const RESTORE_BEFORE_DEVICES: bool = true;

    fn map(&self, memory: &Memory, access: Access) -> Result<()> {
        let flags = ffi::READ
            | ffi::EXECUTE
            | if access == Access::ReadWrite {
                ffi::WRITE
            } else {
                0
            };
        self.partition.map(memory, flags, None, None)
    }

    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()> {
        if memory.num_regions() != 1
            || log.page() != self.page()
            || memory.iter().next().unwrap().len() != log.pages * log.page()
        {
            return Err(Error::Config(
                "the dirty log must cover one region of 4 KiB pages".into(),
            ));
        }
        self.partition.map(
            memory,
            ffi::READ | ffi::WRITE | ffi::EXECUTE | ffi::TRACK_DIRTY,
            Some(log),
            None,
        )
    }

    fn unmap(&self, memory: &Memory) -> Result<()> {
        self.partition
            .unmap(|m| m.owner.is_none() && memory::same_mapping(&m.memory, memory))
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn map_host(&self, host: *mut u8, bytes: u64, at: u64) -> Result<()> {
        // SAFETY: The device keeps the pages alive until unmap_host.
        let memory = unsafe { memory::borrowed(host, bytes, at) }?;
        self.map(&memory, Access::ReadWrite)
    }

    #[cfg(target_arch = "x86_64")]
    fn unmap_host(&self, at: u64) -> Result<()> {
        self.partition
            .unmap(|m| m.owner.is_none() && m.starts_at(at))
    }

    fn protect(&self, memory: &Memory, offset: u64, bytes: u64, _: bool) -> Result<()> {
        if offset
            .checked_add(bytes)
            .is_none_or(|end| end > memory.iter().next().unwrap().len())
        {
            return Err(Error::Config("protecting beyond the mapping".into()));
        }
        Ok(())
    }

    fn page(&self) -> u64 {
        4096
    }

    fn vcpu(&self, index: u32) -> Result<Self::Vcpu<'_>> {
        if index >= self.partition.cpus {
            return Err(Error::Config(format!("the VM has no vCPU {index}")));
        }
        Ok(vcpu::Processor {
            vm: self,
            index,
            #[cfg(target_arch = "x86_64")]
            ignne: false,
        })
    }

    fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    fn sleep(&self) -> Sleep {
        self.sleep.clone()
    }

    fn save(&self) -> Result<Self::State> {
        Ok(State {
            registers: self.registers.clone(),
            machine: self.save_machine()?,
        })
    }

    fn decode_state(&self, bytes: &[u8]) -> Result<State> {
        let state: State = crate::snapshot::decode(bytes)?;
        #[cfg(target_arch = "x86_64")]
        if !self.machine.host.accepts(&state.machine) {
            return Err(Error::State(
                "the saved PC requires a different native CPU".into(),
            ));
        }
        if self.registers != state.registers {
            return Err(Error::State(
                "this host has a different WHP register set".into(),
            ));
        }
        Ok(state)
    }

    fn restore(&self, state: &State) -> Result<()> {
        self.restore_machine(&state.machine)
    }
}
