//! Hypervisor.framework backend for ARM64 guests. The interrupt controller is
//! the in-kernel GICv3 (macOS 15) or the VMM's [software GIC](crate::device::system::gic);
//! the stage-2 granule is 4 KiB (macOS 26) or 16 KiB. The process may hold one
//! VM at a time.
mod ffi;
mod vcpu;

use super::{
    Access, Log, Sleep, Stopper,
    arm::{ArmVm, Config, Granule, Host, Interrupts},
};
use crate::{
    Error, Result,
    clock::Clock,
    device::system::gic::{self, Gic},
    irq::Line,
    memory::{self, Memory},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::c_void,
    ops::Range,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use thufur_platform::hypervisor;
pub use vcpu::{HvfVcpu, VcpuState};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

static ACTIVE: AtomicBool = AtomicBool::new(false);

fn check(call: &'static str, code: ffi::hv_return_t) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::Hypervisor { call, code })
    }
}

/// A vCPU's PSCI power state. vCPU 0 starts on and the others off.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Power {
    #[default]
    Off,
    /// CPU_ON was accepted; the vCPU starts at `pc` with `context` in x0.
    Pending {
        pc: u64,
        context: u64,
    },
    On,
}

#[derive(Default)]
struct CpuState {
    woken: bool,
    power: Power,
    /// The EL2 configuration a pending start from CPU_ON at EL1 enters EL1
    /// under. The saved state has no place for it, so a save starts the vCPU
    /// first.
    handover: Option<vcpu::El2Config>,
}

/// One vCPU as other threads see it: its power state, the wakeup that ends a
/// WFI or power-off wait, and its Hypervisor.framework ID once created.
#[derive(Default)]
struct Cpu {
    state: Mutex<CpuState>,
    wake: Condvar,
    id: Mutex<Option<ffi::hv_vcpu_t>>,
}

impl Cpu {
    fn kick(&self) {
        self.state.lock().unwrap().woken = true;
        self.wake.notify_one();
        if let Some(id) = *self.id.lock().unwrap() {
            // SAFETY: The vCPU is live while its ID is recorded; exiting is allowed from
            // any thread, and a vCPU that is not running returns from its next run at once.
            unsafe { ffi::hv_vcpus_exit(&id, 1) };
        }
    }

    /// Waits in WFI until a kick, `ready` or the timeout.
    fn idle(&self, ready: impl Fn() -> bool, timeout: Option<Duration>) {
        let mut state = self.state.lock().unwrap();
        if !state.woken && !ready() {
            state = match timeout {
                Some(timeout) => {
                    self.wake
                        .wait_timeout_while(state, timeout, |s| !s.woken)
                        .unwrap()
                        .0
                }
                None => self.wake.wait_while(state, |s| !s.woken).unwrap(),
            };
        }
        state.woken = false;
    }
}

struct Cpus(Vec<Cpu>);

impl Cpus {
    fn kick(&self, selected: impl Fn(u32) -> bool) {
        for (index, cpu) in (0..).zip(&self.0) {
            if selected(index) {
                cpu.kick();
            }
        }
    }
}

enum Mode {
    Kernel(Range<u32>),
    Emulated(Arc<Gic>),
}

pub struct Hvf {
    clock: Arc<Clock>,
    cpus: Arc<Cpus>,
    stopper: Stopper,
    sleep: Sleep,
    mode: Mode,
    cycle_mhz: u32,
    el2: bool,
    el1_start: bool,
    /// The levels the machine's lines drive on the in-kernel GIC's SPIs,
    /// which a restored GIC state takes again.
    levels: Arc<Mutex<BTreeMap<u32, bool>>>,
    granule: Granule,
    memory: Mutex<Vec<Mapping>>,
    /// vCPUs created so far; creation follows the index, so the boot vCPU
    /// owns the first redistributor frame, which EDK2 configures as its own.
    created: (Mutex<u32>, Condvar),
}

impl Hvf {
    fn map_with(&self, memory: &Memory, flags: u64, log: Option<Arc<Log>>) -> Result<()> {
        let granule = self.granule.bytes();
        let mut mapped = self.memory.lock().unwrap();
        if mapped
            .iter()
            .any(|m| memory::same_mapping(&m.memory, memory))
        {
            return Err(Error::Config("memory is already mapped".into()));
        }
        for region in memory.iter() {
            let (base, len) = (region.start_addr().0, region.len());
            if base % granule != 0 || len % granule != 0 {
                return Err(Error::Config(format!(
                    "memory {base:#x}+{len:#x} is not aligned to the {granule:#x}-byte granule"
                )));
            }
            // SAFETY: The host range belongs to `memory`, which `self.memory` keeps alive
            // until the VM, and with it the mapping, is destroyed.
            check("hv_vm_map", unsafe {
                ffi::hv_vm_map(region.as_ptr().cast::<c_void>(), base, len as usize, flags)
            })?;
        }
        if let Some(log) = &log {
            let base = memory.iter().next().expect("one region").start_addr().0;
            log.mapped(&|offset, bytes, writable| protect(base + offset, bytes, writable))?;
        }
        mapped.push(Mapping {
            memory: memory.clone(),
            writable: flags & ffi::HV_MEMORY_WRITE != 0,
            log,
        });
        Ok(())
    }

    /// Handles a guest write that faulted on writable memory: one to a
    /// logged page is recorded and its protection lifted, and others, which
    /// Hypervisor.framework may report on first touch of lent pages, retry.
    /// False when the write was not to such memory.
    fn mapped_write(&self, syndrome: u64, address: u64) -> Result<bool> {
        if syndrome & 1 << 6 == 0 {
            return Ok(false);
        }
        let mapped = self.memory.lock().unwrap();
        for mapping in mapped.iter() {
            let Some(region) = mapping.memory.iter().find(|region| {
                let base = region.start_addr().0;
                (base..base + region.len()).contains(&address)
            }) else {
                continue;
            };
            if !mapping.writable {
                return Ok(false);
            }
            let base = region.start_addr().0;
            if let Some(log) = &mapping.log {
                log.caught(address - base, &|offset, bytes, writable| {
                    protect(base + offset, bytes, writable)
                })?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn cpu_by_affinity(&self, affinity: u64) -> Option<&Cpu> {
        self.cpus.0.get(gic::cpu(affinity)? as usize)
    }
}

/// Sets the guest's access to `bytes` at guest address `base`: read and
/// execute, and write when `writable`.
fn protect(base: u64, bytes: u64, writable: bool) -> Result<()> {
    let write = if writable { ffi::HV_MEMORY_WRITE } else { 0 };
    let flags = ffi::HV_MEMORY_READ | ffi::HV_MEMORY_EXEC | write;
    // SAFETY: Changing a mapping's protection touches no host memory.
    check("hv_vm_protect", unsafe {
        ffi::hv_vm_protect(base, bytes as usize, flags)
    })
}

/// The in-kernel GIC API; present whenever a VM uses it.
fn kernel_gic() -> &'static ffi::Gic {
    ffi::optional().gic.as_ref().unwrap()
}

/// Creates the in-kernel GIC and returns its SPI range.
fn create_gic(distributor: u64, redistributors: u64) -> Result<Range<u32>> {
    let api = kernel_gic();
    // SAFETY: The configuration object is released once after its last use.
    unsafe {
        let config = (api.config_create)();
        if config.is_null() {
            return Err(Error::Config("cannot create the GIC configuration".into()));
        }
        let created = check(
            "hv_gic_config_set_distributor_base",
            (api.config_set_distributor_base)(config, distributor),
        )
        .and_then(|()| {
            check(
                "hv_gic_config_set_redistributor_base",
                (api.config_set_redistributor_base)(config, redistributors),
            )
        })
        .and_then(|()| check("hv_gic_create", (api.create)(config)));
        ffi::os_release(config);
        created?;
    }
    let (mut base, mut count) = (0, 0);
    // SAFETY: Both outputs are live locals.
    check("hv_gic_get_spi_interrupt_range", unsafe {
        (api.get_spi_interrupt_range)(&mut base, &mut count)
    })?;
    Ok(base..base + count)
}

impl ArmVm for Hvf {
    fn host() -> Host {
        if let Some(reason) = hypervisor::obstacle() {
            return Host::fallback(reason);
        }
        let optional = ffi::optional();
        Host {
            translated: false,
            fallback: None,
            kernel_gic: optional.gic.is_some(),
            granule_4k: optional.set_ipa_granule.is_some_and(|set| {
                // SAFETY: The configuration is created, used and released here.
                unsafe {
                    let vm = ffi::hv_vm_config_create();
                    let accepted = set(vm, ffi::HV_IPA_GRANULE_4KB) == 0;
                    ffi::os_release(vm);
                    accepted
                }
            }),
            el2: optional.el2.as_ref().is_some_and(|el2| {
                let mut supported = false;
                // SAFETY: The output is a live local.
                unsafe { (el2.supported)(&mut supported) == 0 && supported }
            }),
        }
    }

    fn new(config: Config, clock: Arc<Clock>) -> Result<Self> {
        let optional = ffi::optional();
        let set_granule = match (config.granule, optional.set_ipa_granule) {
            (Granule::K4, None) => {
                return Err(Error::Config(
                    "this host has no 4 KiB stage-2 granule".into(),
                ));
            }
            (Granule::K4, set) => set,
            (Granule::K16, _) => None,
        };
        match &config.interrupts {
            Interrupts::Kernel { .. } if optional.gic.is_none() => {
                return Err(Error::Config("this host has no in-kernel GIC".into()));
            }
            Interrupts::Emulated(gic) if gic.cpus() != config.cpus => {
                return Err(Error::Config("the GIC serves another vCPU count".into()));
            }
            Interrupts::Emulated(_) if config.el2 => {
                return Err(Error::Config(
                    "a virtual EL2 needs the in-kernel GIC".into(),
                ));
            }
            _ if config.cpus == 0 => return Err(Error::Config("a VM needs a vCPU".into())),
            _ if config.el2 && !Self::host().el2 => {
                return Err(Error::Config("this host has no virtual EL2".into()));
            }
            _ => {}
        }
        if ACTIVE.swap(true, Ordering::AcqRel) {
            return Err(Error::Config("this process already holds a VM".into()));
        }
        // SAFETY: The configuration is created, used and released here; the
        // outputs are live locals.
        let created = unsafe {
            let vm = ffi::hv_vm_config_create();
            let created = (|| {
                if config.el2 {
                    let enable = optional.el2.as_ref().unwrap().enable;
                    check("hv_vm_config_set_el2_enabled", enable(vm, true))?;
                }
                if let Some(set) = set_granule {
                    check(
                        "hv_vm_config_set_ipa_granule",
                        set(vm, ffi::HV_IPA_GRANULE_4KB),
                    )?;
                }
                let (mut default, mut max) = (0, 0);
                check(
                    "hv_vm_config_get_default_ipa_size",
                    ffi::hv_vm_config_get_default_ipa_size(&mut default),
                )?;
                if config.address_bits > default {
                    check(
                        "hv_vm_config_get_max_ipa_size",
                        ffi::hv_vm_config_get_max_ipa_size(&mut max),
                    )?;
                    if config.address_bits > max {
                        return Err(Error::Config(format!(
                            "the machine needs {}-bit guest addresses; this host has {max}",
                            config.address_bits
                        )));
                    }
                    check(
                        "hv_vm_config_set_ipa_size",
                        ffi::hv_vm_config_set_ipa_size(vm, config.address_bits),
                    )?;
                }
                check("hv_vm_create", ffi::hv_vm_create(vm))
            })();
            ffi::os_release(vm);
            created
        };
        if let Err(error) = created {
            ACTIVE.store(false, Ordering::Release);
            return Err(error);
        }
        let cpus = Arc::new(Cpus((0..config.cpus).map(|_| Cpu::default()).collect()));
        cpus.0[0].state.lock().unwrap().power = Power::On;
        let (kick, wake) = (Arc::clone(&cpus), Arc::clone(&cpus));
        let mut vm = Self {
            clock,
            stopper: Stopper::new(move || kick.kick(|_| true)),
            sleep: Sleep::new(move || wake.kick(|_| true)),
            cpus,
            mode: Mode::Kernel(0..0),
            cycle_mhz: config.cycle_mhz,
            el2: config.el2,
            el1_start: config.el2 && config.el1_start,
            levels: Arc::default(),
            granule: config.granule,
            memory: Mutex::default(),
            created: Default::default(),
        };
        vm.mode = match config.interrupts {
            Interrupts::Kernel {
                distributor,
                redistributors,
            } => Mode::Kernel(create_gic(distributor, redistributors)?),
            Interrupts::Emulated(gic) => {
                let wake = Arc::clone(&vm.cpus);
                gic.connect(move |cpu| wake.kick(|index| index == cpu))?;
                Mode::Emulated(gic)
            }
        };
        Ok(vm)
    }

    fn line(&self, intid: u32) -> Result<Box<dyn Line>> {
        match &self.mode {
            Mode::Kernel(spis) if spis.contains(&intid) => Ok(Box::new(Spi {
                intid,
                set: kernel_gic().set_spi,
                levels: Arc::clone(&self.levels),
            })),
            Mode::Kernel(spis) => Err(Error::Config(format!("SPI {intid} is outside {spis:?}"))),
            Mode::Emulated(gic) => Ok(Box::new(gic.line(intid)?)),
        }
    }
}

impl Drop for Hvf {
    fn drop(&mut self) {
        // SAFETY: Every vCPU borrows the VM and has been destroyed; mapped memory is
        // still owned by `self.memory` until the VM is gone.
        let code = unsafe { ffi::hv_vm_destroy() };
        debug_assert_eq!(code, 0, "hv_vm_destroy failed");
        ACTIVE.store(false, Ordering::Release);
    }
}

impl super::Vm for Hvf {
    const HYPERVISOR: Option<&'static str> = Some("hvf");
    type Vcpu<'a> = HvfVcpu<'a>;
    /// The in-kernel GIC's state; the software GIC is saved with the devices.
    type State = Option<Vec<u8>>;

    fn map(&self, memory: &Memory, access: Access) -> Result<()> {
        let flags = ffi::HV_MEMORY_READ
            | ffi::HV_MEMORY_EXEC
            | match access {
                Access::ReadWrite => ffi::HV_MEMORY_WRITE,
                Access::ReadOnly => 0,
            };
        self.map_with(memory, flags, None)
    }

    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()> {
        if memory.num_regions() != 1 {
            return Err(Error::Config("logged memory must be one region".into()));
        }
        let flags = ffi::HV_MEMORY_READ | ffi::HV_MEMORY_WRITE | ffi::HV_MEMORY_EXEC;
        self.map_with(memory, flags, Some(log))
    }

    fn unmap(&self, memory: &Memory) -> Result<()> {
        let mut mapped = self.memory.lock().unwrap();
        let index = mapped
            .iter()
            .position(|m| memory::same_mapping(&m.memory, memory))
            .ok_or_else(|| Error::Config("memory is not mapped".into()))?;
        for region in memory.iter() {
            // SAFETY: The range was mapped from `memory`, which stays alive until the
            // mapping is gone.
            check("hv_vm_unmap", unsafe {
                ffi::hv_vm_unmap(region.start_addr().0, region.len() as usize)
            })?;
        }
        mapped.swap_remove(index);
        Ok(())
    }

    fn protect(&self, memory: &Memory, offset: u64, bytes: u64, writable: bool) -> Result<()> {
        let region = memory.iter().next().expect("one region");
        if offset
            .checked_add(bytes)
            .is_none_or(|end| end > region.len())
        {
            return Err(Error::Config("protecting beyond the mapping".into()));
        }
        protect(region.start_addr().0 + offset, bytes, writable)
    }

    fn page(&self) -> u64 {
        self.granule.bytes()
    }

    fn vcpu(&self, index: u32) -> Result<HvfVcpu<'_>> {
        let cpu = self
            .cpus
            .0
            .get(index as usize)
            .ok_or_else(|| Error::Config(format!("the VM has no vCPU {index}")))?;
        let (count, turn) = &self.created;
        let mut created = turn
            .wait_while(count.lock().unwrap(), |n| *n < index)
            .unwrap();
        *created = (*created).max(index + 1);
        turn.notify_all();
        // Creation stays serialized until this vCPU exists.
        let _created = created;
        HvfVcpu::create(self, index, cpu)
    }

    fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    fn sleep(&self) -> Sleep {
        self.sleep.clone()
    }

    fn save(&self) -> Result<Option<Vec<u8>>> {
        let Mode::Kernel(_) = self.mode else {
            return Ok(None);
        };
        let api = kernel_gic();
        // SAFETY: The state object is released once after the data is copied out.
        unsafe {
            let state = (api.state_create)();
            if state.is_null() {
                return Err(Error::State("the GIC state cannot be captured".into()));
            }
            let mut size = 0;
            let result = check(
                "hv_gic_state_get_size",
                (api.state_get_size)(state, &mut size),
            )
            .and_then(|()| {
                let mut data = vec![0u8; size];
                check(
                    "hv_gic_state_get_data",
                    (api.state_get_data)(state, data.as_mut_ptr().cast()),
                )
                .map(|()| data)
            });
            ffi::os_release(state);
            result.map(Some)
        }
    }

    fn restore(&self, state: &Option<Vec<u8>>) -> Result<()> {
        match (&self.mode, state) {
            (Mode::Kernel(_), Some(state)) => {
                // Lines that changed since the state was captured keep their
                // level.
                let levels = self.levels.lock().unwrap();
                // SAFETY: The buffer is live for the call.
                check("hv_gic_set_state", unsafe {
                    (kernel_gic().set_state)(state.as_ptr().cast(), state.len())
                })?;
                for (&intid, &level) in levels.iter() {
                    // SAFETY: The SPI is in the range the GIC reported.
                    check("hv_gic_set_spi", unsafe {
                        (kernel_gic().set_spi)(intid, level)
                    })?;
                }
                Ok(())
            }
            (Mode::Emulated(_), None) => Ok(()),
            _ => Err(Error::State(
                "saved with another interrupt controller".into(),
            )),
        }
    }
}

struct Mapping {
    memory: Memory,
    writable: bool,
    log: Option<Arc<Log>>,
}

struct Spi {
    intid: u32,
    set: unsafe extern "C" fn(u32, bool) -> ffi::hv_return_t,
    levels: Arc<Mutex<BTreeMap<u32, bool>>>,
}

impl Line for Spi {
    fn set(&self, level: bool) {
        let mut levels = self.levels.lock().unwrap();
        levels.insert(self.intid, level);
        // SAFETY: The SPI is in the range the GIC reported.
        let code = unsafe { (self.set)(self.intid, level) };
        debug_assert_eq!(code, 0, "hv_gic_set_spi failed");
    }
}
