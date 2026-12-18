//! WinHvPlatform.h on ARM64. The generated bindings describe the x64 exit context.
use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
use std::{ffi::c_void, sync::OnceLock};

pub type Handle = *mut c_void;

macro_rules! imports {
    ($($name:ident($($arg:ty),*)),* $(,)?) => {
        #[allow(non_snake_case)]
        pub struct Api {
            $(pub $name: unsafe extern "system" fn($($arg),*) -> i32,)*
            _library: Library,
        }

        impl Api {
            fn load() -> Option<Self> {
                // SAFETY: The system library supplies these signatures and stays loaded with the table.
                unsafe {
                    let library = Library::load_with_flags("WinHvPlatform.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
                    Some(Self {
                        $($name: *library.get(stringify!($name).as_bytes()).ok()?,)*
                        _library: library,
                    })
                }
            }
        }
    };
}

imports! {
    WHvGetCapability(u32, *mut c_void, u32, *mut u32),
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
    WHvGetVirtualProcessorRegisters(Handle, u32, *const u32, u32, *mut u128),
    WHvSetVirtualProcessorRegisters(Handle, u32, *const u32, u32, *const u128),
    WHvGetVirtualProcessorState(Handle, u32, u32, *mut u8, u32, *mut u32),
    WHvSetVirtualProcessorState(Handle, u32, u32, *const u8, u32),
    WHvRequestInterrupt(Handle, *const Interrupt, u32),
}

pub fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref()
}

pub const PRESENT: u32 = 0;
pub const FEATURES: u32 = 1;
pub const EXTENDED_EXITS: u32 = 2;
pub const EXIT_PROPERTY: u32 = 1;
pub const HYPERCALL_EXIT: u64 = 1 << 5;
pub const DIRTY_TRACKING: u64 = 1 << 3;
pub const ARM64_SUPPORT: u64 = 1 << 11;
pub const PROCESSORS: u32 = 0x1fff;
pub const INTERRUPT_CONTROLLER: u32 = 0x1012;
pub const READ: u32 = 1;
pub const WRITE: u32 = 2;
pub const EXECUTE: u32 = 4;
pub const TRACK_DIRTY: u32 = 8;
pub const LOCAL_INTERRUPTS: u32 = 0x8000_0000;
pub const GLOBAL_INTERRUPTS: u32 = 0xc000_0006;
pub const ANY_VP: u32 = u32::MAX;

#[repr(C)]
#[derive(Default)]
pub struct Gic {
    pub mode: u32,
    pub reserved: u32,
    pub distributor: u64,
    pub translator: u64,
    pub reserved0: u32,
    pub lpi_bits: u32,
    pub timer: u32,
    pub pmu: u32,
    pub reserved1: [u32; 6],
}

#[repr(C)]
#[derive(Default)]
pub struct Interrupt {
    pub partition: u64,
    pub control: u64,
    pub destination: u64,
    pub vector: u32,
    pub reserved: u32,
}

pub const UNMAPPED: u32 = 0x8000_0000;
pub const INTERCEPT: u32 = 0x8000_0001;
pub const HYPERCALL: u32 = 0x8000_0050;
pub const RESET: u32 = 0x8001_000c;
pub const CANCELED: u32 = u32::MAX;

#[repr(C, align(16))]
#[derive(Default)]
pub struct Exit {
    pub reason: u32,
    reserved: [u32; 3],
    processor: u32,
    pub length: u8,
    pub access: u8,
    execution_state: u16,
    pub pc: u64,
    pub cpsr: u64,
    pub detail: u32,
    instruction_bytes: u8,
    access_info: u8,
    reserved1: u16,
    instruction: u32,
    reserved2: u32,
    pub gva: u64,
    pub gpa: u64,
    pub syndrome: u64,
    rest: [u64; 24],
}

const _: () = {
    assert!(align_of::<u128>() == 16);
    assert!(size_of::<Gic>() == 64);
    assert!(size_of::<Interrupt>() == 32);
    assert!(size_of::<Exit>() == 272);
    assert!(std::mem::offset_of!(Exit, gpa) == 64);
};
