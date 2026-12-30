#[cfg(target_arch = "aarch64")]
use super::Feature;

pub(super) const CODE_FLAGS: libc::c_int = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT;

/// Like the VMM's clock, uptime excludes host sleep.
#[cfg(target_arch = "x86_64")]
pub extern "C" fn counter() -> u64 {
    unsafe extern "C" {
        safe fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
    }
    clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW)
}

#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
}

/// # Safety
/// `start..start + len` lies in a live code mapping, and `write` writes
/// only there.
#[cfg(target_arch = "aarch64")]
pub unsafe fn write(start: *mut u8, len: usize, write: impl FnOnce()) {
    // SAFETY: This thread writes code memory only between the protection
    // calls, over the bytes the caller names.
    unsafe {
        libc::pthread_jit_write_protect_np(0);
        write();
        libc::pthread_jit_write_protect_np(1);
        sys_icache_invalidate(start.cast(), len);
    }
}

#[cfg(target_arch = "aarch64")]
pub fn has(feature: Feature) -> bool {
    use std::{ffi::CStr, ptr};
    let name: &CStr = match feature {
        Feature::Afp => c"hw.optional.arm.FEAT_AFP",
        Feature::Lrcpc => c"hw.optional.arm.FEAT_LRCPC",
        Feature::Lse => c"hw.optional.arm.FEAT_LSE",
        Feature::Lse2 => c"hw.optional.arm.FEAT_LSE2",
    };
    let mut value = 0i32;
    let mut len = size_of::<i32>();
    // SAFETY: The name is a C string and the output is an `i32` of `len`
    // bytes.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    status == 0 && value != 0
}
