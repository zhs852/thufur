use super::Obstacle;
use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
use std::{ffi::c_void, sync::OnceLock};
use windows_sys::Win32::System::Hypervisor::*;
#[cfg(target_arch = "x86_64")]
use windows_sys::Win32::System::Threading::{IsProcessorFeaturePresent, PF_VIRT_FIRMWARE_ENABLED};
#[cfg(target_arch = "aarch64")]
use windows_sys::{
    Wdk::System::SystemServices::RtlGetVersion, Win32::System::SystemInformation::OSVERSIONINFOW,
};

pub type Handle = *mut c_void;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub use arm::*;

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    pub type Register = WHV_REGISTER_NAME;
    pub type Interrupt = WHV_INTERRUPT_CONTROL;
    pub const CPUID_AND_MSR_EXITS: u64 = 3;
    pub enum VpState {
        LocalInterrupts,
        Xsave,
    }

    #[repr(C, align(16))]
    #[derive(Default)]
    pub struct Exit(pub WHV_RUN_VP_EXIT_CONTEXT);

    const _: () = assert!(size_of::<Exit>() == 224);
}
#[cfg(target_arch = "x86_64")]
pub use x86::*;

const _: () = assert!(align_of::<u128>() == 16);

macro_rules! imports {
    ($table:ident, $dll:literal, $($(#[$cfg:meta])* $name:ident($($arg:ty),*)),* $(,)?) => {
        #[allow(non_snake_case)]
        pub struct $table {
            $($(#[$cfg])* pub $name: unsafe extern "system" fn($($arg),*) -> i32,)*
            _library: Library,
        }

        impl $table {
            fn load() -> Result<Self, Obstacle> {
                // SAFETY: The system library supplies these signatures and stays loaded with the table.
                unsafe {
                    let library = Library::load_with_flags($dll, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|_| Obstacle::Off)?;
                    Ok(Self {
                        $($(#[$cfg])* $name: *library.get(stringify!($name).as_bytes()).map_err(|_| Obstacle::Incomplete)?,)*
                        _library: library,
                    })
                }
            }
        }
    };
}

imports! {
    Api, "WinHvPlatform.dll",
    WHvCreatePartition(*mut Handle),
    WHvDeletePartition(Handle),
    WHvSetPartitionProperty(Handle, u32, *const c_void, u32),
    WHvSetupPartition(Handle),
    WHvSuspendPartitionTime(Handle),
    WHvResumePartitionTime(Handle),
    WHvMapGpaRange(Handle, *mut c_void, u64, u64, u32),
    WHvUnmapGpaRange(Handle, u64, u64),
    WHvQueryGpaRangeDirtyBitmap(Handle, u64, u64, *mut u64, u32),
    WHvCreateVirtualProcessor(Handle, u32, u32),
    WHvRunVirtualProcessor(Handle, u32, *mut Exit, u32),
    WHvCancelRunVirtualProcessor(Handle, u32, u32),
    WHvGetVirtualProcessorRegisters(Handle, u32, *const Register, u32, *mut u128),
    WHvSetVirtualProcessorRegisters(Handle, u32, *const Register, u32, *const u128),
    #[cfg(target_arch = "aarch64")]
    WHvGetVirtualProcessorState(Handle, u32, u32, *mut u8, u32, *mut u32),
    #[cfg(target_arch = "aarch64")]
    WHvSetVirtualProcessorState(Handle, u32, u32, *const u8, u32),
    #[cfg(target_arch = "x86_64")]
    WHvGetVirtualProcessorInterruptControllerState2(Handle, u32, *mut u8, u32, *mut u32),
    #[cfg(target_arch = "x86_64")]
    WHvSetVirtualProcessorInterruptControllerState2(Handle, u32, *const u8, u32),
    #[cfg(target_arch = "x86_64")]
    WHvGetVirtualProcessorXsaveState(Handle, u32, *mut u8, u32, *mut u32),
    #[cfg(target_arch = "x86_64")]
    WHvSetVirtualProcessorXsaveState(Handle, u32, *const u8, u32),
    WHvRequestInterrupt(Handle, *const Interrupt, u32),
    #[cfg(target_arch = "x86_64")]
    WHvTranslateGva(Handle, u32, u64, i32, *mut WHV_TRANSLATE_GVA_RESULT, *mut u64),
    WHvGetCapability(i32, *mut c_void, u32, *mut u32),
}

#[cfg(target_arch = "x86_64")]
imports! {
    Nested, "WinHvPlatform.dll",
    WHvGetVirtualProcessorState(Handle, u32, u32, *mut u8, u32, *mut u32),
    WHvSetVirtualProcessorState(Handle, u32, u32, *const u8, u32),
}

#[cfg(target_arch = "x86_64")]
imports! {
    Emulation, "WinHvEmulation.dll",
    WHvEmulatorCreateEmulator(*const WHV_EMULATOR_CALLBACKS, *mut Handle),
    WHvEmulatorDestroyEmulator(Handle),
    WHvEmulatorTryIoEmulation(Handle, *mut c_void, *const WHV_VP_EXIT_CONTEXT, *const WHV_X64_IO_PORT_ACCESS_CONTEXT, *mut u32),
    WHvEmulatorTryMmioEmulation(Handle, *mut c_void, *const WHV_VP_EXIT_CONTEXT, *const WHV_MEMORY_ACCESS_CONTEXT, *mut u32),
}

pub fn api() -> Result<&'static Api, Obstacle> {
    static API: OnceLock<Result<Api, Obstacle>> = OnceLock::new();
    API.get_or_init(Api::load)
        .as_ref()
        .map_err(|&reason| reason)
}

#[cfg(target_arch = "x86_64")]
pub fn nested() -> Option<&'static Nested> {
    static API: OnceLock<Option<Nested>> = OnceLock::new();
    API.get_or_init(|| Nested::load().ok()).as_ref()
}

#[cfg(target_arch = "x86_64")]
pub fn emulation() -> Option<&'static Emulation> {
    static API: OnceLock<Option<Emulation>> = OnceLock::new();
    API.get_or_init(|| Emulation::load().ok()).as_ref()
}

impl Api {
    pub fn capability(&self, id: WHV_CAPABILITY_CODE) -> Result<u64, i32> {
        let size = if id == WHvCapabilityCodeHypervisorPresent {
            4
        } else {
            8
        };
        let mut value = 0u64;
        // SAFETY: The requested capabilities are a BOOL or a 64-bit value.
        let status = unsafe {
            (self.WHvGetCapability)(id, (&raw mut value).cast(), size, std::ptr::null_mut())
        };
        if status < 0 { Err(status) } else { Ok(value) }
    }
}

#[cfg(target_arch = "aarch64")]
fn hopeless() -> Option<Obstacle> {
    const WINDOWS_11_24H2: u32 = 26100;
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: The output is live and states its size.
    unsafe { RtlGetVersion(&mut version) };
    (version.dwBuildNumber < WINDOWS_11_24H2).then_some(Obstacle::Incomplete)
}

#[cfg(target_arch = "x86_64")]
fn hopeless() -> Option<Obstacle> {
    const HYPERVISOR: u32 = 1 << 31;
    // A running hypervisor hides the processor's own virtualization.
    let running = std::arch::x86_64::__cpuid(1).ecx & HYPERVISOR != 0;
    // SAFETY: The call only reads the features Windows found at boot.
    let enabled = unsafe { IsProcessorFeaturePresent(PF_VIRT_FIRMWARE_ENABLED) } != 0;
    (!running && !enabled).then_some(Obstacle::Absent)
}

pub(super) fn probe() -> Option<Obstacle> {
    if let Some(reason) = hopeless() {
        return Some(reason);
    }
    let api = match api() {
        Ok(api) => api,
        Err(reason) => return Some(reason),
    };
    match api.capability(WHvCapabilityCodeHypervisorPresent) {
        Ok(0) => return Some(Obstacle::Off),
        Err(_) => return Some(Obstacle::Incomplete),
        Ok(_) => {}
    }
    const DIRTY_TRACKING: u64 = 1 << 3;
    #[cfg(target_arch = "aarch64")]
    let (needed, exit) = {
        const ARM64_SUPPORT: u64 = 1 << 11;
        (ARM64_SUPPORT | DIRTY_TRACKING, HYPERCALL_EXIT)
    };
    #[cfg(target_arch = "x86_64")]
    let (needed, exit) = {
        const LOCAL_APIC: u64 = 1 << 1;
        const XSAVE: u64 = 1 << 2;
        if emulation().is_none() {
            return Some(Obstacle::Incomplete);
        }
        (LOCAL_APIC | XSAVE | DIRTY_TRACKING, CPUID_AND_MSR_EXITS)
    };
    let complete = api
        .capability(WHvCapabilityCodeFeatures)
        .is_ok_and(|features| features & needed == needed)
        && api
            .capability(WHvCapabilityCodeExtendedVmExits)
            .is_ok_and(|exits| exits & exit == exit);
    (!complete).then_some(Obstacle::Incomplete)
}

pub const EXIT_PROPERTY: u32 = WHvPartitionPropertyCodeExtendedVmExits as u32;
pub const PROCESSORS: u32 = WHvPartitionPropertyCodeProcessorCount as u32;
pub const READ: u32 = WHvMapGpaRangeFlagRead as u32;
pub const WRITE: u32 = WHvMapGpaRangeFlagWrite as u32;
pub const EXECUTE: u32 = WHvMapGpaRangeFlagExecute as u32;
pub const TRACK_DIRTY: u32 = WHvMapGpaRangeFlagTrackDirtyPages as u32;
