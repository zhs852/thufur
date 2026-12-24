//! The SDK uses a different exit context and interrupt layout on ARM64.
pub type Register = u32;
pub const HYPERCALL_EXIT: u64 = 1 << 5;
pub const INTERRUPT_CONTROLLER: u32 = 0x1012;
pub const ANY_VP: u32 = u32::MAX;

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum VpState {
    LocalInterrupts = 0x8000_0000,
    GlobalInterrupts = 0xc000_0006,
}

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
    assert!(size_of::<Gic>() == 64);
    assert!(size_of::<Interrupt>() == 32);
    assert!(size_of::<Exit>() == 272);
    assert!(std::mem::offset_of!(Exit, gpa) == 64);
};
