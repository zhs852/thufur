//! The native PC vCPU. Pending I/O must be completed with one more KVM_RUN
//! before its registers can be captured, even when a device requested a stop.
use super::{Kvm, failed};
use crate::{
    Error, Result,
    bus::Io,
    device::vmport,
    exec::{
        Stop, Vcpu,
        kvm::Registration,
        x86::{Config, Model},
    },
};
use kvm_bindings::{
    CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KVM_STATE_NESTED_FORMAT_SVM,
    KVM_STATE_NESTED_FORMAT_VMX, KVM_STATE_NESTED_GUEST_MODE, Msrs, Xsave, kvm_cpuid_entry2,
    kvm_debugregs, kvm_interrupt, kvm_lapic_state, kvm_mp_state, kvm_msr_entry, kvm_nested_state,
    kvm_regs, kvm_sregs, kvm_vcpu_events, kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::{Cap, KvmNestedStateBuffer, VcpuExit, VcpuFd};
use serde::{Deserialize, Serialize};
use std::{os::fd::AsRawFd, sync::atomic::Ordering};
use thufur_x86::cpuid::{HTT, TSC_DEADLINE, brand_leaf, p6_leaves};

/// `KVM_INTERRUPT`: `_IOW(KVMIO, 0x86, struct kvm_interrupt)`, which
/// kvm-ioctls does not wrap.
const INTERRUPT: libc::Ioctl = 0x4004_ae86;
const NESTED_SIZES: std::ops::RangeInclusive<usize> =
    size_of::<kvm_nested_state>()..=size_of::<KvmNestedStateBuffer>();

#[derive(Serialize, Deserialize)]
pub struct VcpuState {
    registers: Registers,
    model: Model,
    nested: Option<Box<KvmNestedStateBuffer>>,
}

#[derive(Serialize, Deserialize)]
struct Registers {
    regs: kvm_regs,
    sregs: kvm_sregs,
    debug: kvm_debugregs,
    events: kvm_vcpu_events,
    lapic: kvm_lapic_state,
    mp: kvm_mp_state,
    xcrs: kvm_xcrs,
    xsave: kvm_xsave,
    extra: Vec<u32>,
    msrs: Vec<kvm_msr_entry>,
    khz: u32,
}

pub struct KvmVcpu<'a> {
    pub(super) vm: &'a Kvm,
    _registration: Registration<'a>,
    pub(super) fd: VcpuFd,
    index: usize,
    paused_tsc: Option<kvm_msr_entry>,
}

pub(super) fn cpuid(
    mut supported: CpuId,
    config: &Config,
    vm: &kvm_ioctls::VmFd,
) -> Result<(CpuId, Option<u32>)> {
    let features = supported
        .as_mut_slice()
        .iter_mut()
        .find(|e| e.function == 1)
        .ok_or_else(|| Error::Config("KVM omitted the CPU feature leaf".into()))?;
    if config.model == Model::P6 {
        // Clearing long mode alone would still expose the host's extended
        // leaves, caches and XSAVE state on a Pentium III.
        let entries: Vec<_> = p6_leaves(config.brand.as_bytes())
            .map(|(function, [eax, ebx, ecx, edx])| kvm_cpuid_entry2 {
                function,
                eax,
                ebx,
                ecx,
                edx: if function == 1 {
                    edx & features.edx
                } else {
                    edx
                },
                ..Default::default()
            })
            .collect();
        return Ok((
            CpuId::from_entries(&entries).map_err(|e| Error::Config(e.to_string()))?,
            None,
        ));
    }
    // One package, one thread per core.
    features.ebx = features.ebx & 0xffff | config.cpus << 16;
    features.ecx |= 1 << 31;
    features.edx = (features.edx & !HTT) | if config.cpus > 1 { HTT } else { 0 };
    if vm.check_extension(Cap::TscDeadlineTimer) {
        features.ecx |= TSC_DEADLINE;
    }

    // Only expose an extension KVM can save into this ABI's buffer.
    let can_save = NESTED_SIZES.contains(&(vm.check_extension_int(Cap::NestedState) as usize));
    let mut nested = None;
    for e in supported.as_mut_slice() {
        let (bit, format) = match e.function {
            1 => (1 << 5, KVM_STATE_NESTED_FORMAT_VMX),
            0x8000_0001 => (1 << 2, KVM_STATE_NESTED_FORMAT_SVM),
            _ => continue,
        };
        if !can_save {
            e.ecx &= !bit;
        } else if e.ecx & bit != 0 {
            nested = Some(format);
        }
    }
    if nested != Some(KVM_STATE_NESTED_FORMAT_SVM) {
        supported.retain(|e| e.function != 0x8000_000a);
    }
    // KVM can return just one empty subleaf. Describe one thread per
    // core, the package, and an explicit terminator for both interfaces.
    let count = config.cpus;
    let shift = count.next_power_of_two().trailing_zeros();
    for function in [0xb, 0x1f] {
        if !supported.as_slice().iter().any(|e| e.function == function) {
            continue;
        }
        supported.retain(|e| e.function != function);
        for (index, (eax, ebx, kind)) in [(0, 1, 1), (shift, count, 2), (0, 0, 0)]
            .into_iter()
            .enumerate()
        {
            supported
                .push(kvm_cpuid_entry2 {
                    function,
                    index: index as u32,
                    flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
                    eax,
                    ebx,
                    ecx: kind << 8 | index as u32,
                    ..Default::default()
                })
                .map_err(|e| Error::Config(e.to_string()))?;
        }
    }
    for e in supported.as_mut_slice() {
        match e.function {
            4 | 0x8000_001d if e.eax & 31 != 0 => {
                e.eax = e.eax & 0x3fff | (count - 1).min(63) << 26
            }
            0x8000_0002..=0x8000_0004 => {
                [e.eax, e.ebx, e.ecx, e.edx] = brand_leaf(e.function, config.brand.as_bytes())
            }
            0x8000_0008 => e.ecx = (e.ecx & !0xf0ff) | shift << 12 | (count - 1),
            0x8000_001e => [e.eax, e.ebx, e.ecx, e.edx] = [0; 4],
            _ => {}
        }
    }
    Ok((supported, nested))
}

impl<'a> KvmVcpu<'a> {
    pub(super) fn new(vm: &'a Kvm, index: u32) -> Result<Self> {
        let cpus = &vm.intr.cpus.0;
        let cpu = cpus
            .get(index as usize)
            .ok_or_else(|| Error::Config(format!("no vCPU {index}")))?;
        let mut fd = vm
            .vm
            .create_vcpu(index.into())
            .map_err(failed("KVM_CREATE_VCPU"))?;
        let mut cpuid = vm.cpuid.clone();
        for e in cpuid.as_mut_slice() {
            match e.function {
                1 => e.ebx |= index << 24,
                0xb | 0x1f => e.edx = index,
                0x8000_001e => [e.eax, e.ebx] = [index; 2],
                _ => {}
            }
        }
        fd.set_cpuid2(&cpuid).map_err(failed("KVM_SET_CPUID2"))?;
        // KVM reset the BSP before it had a CPUID table. INIT on the
        // other CPUs already uses the signature from leaf 1.
        if index == 0 {
            let mut regs = fd.get_regs().map_err(failed("KVM_GET_REGS"))?;
            regs.rdx = cpuid
                .as_slice()
                .iter()
                .find(|e| e.function == 1)
                .unwrap()
                .eax
                .into();
            fd.set_regs(&regs).map_err(failed("KVM_SET_REGS"))?;
        }
        let registration = cpu.register(&mut fd)?;
        Ok(Self {
            vm,
            _registration: registration,
            fd,
            index: index as usize,
            paused_tsc: None,
        })
    }

    fn execute<const DEBUG: bool>(&mut self, io: &mut Io) -> Result<Stop> {
        let debugger = self.vm.debugger.as_ref().filter(|_| DEBUG);
        let mut control = kvm_bindings::kvm_guest_debug::default();
        let mut pending = false;
        loop {
            self.fd.set_kvm_immediate_exit(0);
            if self.vm.stopper.requested() || debugger.is_some_and(|d| d.stub.wanted()) {
                if pending {
                    self.fd.set_kvm_immediate_exit(1);
                } else {
                    if control.control != 0 {
                        control = Default::default();
                        self.guest_debug(&control)?;
                    }
                    if let Some(debug) = debugger
                        && !self.vm.stopper.requested()
                    {
                        let vm = self.vm;
                        let step = debug.stub.park(self.index, self, || vm.stopper.requested());
                        if !vm.stopper.requested() {
                            control = debug.control(step);
                            if control.control != 0 {
                                self.guest_debug(&control)?;
                            }
                        }
                        continue;
                    }
                    return self
                        .vm
                        .stop
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or(Ok(Stop::Requested));
                }
            } else if self.index == 0 {
                self.pic()?;
            }
            let run = self.fd.get_kvm_run() as *const kvm_bindings::kvm_run;
            // SAFETY: Only used on I/O exits, while the mapped run structure
            // is live. The data slices from run() are past the header.
            let width = || usize::from(unsafe { (*run).__bindgen_anon_1.io.size });
            pending = true;
            match self.fd.run() {
                Ok(VcpuExit::MmioRead(at, data)) => {
                    if !io.mmio.read(at, data) {
                        data.fill(0xff)
                    }
                }
                Ok(VcpuExit::MmioWrite(at, data)) => {
                    io.mmio.write(at, data);
                }
                Ok(VcpuExit::IoIn(port, data))
                    if u64::from(port) == vmport::PORT && width() == 4 && data.len() == 4 =>
                {
                    let out = data.as_mut_ptr();
                    let value = self.backdoor()?;
                    // SAFETY: GET/SET_REGS do not change the I/O buffer,
                    // valid up to the next run. Its length was checked.
                    unsafe { out.cast::<u32>().write_unaligned(value) }
                }
                Ok(VcpuExit::IoIn(port, data)) => {
                    for item in data.chunks_exact_mut(width()) {
                        if !io.pio.read(port.into(), item) {
                            item.fill(0xff)
                        }
                    }
                }
                Ok(VcpuExit::IoOut(port, data)) => {
                    for item in data.chunks_exact(width()) {
                        io.pio.write(port.into(), item);
                    }
                }
                Ok(VcpuExit::IoapicEoi(vector)) => {
                    pending = false;
                    self.vm.board.eoi(vector)
                }
                Ok(VcpuExit::Debug(exit)) if DEBUG => {
                    pending = false;
                    self.debug_exit(self.index, &control, &exit)?;
                }
                Ok(VcpuExit::Shutdown) => return Ok(Stop::Reset),
                Ok(VcpuExit::Intr | VcpuExit::IrqWindowOpen) => pending = false,
                Err(e) if matches!(e.errno(), libc::EINTR | libc::EAGAIN) => pending = false,
                Err(e) => return Err(failed("KVM_RUN")(e)),
                Ok(exit) => return Err(Error::Guest(format!("unhandled exit {exit:?}"))),
            }
        }
    }

    fn pic(&mut self) -> Result<()> {
        let high = self.vm.intr.raised.load(Ordering::Acquire);
        let run = self.fd.get_kvm_run();
        run.request_interrupt_window = u8::from(high);
        if high && run.ready_for_interrupt_injection != 0 && run.if_flag != 0 {
            run.request_interrupt_window = 0;
            let interrupt = kvm_interrupt {
                irq: self.vm.board.acknowledge().into(),
            };
            // SAFETY: The kernel reads one live interrupt on this vCPU.
            if unsafe { libc::ioctl(self.fd.as_raw_fd(), INTERRUPT, &interrupt) } != 0 {
                return Err(Error::Hypervisor {
                    call: "KVM_INTERRUPT",
                    code: std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
                });
            }
        }
        Ok(())
    }

    fn backdoor(&self) -> Result<u32> {
        let mut regs = self.fd.get_regs().map_err(failed("KVM_GET_REGS"))?;
        if regs.rax as u32 != vmport::MAGIC || regs.rdx & 0xffff != vmport::PORT {
            return Ok(u32::MAX);
        }
        if regs.rcx & 255 == thufur_x86::ports::BACKDOOR_CAPABILITIES
            && self.fd.get_sregs().map_err(failed("KVM_GET_SREGS"))?.cs.dpl != 0
        {
            return Ok(u32::MAX);
        }
        let mut args = [
            regs.rax,
            regs.rbx,
            regs.rcx,
            regs.rdx,
            regs.rsi,
            regs.rdi,
            regs.rbp,
            vmport::MARKER.into(),
        ]
        .map(|r| r & 0xffff_ffff);
        if !self.vm.board.backdoor(&mut args, None) {
            return Ok(u32::MAX);
        }
        for (field, value) in [
            &mut regs.rbx,
            &mut regs.rcx,
            &mut regs.rdx,
            &mut regs.rsi,
            &mut regs.rdi,
            &mut regs.rbp,
        ]
        .into_iter()
        .zip(&args[1..])
        {
            if *field as u32 != *value as u32 {
                *field = *value & 0xffff_ffff
            }
        }
        self.fd.set_regs(&regs).map_err(failed("KVM_SET_REGS"))?;
        Ok(args[0] as u32)
    }

    fn write_msrs(&self, entries: &[kvm_msr_entry]) -> Result<()> {
        for group in entries.chunks(128) {
            let chunk = Msrs::from_entries(group).map_err(|e| Error::State(e.to_string()))?;
            let n = self.fd.set_msrs(&chunk).map_err(failed("KVM_SET_MSRS"))?;
            if n != group.len() {
                return Err(Error::State(format!(
                    "cannot restore MSR {:#x}",
                    group[n].index
                )));
            }
        }
        Ok(())
    }

    fn xsave(&self) -> Result<Xsave> {
        let size = self.vm.vm.check_extension_int(Cap::Xsave2).max(0) as usize;
        let words = size.saturating_sub(size_of::<kvm_xsave>()).div_ceil(4);
        Xsave::new(words).map_err(|e| Error::State(e.to_string()))
    }

    fn check_nested(&self, state: &KvmNestedStateBuffer) -> Result<()> {
        let format = u32::from(state.format);
        if self.vm.nested != Some(format) || !NESTED_SIZES.contains(&(state.size as usize)) {
            return Err(Error::State("incompatible nested CPU state".into()));
        }
        // KVM cannot safely resume a live L2 on AMD, even on the same host.
        if format == KVM_STATE_NESTED_FORMAT_SVM
            && u32::from(state.flags) & KVM_STATE_NESTED_GUEST_MODE != 0
        {
            return Err(Error::State(
                "shut down the nested AMD guest before saving".into(),
            ));
        }
        Ok(())
    }
}

impl Vcpu for KvmVcpu<'_> {
    type State = VcpuState;
    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        if pc >= 1 << 20 {
            return Err(Error::Config("entry is beyond real mode memory".into()));
        }
        let mut s = self.fd.get_sregs().map_err(failed("KVM_GET_SREGS"))?;
        s.cs.base = pc & !0xffff;
        s.cs.selector = (s.cs.base >> 4) as u16;
        self.fd.set_sregs(&s).map_err(failed("KVM_SET_SREGS"))?;
        self.fd
            .set_regs(&kvm_regs {
                rflags: 2,
                rip: pc & 0xffff,
                rdi: context,
                ..Default::default()
            })
            .map_err(failed("KVM_SET_REGS"))
    }

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        // The runtime stops every CPU before a pause or snapshot. Restore
        // the shared clock once, and each CPU's TSC just before re-entry.
        if let Some(clock) = self.vm.paused.lock().unwrap().take() {
            self.vm
                .vm
                .set_clock(&kvm_bindings::kvm_clock_data {
                    clock,
                    ..Default::default()
                })
                .map_err(failed("KVM_SET_CLOCK"))?;
        }
        if let Some(tsc) = self.paused_tsc.take() {
            self.write_msrs(&[tsc])?;
        }
        if self.vm.debugger.is_some() {
            self.execute::<true>(io)
        } else {
            self.execute::<false>(io)
        }
    }

    fn save(&mut self) -> Result<Self::State> {
        let mut x = self.xsave()?;
        let extra = if x.as_slice().is_empty() {
            Vec::new()
        } else {
            // SAFETY: x includes all extra words reported by this VM.
            unsafe { self.fd.get_xsave2(&mut x) }.map_err(failed("KVM_GET_XSAVE2"))?;
            x.as_slice().to_vec()
        };
        let xsave = if extra.is_empty() {
            self.fd.get_xsave().map_err(failed("KVM_GET_XSAVE"))?
        } else {
            kvm_xsave {
                region: x.as_fam_struct_ref().xsave.region,
                ..Default::default()
            }
        };
        let mut msrs = Vec::new();
        for indices in self.vm.msrs.chunks(128) {
            let mut chunk = Msrs::new(indices.len()).map_err(|e| Error::State(e.to_string()))?;
            for (entry, &index) in chunk.as_mut_slice().iter_mut().zip(indices) {
                entry.index = index;
            }
            let n = self
                .fd
                .get_msrs(&mut chunk)
                .map_err(failed("KVM_GET_MSRS"))?;
            if n != indices.len() {
                return Err(Error::State(format!("cannot read MSR {:#x}", indices[n])));
            }
            msrs.extend_from_slice(chunk.as_slice());
        }
        // The TSC runs on through a pause; the guest's stands at the first
        // capture.
        if let Some(tsc) = msrs
            .iter_mut()
            .find(|m| u64::from(m.index) == thufur_x86::msr::TIME_STAMP_COUNTER)
        {
            *tsc = *self.paused_tsc.get_or_insert(*tsc);
        }
        let registers = Registers {
            regs: self.fd.get_regs().map_err(failed("KVM_GET_REGS"))?,
            sregs: self.fd.get_sregs().map_err(failed("KVM_GET_SREGS"))?,
            debug: self
                .fd
                .get_debug_regs()
                .map_err(failed("KVM_GET_DEBUGREGS"))?,
            events: self
                .fd
                .get_vcpu_events()
                .map_err(failed("KVM_GET_VCPU_EVENTS"))?,
            lapic: self.fd.get_lapic().map_err(failed("KVM_GET_LAPIC"))?,
            mp: self.fd.get_mp_state().map_err(failed("KVM_GET_MP_STATE"))?,
            xcrs: self.fd.get_xcrs().map_err(failed("KVM_GET_XCRS"))?,
            khz: self.fd.get_tsc_khz().map_err(failed("KVM_GET_TSC_KHZ"))?,
            msrs,
            xsave,
            extra,
        };
        let nested = if self.vm.nested.is_some() {
            let mut nested = Box::new(KvmNestedStateBuffer::empty());
            // Even without a VMCS or VMCB payload, the header holds VMXON
            // or the global interrupt flag.
            self.fd
                .nested_state(&mut nested)
                .map_err(failed("KVM_GET_NESTED_STATE"))?;
            self.check_nested(&nested)?;
            Some(nested)
        } else {
            None
        };
        Ok(VcpuState {
            registers,
            model: self.vm.model,
            nested,
        })
    }

    fn restore(&mut self, state: &VcpuState) -> Result<()> {
        let s = &state.registers;
        let mut x = self.xsave()?;
        if state.model != self.vm.model
            || s.extra.len() != x.as_slice().len()
            || s.msrs
                .iter()
                .map(|m| m.index)
                .ne(self.vm.msrs.iter().copied())
        {
            return Err(Error::State("incompatible native CPU state".into()));
        }
        if let Some(nested) = &state.nested {
            self.check_nested(nested)?;
        }
        if self.fd.get_tsc_khz().map_err(failed("KVM_GET_TSC_KHZ"))? != s.khz {
            self.fd
                .set_tsc_khz(s.khz)
                .map_err(failed("KVM_SET_TSC_KHZ"))?;
        }
        self.fd.set_regs(&s.regs).map_err(failed("KVM_SET_REGS"))?;
        self.fd
            .set_sregs(&s.sregs)
            .map_err(failed("KVM_SET_SREGS"))?;
        self.fd.set_xcrs(&s.xcrs).map_err(failed("KVM_SET_XCRS"))?;
        x.as_mut_slice().copy_from_slice(&s.extra);
        // SAFETY: Only the fixed part is changed. The length stays equal
        // to this VM's XSAVE allocation, independently of the input.
        unsafe {
            x.as_mut_fam_struct().xsave.region = s.xsave.region;
            self.fd.set_xsave2(&x)
        }
        .map_err(failed("KVM_SET_XSAVE"))?;
        self.fd
            .set_debug_regs(&s.debug)
            .map_err(failed("KVM_SET_DEBUGREGS"))?;
        self.fd
            .set_lapic(&s.lapic)
            .map_err(failed("KVM_SET_LAPIC"))?;
        self.write_msrs(&s.msrs)?;
        // VMX needs IA32_FEATURE_CONTROL and SVM needs EFER.SVME in place.
        if let Some(nested) = &state.nested {
            self.fd
                .set_nested_state(nested)
                .map_err(failed("KVM_SET_NESTED_STATE"))?;
        }
        self.fd
            .set_mp_state(s.mp)
            .map_err(failed("KVM_SET_MP_STATE"))?;
        self.fd
            .set_vcpu_events(&s.events)
            .map_err(failed("KVM_SET_VCPU_EVENTS"))?;
        if self.index == 0 && s.mp.mp_state == kvm_bindings::KVM_MP_STATE_HALTED {
            // Prime the fresh run page without executing guest code. A PIC
            // line already high at resume won't send another kick to wake HLT.
            self.fd.set_kvm_immediate_exit(1);
            match self.fd.run() {
                Err(e) if e.errno() == libc::EINTR => {}
                Err(e) => return Err(failed("KVM_RUN")(e)),
                Ok(exit) => return Err(Error::State(format!("unexpected exit {exit:?}"))),
            }
        }
        // The TMR names the level-triggered vectors this APIC still owes an
        // EOI, which the board's I/O APIC waits to hear from every vCPU.
        let tmr = std::array::from_fn(|index| {
            let at = 0x180 + 0x10 * index;
            u32::from_le_bytes(std::array::from_fn(|byte| s.lapic.regs[at + byte] as u8))
        });
        self.vm.board.apic_restored(&tmr, self.vm.intr.cpus.0.len());
        Ok(())
    }
}
