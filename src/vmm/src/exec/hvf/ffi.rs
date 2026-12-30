//! Functions up to macOS 14 are linked; newer ones are looked up at run time
//! so the VMM loads on older macOS releases.
#![allow(non_camel_case_types)]
use std::{
    ffi::{CStr, c_char, c_void},
    sync::OnceLock,
};

pub type hv_return_t = i32;
pub type hv_vcpu_t = u64;
pub type hv_ipa_t = u64;

pub const HV_MEMORY_READ: u64 = 1 << 0;
pub const HV_MEMORY_WRITE: u64 = 1 << 1;
pub const HV_MEMORY_EXEC: u64 = 1 << 2;

pub const HV_EXIT_REASON_CANCELED: u32 = 0;
pub const HV_EXIT_REASON_EXCEPTION: u32 = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: u32 = 2;

pub const HV_INTERRUPT_TYPE_IRQ: u32 = 0;
pub const HV_INTERRUPT_TYPE_FIQ: u32 = 1;
pub const HV_IPA_GRANULE_4KB: u32 = 0;

pub const HV_REG_PC: u32 = 31;
pub const HV_REG_FPCR: u32 = 32;
pub const HV_REG_FPSR: u32 = 33;
pub const HV_REG_CPSR: u32 = 34;
pub const HV_SYS_REG_MPIDR_EL1: u16 = 0xc005;
pub const HV_SYS_REG_SCTLR_EL1: u16 = 0xc080;
pub const HV_SYS_REG_SCTLR_EL2: u16 = 0xe080;
pub const HV_SYS_REG_HCR_EL2: u16 = 0xe088;
pub const HV_SYS_REG_ID_AA64PFR1_EL1: u16 = 0xc021;
pub const HV_SYS_REG_ID_AA64DFR0_EL1: u16 = 0xc028;
pub const HV_SYS_REG_ID_AA64MMFR1_EL1: u16 = 0xc039;
pub const HV_SYS_REG_CNTV_CTL_EL0: u16 = 0xdf19;
pub const HV_SYS_REG_CNTV_CVAL_EL0: u16 = 0xdf1a;

#[repr(C)]
pub struct hv_vcpu_exit_exception_t {
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: hv_ipa_t,
}

#[repr(C)]
pub struct hv_vcpu_exit_t {
    pub reason: u32,
    pub exception: hv_vcpu_exit_exception_t,
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    pub fn hv_vm_create(config: *mut c_void) -> hv_return_t;
    pub fn hv_vm_destroy() -> hv_return_t;
    pub fn hv_vm_unmap(ipa: hv_ipa_t, size: usize) -> hv_return_t;
    pub fn hv_vm_map(addr: *mut c_void, ipa: hv_ipa_t, size: usize, flags: u64) -> hv_return_t;
    pub fn hv_vm_protect(ipa: hv_ipa_t, size: usize, flags: u64) -> hv_return_t;
    pub fn hv_vm_config_create() -> *mut c_void;
    pub fn hv_vm_config_get_default_ipa_size(bits: *mut u32) -> hv_return_t;
    pub fn hv_vm_config_get_max_ipa_size(bits: *mut u32) -> hv_return_t;
    pub fn hv_vm_config_set_ipa_size(config: *mut c_void, bits: u32) -> hv_return_t;

    pub fn hv_vcpu_create(
        vcpu: *mut hv_vcpu_t,
        exit: *mut *const hv_vcpu_exit_t,
        config: *mut c_void,
    ) -> hv_return_t;
    pub fn hv_vcpu_destroy(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpu_run(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpus_exit(vcpus: *const hv_vcpu_t, count: u32) -> hv_return_t;
    pub fn hv_vcpu_get_reg(vcpu: hv_vcpu_t, reg: u32, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_reg(vcpu: hv_vcpu_t, reg: u32, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_simd_fp_reg(vcpu: hv_vcpu_t, reg: u32, value: *mut [u8; 16]) -> hv_return_t;
    /// Takes `(vcpu, reg, value: uint8x16_t)`, whose vector argument stable Rust cannot
    /// declare; [`set_simd_fp_reg`] calls it.
    fn hv_vcpu_set_simd_fp_reg();
    pub fn hv_vcpu_get_sys_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_sys_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;
    pub fn hv_vcpu_set_pending_interrupt(vcpu: hv_vcpu_t, kind: u32, pending: bool) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_mask(vcpu: hv_vcpu_t, masked: bool) -> hv_return_t;
    pub fn hv_vcpu_set_trap_debug_exceptions(vcpu: hv_vcpu_t, trap: bool) -> hv_return_t;
    pub fn hv_vcpu_set_trap_debug_reg_accesses(vcpu: hv_vcpu_t, trap: bool) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_offset(vcpu: hv_vcpu_t, offset: u64) -> hv_return_t;
}

/// The in-kernel GICv3, macOS 15.
pub struct Gic {
    pub config_create: unsafe extern "C" fn() -> *mut c_void,
    pub config_set_distributor_base: unsafe extern "C" fn(*mut c_void, hv_ipa_t) -> hv_return_t,
    pub config_set_redistributor_base: unsafe extern "C" fn(*mut c_void, hv_ipa_t) -> hv_return_t,
    pub create: unsafe extern "C" fn(*mut c_void) -> hv_return_t,
    pub get_spi_interrupt_range: unsafe extern "C" fn(*mut u32, *mut u32) -> hv_return_t,
    pub set_spi: unsafe extern "C" fn(u32, bool) -> hv_return_t,
    pub get_icc_reg: unsafe extern "C" fn(hv_vcpu_t, u16, *mut u64) -> hv_return_t,
    pub set_icc_reg: unsafe extern "C" fn(hv_vcpu_t, u16, u64) -> hv_return_t,
    pub get_ich_reg: unsafe extern "C" fn(hv_vcpu_t, u16, *mut u64) -> hv_return_t,
    pub set_ich_reg: unsafe extern "C" fn(hv_vcpu_t, u16, u64) -> hv_return_t,
    pub get_icv_reg: unsafe extern "C" fn(hv_vcpu_t, u16, *mut u64) -> hv_return_t,
    pub set_icv_reg: unsafe extern "C" fn(hv_vcpu_t, u16, u64) -> hv_return_t,
    pub state_create: unsafe extern "C" fn() -> *mut c_void,
    pub state_get_size: unsafe extern "C" fn(*mut c_void, *mut usize) -> hv_return_t,
    pub state_get_data: unsafe extern "C" fn(*mut c_void, *mut c_void) -> hv_return_t,
    pub set_state: unsafe extern "C" fn(*const c_void, usize) -> hv_return_t,
}

/// A virtual EL2, macOS 15.
pub struct El2 {
    pub supported: unsafe extern "C" fn(*mut bool) -> hv_return_t,
    pub enable: unsafe extern "C" fn(*mut c_void, bool) -> hv_return_t,
}

pub struct Optional {
    pub gic: Option<Gic>,
    pub el2: Option<El2>,
    /// `hv_vm_config_set_ipa_granule`, macOS 26.
    pub set_ipa_granule: Option<unsafe extern "C" fn(*mut c_void, u32) -> hv_return_t>,
}

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// # Safety
/// `T` must be the C function pointer type the SDK declares for `name`.
unsafe fn symbol<T: Copy>(name: &CStr) -> Option<T> {
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    // SAFETY: The name is a valid C string; RTLD_DEFAULT searches loaded images.
    let address = unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) };
    // SAFETY: The caller names the symbol's own function pointer type.
    (!address.is_null()).then(|| unsafe { std::mem::transmute_copy(&address) })
}

pub fn optional() -> &'static Optional {
    static OPTIONAL: OnceLock<Optional> = OnceLock::new();
    // SAFETY: Each field's type is the SDK declaration of the named function.
    OPTIONAL.get_or_init(|| unsafe {
        Optional {
            gic: (|| {
                Some(Gic {
                    config_create: symbol(c"hv_gic_config_create")?,
                    config_set_distributor_base: symbol(c"hv_gic_config_set_distributor_base")?,
                    config_set_redistributor_base: symbol(c"hv_gic_config_set_redistributor_base")?,
                    create: symbol(c"hv_gic_create")?,
                    get_spi_interrupt_range: symbol(c"hv_gic_get_spi_interrupt_range")?,
                    set_spi: symbol(c"hv_gic_set_spi")?,
                    get_icc_reg: symbol(c"hv_gic_get_icc_reg")?,
                    set_icc_reg: symbol(c"hv_gic_set_icc_reg")?,
                    get_ich_reg: symbol(c"hv_gic_get_ich_reg")?,
                    set_ich_reg: symbol(c"hv_gic_set_ich_reg")?,
                    get_icv_reg: symbol(c"hv_gic_get_icv_reg")?,
                    set_icv_reg: symbol(c"hv_gic_set_icv_reg")?,
                    state_create: symbol(c"hv_gic_state_create")?,
                    state_get_size: symbol(c"hv_gic_state_get_size")?,
                    state_get_data: symbol(c"hv_gic_state_get_data")?,
                    set_state: symbol(c"hv_gic_set_state")?,
                })
            })(),
            el2: (|| {
                Some(El2 {
                    supported: symbol(c"hv_vm_config_get_el2_supported")?,
                    enable: symbol(c"hv_vm_config_set_el2_enabled")?,
                })
            })(),
            set_ipa_granule: symbol(c"hv_vm_config_set_ipa_granule"),
        }
    })
}

unsafe extern "C" {
    pub fn os_release(object: *mut c_void);
}

/// Calls `hv_vcpu_set_simd_fp_reg` with the vector in `v0`, as AAPCS64 passes it.
///
/// # Safety
/// `vcpu` must belong to the calling thread.
pub unsafe fn set_simd_fp_reg(vcpu: hv_vcpu_t, reg: u32, value: [u8; 16]) -> hv_return_t {
    // SAFETY: Both types are 16 plain bytes.
    let vector: std::arch::aarch64::uint8x16_t = unsafe { std::mem::transmute(value) };
    let code: u64;
    // SAFETY: This is a C call with the declared arguments in their AAPCS64 registers;
    // the C ABI clobbers are declared, and the caller guarantees the vCPU's thread.
    unsafe {
        std::arch::asm!(
            "bl {call}",
            call = sym hv_vcpu_set_simd_fp_reg,
            inout("x0") vcpu => code,
            in("x1") u64::from(reg),
            in("v0") vector,
            clobber_abi("C"),
        );
    }
    code as hv_return_t
}
