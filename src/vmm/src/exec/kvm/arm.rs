//! KVM backend for ARM64 guests on Linux. The kernel keeps the GICv3, the
//! generic timer and PSCI, so vCPUs leave it only for MMIO and the machine's
//! power events. The guest's counter follows the machine's [`Clock`] through
//! the VM's counter offset, set while no vCPU runs. A saved machine restores
//! only on KVM, whose GIC and vCPU registers its state holds as KVM gives
//! them.
mod gic;
mod vcpu;

use super::{Cpus, absent, failed, open, set_slot, track};
use crate::exec::{
    Access, ArmTranslator, Log, Sleep, Stopper,
    arm::{ArmVm, Config, Granule, Host, Interrupts},
};
use crate::{Error, Result, clock::Clock, irq::Line, memory::Memory};
pub use gic::GicState;
use kvm_bindings::{
    KVM_ARM_IRQ_TYPE_SPI, KVM_DEV_ARM_VGIC_CTRL_INIT, KVM_DEV_ARM_VGIC_GRP_ADDR,
    KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, KVM_MEM_LOG_DIRTY_PAGES,
    KVM_MEM_READONLY, KVM_VGIC_V3_ADDR_TYPE_DIST, KVM_VGIC_V3_ADDR_TYPE_REDIST, kvm_create_device,
    kvm_device_attr, kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
};
use kvm_ioctls::{Cap, DeviceFd, Kvm as System, VmFd};
use std::{
    os::fd::AsRawFd,
    sync::{Arc, Condvar, Mutex, RwLock},
};
pub use vcpu::{KvmVcpu, VcpuState};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

/// `KVM_CAP_ARM_EL2`, newer than the bindings: vCPUs may have a virtual EL2.
const CAP_ARM_EL2: u64 = 240;
/// `KVM_ARM_SET_COUNTER_OFFSET`: `_IOW(KVMIO, 0xb5, struct kvm_arm_counter_offset)`.
const SET_COUNTER_OFFSET: libc::c_ulong = 0x4010_aeb5;
/// Interrupt IDs the GIC has, SGIs and PPIs included: the most KVM takes,
/// a multiple of 32 below the special IDs from 1020.
const INTIDS: u32 = 992;

pub struct Kvm {
    vm: Arc<VmFd>,
    clock: Arc<Clock>,
    cpus: Arc<Cpus>,
    stopper: Stopper,
    sleep: Sleep,
    gic: DeviceFd,
    /// The PMU's private interrupt when the host's KVM emulates PMUv3,
    /// whose cycle counter Windows Boot Manager reads unconditionally.
    pmu: Option<u32>,
    el2: bool,
    granule: Granule,
    memory: Mutex<Mappings>,
    /// vCPUs created so far; creation follows the index, so each takes the
    /// redistributor frame of its own index. The GIC initializes once the
    /// last exists, and no vCPU runs before.
    created: (Mutex<u32>, Condvar),
    /// The counter offset the VM has, held for reading while a vCPU runs.
    offset: RwLock<Option<u64>>,
}

#[derive(Default)]
struct Mappings {
    mapped: Vec<Mapping>,
    free: Vec<u32>,
    next: u32,
}

struct Mapping {
    memory: Memory,
    slots: Vec<u32>,
    log: Option<Arc<Log>>,
}

fn same(a: &Memory, b: &Memory) -> bool {
    a.iter()
        .map(|r| (r.start_addr(), r.as_ptr()))
        .eq(b.iter().map(|r| (r.start_addr(), r.as_ptr())))
}

fn gic_attribute(gic: &DeviceFd, group: u32, attr: u64, value: Option<&u64>) -> Result<()> {
    let attribute = kvm_device_attr {
        flags: 0,
        group,
        attr,
        addr: value.map_or(0, |value| std::ptr::from_ref(value) as u64),
    };
    gic.set_device_attr(&attribute)
        .map_err(failed("KVM_SET_DEVICE_ATTR"))
}

impl Kvm {
    fn map_with(&self, memory: &Memory, flags: u32, log: Option<Arc<Log>>) -> Result<()> {
        let granule = self.granule.bytes();
        let mut mappings = self.memory.lock().unwrap();
        if mappings.mapped.iter().any(|m| same(&m.memory, memory)) {
            return Err(Error::Config("memory is already mapped".into()));
        }
        let mut slots = Vec::new();
        for region in memory.iter() {
            let (base, len) = (region.start_addr().0, region.len());
            if base % granule != 0 || len % granule != 0 {
                return Err(Error::Config(format!(
                    "memory {base:#x}+{len:#x} is not aligned to the {granule:#x}-byte granule"
                )));
            }
            let slot = mappings.free.pop().unwrap_or_else(|| {
                mappings.next += 1;
                mappings.next - 1
            });
            set_slot(&self.vm, slot, base, len, region.as_ptr() as u64, flags)?;
            slots.push(slot);
        }
        if let Some(log) = &log {
            let (vm, slot, bytes) = (
                Arc::clone(&self.vm),
                slots[0],
                memory.iter().next().unwrap().len(),
            );
            track(log, vm, slot, bytes);
        }
        mappings.mapped.push(Mapping {
            memory: memory.clone(),
            slots,
            log,
        });
        Ok(())
    }

    /// Sets the counter offset to the clock's unless it has it; no vCPU
    /// runs meanwhile.
    fn offset_counter(&self) -> Result<()> {
        let offset = self.clock.offset();
        if *self.offset.read().unwrap() == Some(offset) {
            return Ok(());
        }
        let mut set = self.offset.write().unwrap();
        if *set != Some(offset) {
            let argument = [offset, 0];
            // KVM only tries each vCPU's mutex, so another vCPU's own ioctl
            // outside a run, such as setting up its PMU, makes it busy for
            // a moment; the write lock keeps every run out meanwhile.
            for attempt in 0.. {
                // SAFETY: The argument is a live `kvm_arm_counter_offset`.
                let result = unsafe {
                    libc::ioctl(self.vm.as_raw_fd(), SET_COUNTER_OFFSET, argument.as_ptr())
                };
                if result == 0 {
                    break;
                }
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if code != libc::EBUSY || attempt == 1000 {
                    return Err(Error::Hypervisor {
                        call: "KVM_ARM_SET_COUNTER_OFFSET",
                        code,
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            *set = Some(offset);
        }
        Ok(())
    }

    fn capabilities(system: &System) -> Host {
        // SAFETY: sysconf takes no pointers.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Host {
            translated: false,
            fallback: None,
            // KVM traps no GICv3 system registers to user space, so the
            // software GIC cannot stand in; `new` reports what is missing.
            kernel_gic: true,
            granule_4k: page == 4096,
            el2: system.check_extension_raw(CAP_ARM_EL2) > 0,
        }
    }
}

impl ArmVm for Kvm {
    fn host() -> Host {
        match System::new() {
            Ok(system) => Self::capabilities(&system),
            Err(error) if absent(error.errno()) => ArmTranslator::host(),
            // Let open() report permissions and other errors at machine creation.
            Err(_) => Host {
                kernel_gic: true,
                ..Host::default()
            },
        }
    }

    fn new(config: Config, clock: Arc<Clock>) -> Result<Self> {
        let (distributor, redistributors) = match config.interrupts {
            Interrupts::Kernel {
                distributor,
                redistributors,
            } => (distributor, redistributors),
            Interrupts::Emulated(_) => {
                return Err(Error::Config("KVM machines use the in-kernel GIC".into()));
            }
        };
        let system = open()?;
        let host = Self::capabilities(&system);
        if config.cpus == 0 {
            return Err(Error::Config("a VM needs a vCPU".into()));
        }
        if (config.granule == Granule::K4) != host.granule_4k {
            return Err(Error::Config(
                "the stage-2 granule must be the host's page size".into(),
            ));
        }
        if config.el2 && !host.el2 {
            return Err(Error::Config("this host has no virtual EL2".into()));
        }
        if !system.check_extension(Cap::CounterOffset) {
            return Err(Error::Config(
                "this host's KVM cannot offset the guest's counter".into(),
            ));
        }
        let limit = system.get_host_ipa_limit().max(40) as u32;
        if config.address_bits > limit {
            return Err(Error::Config(format!(
                "the machine needs {}-bit guest addresses; this host has {limit}",
                config.address_bits
            )));
        }
        let vm_type = if config.address_bits > 40 {
            u64::from(config.address_bits)
        } else {
            0
        };
        let vm = system
            .create_vm_with_type(vm_type)
            .map_err(failed("KVM_CREATE_VM"))?;
        let mut device = kvm_create_device {
            type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
            fd: 0,
            flags: 0,
        };
        let gic = vm
            .create_device(&mut device)
            .map_err(|error| match error.errno() {
                libc::ENODEV => Error::Config(
                    "this host has no GICv3 interrupt controller, which ARM64 machines need".into(),
                ),
                _ => failed("KVM_CREATE_DEVICE")(error),
            })?;
        gic_attribute(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_DIST.into(),
            Some(&distributor),
        )?;
        gic_attribute(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_REDIST.into(),
            Some(&redistributors),
        )?;
        gic_attribute(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
            0,
            Some(&u64::from(INTIDS)),
        )?;
        let cpus = Cpus::new(config.cpus)?;
        let (kick, wake) = (Arc::clone(&cpus), Arc::clone(&cpus));
        Ok(Self {
            vm: Arc::new(vm),
            clock,
            cpus,
            stopper: Stopper::new(move || kick.kick()),
            sleep: Sleep::new(move || wake.kick()),
            gic,
            pmu: system
                .check_extension(Cap::ArmPmuV3)
                .then_some(config.pmu_interrupt),
            el2: config.el2,
            granule: config.granule,
            memory: Mutex::default(),
            created: Default::default(),
            offset: RwLock::default(),
        })
    }

    fn line(&self, intid: u32) -> Result<Box<dyn Line>> {
        if !(32..INTIDS).contains(&intid) {
            return Err(Error::Config(format!(
                "SPI {intid} is outside 32..{INTIDS}"
            )));
        }
        Ok(Box::new(Spi {
            vm: Arc::clone(&self.vm),
            irq: KVM_ARM_IRQ_TYPE_SPI << 24 | intid,
        }))
    }
}

impl crate::exec::Vm for Kvm {
    const HYPERVISOR: Option<&'static str> = Some("kvm");
    type Vcpu<'a> = KvmVcpu<'a>;
    type State = GicState;

    fn map(&self, memory: &Memory, access: Access) -> Result<()> {
        let flags = match access {
            Access::ReadWrite => 0,
            Access::ReadOnly => KVM_MEM_READONLY,
        };
        self.map_with(memory, flags, None)
    }

    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()> {
        if memory.num_regions() != 1 {
            return Err(Error::Config("logged memory must be one region".into()));
        }
        self.map_with(memory, KVM_MEM_LOG_DIRTY_PAGES, Some(log))
    }

    fn unmap(&self, memory: &Memory) -> Result<()> {
        let mut mappings = self.memory.lock().unwrap();
        let index = mappings
            .mapped
            .iter()
            .position(|m| same(&m.memory, memory))
            .ok_or_else(|| Error::Config("memory is not mapped".into()))?;
        let mapping = mappings.mapped.swap_remove(index);
        if let Some(log) = &mapping.log {
            log.harvest_with(None);
        }
        for (&slot, region) in mapping.slots.iter().zip(memory.iter()) {
            set_slot(
                &self.vm,
                slot,
                region.start_addr().0,
                0,
                region.as_ptr() as u64,
                0,
            )?;
            mappings.free.push(slot);
        }
        Ok(())
    }

    /// KVM logs every write to a logged mapping and protects its pages again
    /// as the log is harvested, so there is nothing to change.
    fn protect(&self, memory: &Memory, offset: u64, bytes: u64, _writable: bool) -> Result<()> {
        let region = memory.iter().next().expect("one region");
        if offset
            .checked_add(bytes)
            .is_none_or(|end| end > region.len())
        {
            return Err(Error::Config("protecting beyond the mapping".into()));
        }
        Ok(())
    }

    fn page(&self) -> u64 {
        self.granule.bytes()
    }

    fn vcpu(&self, index: u32) -> Result<KvmVcpu<'_>> {
        let cpu = self
            .cpus
            .0
            .get(index as usize)
            .ok_or_else(|| Error::Config(format!("the VM has no vCPU {index}")))?;
        let (count, turn) = &self.created;
        let mut created = turn
            .wait_while(count.lock().unwrap(), |n| *n < index)
            .unwrap();
        let vcpu = KvmVcpu::create(self, index, cpu);
        // The others wait for this one even when it failed, and learn of it
        // as the VM goes.
        *created = (*created).max(index + 1);
        if *created == self.cpus.0.len() as u32 && vcpu.is_ok() {
            gic_attribute(
                &self.gic,
                KVM_DEV_ARM_VGIC_GRP_CTRL,
                KVM_DEV_ARM_VGIC_CTRL_INIT.into(),
                None,
            )?;
        }
        turn.notify_all();
        vcpu
    }

    fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    fn sleep(&self) -> Sleep {
        self.sleep.clone()
    }

    fn save(&self) -> Result<GicState> {
        GicState::save(&self.gic, self.cpus.0.len() as u32)
    }

    fn restore(&self, state: &GicState) -> Result<()> {
        state.restore(&self.gic, self.cpus.0.len() as u32)
    }
}

struct Spi {
    vm: Arc<VmFd>,
    irq: u32,
}

impl Line for Spi {
    fn set(&self, level: bool) {
        let result = self.vm.set_irq_line(self.irq, level);
        debug_assert!(result.is_ok(), "KVM_IRQ_LINE failed");
    }
}
