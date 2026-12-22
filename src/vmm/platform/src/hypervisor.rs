//! Whether the host's hypervisor can run machines of the host's architecture.
use serde::Serialize;
use std::{fmt, sync::OnceLock};

/// Why machines of the host's architecture run on the translator.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Obstacle {
    /// The host has no hypervisor, or its processor or firmware offers none.
    Absent,
    /// The user may not open the hypervisor.
    Denied,
    /// The system's hypervisor is a feature that is turned off.
    Off,
    /// The hypervisor lacks something Thufur needs.
    Incomplete,
}

impl fmt::Display for Obstacle {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Absent => "this host has no hardware virtualization",
            Self::Denied => {
                "no permission to open /dev/kvm; add your user to the group that owns it, \
                 usually kvm, and sign in again"
            }
            Self::Off => "turn on Windows Hypervisor Platform in Windows Features",
            Self::Incomplete => "this host's hypervisor lacks features Thufur needs",
        })
    }
}

/// What keeps machines of the host's architecture on the translator, or none
/// where Thufur has no hardware backend to miss. The answer holds for the
/// process: what changes it takes a new sign-in or a restart.
pub fn obstacle() -> Option<Obstacle> {
    static OBSTACLE: OnceLock<Option<Obstacle>> = OnceLock::new();
    *OBSTACLE.get_or_init(probe)
}

#[cfg(target_os = "linux")]
fn probe() -> Option<Obstacle> {
    use rustix::io::Errno;
    match kvm_ioctls::Kvm::new() {
        #[cfg(target_arch = "x86_64")]
        Ok(kvm) => {
            use kvm_ioctls::Cap;
            let complete = [
                Cap::SplitIrqchip,
                Cap::SignalMsi,
                Cap::ReadonlyMem,
                Cap::ImmediateExit,
                Cap::Xsave,
                Cap::Xcrs,
                Cap::GetTscKhz,
                Cap::AdjustClock,
            ]
            .into_iter()
            .all(|cap| kvm.check_extension(cap));
            (!complete).then_some(Obstacle::Incomplete)
        }
        #[cfg(not(target_arch = "x86_64"))]
        Ok(_) => None,
        Err(error) => match Errno::from_raw_os_error(error.errno()) {
            Errno::NOENT | Errno::NXIO | Errno::NODEV => Some(Obstacle::Absent),
            // Creating an ARM64 machine reports the rest.
            _ if cfg!(target_arch = "aarch64") => None,
            Errno::ACCESS | Errno::PERM => Some(Obstacle::Denied),
            _ => Some(Obstacle::Incomplete),
        },
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn probe() -> Option<Obstacle> {
    let mut supported = 0_i32;
    let mut size = size_of_val(&supported);
    // SAFETY: The name is a C string, and the output is a live int of the
    // size given.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.hv_support".as_ptr(),
            (&raw mut supported).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status != 0 || supported == 0).then_some(Obstacle::Absent)
}

#[cfg(all(windows, target_arch = "aarch64"))]
fn probe() -> Option<Obstacle> {
    use std::{ffi::c_void, mem, ptr};
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    type GetCapability = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;
    const PRESENT: u32 = 0;
    const FEATURES: u32 = 1;
    const EXTENDED_EXITS: u32 = 2;
    const DIRTY_TRACKING: u64 = 1 << 3;
    const ARM64_SUPPORT: u64 = 1 << 11;
    const HYPERCALL_EXIT: u64 = 1 << 5;

    // SAFETY: The name is a constant, and the library stays loaded.
    let library = unsafe {
        LoadLibraryExW(
            windows_sys::w!("WinHvPlatform.dll"),
            ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    // Some versions of Windows install the library only with the feature.
    if library.is_null() {
        return Some(Obstacle::Off);
    }
    // SAFETY: The library is loaded, and WinHvPlatform.h declares the
    // function with this signature.
    let get: GetCapability = unsafe {
        let Some(get) = GetProcAddress(library, windows_sys::s!("WHvGetCapability")) else {
            return Some(Obstacle::Incomplete);
        };
        mem::transmute(get)
    };
    let get = |id| {
        let size = if id == PRESENT { 4 } else { 8 };
        let mut value = 0_u64;
        // SAFETY: Each output is a BOOL or a 64-bit mask.
        let status = unsafe { get(id, (&raw mut value).cast(), size, ptr::null_mut()) };
        (status == 0).then_some(value)
    };
    if get(PRESENT) == Some(0) {
        return Some(Obstacle::Off);
    }
    let needed = ARM64_SUPPORT | DIRTY_TRACKING;
    let complete = get(FEATURES).is_some_and(|features| features & needed == needed)
        && get(EXTENDED_EXITS).is_some_and(|exits| exits & HYPERCALL_EXIT != 0);
    (!complete).then_some(Obstacle::Incomplete)
}

#[cfg(not(any(
    target_os = "linux",
    all(any(target_os = "macos", windows), target_arch = "aarch64")
)))]
fn probe() -> Option<Obstacle> {
    None
}
