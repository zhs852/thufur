//! Native PC execution. Only the local APICs live in KVM. The board owns
//! the PICs and I/O APIC, including each pin's level and remote IRR.
mod debug;
mod vcpu;
use super::{Cpus, failed, open, set_slot, track};
use crate::exec::{
    Access, Log, Sleep, Stop, Stopper, Vm, gdb,
    x86::{Board, Config, Interrupts, Message, Model, X86Vm},
};
use crate::{
    Error, Result,
    clock::Clock,
    device::system::ioapic::PINS,
    irq::Line,
    memory::{GuestAddress, Memory},
};
use kvm_bindings::{
    CpuId, KVM_CAP_SPLIT_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_MAX_CPUID_ENTRIES,
    KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, KVM_STATE_NESTED_FORMAT_VMX, KvmIrqRouting,
    kvm_cpuid_entry2, kvm_enable_cap, kvm_irq_routing_entry, kvm_irq_routing_msi, kvm_msi,
};
use kvm_ioctls::{Cap, Kvm as System, VmFd};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
pub use vcpu::{KvmVcpu, VcpuState};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

const PAGE: u64 = 4096;
const VMX_MSRS: std::ops::RangeInclusive<u32> = 0x480..=0x492;
type Routes = [Option<(u32, u32)>; PINS];

#[derive(Serialize, Deserialize)]
pub struct State {
    clock: u64,
    routes: Routes,
    cpu: Vec<kvm_cpuid_entry2>,
}

struct Slot {
    address: u64,
    // Only a display's borrowed host mapping has no owner here.
    owner: Option<Mapping>,
    log: Option<Arc<Log>>,
}

struct Mapping {
    memory: Memory,
    source: u64,
    len: u64,
    writable: bool,
}

struct Intr {
    raised: AtomicBool,
    cpus: Arc<Cpus>,
}
struct PicLine(Arc<Intr>);
impl Line for PicLine {
    fn set(&self, level: bool) {
        if !self.0.raised.swap(level, Ordering::AcqRel) && level {
            self.0.cpus.0[0].kick();
        }
    }
}

pub struct Kvm {
    vm: Arc<VmFd>,
    board: Arc<dyn Board>,
    intr: Arc<Intr>,
    routes: Mutex<Routes>,
    paused: Mutex<Option<u64>>,
    slots: Mutex<Vec<Option<Slot>>>,
    stopper: Stopper,
    stop: Mutex<Option<Result<Stop>>>,
    model: Model,
    cpuid: CpuId,
    nested: Option<u32>,
    msrs: Vec<u32>,
    debugger: Option<debug::Debug>,
}

impl Kvm {
    pub fn available(debug: bool) -> bool {
        System::new().is_ok_and(|k| {
            [
                Cap::SplitIrqchip,
                Cap::SignalMsi,
                Cap::ReadonlyMem,
                Cap::ImmediateExit,
                Cap::Xsave,
                Cap::Xcrs,
                Cap::GetTscKhz,
                Cap::AdjustClock,
            ]
            .into_iter()
            .all(|cap| k.check_extension(cap))
                && (!debug || k.check_extension(Cap::SetGuestDebug))
        })
    }

    // The brand is cosmetic. All CPUs otherwise share this template
    // before their individual APIC IDs are filled in.
    fn cpu(&self) -> impl Iterator<Item = kvm_cpuid_entry2> {
        self.cpuid
            .as_slice()
            .iter()
            .copied()
            .filter(|e| !matches!(e.function, 0x8000_0002..=0x8000_0004))
    }

    fn map_slot(&self, slot: Slot, host: u64, len: u64, flags: u32) -> Result<()> {
        let at = slot.address;
        if len == 0 || at.checked_add(len).is_none() || (at | host | len) & (PAGE - 1) != 0 {
            return Err(Error::Config(format!(
                "invalid memory slot at {at:#x}+{len:#x}"
            )));
        }
        let mut slots = self.slots.lock().unwrap();
        let id = slots
            .iter()
            .position(Option::is_none)
            .unwrap_or(slots.len());
        set_slot(&self.vm, id as u32, at, len, host, flags)?;
        if let Some(log) = &slot.log {
            track(log, Arc::clone(&self.vm), id as u32, len)
        }
        if id == slots.len() {
            slots.push(Some(slot))
        } else {
            slots[id] = Some(slot)
        }
        Ok(())
    }

    fn remove(&self, at: u64, owned: bool) -> Result<()> {
        let mut slots = self.slots.lock().unwrap();
        let (id, slot) = slots
            .iter_mut()
            .enumerate()
            .find(|(_, s)| {
                s.as_ref()
                    .is_some_and(|s| s.address == at && s.owner.is_some() == owned)
            })
            .ok_or_else(|| Error::Config(format!("no memory mapped at {at:#x}")))?;
        set_slot(&self.vm, id as u32, at, 0, 0, 0)?;
        if let Some(log) = slot.take().and_then(|s| s.log) {
            log.harvest_with(None)
        }
        Ok(())
    }

    fn stop(&self, result: Result<Stop>) {
        self.stop.lock().unwrap().get_or_insert(result);
        self.stopper.request();
    }

    fn route(&self, routes: &Routes) -> Result<()> {
        let entries: Vec<_> = routes
            .iter()
            .enumerate()
            .filter_map(|(pin, route)| {
                let (address_lo, data) = (*route)?;
                let mut entry = kvm_irq_routing_entry {
                    gsi: pin as u32,
                    type_: KVM_IRQ_ROUTING_MSI,
                    ..Default::default()
                };
                entry.u.msi = kvm_irq_routing_msi {
                    address_lo,
                    data,
                    ..Default::default()
                };
                Some(entry)
            })
            .collect();
        let table =
            KvmIrqRouting::from_entries(&entries).map_err(|e| Error::Config(e.to_string()))?;
        self.vm
            .set_gsi_routing(&table)
            .map_err(failed("KVM_SET_GSI_ROUTING"))
    }
}

fn msi(m: Message) -> kvm_msi {
    kvm_msi {
        address_lo: 0xfee0_0000 | m.destination << 12 | u32::from(m.logical) << 2,
        data: u32::from(m.vector) | m.mode << 8 | 1 << 14 | u32::from(m.level) << 15,
        ..Default::default()
    }
}

impl Interrupts for Kvm {
    fn intr(&self) -> Box<dyn Line> {
        Box::new(PicLine(Arc::clone(&self.intr)))
    }

    fn message(&self, message: Message) {
        if let Err(e) = self.vm.signal_msi(msi(message)) {
            self.stop(Err(failed("KVM_SIGNAL_MSI")(e)))
        }
    }

    fn pin_message(&self, pin: usize, message: Message) {
        // Split irqchip uses the reserved routes to decide which EOIs
        // must exit to the board. Publish the route before injection.
        let m = msi(message);
        let route = message.level.then_some((m.address_lo, m.data));
        let mut routes = self.routes.lock().unwrap();
        if routes[pin] != route {
            routes[pin] = route;
            if let Err(e) = self.route(&routes) {
                self.stop(Err(e));
                return;
            }
        }
        drop(routes);
        self.message(message)
    }
}

impl X86Vm for Kvm {
    fn new(config: Config, board: Option<Arc<dyn Board>>, _clock: Arc<Clock>) -> Result<Arc<Self>> {
        let board =
            board.ok_or_else(|| Error::Config("native execution needs a PC board".into()))?;
        let system = open()?;
        if config.cpus == 0 || config.cpus > 255 {
            return Err(Error::Config("unsupported native PC configuration".into()));
        }
        if config.debugger.is_some() && !system.check_extension(Cap::SetGuestDebug) {
            return Err(Error::Config("KVM does not support guest debugging".into()));
        }
        let vm = Arc::new(system.create_vm().map_err(failed("KVM_CREATE_VM"))?);
        // Reserve the identity map and three real-mode TSS pages in the
        // PCI hole, clear of the top-of-memory firmware and APICs.
        vm.set_identity_map_address(0xfef0_0000)
            .map_err(failed("KVM_SET_IDENTITY_MAP_ADDR"))?;
        vm.set_tss_address(0xfef0_1000)
            .map_err(failed("KVM_SET_TSS_ADDR"))?;
        vm.enable_cap(&kvm_enable_cap {
            cap: KVM_CAP_SPLIT_IRQCHIP,
            args: [PINS as u64, 0, 0, 0],
            ..Default::default()
        })
        .map_err(failed("KVM_CAP_SPLIT_IRQCHIP"))?;
        let cpuid = system
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(failed("KVM_GET_SUPPORTED_CPUID"))?;
        let (cpuid, nested) = vcpu::cpuid(cpuid, &config, &vm)?;
        let mut msrs = system
            .get_msr_index_list()
            .map_err(failed("KVM_GET_MSR_INDEX_LIST"))?
            .as_slice()
            .to_vec();
        // The system list includes VMX controls that KVM refuses to read
        // on a vCPU without CPUID.VMX.
        if nested != Some(KVM_STATE_NESTED_FORMAT_VMX) {
            msrs.retain(|index| !VMX_MSRS.contains(index));
        }
        let cpus = Cpus::new(config.cpus)?;
        let kick = Arc::clone(&cpus);
        let intr = Arc::new(Intr {
            raised: AtomicBool::new(false),
            cpus,
        });
        let mut machine = Self {
            debugger: config
                .debugger
                .as_ref()
                .map(|d| debug::Debug::new(config.cpus, d.waits)),
            vm,
            board,
            intr,
            model: config.model,
            cpuid,
            nested,
            msrs,
            stopper: Stopper::new(move || kick.kick()),
            routes: Mutex::new([None; PINS]),
            paused: Mutex::default(),
            slots: Mutex::default(),
            stop: Mutex::default(),
        };
        if let Some(debug) = &machine.debugger {
            debug.stub.watch(&mut machine.stopper);
        }
        let machine = Arc::new(machine);
        if let (Some(config), Some(debug)) = (config.debugger, &machine.debugger) {
            gdb::serve(
                &config.address,
                Arc::clone(&debug.stub),
                Arc::clone(&machine),
            )?;
        }
        Ok(machine)
    }

    fn map_part(
        &self,
        memory: &Memory,
        source: u64,
        len: u64,
        at: u64,
        writable: bool,
    ) -> Result<()> {
        let address = GuestAddress(source);
        let region = memory
            .find_region(address)
            .filter(|r| len <= r.len() - (source - r.start_addr().0))
            .ok_or_else(|| {
                Error::Config(format!("no contiguous memory at {source:#x}+{len:#x}"))
            })?;
        let host = region.as_ptr() as u64 + (source - region.start_addr().0);
        self.map_slot(
            Slot {
                address: at,
                owner: Some(Mapping {
                    memory: memory.clone(),
                    source,
                    len,
                    writable,
                }),
                log: None,
            },
            host,
            len,
            if writable { 0 } else { KVM_MEM_READONLY },
        )
    }
    fn unmap_part(&self, at: u64) -> Result<()> {
        self.remove(at, true)
    }
    // KVM runs with A20 permanently enabled. Legacy machines requiring
    // wraparound use the translator.
    fn set_a20(&self, _enabled: bool) {}
    fn device_wrote(&self, _address: u64, _bytes: u64) {}
    fn power(&self, stop: Stop) {
        self.stop(Ok(stop))
    }
}

impl Vm for Kvm {
    const HYPERVISOR: Option<&'static str> = Some("kvm");
    type Vcpu<'a> = KvmVcpu<'a>;
    type State = State;
    fn map(&self, memory: &Memory, access: Access) -> Result<()> {
        for (n, r) in memory.iter().enumerate() {
            let base = r.start_addr().0;
            if let Err(e) = self.map_part(memory, base, r.len(), base, access == Access::ReadWrite)
            {
                for r in memory.iter().take(n) {
                    self.unmap_part(r.start_addr().0)?
                }
                return Err(e);
            }
        }
        Ok(())
    }
    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()> {
        if memory.num_regions() != 1 || log.page() != PAGE {
            return Err(Error::Config(
                "logged memory needs one region with 4 KiB pages".into(),
            ));
        }
        let r = memory.iter().next().unwrap();
        self.map_slot(
            Slot {
                address: r.start_addr().0,
                owner: Some(Mapping {
                    memory: memory.clone(),
                    source: r.start_addr().0,
                    len: r.len(),
                    writable: true,
                }),
                log: Some(log),
            },
            r.as_ptr() as u64,
            r.len(),
            KVM_MEM_LOG_DIRTY_PAGES,
        )
    }
    fn unmap(&self, memory: &Memory) -> Result<()> {
        for region in memory.iter() {
            self.unmap_part(region.start_addr().0)?
        }
        Ok(())
    }
    unsafe fn map_host(&self, host: *mut u8, bytes: u64, at: u64) -> Result<()> {
        self.map_slot(
            Slot {
                address: at,
                owner: None,
                log: None,
            },
            host as u64,
            bytes,
            0,
        )
    }
    fn unmap_host(&self, at: u64) -> Result<()> {
        self.remove(at, false)
    }
    fn protect(&self, memory: &Memory, offset: u64, bytes: u64, _writable: bool) -> Result<()> {
        if offset
            .checked_add(bytes)
            .is_none_or(|end| end > crate::memory::size(memory))
        {
            return Err(Error::Config("protecting beyond the mapping".into()));
        }
        Ok(())
    }
    fn page(&self) -> u64 {
        PAGE
    }
    fn vcpu(&self, index: u32) -> Result<KvmVcpu<'_>> {
        KvmVcpu::new(self, index)
    }
    fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }
    fn sleep(&self) -> Sleep {
        Sleep::new(|| {})
    }
    fn save(&self) -> Result<State> {
        gdb::Target::stopped(self);
        let now = self.vm.get_clock().map_err(failed("KVM_GET_CLOCK"))?.clock;
        let clock = *self.paused.lock().unwrap().get_or_insert(now);
        Ok(State {
            clock,
            routes: *self.routes.lock().unwrap(),
            cpu: self.cpu().collect(),
        })
    }
    fn decode_state(&self, bytes: &[u8]) -> Result<State> {
        let state: State = crate::snapshot::decode(bytes)?;
        if self.cpu().ne(state.cpu.iter().copied()) {
            return Err(Error::State(
                "the saved PC requires a different native CPU".into(),
            ));
        }
        Ok(state)
    }
    fn restore(&self, state: &State) -> Result<()> {
        *self.paused.lock().unwrap() = Some(state.clock);
        self.route(&state.routes)?;
        *self.routes.lock().unwrap() = state.routes;
        Ok(())
    }
}
