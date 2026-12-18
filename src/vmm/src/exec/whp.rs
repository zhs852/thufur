//! Windows Hypervisor Platform on ARM64. The partition owns the GICv3, PSCI
//! and the virtual timers.
mod ffi;
mod vcpu;

use super::{
    Access, ArmTranslator, Log, Sleep, Stopper, Vm,
    arm::{ArmVm, Config, Granule, Host, Interrupts},
};
use crate::{
    Error, Result,
    clock::Clock,
    device::system::gic,
    irq::Line,
    memory::{self, Memory},
};
use ffi::{Api, Handle};
use serde::{Deserialize, Serialize};
use std::{
    ptr,
    sync::{Arc, Mutex},
};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

fn check(call: &'static str, code: i32) -> Result<()> {
    if code < 0 {
        return Err(Error::Hypervisor { call, code });
    }
    Ok(())
}

struct Mapping {
    memory: Memory,
    log: Option<Arc<Log>>,
}

struct Partition {
    api: &'static Api,
    raw: Handle,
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
    registers: Vec<u32>,
    interrupts: Vec<u8>,
}

pub struct Whp {
    registers: Vec<u32>,
    partition: Arc<Partition>,
    cpus: u32,
    clock: Arc<Clock>,
    running: Mutex<u32>,
    stopper: Stopper,
    sleep: Sleep,
}

fn capabilities() -> std::result::Result<(), &'static str> {
    let api = ffi::api().ok_or("Windows Hypervisor Platform is unavailable")?;
    let get = |id| {
        let size = if id == ffi::PRESENT { 4 } else { 8 };
        let mut value = 0u64;
        // SAFETY: Each output is a BOOL or a 64-bit mask.
        let status =
            unsafe { (api.WHvGetCapability)(id, (&raw mut value).cast(), size, ptr::null_mut()) };
        if status != 0 {
            return Err("WHP capability query failed");
        }
        Ok(value)
    };
    if get(ffi::PRESENT)? == 0 {
        return Err("turn on Windows Hypervisor Platform in Windows Features");
    }
    let features = get(ffi::FEATURES)?;
    if features & ffi::ARM64_SUPPORT == 0 {
        return Err("WHP lacks ARM64 support");
    }
    if features & ffi::DIRTY_TRACKING == 0 {
        return Err("WHP lacks dirty page tracking");
    }
    if get(ffi::EXTENDED_EXITS)? & ffi::HYPERCALL_EXIT == 0 {
        return Err("WHP lacks hypercall exits");
    }
    Ok(())
}

impl ArmVm for Whp {
    fn host() -> Host {
        match capabilities() {
            Ok(()) => Host {
                kernel_gic: true,
                granule_4k: true,
                ..Host::default()
            },
            Err(reason) => Host {
                fallback: Some(reason),
                ..ArmTranslator::host()
            },
        }
    }

    fn new(config: Config, clock: Arc<Clock>) -> Result<Self> {
        let Interrupts::Kernel {
            distributor,
            redistributors,
        } = config.interrupts
        else {
            return Err(Error::Config("WHP requires the in-kernel GIC".into()));
        };
        if config.el2 || !matches!(config.granule, Granule::K4) {
            return Err(Error::Config(
                "WHP requires 4 KiB pages and an EL1 guest".into(),
            ));
        }
        let api = ffi::api().ok_or_else(|| Error::Config("WHP is unavailable".into()))?;
        let mut raw = ptr::null_mut();
        // SAFETY: The new handle passes directly to its owner.
        check("WHvCreatePartition", unsafe {
            (api.WHvCreatePartition)(&mut raw)
        })?;
        let partition = Arc::new(Partition {
            api,
            raw,
            mappings: Mutex::default(),
        });
        let cpus = config.cpus;
        let controller = ffi::Gic {
            mode: 1,
            distributor,
            translator: distributor + 0x8_0000,
            lpi_bits: 1,
            timer: gic::VIRTUAL_TIMER,
            pmu: config.pmu_interrupt,
            ..Default::default()
        };
        // SAFETY: The property buffers have their specified sizes and precede setup.
        unsafe {
            check(
                "WHvSetPartitionProperty(processors)",
                (api.WHvSetPartitionProperty)(
                    raw,
                    ffi::PROCESSORS,
                    (&raw const cpus).cast(),
                    size_of_val(&cpus) as u32,
                ),
            )?;
            check(
                "WHvSetPartitionProperty(GIC)",
                (api.WHvSetPartitionProperty)(
                    raw,
                    ffi::INTERRUPT_CONTROLLER,
                    (&raw const controller).cast(),
                    size_of_val(&controller) as u32,
                ),
            )?;
            check(
                "WHvSetPartitionProperty(exits)",
                (api.WHvSetPartitionProperty)(
                    raw,
                    ffi::EXIT_PROPERTY,
                    ptr::from_ref(&ffi::HYPERCALL_EXIT).cast(),
                    8,
                ),
            )?;
            check("WHvSetupPartition", (api.WHvSetupPartition)(raw))?;
        }
        for index in 0..cpus {
            // SAFETY: Each index is in the configured range and is created once.
            check("WHvCreateVirtualProcessor", unsafe {
                (api.WHvCreateVirtualProcessor)(raw, index, 0)
            })?;
            let base = redistributors + u64::from(index) * gic::REDISTRIBUTOR_SIZE;
            partition.set(index, &[vcpu::GICR_BASE], &[base.into()])?;
        }
        partition.suspend()?;
        let partition_ref = Arc::downgrade(&partition);
        let stopper = Stopper::new(move || {
            let Some(kick) = partition_ref.upgrade() else {
                return;
            };
            for index in 0..cpus {
                // SAFETY: Cancellation can race with the processor entering or leaving WHP.
                unsafe { (kick.api.WHvCancelRunVirtualProcessor)(kick.raw, index, 0) };
            }
        });
        let registers = partition.registers()?;
        Ok(Self {
            registers,
            partition,
            cpus,
            clock,
            running: Mutex::default(),
            stopper,
            sleep: Sleep::new(|| {}),
        })
    }

    fn line(&self, intid: u32) -> Result<Box<dyn Line>> {
        if !(32..1020).contains(&intid) {
            return Err(Error::Config(format!("invalid SPI {intid}")));
        }
        Ok(Box::new(Spi(Arc::clone(&self.partition), intid)))
    }
}

struct Spi(Arc<Partition>, u32);

impl Line for Spi {
    fn set(&self, level: bool) {
        let interrupt = ffi::Interrupt {
            control: u64::from(level) << 34,
            vector: self.1,
            ..Default::default()
        };
        // SAFETY: This line owns a reference to the partition for the whole request.
        let code = unsafe {
            (self.0.api.WHvRequestInterrupt)(self.0.raw, &interrupt, size_of_val(&interrupt) as u32)
        };
        if let Err(error) = check("WHvRequestInterrupt", code) {
            crate::report::error(crate::report::Source::Vmm, error.to_string());
        }
    }
}

impl Partition {
    fn suspend(&self) -> Result<()> {
        // SAFETY: No processor is running when the last one leaves.
        check("WHvSuspendPartitionTime", unsafe {
            (self.api.WHvSuspendPartitionTime)(self.raw)
        })
    }

    fn map(self: &Arc<Self>, memory: &Memory, flags: u32, log: Option<Arc<Log>>) -> Result<()> {
        let mut mappings = self.mappings.lock().unwrap();
        for region in memory.iter() {
            let (start, len) = (region.start_addr().0, region.len());
            if start % 4096 != 0
                || len % 4096 != 0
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
            log: log.clone(),
        });
        for region in memory.iter() {
            // SAFETY: The partition retains every region until unmap or destruction.
            check("WHvMapGpaRange", unsafe {
                (self.api.WHvMapGpaRange)(
                    self.raw,
                    region.as_ptr().cast(),
                    region.start_addr().0,
                    region.len(),
                    flags,
                )
            })?;
        }
        if let Some(log) = log {
            let region = memory.iter().next().unwrap();
            let (base, len) = (region.start_addr().0, region.len());
            let partition = Arc::downgrade(self);
            let mut words = vec![0; (len / 4096).div_ceil(64) as usize];
            log.harvest_with(Some(Box::new(move |log| {
                let Some(vm) = partition.upgrade() else {
                    return Ok(());
                };
                // SAFETY: Each page has a bit in the writable bitmap.
                check("WHvQueryGpaRangeDirtyBitmap", unsafe {
                    (vm.api.WHvQueryGpaRangeDirtyBitmap)(
                        vm.raw,
                        base,
                        len,
                        words.as_mut_ptr(),
                        size_of_val(&words[..]) as u32,
                    )
                })?;
                log.merge(&words);
                Ok(())
            })));
        }
        Ok(())
    }

    fn interrupts(&self, cpu: u32, kind: u32) -> Result<Vec<u8>> {
        let mut size = 0;
        let get = self.api.WHvGetVirtualProcessorState;
        // SAFETY: A zero-length query returns the needed buffer size.
        let code = unsafe { get(self.raw, cpu, kind, ptr::null_mut(), 0, &mut size) };
        if code != windows_sys::Win32::Foundation::WHV_E_INSUFFICIENT_BUFFER {
            check("WHvGetVirtualProcessorState", code)?;
        }
        let mut state = vec![0; size as usize];
        // SAFETY: The partition is paused and the buffer has the size it requested.
        check("WHvGetVirtualProcessorState", unsafe {
            get(self.raw, cpu, kind, state.as_mut_ptr(), size, &mut size)
        })?;
        state.truncate(size as usize);
        Ok(state)
    }

    fn restore_interrupts(&self, cpu: u32, kind: u32, state: &[u8]) -> Result<()> {
        let len = u32::try_from(state.len())
            .map_err(|_| Error::State("GIC state is too large".into()))?;
        // SAFETY: WHP validates the state against the configured controller.
        check("WHvSetVirtualProcessorState", unsafe {
            (self.api.WHvSetVirtualProcessorState)(self.raw, cpu, kind, state.as_ptr(), len)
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
        self.partition.map(memory, flags, None)
    }

    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()> {
        if memory.num_regions() != 1 || log.page() != self.page() {
            return Err(Error::Config(
                "logged memory must be one region of 4 KiB pages".into(),
            ));
        }
        self.partition.map(
            memory,
            ffi::READ | ffi::WRITE | ffi::EXECUTE | ffi::TRACK_DIRTY,
            Some(log),
        )
    }

    fn unmap(&self, memory: &Memory) -> Result<()> {
        let mut mappings = self.partition.mappings.lock().unwrap();
        let index = mappings
            .iter()
            .position(|m| memory::same_mapping(&m.memory, memory))
            .ok_or_else(|| Error::Config("memory is not mapped".into()))?;
        for region in memory.iter() {
            // SAFETY: The mapping is still retained and the lock prevents replacement.
            check("WHvUnmapGpaRange", unsafe {
                (self.partition.api.WHvUnmapGpaRange)(
                    self.partition.raw,
                    region.start_addr().0,
                    region.len(),
                )
            })?;
        }
        if let Some(log) = mappings.swap_remove(index).log {
            log.harvest_with(None);
        }
        Ok(())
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
        Granule::K4.bytes()
    }

    fn vcpu(&self, index: u32) -> Result<Self::Vcpu<'_>> {
        if index >= self.cpus {
            return Err(Error::Config(format!("the VM has no vCPU {index}")));
        }
        Ok(vcpu::Processor { vm: self, index })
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
            interrupts: self
                .partition
                .interrupts(ffi::ANY_VP, ffi::GLOBAL_INTERRUPTS)?,
        })
    }

    fn decode_state(&self, bytes: &[u8]) -> Result<State> {
        let state: State = crate::snapshot::decode(bytes)?;
        if self.registers != state.registers {
            return Err(Error::State(
                "this host has a different WHP register set".into(),
            ));
        }
        Ok(state)
    }

    fn restore(&self, state: &Self::State) -> Result<()> {
        self.partition
            .restore_interrupts(ffi::ANY_VP, ffi::GLOBAL_INTERRUPTS, &state.interrupts)
    }
}
