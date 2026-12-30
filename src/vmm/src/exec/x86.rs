use super::{Stop, Vm};
use crate::{Result, clock::Clock, irq::Line, memory::Memory};
use std::sync::Arc;

pub use thufur_x86::{apic::Message, cpuid::Model};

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

pub trait Board: Send + Sync {
    fn acknowledge(&self) -> u8;
    /// An EOI for level-triggered `vector`.
    fn eoi(&self, vector: u8);
    /// The vectors for which one restored local APIC owes an EOI.
    fn apic_restored(&self, levels: &[u32; 8], cpus: usize);
    /// An x87 exception with CR0.NE clear, which raises FERR#.
    fn ferr(&self);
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

pub trait Interrupts: Send + Sync {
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

pub trait X86Vm: Vm + Interrupts + Sized + 'static {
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
    fn set_a20(&self, enabled: bool);
    fn device_wrote(&self, address: u64, bytes: u64);
    fn power(&self, stop: Stop);
}
