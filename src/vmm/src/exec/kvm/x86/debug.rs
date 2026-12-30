//! Software breakpoints live in RAM only between a continue and the next
//! all-CPU stop.
use super::{Kvm, KvmVcpu, failed};
use crate::{
    Result,
    exec::gdb,
    memory::{Bytes, GuestAddress, Memory},
};
use kvm_bindings::{
    KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_INJECT_BP, KVM_GUESTDBG_INJECT_DB, KVM_GUESTDBG_SINGLESTEP,
    KVM_GUESTDBG_USE_HW_BP, KVM_GUESTDBG_USE_SW_BP, Msrs, kvm_debug_exit_arch, kvm_guest_debug,
    kvm_msr_entry, kvm_regs, kvm_sregs,
};
use std::sync::{Arc, Mutex};
use thufur_x86::{State, fpu::Xmm, msr::KERNEL_GS_BASE, rflags, set_rflags};

const INT3: u8 = 0xcc;

pub(super) struct Debug {
    pub stub: Arc<gdb::Debugger>,
    points: Mutex<Points>,
}

#[derive(Default)]
struct Points {
    hardware: Vec<u64>,
    software: Vec<Software>,
}

struct Software {
    address: u64,
    memory: Memory,
    at: GuestAddress,
    saved: Option<u8>,
}

impl Software {
    fn patch(&mut self) {
        let byte = self.memory.read_obj(self.at).expect("mapped breakpoint");
        self.memory
            .write_obj(INT3, self.at)
            .expect("mapped breakpoint");
        self.saved = Some(byte);
    }

    fn restore(&mut self) {
        if let Some(byte) = self.saved.take()
            && self.memory.read_obj::<u8>(self.at).ok() == Some(INT3)
        {
            self.memory
                .write_obj(byte, self.at)
                .expect("mapped breakpoint");
        }
    }
}

impl Debug {
    pub fn new(cpus: u32, waits: bool) -> Self {
        Self {
            stub: Arc::new(gdb::Debugger::new(cpus, waits)),
            points: Mutex::default(),
        }
    }

    pub fn control(&self, step: bool) -> kvm_guest_debug {
        let mut debug = kvm_guest_debug::default();
        if step {
            debug.control = KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP;
            return debug;
        }
        let points = self.points.lock().unwrap();
        if !points.software.is_empty() {
            debug.control |= KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_SW_BP;
        }
        if !points.hardware.is_empty() {
            debug.control |= KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP;
            let dr = &mut debug.arch.debugreg;
            dr[7] = 1 << 10;
            for (i, &address) in points.hardware.iter().enumerate() {
                dr[i] = address;
                dr[7] |= 2 << (i * 2);
            }
        }
        debug
    }
}

impl gdb::Target for Kvm {
    fn interrupt(&self) {
        self.intr.cpus.kick();
    }

    fn stopped(&self) {
        if let Some(debug) = &self.debugger {
            for point in &mut debug.points.lock().unwrap().software {
                point.restore();
            }
        }
    }

    fn resume(&self, step: bool) {
        if !step && !self.stopper.requested() {
            let debug = self.debugger.as_ref().unwrap();
            for point in &mut debug.points.lock().unwrap().software {
                point.patch();
            }
        }
    }

    fn detach(&self) {
        self.stopped();
        *self.debugger.as_ref().unwrap().points.lock().unwrap() = Points::default();
    }
}

impl KvmVcpu<'_> {
    pub(super) fn guest_debug(&self, debug: &kvm_guest_debug) -> Result<()> {
        self.fd
            .set_guest_debug(debug)
            .map_err(failed("KVM_SET_GUEST_DEBUG"))
    }

    pub(super) fn debug_exit(
        &self,
        index: usize,
        control: &kvm_guest_debug,
        exit: &kvm_debug_exit_arch,
    ) -> Result<()> {
        let debug = self.vm.debugger.as_ref().unwrap();
        let ours = match exit.exception {
            1 => {
                (control.control & KVM_GUESTDBG_SINGLESTEP != 0 && exit.dr6 & (1 << 14) != 0)
                    || control.control & KVM_GUESTDBG_USE_HW_BP != 0
                        && (0..4).any(|i| {
                            exit.dr6 & (1 << i) != 0 && control.arch.debugreg[i] == exit.pc
                        })
            }
            3 => debug
                .points
                .lock()
                .unwrap()
                .software
                .iter()
                .any(|p| p.address == exit.pc),
            _ => {
                return Err(crate::Error::Guest(format!(
                    "unexpected debug exception {}",
                    exit.exception
                )));
            }
        };
        if ours {
            debug.stub.hit(index, self.vm);
            Ok(())
        } else {
            // A guest's own INT3 or trap flag still belongs to its handler.
            let mut inject = *control;
            inject.control |= if exit.exception == 3 {
                KVM_GUESTDBG_INJECT_BP
            } else {
                KVM_GUESTDBG_INJECT_DB
            };
            self.guest_debug(&inject)
        }
    }

    fn mapping(&self, at: u64, len: usize, write: bool) -> Option<(Memory, GuestAddress)> {
        self.vm
            .slots
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .find_map(|slot| {
                let mapping = slot.owner.as_ref()?;
                let offset = at.checked_sub(slot.address)?;
                (offset.checked_add(len as u64)? <= mapping.len && (!write || mapping.writable))
                    .then(|| {
                        (
                            mapping.memory.clone(),
                            GuestAddress(mapping.source + offset),
                        )
                    })
            })
    }
}

fn registers(r: &mut kvm_regs) -> [&mut u64; 16] {
    [
        &mut r.rax, &mut r.rcx, &mut r.rdx, &mut r.rbx, &mut r.rsp, &mut r.rbp, &mut r.rsi,
        &mut r.rdi, &mut r.r8, &mut r.r9, &mut r.r10, &mut r.r11, &mut r.r12, &mut r.r13,
        &mut r.r14, &mut r.r15,
    ]
}

fn cs_base(s: &kvm_sregs) -> u64 {
    if s.cs.l != 0 { 0 } else { s.cs.base }
}

fn xmm(bytes: [u8; 16]) -> Xmm {
    let value = u128::from_le_bytes(bytes);
    Xmm([value as u64, (value >> 64) as u64])
}

fn bytes(Xmm([lo, hi]): Xmm) -> [u8; 16] {
    (u128::from(lo) | u128::from(hi) << 64).to_le_bytes()
}

impl gdb::Cpu for KvmVcpu<'_> {
    fn state(&self) -> Option<State> {
        let mut r = self.fd.get_regs().ok()?;
        let s = self.fd.get_sregs().ok()?;
        let mut msrs = Msrs::from_entries(&[kvm_msr_entry {
            index: KERNEL_GS_BASE as u32,
            ..Default::default()
        }])
        .ok()?;
        (self.fd.get_msrs(&mut msrs).ok()? == 1).then_some(())?;
        let mut state = State {
            regs: registers(&mut r).map(|v| *v),
            rip: cs_base(&s).wrapping_add(r.rip),
            cr0: s.cr0,
            cr2: s.cr2,
            cr3: s.cr3,
            cr4: s.cr4,
            efer: s.efer,
            kernel_gs_base: msrs.as_slice()[0].data,
            ..State::default()
        };
        set_rflags(&mut state, r.rflags);
        for (target, src) in state
            .segments
            .0
            .iter_mut()
            .zip([s.es, s.cs, s.ss, s.ds, s.fs, s.gs])
        {
            target.selector = src.selector.into();
            target.base = src.base;
        }
        let f = self.fd.get_fpu().ok()?;
        let out = &mut state.fpu;
        out.fcw = f.fcw.into();
        out.fsw = f.fsw.into();
        out.ftw = f.ftwx.into();
        out.fop = f.last_opcode.into();
        out.fip = f.last_ip;
        out.fdp = f.last_dp;
        out.mxcsr = f.mxcsr.into();
        out.xmm[..16].copy_from_slice(&f.xmm.map(xmm));
        // FXSAVE stores ST(0) first, while State indexes physical x87 registers.
        out.st = f.fpr.map(xmm);
        out.st.rotate_right(usize::from(f.fsw >> 11 & 7));
        Some(state)
    }

    fn set_state(&mut self, state: State) -> Option<()> {
        let s = self.fd.get_sregs().ok()?;
        let mut r = kvm_regs {
            rip: state.rip.checked_sub(cs_base(&s))?,
            rflags: rflags(&state),
            ..Default::default()
        };
        if s.cs.l == 0 && r.rip > u32::MAX.into() {
            return None;
        }
        for (reg, value) in registers(&mut r).into_iter().zip(state.regs) {
            *reg = value;
        }
        let old = self.fd.get_fpu().ok()?;
        let mut f = old;
        f.fpr = state.fpu.st.map(bytes);
        f.fpr.rotate_left(usize::from(f.fsw >> 11 & 7));
        for (reg, value) in f.xmm.iter_mut().zip(state.fpu.xmm) {
            *reg = bytes(value);
        }
        if f != old {
            self.fd.set_fpu(&f).ok()?;
        }
        if self.fd.set_regs(&r).is_err() {
            if f != old {
                let _ = self.fd.set_fpu(&old);
            }
            return None;
        }
        Some(())
    }

    fn physical(&self, address: u64) -> Option<u64> {
        let mapping = self.fd.translate_gva(address).ok()?;
        (mapping.valid != 0).then_some(mapping.physical_address)
    }

    fn peek(&self, at: u64, bytes: &mut [u8]) -> bool {
        self.mapping(at, bytes.len(), false)
            .is_some_and(|(m, at)| m.read_slice(bytes, at).is_ok())
    }

    fn poke(&self, at: u64, bytes: &[u8]) -> bool {
        self.mapping(at, bytes.len(), true)
            .is_some_and(|(m, at)| m.write_slice(bytes, at).is_ok())
    }

    fn step_over(&self) -> bool {
        let points = self.vm.debugger.as_ref().unwrap().points.lock().unwrap();
        if points.hardware.is_empty() && points.software.is_empty() {
            return false;
        }
        let (Ok(r), Ok(s)) = (self.fd.get_regs(), self.fd.get_sregs()) else {
            return false;
        };
        let pc = cs_base(&s).wrapping_add(r.rip);
        points.hardware.contains(&pc) || points.software.iter().any(|p| p.address == pc)
    }

    fn breakpoint(&self, address: u64, hardware: bool, add: bool) -> Option<()> {
        let mut points = self.vm.debugger.as_ref()?.points.lock().unwrap();
        if hardware {
            if !add {
                points.hardware.retain(|&a| a != address);
            } else if !points.hardware.contains(&address) {
                (points.hardware.len() < 4).then_some(())?;
                points.hardware.push(address);
            }
        } else if !add {
            points.software.retain(|p| p.address != address);
        } else if !points.software.iter().any(|p| p.address == address) {
            let (memory, at) = self.mapping(self.physical(address)?, 1, true)?;
            points.software.push(Software {
                address,
                memory,
                at,
                saved: None,
            });
        }
        Some(())
    }
}
