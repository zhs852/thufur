//! What an x86 board and its backend give each other. The board's
//! interrupt controllers deliver into the processors through the VM's
//! [`Interrupts`], made once the VM exists, and the processors reach back
//! into the board through its [`Board`]. The local APICs belong to the backend, whether
//! it emulates them or the hypervisor does. [`X86Backend`](super::X86Backend)
//! names the backend this host has.
use super::{Stop, Vm};
use crate::{Result, clock::Clock, irq::Line, memory::Memory};
use std::sync::Arc;

pub use thufur_x86::{apic::Message, cpuid::Model};

/// The processors a machine's vCPUs present.
pub struct Config {
    pub cpus: u32,
    pub brand: String,
    /// The TSC's frequency.
    pub hz: u64,
    pub model: Model,
    pub debugger: Option<Debugger>,
}

pub struct Debugger {
    /// `tcp:ADDRESS` or `unix:PATH`.
    pub address: String,
    /// Whether the boot vCPU waits for the debugger before its first
    /// instruction; otherwise connecting stops the guest.
    pub waits: bool,
}

/// The board's side of its processors' bus cycles and pins.
pub trait Board: Send + Sync {
    /// Answers INTR's acknowledge cycle with a vector.
    fn acknowledge(&self) -> u8;
    /// An EOI for level-triggered `vector`.
    fn eoi(&self, vector: u8);
    /// The vectors for which one restored local APIC owes an EOI.
    fn apic_restored(&self, levels: &[u32; 8], cpus: usize);
    /// An x87 exception with CR0.NE clear, which raises FERR#.
    fn ferr(&self);
    /// Answers a VMware backdoor call in place, or returns false.
    fn backdoor(&self, registers: &mut [u64; 8], rates: Option<(u64, u64)>) -> bool;
}

#[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
pub(super) fn backdoor(
    board: &dyn Board,
    regs: &mut [u64; 8],
    rates: Option<(u64, u64)>,
    privileged: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    use crate::device::vmport;
    let mut args = regs.map(|v| v & 0xffff_ffff);
    args[7] = vmport::MARKER.into();
    if args[0] as u32 != vmport::MAGIC
        || args[3] & 0xffff != vmport::PORT
        || (args[2] & 255 == thufur_x86::ports::BACKDOOR_CAPABILITIES && !privileged()?)
        || !board.backdoor(&mut args, rates)
    {
        regs[0] = u32::MAX.into();
        return Ok(false);
    }
    // IN clears the high half of RAX. Unchanged arguments keep theirs.
    regs[0] = args[0] & 0xffff_ffff;
    for (reg, &value) in regs[1..7].iter_mut().zip(&args[1..]) {
        if *reg as u32 != value as u32 {
            *reg = value & 0xffff_ffff;
        }
    }
    Ok(true)
}

/// Delivery into a VM's processors.
pub trait Interrupts: Send + Sync {
    /// Delivers `message` to the local APICs, as the I/O APIC and
    /// message-signaled interrupts send it.
    fn message(&self, message: Message);
    /// Delivers `message` from the I/O APIC's `pin`, which a backend whose
    /// local APICs are elsewhere needs to route the EOI of a level-triggered
    /// pin back to the board.
    fn pin_message(&self, _pin: usize, message: Message) {
        self.message(message)
    }
    /// The boot vCPU's INTR, which the PICs' output drives; it holds its
    /// level until the vCPU exists.
    fn intr(&self) -> Box<dyn Line>;
}

/// A backend that runs x86 machines.
pub trait X86Vm: Vm + Interrupts + Sized + 'static {
    /// A VM whose processors reach back into `board`, which a minimal
    /// board leaves out.
    fn new(config: Config, board: Option<Arc<dyn Board>>, clock: Arc<Clock>) -> Result<Arc<Self>>;
    /// Maps the `len` bytes of `memory` at its address `source` at guest
    /// physical `at` too, for as long as the VM lives or until
    /// [`X86Vm::unmap_part`].
    fn map_part(
        &self,
        memory: &Memory,
        source: u64,
        len: u64,
        at: u64,
        writable: bool,
    ) -> Result<()>;
    fn unmap_part(&self, at: u64) -> Result<()>;
    /// Opens or closes the A20 gate on every vCPU.
    fn set_a20(&self, enabled: bool);
    /// Tells the VM a device wrote guest memory.
    fn device_wrote(&self, address: u64, bytes: u64);
    /// Stops every vCPU for `stop`, as a device's power control asks.
    fn power(&self, stop: Stop);
}
