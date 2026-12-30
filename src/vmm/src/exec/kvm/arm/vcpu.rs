//! Another thread stops a running vCPU via a signal whose handler sets
//! `immediate_exit`, so a signal arriving before `KVM_RUN` still returns
//! immediately.
use super::{Kvm, failed};
use crate::exec::kvm::{Cpu, Registration};
use crate::{
    Error, Result,
    bus::Io,
    exec::{Stop, Vcpu},
};
use kvm_bindings::{
    KVM_ARM_VCPU_HAS_EL2, KVM_ARM_VCPU_PMU_V3, KVM_ARM_VCPU_PMU_V3_CTRL, KVM_ARM_VCPU_PMU_V3_INIT,
    KVM_ARM_VCPU_PMU_V3_IRQ, KVM_ARM_VCPU_POWER_OFF, KVM_ARM_VCPU_PSCI_0_2, KVM_EXIT_ARM_NISV,
    KVM_REG_ARM_CORE, KVM_REG_ARM64, KVM_REG_SIZE_MASK, KVM_REG_SIZE_SHIFT, KVM_REG_SIZE_U64,
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, kvm_device_attr, kvm_mp_state,
    kvm_vcpu_init,
};
use kvm_ioctls::{VcpuExit, VcpuFd};
use serde::{Deserialize, Serialize};
use std::os::fd::AsRawFd;

/// `KVM_GET_REG_LIST`: `_IOWR(KVMIO, 0xb0, struct kvm_reg_list)`.
const GET_REG_LIST: libc::c_ulong = 0xc008_aeb0;

/// The ID of core register `offset`, in 32-bit words into `kvm_regs`.
const fn core(offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE as u64 | offset
}

const X0: u64 = core(0);
/// After x0 to x30 and SP.
const PC: u64 = core(64);

#[derive(Deserialize, Serialize)]
pub struct VcpuState {
    registers: Vec<(u64, Vec<u8>)>,
    mp_state: u32,
    serror: Option<Option<u64>>,
}

pub struct KvmVcpu<'a> {
    vm: &'a Kvm,
    _registration: Registration<'a>,
    fd: VcpuFd,
    /// The PMU's interrupt until the PMU initializes, after the GIC, which
    /// initializes once every vCPU exists.
    pmu_pending: Option<u32>,
}

impl<'a> KvmVcpu<'a> {
    pub(super) fn create(vm: &'a Kvm, index: u32, cpu: &'a Cpu) -> Result<Self> {
        let mut fd = vm
            .vm
            .create_vcpu(index.into())
            .map_err(failed("KVM_CREATE_VCPU"))?;
        let mut init = kvm_vcpu_init::default();
        vm.vm
            .get_preferred_target(&mut init)
            .map_err(failed("KVM_ARM_PREFERRED_TARGET"))?;
        init.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
        if index != 0 {
            init.features[0] |= 1 << KVM_ARM_VCPU_POWER_OFF;
        }
        if vm.el2 {
            init.features[0] |= 1 << KVM_ARM_VCPU_HAS_EL2;
        }
        if vm.pmu.is_some() {
            init.features[0] |= 1 << KVM_ARM_VCPU_PMU_V3;
        }
        fd.vcpu_init(&init).map_err(failed("KVM_ARM_VCPU_INIT"))?;
        Ok(Self {
            vm,
            _registration: cpu.register(&mut fd)?,
            fd,
            pmu_pending: vm.pmu,
        })
    }

    fn set(&self, reg: u64, value: u64) -> Result<()> {
        self.fd
            .set_one_reg(reg, &value.to_le_bytes())
            .map(drop)
            .map_err(failed("KVM_SET_ONE_REG"))
    }

    fn init_pmu(&self, interrupt: u32) -> Result<()> {
        let interrupt = interrupt as libc::c_int;
        for (attr, addr) in [
            (
                KVM_ARM_VCPU_PMU_V3_IRQ,
                std::ptr::from_ref(&interrupt) as u64,
            ),
            (KVM_ARM_VCPU_PMU_V3_INIT, 0),
        ] {
            let attribute = kvm_device_attr {
                flags: 0,
                group: KVM_ARM_VCPU_PMU_V3_CTRL,
                attr: attr.into(),
                addr,
            };
            self.fd
                .set_device_attr(&attribute)
                .map_err(failed("KVM_SET_DEVICE_ATTR"))?;
        }
        Ok(())
    }

    /// KVM's register list can exceed `kvm-bindings`'s fixed-size wrapper, so
    /// query its length first.
    fn registers(&self) -> Result<Vec<u64>> {
        let mut list = vec![0u64];
        loop {
            // SAFETY: The list's first word is its capacity, which the
            // words after it have; KVM writes the count there and the IDs
            // after it.
            let result =
                unsafe { libc::ioctl(self.fd.as_raw_fd(), GET_REG_LIST, list.as_mut_ptr()) };
            let needed = list[0] as usize;
            if result == 0 {
                list.truncate(needed + 1);
                list.remove(0);
                return Ok(list);
            }
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if code != libc::E2BIG || needed < list.len() {
                return Err(Error::Hypervisor {
                    call: "KVM_GET_REG_LIST",
                    code,
                });
            }
            list.resize(needed + 1, 0);
            list[0] = needed as u64;
        }
    }

    fn abort(&self) -> Result<()> {
        let mut events = self
            .fd
            .get_vcpu_events()
            .map_err(failed("KVM_GET_VCPU_EVENTS"))?;
        events.exception.ext_dabt_pending = 1;
        self.fd
            .set_vcpu_events(&events)
            .map_err(failed("KVM_SET_VCPU_EVENTS"))
    }
}

impl Vcpu for KvmVcpu<'_> {
    type State = VcpuState;

    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        self.set(X0, context)?;
        self.set(PC, pc)
    }

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        let vm = self.vm;
        let (count, turn) = &vm.created;
        drop(
            turn.wait_while(count.lock().unwrap(), |n| *n < vm.cpus.0.len() as u32)
                .unwrap(),
        );
        if let Some(interrupt) = self.pmu_pending.take() {
            self.init_pmu(interrupt)?;
        }
        vm.offset_counter()?;
        loop {
            if vm.stopper.requested() {
                return Ok(Stop::Requested);
            }
            let running = vm.offset.read().unwrap();
            let exit = self.fd.run();
            drop(running);
            let reached = match exit {
                Ok(VcpuExit::MmioRead(address, data)) => io.mmio.read(address, data),
                Ok(VcpuExit::MmioWrite(address, data)) => {
                    let mut bytes = [0u8; 8];
                    let bytes = &mut bytes[..data.len()];
                    bytes.copy_from_slice(data);
                    io.mmio.write(address, bytes)
                }
                Ok(VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_SHUTDOWN, _)) => {
                    return Ok(Stop::PowerOff);
                }
                Ok(VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_RESET, _)) => return Ok(Stop::Reset),
                Ok(VcpuExit::Intr) => {
                    self.fd.set_kvm_immediate_exit(0);
                    true
                }
                Err(error) if error.errno() == libc::EINTR || error.errno() == libc::EAGAIN => {
                    self.fd.set_kvm_immediate_exit(0);
                    true
                }
                Ok(VcpuExit::Unsupported(KVM_EXIT_ARM_NISV)) => {
                    // SAFETY: KVM filled the exit's union for this reason.
                    let address =
                        unsafe { self.fd.get_kvm_run().__bindgen_anon_1.arm_nisv.fault_ipa };
                    return Err(Error::Guest(format!(
                        "MMIO access at {address:#x} without instruction syndrome"
                    )));
                }
                Ok(exit) => return Err(Error::Guest(format!("unhandled exit {exit:?}"))),
                Err(error) => return Err(failed("KVM_RUN")(error)),
            };
            if !reached {
                self.abort()?;
            }
        }
    }

    fn save(&mut self) -> Result<VcpuState> {
        let registers = self
            .registers()?
            .into_iter()
            .map(|id| {
                let mut value = vec![0; size(id)];
                self.fd
                    .get_one_reg(id, &mut value)
                    .map_err(failed("KVM_GET_ONE_REG"))?;
                Ok((id, value))
            })
            .collect::<Result<_>>()?;
        let events = self
            .fd
            .get_vcpu_events()
            .map_err(failed("KVM_GET_VCPU_EVENTS"))?;
        let exception = events.exception;
        Ok(VcpuState {
            registers,
            mp_state: self
                .fd
                .get_mp_state()
                .map_err(failed("KVM_GET_MP_STATE"))?
                .mp_state,
            serror: (exception.serror_pending != 0)
                .then(|| (exception.serror_has_esr != 0).then_some(exception.serror_esr)),
        })
    }

    /// Writes every register in KVM's order, ID registers before what they
    /// describe; a counter register is ignored, since the VM's counter
    /// offset decides the count.
    fn restore(&mut self, state: &VcpuState) -> Result<()> {
        let mut ids = self.registers()?;
        let mut saved: Vec<u64> = state.registers.iter().map(|&(id, _)| id).collect();
        ids.sort_unstable();
        saved.sort_unstable();
        if ids != saved {
            return Err(Error::State("vCPU state from another configuration".into()));
        }
        for (id, value) in &state.registers {
            if value.len() != size(*id) {
                return Err(Error::State("vCPU state from another configuration".into()));
            }
            self.fd.set_one_reg(*id, value).map_err(|error| {
                Error::State(format!(
                    "KVM_SET_ONE_REG of register {id:#x} failed with errno {}",
                    error.errno()
                ))
            })?;
        }
        if let Some(esr) = state.serror {
            let mut events = self
                .fd
                .get_vcpu_events()
                .map_err(failed("KVM_GET_VCPU_EVENTS"))?;
            events.exception.serror_pending = 1;
            events.exception.serror_has_esr = esr.is_some().into();
            events.exception.serror_esr = esr.unwrap_or(0);
            self.fd
                .set_vcpu_events(&events)
                .map_err(failed("KVM_SET_VCPU_EVENTS"))?;
        }
        self.fd
            .set_mp_state(kvm_mp_state {
                mp_state: state.mp_state,
            })
            .map_err(failed("KVM_SET_MP_STATE"))
    }
}

fn size(id: u64) -> usize {
    1 << ((id & KVM_REG_SIZE_MASK) >> KVM_REG_SIZE_SHIFT)
}
