//! KVM on Linux: [`arm`] runs ARM64 machines and [`x86`] the PCs an x86-64
//! host can run natively. Both share opening KVM, memory slots with their
//! write logs, and the signal that sends a vCPU out of `KVM_RUN`.
#[cfg(target_arch = "aarch64")]
pub mod arm;
#[cfg(target_arch = "x86_64")]
pub mod x86;

use super::Log;
use crate::{Error, Result};
use kvm_bindings::{kvm_run, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm as System, VcpuFd, VmFd};
use std::{
    cell::Cell,
    marker::PhantomData,
    ptr,
    sync::{Arc, Mutex, OnceLock},
};

fn failed(call: &'static str) -> impl Fn(kvm_ioctls::Error) -> Error {
    move |error| Error::Hypervisor {
        call,
        code: error.errno(),
    }
}

fn absent(errno: i32) -> bool {
    matches!(errno, libc::ENOENT | libc::ENXIO | libc::ENODEV)
}

/// Opens KVM, saying what a user can do about a host that refuses.
fn open() -> Result<System> {
    System::new().map_err(|error| match error.errno() {
        code if absent(code) => Error::Config("this host has no KVM (/dev/kvm)".into()),
        libc::EACCES | libc::EPERM => Error::Config(
            "no permission to open /dev/kvm; add your user to the group that owns it, \
             usually kvm, and sign in again"
                .into(),
        ),
        _ => failed("open /dev/kvm")(error),
    })
}

/// One vCPU as other threads see it: the thread running it, as a word for
/// libc's that make `pthread_t` a pointer, which a signal sends out of the
/// kernel.
#[derive(Default)]
struct Cpu {
    thread: Mutex<Option<usize>>,
}

impl Cpu {
    fn kick(&self) {
        if let Some(thread) = *self.thread.lock().unwrap() {
            // SAFETY: The thread is recorded only while it holds its vCPU.
            unsafe { libc::pthread_kill(thread as libc::pthread_t, kick_signal()) };
        }
    }

    /// Records the calling thread as the one running `fd`, until the
    /// registration drops.
    fn register(&self, fd: &mut VcpuFd) -> Result<Registration<'_>> {
        let mut thread = self.thread.lock().unwrap();
        if thread.is_some() || !RUN.with(Cell::get).is_null() {
            return Err(Error::Config("vCPU thread already registered".into()));
        }
        RUN.with(|run| run.set(fd.get_kvm_run()));
        // SAFETY: pthread_self takes no arguments.
        *thread = Some(unsafe { libc::pthread_self() } as usize);
        Ok(Registration(self, PhantomData))
    }
}

/// A vCPU's thread as its [`Cpu`] records it. Its holder declares it before
/// the vCPU's fd, so it drops first and a kick never reaches an unmapped run
/// structure; it stays on the thread it records.
struct Registration<'a>(&'a Cpu, PhantomData<*mut ()>);

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        *self.0.thread.lock().unwrap() = None;
        RUN.with(|run| run.set(ptr::null_mut()));
    }
}

struct Cpus(Vec<Cpu>);

impl Cpus {
    fn new(count: u32) -> Result<Arc<Self>> {
        install_kick()?;
        Ok(Arc::new(Self((0..count).map(|_| Cpu::default()).collect())))
    }

    fn kick(&self) {
        self.0.iter().for_each(Cpu::kick);
    }
}

thread_local! {
    /// The run structure of the vCPU this thread holds.
    static RUN: Cell<*mut kvm_run> = const { Cell::new(ptr::null_mut()) };
}

fn kick_signal() -> libc::c_int {
    libc::SIGRTMIN()
}

extern "C" fn kicked(_signal: libc::c_int) {
    let run = RUN.with(Cell::get);
    if !run.is_null() {
        // SAFETY: The structure is the thread's vCPU's, mapped while it is
        // recorded; the kernel reads the flag only on this thread.
        unsafe { (*run).immediate_exit = 1 };
    }
}

/// Installs the kick's handler, once for the process.
fn install_kick() -> Result<()> {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    let installed = *INSTALLED.get_or_init(|| {
        // SAFETY: The action is a zeroed live local with the handler set; the
        // handler only stores to the thread's own run structure.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = kicked as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(kick_signal(), &action, ptr::null_mut()) == 0
        }
    });
    if installed {
        Ok(())
    } else {
        Err(Error::Config(
            "cannot install the vCPU kick's handler".into(),
        ))
    }
}

/// Sets memory slot `slot`; a size of zero removes it.
fn set_slot(vm: &VmFd, slot: u32, base: u64, size: u64, host: u64, flags: u32) -> Result<()> {
    let region = kvm_userspace_memory_region {
        slot,
        flags,
        guest_phys_addr: base,
        memory_size: size,
        userspace_addr: host,
    };
    // SAFETY: Each backend retains the mapping until the slot is removed.
    unsafe { vm.set_user_memory_region(region) }.map_err(failed("KVM_SET_USER_MEMORY_REGION"))
}

/// Has `log` harvest slot `slot`'s dirty bitmap, `bytes` long, from KVM.
fn track(log: &Log, vm: Arc<VmFd>, slot: u32, bytes: u64) {
    log.harvest_with(Some(Box::new(move |log: &Log| {
        let words = vm
            .get_dirty_log(slot, bytes as usize)
            .map_err(failed("KVM_GET_DIRTY_LOG"))?;
        log.merge(&words);
        Ok(())
    })));
}
