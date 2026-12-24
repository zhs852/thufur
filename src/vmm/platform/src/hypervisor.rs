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

/// An emulated process cannot use a hypervisor for its own instruction set.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn native_process() -> bool {
    use windows_sys::Win32::System::{
        SystemInformation::IMAGE_FILE_MACHINE_AMD64,
        Threading::{GetCurrentProcess, IsWow64Process2},
    };
    static NATIVE: OnceLock<bool> = OnceLock::new();
    *NATIVE.get_or_init(|| {
        let (mut process, mut native) = (0, 0);
        // SAFETY: Both outputs are live machine codes for the current process.
        let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
        ok != 0 && native == IMAGE_FILE_MACHINE_AMD64
    })
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn native_process() -> bool {
    true
}

/// What keeps machines of the host's architecture on the translator, or none
/// where Thufur has no hardware backend to miss. The answer holds for the
/// process: what changes it takes a new sign-in or a restart.
pub fn obstacle() -> Option<Obstacle> {
    static OBSTACLE: OnceLock<Option<Obstacle>> = OnceLock::new();
    *OBSTACLE.get_or_init(|| native_process().then(probe).flatten())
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

#[cfg(windows)]
pub mod whp;
#[cfg(windows)]
use whp::probe;

#[cfg(not(any(
    target_os = "linux",
    windows,
    all(target_os = "macos", target_arch = "aarch64")
)))]
fn probe() -> Option<Obstacle> {
    None
}
