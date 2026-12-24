mod emulation;
mod vcpu;

use super::{Mapping, Partition, Whp, ffi};
use crate::{
    Error, Result,
    clock::Clock,
    exec::{
        Stop,
        x86::{Board, Config, Interrupts, Message, Model, X86Vm},
    },
    irq::Line,
    memory::{self, Bytes, GuestAddress, Memory},
};
use emulation::Emulator;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};
use thufur_x86::cpuid::{SVM, VMX, X2APIC, leaf_p6, native_leaf};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
use windows_sys::Win32::System::Hypervisor::*;

const LEAVES: [u32; 7] = [0, 1, 7, 0xd, 0x8000_0000, 0x8000_0001, 0x8000_0008];

fn cpuid_defaults(exit: &WHV_X64_CPUID_ACCESS_CONTEXT) -> [u32; 4] {
    [
        exit.DefaultResultRax,
        exit.DefaultResultRbx,
        exit.DefaultResultRcx,
        exit.DefaultResultRdx,
    ]
    .map(|v| v as u32)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Cpu {
    model: Model,
    leaves: [[u32; 4]; LEAVES.len()],
    tsc: u64,
    apic: u64,
    extended: Vec<[u32; 4]>,
}

impl Cpu {
    fn leaf(
        &self,
        leaf: u32,
        index: u32,
        mut values: [u32; 4],
        brand: &[u8],
        cpus: u32,
        id: u32,
    ) -> [u32; 4] {
        if self.model == Model::P6 {
            let mut result = leaf_p6(leaf, brand);
            if leaf == 1 {
                result[1] = id << 24;
                result[3] &= values[3];
            }
            return result;
        }
        match leaf {
            1 => values[2] &= !(VMX | X2APIC),
            0x8000_0001 => values[2] &= !SVM,
            0x8000_000a => return [0; 4],
            0xb | 0x1f if leaf > self.leaves[0][0] => return values,
            0x8000_001e if leaf > self.leaves[4][0] => return values,
            _ => {}
        }
        native_leaf(leaf, index, values, brand, cpus, id)
    }

    /// Some hosts measure their clocks at boot, so a restart can shift the
    /// rates a little. KVM lets a guest's TSC be off by the same 250 ppm.
    pub(super) fn accepts(&self, saved: &Self) -> bool {
        let near = |ours: u64, theirs: u64| ours.abs_diff(theirs) <= ours / 4000;
        near(self.tsc, saved.tsc)
            && near(self.apic, saved.apic)
            && self.model == saved.model
            && self.leaves == saved.leaves
            && self.extended == saved.extended
    }
}

pub(super) type Saved = Cpu;

pub(super) struct Machine {
    pub(super) cpu: Cpu,
    brand: String,
    board: Arc<dyn Board>,
    intr: Arc<AtomicBool>,
    /// Makes the boot processor leave WHP soon.
    recheck: SyncSender<()>,
    stop: Mutex<Option<Result<Stop>>>,
}

impl Partition {
    fn pc(cpus: u32) -> Result<Arc<Self>> {
        if !(1..=255).contains(&cpus) {
            return Err(Error::Config("unsupported native PC configuration".into()));
        }
        let vm = Self::new(cpus)?;
        vm.property(
            "WHvSetPartitionProperty(APIC)",
            WHvPartitionPropertyCodeLocalApicEmulationMode as u32,
            &WHvX64LocalApicEmulationModeXApic,
        )?;
        vm.property(
            "WHvSetPartitionProperty(exits)",
            ffi::EXIT_PROPERTY,
            &ffi::CPUID_AND_MSR_EXITS,
        )?;
        vm.setup()?;
        // Windows 10 resets the first processor to 0xffff0 instead.
        let cs = vcpu::real_mode_cs(0xffff_0000, 0xf000);
        vm.set(0, &[WHvX64RegisterCs], &[cs])?;
        Ok(vm)
    }

    fn cpu(self: &Arc<Self>, model: Model) -> Result<Cpu> {
        // Windows 10 exposes CPUID defaults only on exit. Leave RIP on CPUID for each leaf.
        const RESET: u64 = 0xffff_fff0;
        const RESET_PAGE: u64 = RESET & !4095;
        let page = memory::new(&[(RESET_PAGE, 4096)])?;
        page.write_slice(&[0x0f, 0xa2], GuestAddress(RESET))
            .map_err(|e| Error::Config(e.to_string()))?;
        self.map(&page, ffi::READ | ffi::EXECUTE, None, None)?;
        let inputs = [WHvX64RegisterRax, WHvX64RegisterRcx];
        let cpuid = |leaf: u32, index: u32| {
            self.set(0, &inputs, &[leaf.into(), index.into()])?;
            let exit = self.enter(0)?.0;
            if exit.ExitReason != WHvRunVpExitReasonX64Cpuid {
                return Err(Error::Hypervisor {
                    call: "WHP CPUID probe (unexpected exit)",
                    code: exit.ExitReason,
                });
            }
            // SAFETY: The exit reason selects the CPUID context.
            Ok(cpuid_defaults(unsafe { &exit.Anonymous.CpuidAccess }))
        };
        let frequency = |id| {
            self.api.capability(id).map_err(|code| Error::Hypervisor {
                call: "WHvGetCapability(clock)",
                code,
            })
        };
        let mut cpu = Cpu {
            model,
            leaves: [[0; 4]; LEAVES.len()],
            tsc: frequency(WHvCapabilityCodeProcessorClockFrequency)?,
            apic: frequency(WHvCapabilityCodeInterruptClockFrequency)?,
            extended: Vec::new(),
        };
        for (i, leaf) in LEAVES.into_iter().enumerate() {
            cpu.leaves[i] = cpu.leaf(leaf, 0, cpuid(leaf, 0)?, &[], self.cpus, 0);
        }
        let [basic, _, features, xsave, extended, ..] = cpu.leaves;
        if basic[0] >= 7 {
            for index in 1..=features[0] {
                cpu.extended.push(cpuid(7, index)?);
            }
        }
        if basic[0] >= 0xd && xsave[0] != 0 {
            let supervisor = cpuid(0xd, 1)?;
            cpu.extended.push(supervisor);
            // Both XCR0 and IA32_XSS select components of the saved XSAVE area.
            let mask =
                u64::from(xsave[0] | supervisor[2]) | u64::from(xsave[3] | supervisor[3]) << 32;
            for index in 2..64 {
                if mask & (1 << index) != 0 {
                    cpu.extended.push(cpuid(0xd, index)?);
                }
            }
        }
        for leaf in [0x8000_0007, 0x8000_0021] {
            if leaf <= extended[0] {
                cpu.extended.push(cpuid(leaf, 0)?);
            }
        }
        self.set(0, &inputs, &[0; 2])?;
        self.unmap(|m| m.starts_at(RESET_PAGE))?;
        Ok(cpu)
    }
}

impl Mapping {
    pub(super) fn starts_at(&self, at: u64) -> bool {
        self.memory.num_regions() == 1 && self.memory.iter().next().unwrap().start_addr().0 == at
    }
}

impl Whp {
    pub(crate) fn probe(cpus: u32, model: Model) -> Result<()> {
        let partition = Partition::pc(cpus)?;
        partition.cpu(model)?;
        partition.suspend()?;
        partition.registers()?;
        Emulator::new()?;
        Ok(())
    }

    pub fn debuggable() -> bool {
        false
    }

    pub(super) fn save_machine(&self) -> Result<Saved> {
        Ok(self.machine.cpu.clone())
    }

    /// The CPU is part of the new machine, and each processor restores its APIC.
    pub(super) fn restore_machine(&self, _: &Saved) -> Result<()> {
        Ok(())
    }

    fn stop(&self, result: Result<Stop>) {
        self.machine.stop.lock().unwrap().get_or_insert(result);
        self.stopper.request();
    }
}

impl X86Vm for Whp {
    fn new(config: Config, board: Option<Arc<dyn Board>>, _: Arc<Clock>) -> Result<Arc<Self>> {
        let board =
            board.ok_or_else(|| Error::Config("native execution needs a PC board".into()))?;
        if config.debugger.is_some() {
            return Err(Error::Config("WHP does not support guest debugging".into()));
        }
        let partition = Partition::pc(config.cpus)?;
        let (recheck, requests) = mpsc::sync_channel(1);
        let weak = Arc::downgrade(&partition);
        thread::spawn(move || {
            for () in requests {
                thread::sleep(Duration::from_millis(1));
                if let Some(partition) = weak.upgrade() {
                    partition.cancel(0);
                }
            }
        });
        let machine = Machine {
            cpu: partition.cpu(config.model)?,
            brand: config.brand,
            board,
            intr: Arc::default(),
            recheck,
            stop: Mutex::default(),
        };
        Ok(Arc::new(Self::from_partition(partition, machine)?))
    }

    fn map_part(
        &self,
        memory: &Memory,
        source: u64,
        len: u64,
        at: u64,
        writable: bool,
    ) -> Result<()> {
        let region = memory
            .find_region(GuestAddress(source))
            .filter(|r| len <= r.len() - (source - r.start_addr().0))
            .ok_or_else(|| {
                Error::Config(format!("no contiguous memory at {source:#x}+{len:#x}"))
            })?;
        let host = region
            .as_ptr()
            .wrapping_add((source - region.start_addr().0) as usize);
        // SAFETY: The mapped view retains the memory containing this range.
        let view = unsafe { memory::borrowed(host, len, at) }?;
        let flags = ffi::READ | ffi::EXECUTE | if writable { ffi::WRITE } else { 0 };
        self.partition.map(&view, flags, None, Some(memory.clone()))
    }

    fn unmap_part(&self, at: u64) -> Result<()> {
        self.partition
            .unmap(|m| m.owner.is_some() && m.starts_at(at))
    }

    fn set_a20(&self, _: bool) {}
    fn device_wrote(&self, _: u64, _: u64) {}
    fn power(&self, stop: Stop) {
        self.stop(Ok(stop))
    }
}

struct Intr(Arc<AtomicBool>, Arc<Partition>);

impl Line for Intr {
    fn set(&self, level: bool) {
        if !self.0.swap(level, Ordering::AcqRel) && level {
            self.1.cancel(0);
        }
    }
}

impl Interrupts for Whp {
    fn intr(&self) -> Box<dyn Line> {
        Box::new(Intr(
            Arc::clone(&self.machine.intr),
            Arc::clone(&self.partition),
        ))
    }

    fn message(&self, message: Message) {
        let request = ffi::Interrupt {
            _bitfield: u64::from(message.mode)
                | u64::from(message.logical) << 8
                | u64::from(message.level) << 12,
            Destination: message.destination,
            Vector: message.vector.into(),
        };
        if let Err(error) = self.partition.interrupt(&request) {
            self.stop(Err(error));
        }
    }
}
