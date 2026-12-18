//! The host's facts on macOS: sysctl, the I/O Registry, Metal and the
//! power sources.
mod battery;

pub use battery::read as battery;

use objc2::{msg_send, rc::Retained, rc::autoreleasepool, runtime::AnyObject};
use objc2_core_foundation::{CFData, CFRetained, CFString, CFType};
use std::{
    ffi::{CStr, c_char, c_void},
    ptr::{self, NonNull},
};

fn read_sysctl<const N: usize>(name: &CStr) -> Result<[u8; N], String> {
    let mut value = [0; N];
    let mut size = value.len();
    // SAFETY: The live name and byte buffer cover the declared size. Every
    // written bit pattern is valid; callers decode only after checking size.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || size != value.len() {
        return Err(format!("Unable to read {}.", name.to_string_lossy()));
    }
    Ok(value)
}

/// Raises this process's open-file limit to the most the system gives one
/// process, for the host sockets and files a machine holds.
pub fn prepare_file_limits() -> Result<(), String> {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let mut limit = getrlimit(Resource::Nofile);
    let maximum = u64::from(u32::from_ne_bytes(read_sysctl(c"kern.maxfilesperproc")?));
    let maximum = limit.maximum.map_or(maximum, |hard| hard.min(maximum));
    if limit.current.is_some_and(|current| current < maximum) {
        limit.current = Some(maximum);
        setrlimit(Resource::Nofile, limit).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn memory() -> Result<u64, String> {
    read_sysctl(c"hw.memsize").map(u64::from_ne_bytes)
}

pub fn cpu_mhz() -> u32 {
    if let Ok(hz) = read_sysctl(c"hw.cpufrequency_max").map(u64::from_ne_bytes)
        && (100_000_000..=10_000_000_000).contains(&hz)
    {
        return (hz / 1_000_000) as u32;
    }
    let maximum = voltage_states().unwrap_or(0);
    // Apple Silicon tables use Hz on older chips and kHz on newer chips.
    if maximum >= 100_000_000 {
        maximum / 1_000_000
    } else if (100_000..=10_000_000).contains(&maximum) {
        maximum / 1000
    } else {
        0
    }
}

/// Highest SRAM voltage-state frequency in the power manager table.
fn voltage_states() -> Option<u32> {
    // SAFETY: The path is NUL-terminated; zero means no entry.
    let entry = unsafe { IORegistryEntryFromPath(0, c"IODeviceTree:/arm-io/pmgr".as_ptr()) };
    if entry == 0 {
        return None;
    }
    let key = CFString::from_static_str("voltage-states5-sram");
    // SAFETY: The entry is live; Create returns a +1 reference or null.
    let value = unsafe {
        IORegistryEntryCreateCFProperty(entry, &key, ptr::null(), 0)
            .map(|value| CFRetained::from_raw(value))
    };
    // SAFETY: This function owns the registry entry reference.
    unsafe { IOObjectRelease(entry) };
    let bytes = value?.downcast::<CFData>().ok()?.to_vec();
    if !(1..=4096).contains(&bytes.len()) || bytes.len() % 8 != 0 {
        return None;
    }
    let (states, _) = bytes.as_chunks::<8>();
    states
        .iter()
        .map(|state| u32::from_le_bytes([state[0], state[1], state[2], state[3]]))
        .max()
}

/// The working set Metal recommends for the default device, or zero
/// without one.
pub fn graphics_memory() -> u64 {
    autoreleasepool(|_| {
        // SAFETY: Create returns a +1 device or null.
        let Some(device) = (unsafe { Retained::from_raw(MTLCreateSystemDefaultDevice()) }) else {
            return 0;
        };
        // SAFETY: MTLDevice declares this NSUInteger property.
        let size: usize = unsafe { msg_send![&device, recommendedMaxWorkingSetSize] };
        size as u64
    })
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegistryEntryFromPath(main: u32, path: *const c_char) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: &CFString,
        allocator: *const c_void,
        options: u32,
    ) -> Option<NonNull<CFType>>;
    fn IOObjectRelease(object: u32) -> i32;
}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> *mut AnyObject;
}

/// The processor's brand string as sysctl gives it, if it fits CPUID's 47
/// characters.
pub fn brand() -> Option<String> {
    // CPUID's 47 characters and their terminator: a longer brand fails to read.
    let mut name = [0; 48];
    let mut size = name.len();
    // SAFETY: The live name and byte buffer cover the declared size, and every
    // written bit pattern is valid.
    let result = unsafe {
        libc::sysctlbyname(
            c"machdep.cpu.brand_string".as_ptr(),
            name.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&name[..size]).ok()?;
    name.to_str().ok().map(str::to_owned)
}
