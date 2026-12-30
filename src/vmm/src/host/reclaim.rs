use crate::memory::Memory;
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

pub fn page() -> Option<u64> {
    os::page()
}

/// Releases guest pages; subsequent reads return either zeros or prior
/// contents until written.
pub fn release(memory: &Memory, address: u64, bytes: u64) -> bool {
    // SAFETY: The range lies inside a live region of `memory`.
    host(memory, address, bytes).is_some_and(|host| unsafe { os::release(host, bytes as usize) })
}

/// Counts pages given back as the machine's own again, which the guest
/// writing to them does not.
pub fn retake(memory: &Memory, address: u64, bytes: u64) -> bool {
    // SAFETY: As for `release`.
    host(memory, address, bytes).is_some_and(|host| unsafe { os::retake(host, bytes as usize) })
}

#[derive(Clone, Copy)]
pub struct Pressure {
    pub free: u32,
    pub warned: bool,
}

pub fn pressure() -> Option<Pressure> {
    os::pressure()
}

fn host(memory: &Memory, address: u64, bytes: u64) -> Option<*mut u8> {
    let end = address.checked_add(bytes)?;
    let region = memory.iter().find(|region| {
        let start = region.start_addr().0;
        address >= start && end <= start + region.len()
    })?;
    // SAFETY: The offset is inside the region's mapping.
    Some(unsafe {
        region
            .as_ptr()
            .add((address - region.start_addr().0) as usize)
    })
}

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::c_void;

    const PRESENT: i32 = 0x1;
    const PAGED_OUT: i32 = 0x10;
    const REUSABLE: i32 = 0x800;

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_page_range_query(
            map: u32,
            address: u64,
            size: u64,
            dispositions: u64,
            count: *mut u64,
        ) -> i32;
    }

    pub fn pressure() -> Option<super::Pressure> {
        Some(super::Pressure {
            free: number(c"kern.memorystatus_level")?,
            // 1 is normal; 2 and 4 are the warning and the critical level.
            warned: number(c"kern.memorystatus_vm_pressure_level")? > 1,
        })
    }

    fn number(name: &std::ffi::CStr) -> Option<u32> {
        let (mut value, mut bytes) = (0u32, size_of::<u32>());
        // SAFETY: The kernel writes at most `bytes` of the value.
        let read = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast::<c_void>(),
                &mut bytes,
                std::ptr::null_mut(),
                0,
            )
        };
        (read == 0 && bytes == size_of::<u32>()).then_some(value)
    }

    pub fn page() -> Option<u64> {
        // SAFETY: Reads a system constant.
        u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .ok()
            .filter(|page| page.is_power_of_two())
    }

    /// # Safety
    /// `host` starts `bytes` of a live anonymous mapping, on page bounds.
    pub unsafe fn release(host: *mut u8, bytes: usize) -> bool {
        let Some(page) = page().map(|page| page as usize) else {
            return false;
        };
        let mut dispositions = vec![0i32; bytes / page];
        let mut count = dispositions.len() as u64;
        // SAFETY: The kernel fills at most `count` entries of the vector, for
        // this task's own map.
        let queried = unsafe {
            mach_vm_page_range_query(
                mach_task_self_,
                host as u64,
                bytes as u64,
                dispositions.as_mut_ptr() as u64,
                &mut count,
            )
        };
        if queried == 0 {
            // The kernel leaves a resident page dirty that only the guest's
            // mapping has touched, so each is read once through this one
            // first (macOS 27.2). A compressed page is freed as it is, and
            // reading it would bring it back.
            for (index, _) in dispositions[..count as usize]
                .iter()
                .enumerate()
                .filter(|(_, d)| **d & PRESENT != 0 && **d & (PAGED_OUT | REUSABLE) == 0)
            {
                // SAFETY: A byte of a page inside the mapping.
                unsafe { host.add(index * page).read_volatile() };
            }
        }
        // SAFETY: The caller's range.
        unsafe { libc::madvise(host.cast::<c_void>(), bytes, libc::MADV_FREE_REUSABLE) == 0 }
    }

    /// # Safety
    /// As for `release`.
    pub unsafe fn retake(host: *mut u8, bytes: usize) -> bool {
        // SAFETY: The caller's range.
        unsafe { libc::madvise(host.cast::<c_void>(), bytes, libc::MADV_FREE_REUSE) == 0 }
    }
}

#[cfg(not(target_os = "macos"))]
mod os {
    pub fn page() -> Option<u64> {
        None
    }

    pub fn pressure() -> Option<super::Pressure> {
        None
    }

    /// # Safety
    /// None: this host gives nothing back.
    pub unsafe fn release(_host: *mut u8, _bytes: usize) -> bool {
        false
    }

    /// # Safety
    /// As for `release`.
    pub unsafe fn retake(_host: *mut u8, _bytes: usize) -> bool {
        false
    }
}
