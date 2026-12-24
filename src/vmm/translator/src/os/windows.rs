use super::Mapping;
use std::{io, ptr};
use windows_sys::Win32::System::{
    Diagnostics::Debug::FlushInstructionCache, Memory::*, Threading::GetCurrentProcess,
};

impl Mapping {
    pub fn new(size: usize, executable: bool) -> io::Result<Self> {
        // Other vCPUs may be running the page whose links we patch.
        let access = if executable {
            PAGE_EXECUTE_READWRITE
        } else {
            PAGE_READWRITE
        };
        // SAFETY: The system chooses the address of a new private allocation.
        let base = unsafe { VirtualAlloc(ptr::null(), size, MEM_COMMIT | MEM_RESERVE, access) };
        if base.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base: base.cast(),
            size,
        })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: The allocation belongs to this mapping.
        unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
    }
}

/// # Safety
/// The range belongs to a live code mapping and covers every changed byte.
pub unsafe fn write(start: *mut u8, len: usize, write: impl FnOnce()) {
    write();
    // SAFETY: The caller keeps the range mapped through the flush.
    let flushed = unsafe { FlushInstructionCache(GetCurrentProcess(), start.cast(), len) };
    assert_ne!(flushed, 0);
}

#[cfg(target_arch = "x86_64")]
pub extern "sysv64" fn counter() -> u64 {
    use std::{sync::OnceLock, time::Instant};
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

#[cfg(target_arch = "aarch64")]
pub fn has(feature: super::Feature) -> bool {
    use super::Feature;
    use std::arch::is_aarch64_feature_detected as detected;
    match feature {
        Feature::Afp => field(c"CP 4039", 44),
        Feature::Lse => detected!("lse"),
        // Windows can leave its flags for these clear even when every
        // processor's ID registers report them.
        Feature::Lrcpc => detected!("rcpc") || field(c"CP 4031", 20),
        Feature::Lse2 => detected!("lse2") || field(c"CP 403A", 32),
    }
}

#[cfg(target_arch = "aarch64")]
fn field(register: &std::ffi::CStr, shift: u32) -> bool {
    use std::ffi::CString;
    use windows_sys::Win32::System::{
        Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_QWORD, RegGetValueA},
        Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount},
    };
    // SAFETY: The query has no preconditions.
    let count = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    count != 0
        && (0..count).all(|index| {
            let key = CString::new(format!(
                r"HARDWARE\DESCRIPTION\System\CentralProcessor\{index}"
            ))
            .unwrap();
            let mut value = 0u64;
            let mut size = size_of::<u64>() as u32;
            // SAFETY: Both names are terminated and only a QWORD fits the buffer.
            let status = unsafe {
                RegGetValueA(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr().cast(),
                    register.as_ptr().cast(),
                    RRF_RT_REG_QWORD,
                    ptr::null_mut(),
                    (&raw mut value).cast(),
                    &mut size,
                )
            };
            status == 0 && size == 8 && (value >> shift) & 15 != 0
        })
}
