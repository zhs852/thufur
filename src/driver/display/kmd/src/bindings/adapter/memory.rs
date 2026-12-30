//! The registers of the memory the driver returns to the host. Only the
//! driver's reclaim thread uses them, each in one access, so they need none
//! of the execution's serialization.
use super::*;

#[derive(Clone, Copy)]
pub(in crate::bindings) struct MemoryPort {
    registers: RegisterView,
    pub base: u64,
    pub bytes: u64,
    pub piece: u64,
}

impl Adapter {
    /// The port, on a host that takes memory back; an older one reads zero.
    pub(in crate::bindings) fn memory_port(&self) -> Option<MemoryPort> {
        let (base, bytes, piece) = (
            self.registers.read(REG_MEMORY_BASE),
            self.registers.read(REG_MEMORY_BYTES),
            self.registers.read(REG_MEMORY_PIECE),
        );
        let valid = bytes != 0
            && bytes <= 1 << 40
            && (4096..=2 << 20).contains(&piece)
            && piece.is_power_of_two()
            && base.is_multiple_of(piece)
            && bytes.is_multiple_of(piece)
            && base.checked_add(bytes).is_some();
        valid.then_some(MemoryPort {
            registers: RegisterView(self.registers.base),
            base,
            bytes,
            piece,
        })
    }
}

impl MemoryPort {
    pub fn target(self) -> u64 {
        self.registers.read(REG_MEMORY_TARGET)
    }

    /// Changes when the host has forgotten which pieces are out.
    pub fn generation(self) -> u64 {
        self.registers.read(REG_MEMORY_GENERATION)
    }

    /// Tells the host which pieces from `window` are out: a bit each in the
    /// page at physical address `bitmap`, which the host reads before the
    /// second write returns.
    pub fn report(self, window: u64, bitmap: u64) {
        self.registers.write(REG_MEMORY_WINDOW, window);
        self.registers.write(REG_MEMORY_BITMAP, bitmap);
    }
}
