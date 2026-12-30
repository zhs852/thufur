#[cfg(target_arch = "aarch64")]
use super::Feature;

/// `HWCAP2_AFP`, newer than the libc crate's constants.
#[cfg(target_arch = "aarch64")]
const HWCAP2_AFP: libc::c_ulong = 1 << 20;

pub(super) const CODE_FLAGS: libc::c_int = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;

#[cfg(target_arch = "x86_64")]
pub extern "C" fn counter() -> u64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// # Safety
/// The range lies inside a live code mapping and covers every changed byte.
#[cfg(target_arch = "aarch64")]
pub unsafe fn write(start: *mut u8, len: usize, write: impl FnOnce()) {
    write();
    use std::arch::asm;
    let ctr: u64;
    // SAFETY: Linux lets EL0 read CTR_EL0, or emulates the read.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
    let (begin, end) = (start as usize, start as usize + len);
    // IDC and DIC: the processor needs no data clean or no instruction
    // invalidation for its instruction fetch to see the writes.
    if ctr & 1 << 28 == 0 {
        let line = 4 << (ctr >> 16 & 0xf);
        for at in (begin & !(line - 1)..end).step_by(line) {
            // SAFETY: The line lies in the caller's code mapping.
            unsafe { asm!("dc cvau, {}", in(reg) at, options(nostack)) };
        }
    }
    // SAFETY: Barriers change no memory.
    unsafe { asm!("dsb ish", options(nostack)) };
    if ctr & 1 << 29 == 0 {
        let line = 4 << (ctr & 0xf);
        for at in (begin & !(line - 1)..end).step_by(line) {
            // SAFETY: The line lies in the caller's code mapping.
            unsafe { asm!("ic ivau, {}", in(reg) at, options(nostack)) };
        }
        // SAFETY: This barrier waits for invalidation without touching memory.
        unsafe { asm!("dsb ish", options(nostack)) };
    }
    // SAFETY: The instruction barrier takes no operands and accesses no memory.
    unsafe { asm!("isb", options(nostack)) };
}

#[cfg(target_arch = "aarch64")]
pub fn has(feature: Feature) -> bool {
    let (kind, bit) = match feature {
        Feature::Afp => (libc::AT_HWCAP2, HWCAP2_AFP),
        Feature::Lrcpc => (libc::AT_HWCAP, libc::HWCAP_LRCPC),
        Feature::Lse => (libc::AT_HWCAP, libc::HWCAP_ATOMICS),
        Feature::Lse2 => (libc::AT_HWCAP, libc::HWCAP_USCAT),
    };
    // SAFETY: getauxval only reads the process's auxiliary vector.
    unsafe { libc::getauxval(kind) & bit != 0 }
}
