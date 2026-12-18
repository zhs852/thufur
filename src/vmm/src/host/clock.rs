//! The host's monotonic clock in its own ticks, the counter the hypervisor's
//! virtual timer offset is relative to: `mach_absolute_time` on Apple silicon, the
//! generic timer's virtual counter on other ARM64 hosts, and nanoseconds elsewhere.
use std::{sync::OnceLock, time::Duration};

/// Nanoseconds per tick, as a fraction.
#[derive(Default)]
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    safe fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}

fn timebase() -> &'static Timebase {
    static TIMEBASE: OnceLock<Timebase> = OnceLock::new();
    TIMEBASE.get_or_init(|| {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let mut info = Timebase::default();
            // SAFETY: The output is a live local.
            unsafe { mach_timebase_info(&mut info) };
            info
        }
        #[cfg(all(not(target_os = "macos"), target_arch = "aarch64"))]
        {
            let frequency = thufur_translator::codegen::counter_frequency();
            let divisor = gcd(1_000_000_000, frequency);
            Timebase {
                numer: (1_000_000_000 / divisor) as u32,
                denom: (frequency / divisor) as u32,
            }
        }
        #[cfg(target_arch = "x86_64")]
        Timebase { numer: 1, denom: 1 }
    })
}

#[cfg(all(not(target_os = "macos"), target_arch = "aarch64"))]
fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn now() -> u64 {
    mach_absolute_time()
}

#[cfg(all(not(target_os = "macos"), target_arch = "aarch64"))]
pub fn now() -> u64 {
    let ticks: u64;
    // SAFETY: The host lets user space read the virtual counter. The barrier
    // keeps the read after earlier ones.
    unsafe { std::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) ticks) };
    ticks
}

#[cfg(target_arch = "x86_64")]
pub fn now() -> u64 {
    thufur_translator::codegen::counter()
}

/// The host ticks in `duration`.
pub fn ticks(duration: Duration) -> u64 {
    let timebase = timebase();
    let ticks = duration.as_nanos() * u128::from(timebase.denom) / u128::from(timebase.numer);
    ticks.try_into().unwrap_or(u64::MAX)
}

/// `ticks` of the host's clock in nanoseconds.
pub fn nanoseconds(ticks: u64) -> u64 {
    let timebase = timebase();
    (u128::from(ticks) * u128::from(timebase.numer) / u128::from(timebase.denom))
        .try_into()
        .unwrap_or(u64::MAX)
}
