#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use thufur_vmm::{
    Result,
    bus::{Bus, Device, Io},
    clock::Clock,
    device::system::gic::{self, Gic},
    exec::{
        Access, Stop, Stopper, Vcpu, Vm,
        arm::{ArmVm, Config, Granule, Host, Interrupts},
        hvf::{Hvf, VcpuState},
    },
    irq::Line,
    memory::{self, Bytes, GuestAddress},
    snapshot::{self, Snapshot},
};

const RAM: u64 = 0x4000_0000;
const IRQ_VECTOR: u64 = RAM + 0x800 + 0x280;
const LOWER_SYNC_VECTOR: u64 = RAM + 0x800 + 0x400;
const BACKDOOR_MAGIC: u32 = 0x564d_5868;
const PROBE: u64 = 0x0900_0000;
const DISTRIBUTOR: u64 = 0x0800_0000;
const REDISTRIBUTORS: u64 = 0x080a_0000;
const SPI: u32 = 32;

const PROGRAM: [u32; 87] = [
    0xd2a8_0001, // mov x1, #0x40000000
    0x9120_0021, // add x1, x1, #0x800
    0xd518_c001, // msr VBAR_EL1, x1
    0xd2a0_0602, // mov x2, #0x300000
    0xd518_1042, // msr CPACR_EL1, x2: FP and SIMD
    0xd503_3fdf, // isb
    0xd2a1_2000, // mov x0, #0x9000000: probe
    0xd2a1_0003, // mov x3, #0x8000000: GICD
    0xd2a1_0144, // mov x4, #0x80a0000: GICR of vCPU 0
    0x5280_0245, // mov w5, #0x12
    0xb900_0065, // str w5, [x3]: GICD_CTLR = ARE | EnableGrp1
    0xb940_1485, // ldr w5, [x4, #0x14]
    0x121e_78a5, // and w5, w5, #0xfffffffd
    0xb900_1485, // str w5, [x4, #0x14]: GICR_WAKER, wake
    0xb940_1485, // ldr w5, [x4, #0x14]
    0x3717_ffe5, // tbnz w5, #2, the previous instruction
    0x5280_0025, // mov w5, #1
    0xb900_8465, // str w5, [x3, #0x84]: GICD_IGROUPR1, SPI 32 in group 1
    0xb901_0465, // str w5, [x3, #0x104]: GICD_ISENABLER1
    0x9140_4086, // add x6, x4, #0x10000
    0x52a1_0005, // mov w5, #0x8000000
    0xb900_80c5, // str w5, [x6, #0x80]: GICR_IGROUPR0, PPI 27 in group 1
    0xb901_00c5, // str w5, [x6, #0x100]: GICR_ISENABLER0
    0xd280_1e05, // mov x5, #0xf0
    0xd518_4605, // msr ICC_PMR_EL1, x5
    0xd280_0025, // mov x5, #1
    0xd518_cce5, // msr ICC_IGRPEN1_EL1, x5
    0xd503_3fdf, // isb
    0xf940_0487, // ldr x7, [x4, #8]
    0xd360_fce7, // lsr x7, x7, #32
    0xb900_0407, // str w7, [x0, #4]: the first frame's GICR_TYPER affinity
    0xd538_0427, // mrs x7, ID_AA64PFR1_EL1
    0xd358_6ce7, // ubfx x7, x7, #24, #4
    0xb900_0407, // str w7, [x0, #4]: SME is hidden
    0xd538_0727, // mrs x7, ID_AA64MMFR1_EL1
    0xd350_4ce7, // ubfx x7, x7, #16, #4
    0xb900_0407, // str w7, [x0, #4]: so are limited ordering regions
    0xd53b_9d07, // mrs x7, PMCCNTR_EL0: the cycle counter exists
    0xd530_1187, // mrs x7, OSLSR_EL1
    0xb900_0407, // str w7, [x0, #4]: the OS Lock is set at reset
    0xd538_0507, // mrs x7, ID_AA64DFR0_EL1
    0xd348_2ce7, // ubfx x7, x7, #8, #4
    0xb900_0407, // str w7, [x0, #4]: PMUv3
    0xd53b_e027, // mrs x7, CNTPCT_EL0
    0xd53b_e048, // mrs x8, CNTVCT_EL0
    0xeb07_011f, // cmp x8, x7
    0x1a9f_37e7, // cset w7, hs
    0xb900_0407, // str w7, [x0, #4]: the counters agree
    0x4f02_e745, // movi v5.16b, #0x5a
    0xb940_0001, // ldr w1, [x0]
    0x1100_0421, // add w1, w1, #1
    0xb900_0401, // str w1, [x0, #4]
    0xd282_0007, // mov x7, #0x1000
    0xd510_0247, // msr MDSCR_EL1, x7: TDCC
    0xd280_0015, // mov x21, #0
    0xd503_42ff, // msr DAIFClr, #2
    0xb900_0801, // str w1, [x0, #8]: the probe raises SPI 32 and stops the VM
    0xb400_0015, // cbz x21, .: the handler counts interrupts
    0x1e26_00a6, // fmov w6, s5
    0xb900_0406, // str w6, [x0, #4]: SIMD state survived
    0xd53b_e047, // mrs x7, CNTVCT_EL0
    0x9140_40e7, // add x7, x7, #0x10000
    0xd51b_e347, // msr CNTV_CVAL_EL0, x7
    0xd280_0025, // mov x5, #1
    0xd51b_e325, // msr CNTV_CTL_EL0, x5
    0xd503_207f, // wfi
    0xf100_0abf, // cmp x21, #2
    0x54ff_ffc1, // b.ne the wfi
    0xd530_0247, // mrs x7, MDSCR_EL1
    0xd34c_30e7, // ubfx x7, x7, #12, #1
    0xb900_0407, // str w7, [x0, #4]: TDCC survived
    0xaa00_03f4, // mov x20, x0
    0xd28b_0d00, // mov x0, #0x5868
    0xf2aa_c9a0, // movk x0, #0x564d, lsl #16: the backdoor's magic
    0xd280_0001, // mov x1, #0
    0xd280_01c7, // mov x7, #0xe
    0xf2c0_10c7, // movk x7, #0x86, lsl #32
    0xd400_10c2, // hvc #0x86: the backdoor counts in x1
    0xb900_0681, // str w1, [x20, #4]
    0x1000_00a8, // adr x8, EL0's code
    0xd518_4028, // msr ELR_EL1, x8
    0xd280_7808, // mov x8, #0x3c0
    0xd518_4008, // msr SPSR_EL1, x8: EL0 with DAIF masked
    0xd69f_03e0, // eret
    0xd533_011f, // mrs xzr, MDCCSR_EL0: the backdoor from EL0
    0xb900_0681, // str w1, [x20, #4]
    0xd533_0102, // mrs x2, MDCCSR_EL0: TDCC traps it to EL1
];

const LOWER_SYNC_HANDLER: [u32; 6] = [
    0xd538_5209, // mrs x9, ESR_EL1
    0xd35a_fd29, // lsr x9, x9, #26
    0xb900_0689, // str w9, [x20, #4]
    0xd280_0100, // mov x0, #8
    0xf2b0_8000, // movk x0, #0x8400, lsl #16
    0xd400_0002, // hvc #0: PSCI SYSTEM_OFF
];

const IRQ_HANDLER: [u32; 11] = [
    0xd538_cc09, // mrs x9, ICC_IAR1_EL1
    0xb900_0409, // str w9, [x0, #4]
    0x7100_813f, // cmp w9, #32
    0x5400_0041, // b.ne +2
    0xb900_0c09, // str w9, [x0, #12]: the probe lowers its line
    0x7100_6d3f, // cmp w9, #27
    0x5400_0041, // b.ne +2
    0xd51b_e33f, // msr CNTV_CTL_EL0, xzr: stop the timer
    0xd518_cc29, // msr ICC_EOIR1_EL1, x9
    0x9100_06b5, // add x21, x21, #1
    0xd69f_03e0, // eret
];

const HYPERVISOR: [u32; 33] = [
    0xd2a1_2000, // mov x0, #0x9000000
    0xd538_4241, // mrs x1, CurrentEL
    0xb900_0401, // str w1, [x0, #0x4]
    0xd2a8_0001, // mov x1, #0x40000000
    0x9120_0022, // add x2, x1, #0x800
    0xd51c_c002, // msr VBAR_EL2, x2
    0xd530_0202, // mrs x2, MDCCINT_EL1
    0xd510_0202, // msr MDCCINT_EL1, x2
    0x9140_0822, // add x2, x1, #0x2, lsl #12
    0xd51c_2102, // msr VTTBR_EL2, x2
    0xd286_ac02, // mov x2, #0x3560
    0xf2b0_0002, // movk x2, #0x8000, lsl #16
    0xd51c_2142, // msr VTCR_EL2, x2
    0xd53c_1102, // mrs x2, HCR_EL2
    0xd280_0223, // mov x3, #0x11
    0xf2b0_0003, // movk x3, #0x8000, lsl #16
    0xaa03_0042, // orr x2, x2, x3
    0xd51c_1102, // msr HCR_EL2, x2
    0xd280_0022, // mov x2, #0x1
    0xd51c_cb02, // msr ICH_HCR_EL2, x2
    0xd280_0042, // mov x2, #0x2
    0xf2bf_0002, // movk x2, #0xf800, lsl #16
    0xd51c_cbe2, // msr ICH_VMCR_EL2, x2
    0xd280_0542, // mov x2, #0x2a
    0xf2ea_0002, // movk x2, #0x5000, lsl #48
    0xd51c_cc02, // msr ICH_LR0_EL2, x2
    0x9100_0442, // add x2, x2, #0x1
    0xd51c_cc22, // msr ICH_LR1_EL2, x2
    0x9140_0422, // add x2, x1, #0x1, lsl #12
    0xd51c_4022, // msr ELR_EL2, x2
    0xd280_78a2, // mov x2, #0x3c5
    0xd51c_4002, // msr SPSR_EL2, x2
    0xd69f_03e0, // eret
];

const NESTED_GUEST: [u32; 16] = [
    0xd2a8_0001, // mov x1, #0x40000000
    0x9140_0421, // add x1, x1, #0x1, lsl #12
    0x9120_0021, // add x1, x1, #0x800
    0xd518_c001, // msr VBAR_EL1, x1
    0xd503_3fdf, // isb
    0xd503_42ff, // msr DAIFClr, #0x2
    0xb400_0015, // cbz x21, .
    0xb900_0801, // str w1, [x0, #0x8]
    0xd503_42ff, // msr DAIFClr, #0x2
    0xf100_0abf, // cmp x21, #0x2
    0x54ff_ffe1, // b.ne the previous instruction
    0xd2b8_c000, // mov x0, #0xc6000000 (a vendor hypervisor call, as in Linux nVHE)
    0xd400_0002, // hvc #0
    0xd2b0_0001, // mov x1, #0x80000000
    0xf940_0022, // ldr x2, [x1]
    0x1400_0000, // b .
];

const NESTED_IRQ_HANDLER: [u32; 8] = [
    0xd538_cc09, // mrs x9, ICC_IAR1_EL1
    0xb900_0409, // str w9, [x0, #0x4]
    0xd518_cc29, // msr ICC_EOIR1_EL1, x9
    0x9100_06b5, // add x21, x21, #0x1
    0xd538_400a, // mrs x10, SPSR_EL1
    0xb279_014a, // orr x10, x10, #0x80
    0xd518_400a, // msr SPSR_EL1, x10
    0xd69f_03e0, // eret
];

const HYPERVISOR_SYNC: [u32; 12] = [
    0xd2a1_2000, // mov x0, #0x9000000
    0xd53c_5209, // mrs x9, ESR_EL2
    0xd35a_fd29, // lsr x9, x9, #26
    0xb900_0409, // str w9, [x0, #0x4]
    0x7100_593f, // cmp w9, #0x16
    0x5400_0041, // b.ne .+8
    0xd69f_03e0, // eret
    0xd53c_6089, // mrs x9, HPFAR_EL2
    0xb900_0409, // str w9, [x0, #0x4]
    0xd280_0100, // mov x0, #0x8
    0xf2b0_8000, // movk x0, #0x8400, lsl #16
    0xd400_0003, // smc #0
];

/// Stage 2's first level: the first GiB as device memory and the second,
/// where RAM lies, as normal memory.
const STAGE2: [u32; 4] = [0x4c5, 0, 0x4000_07fd, 0];

const SLEEPER: [u32; 38] = [
    0xd2a1_2000, // mov x0, #0x9000000
    0xd2a8_0001, // mov x1, #0x40000000
    0x9120_0022, // add x2, x1, #0x800
    0xd51c_c002, // msr VBAR_EL2, x2
    0xd2a1_0003, // mov x3, #0x8000000
    0xd2a0_0144, // mov x4, #0xa0000
    0x8b03_0084, // add x4, x4, x3
    0x5280_0245, // mov w5, #0x12
    0xb900_0065, // str w5, [x3]
    0xb940_1485, // ldr w5, [x4, #0x14]
    0x121e_78a5, // and w5, w5, #0xfffffffd
    0xb900_1485, // str w5, [x4, #0x14]
    0xb940_1485, // ldr w5, [x4, #0x14]
    0x3717_ffe5, // tbnz w5, #0x2, the previous instruction
    0x9140_4086, // add x6, x4, #0x10, lsl #12
    0x52a0_8005, // mov w5, #0x4000000
    0xb900_80c5, // str w5, [x6, #0x80]
    0xb901_00c5, // str w5, [x6, #0x100]
    0xd280_1e05, // mov x5, #0xf0
    0xd518_4605, // msr ICC_PMR_EL1, x5
    0xd280_0025, // mov x5, #0x1
    0xd518_cce5, // msr ICC_IGRPEN1_EL1, x5
    0xd53c_1102, // mrs x2, HCR_EL2
    0xb27d_0842, // orr x2, x2, #0x38
    0xd51c_1102, // msr HCR_EL2, x2
    0xd503_3fdf, // isb
    0xd53b_e027, // mrs x7, CNTPCT_EL0
    0x9144_00e7, // add x7, x7, #0x100, lsl #12
    0xd51c_e247, // msr CNTHP_CVAL_EL2, x7
    0xd280_0025, // mov x5, #0x1
    0xd51c_e225, // msr CNTHP_CTL_EL2, x5
    0xd503_3fdf, // isb
    0xb900_0801, // str w1, [x0, #0x8]
    0xd503_42ff, // msr DAIFClr, #0x2
    0xd503_207f, // wfi
    0xd280_0100, // mov x0, #0x8
    0xf2b0_8000, // movk x0, #0x8400, lsl #16
    0xd400_0003, // smc #0
];

const SLEEPER_IRQ_HANDLER: [u32; 5] = [
    0xd538_cc09, // mrs x9, ICC_IAR1_EL1
    0xb900_0409, // str w9, [x0, #0x4]
    0xd51c_e23f, // msr CNTHP_CTL_EL2, xzr
    0xd518_cc29, // msr ICC_EOIR1_EL1, x9
    0xd69f_03e0, // eret
];

const SUSPENDER: [u32; 15] = [
    0xd2a1_2014, // mov x20, #0x9000000: probe
    0x5280_0029, // mov w9, #1
    0xb900_0689, // str w9, [x20, #4]
    0xd280_01c0, // mov x0, #0xe
    0xf2b8_8000, // movk x0, #0xc400, lsl #16: SYSTEM_SUSPEND64
    0x1000_00a1, // adr x1, the entry
    0xd280_0ee2, // mov x2, #0x77: the context
    0xd400_0002, // hvc #0
    0xb900_0680, // str w0, [x20, #4]: a refusal
    0x1400_0003, // b the power-off
    0xd2a1_2014, // mov x20, #0x9000000: the entry
    0xb900_0680, // str w0, [x20, #4]: the context
    0xd280_0100, // mov x0, #8
    0xf2b0_8000, // movk x0, #0x8400, lsl #16
    0xd400_0002, // hvc #0: PSCI SYSTEM_OFF
];

const STRAY: [u32; 14] = [
    0xd2a8_0001, // mov x1, #0x40000000
    0x9120_0021, // add x1, x1, #0x800
    0xd518_c001, // msr VBAR_EL1, x1
    0xd503_3fdf, // isb
    0xd2a1_2000, // mov x0, #0x9000000: probe
    0xd2a1_4002, // mov x2, #0xa000000: nothing
    0xb940_0043, // ldr w3, [x2]
    0xb900_0843, // str w3, [x2, #8]
    0xa940_1043, // ldp x3, x4, [x2]: an access without a syndrome
    0xd2aa_0005, // mov x5, #0x50000000: nothing, beyond RAM
    0xd63f_00a0, // blr x5
    0xd280_0100, // mov x0, #8
    0xf2b0_8000, // movk x0, #0x8400, lsl #16
    0xd400_0002, // hvc #0: PSCI SYSTEM_OFF
];

const STRAY_HANDLER: [u32; 11] = [
    0xd538_5209, // mrs x9, ESR_EL1
    0xb900_0409, // str w9, [x0, #4]
    0xd538_600a, // mrs x10, FAR_EL1
    0xb900_040a, // str w10, [x0, #4]
    0xd538_402a, // mrs x10, ELR_EL1
    0x9100_114a, // add x10, x10, #4
    0xd35a_fd29, // lsr x9, x9, #26
    0xf100_853f, // cmp x9, #0x21: an instruction abort
    0x9a8a_03ca, // csel x10, x30, x10, eq
    0xd518_402a, // msr ELR_EL1, x10
    0xd69f_03e0, // eret
];

const STARTER: [u32; 32] = [
    0xd2a1_2013, // mov x19, #0x9000000
    0xd2a8_0014, // mov x20, #0x40000000
    0x9120_0282, // add x2, x20, #0x800
    0xd51c_c002, // msr VBAR_EL2, x2
    0xd53c_1102, // mrs x2, HCR_EL2
    0xb261_0042, // orr x2, x2, #0x80000000: RW
    0xd51c_1102, // msr HCR_EL2, x2
    0xd503_3fdf, // isb
    0x9400_000a, // bl the start
    0x1000_00a2, // adr x2, EL1's code
    0xd51c_4022, // msr ELR_EL2, x2
    0xd280_78a2, // mov x2, #0x3c5
    0xd51c_4002, // msr SPSR_EL2, x2
    0xd69f_03e0, // eret
    0x9400_0004, // bl the start
    0xd280_0100, // mov x0, #0x8
    0xf2b0_8000, // movk x0, #0x8400, lsl #16
    0xd400_0003, // smc #0: PSCI SYSTEM_OFF
    0xd280_0060, // mov x0, #0x3
    0xf2b0_8000, // movk x0, #0x8400, lsl #16: PSCI CPU_ON
    0xd280_0021, // mov x1, #0x1
    0x9110_0282, // add x2, x20, #0x400: the second processor's entry
    0xaa13_03e3, // mov x3, x19: its context, the probe
    0xd400_0003, // smc #0
    0xd280_0080, // mov x0, #0x4
    0xf2b0_8000, // movk x0, #0x8400, lsl #16: PSCI AFFINITY_INFO
    0xd280_0021, // mov x1, #0x1
    0xd280_0002, // mov x2, #0x0
    0xd400_0003, // smc #0
    0xf100_041f, // cmp x0, #0x1: off
    0x54ff_ff41, // b.ne the AFFINITY_INFO call
    0xd65f_03c0, // ret
];

const STARTED: [u32; 12] = [
    0xaa00_03f4, // mov x20, x0
    0xd538_4241, // mrs x1, CurrentEL
    0xb900_0681, // str w1, [x20, #0x4]
    0xd538_00a2, // mrs x2, MPIDR_EL1
    0x9240_1c42, // and x2, x2, #0xff
    0xb900_0682, // str w2, [x20, #0x4]
    0xf100_203f, // cmp x1, #0x8
    0x5400_0081, // b.ne the hvc
    0xd280_0040, // mov x0, #0x2
    0xf2b0_8000, // movk x0, #0x8400, lsl #16: PSCI CPU_OFF
    0xd400_0003, // smc #0
    0xd400_0022, // hvc #0x1
];

/// The same code for EL2: its system registers are EL1's with op1 4, and
/// PSCI's conduit there is SMC.
fn at_el2(words: &[u32]) -> Vec<u32> {
    let convert = |&word: &u32| match word {
        0xd400_0002 => 0xd400_0003,
        word if word & 0xffd0_0000 == 0xd510_0000 => word | 4 << 16,
        word => word,
    };
    words.iter().map(convert).collect()
}

#[derive(Clone, Copy, Debug)]
enum Controller {
    Kernel,
    Emulated,
    Nested,
    Sleeper,
    Starter { el1: bool },
    Stray,
    StrayHypervisor,
    Suspender { kernel: bool },
}

struct Probe {
    state: Mutex<ProbeState>,
    line: Box<dyn Line>,
    stopper: Stopper,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct ProbeState {
    written: Vec<u32>,
    raised: bool,
}

impl Device for Probe {
    fn read(&self, offset: u64, data: &mut [u8]) {
        assert_eq!((offset, data.len()), (0, 4));
        data.copy_from_slice(&41u32.to_le_bytes());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = u32::from_le_bytes(data.try_into().unwrap());
        let mut state = self.state.lock().unwrap();
        match offset {
            4 => state.written.push(value),
            8 | 12 => {
                state.raised = offset == 8;
                self.line.set(state.raised);
                if state.raised {
                    self.stopper.request();
                }
            }
            _ => panic!("unexpected probe write at {offset:#x}"),
        }
    }
}

impl Snapshot for Probe {
    type State = ProbeState;

    fn save(&self) -> ProbeState {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: ProbeState) -> Result<()> {
        self.line.set(state.raised);
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Saved {
    clock: u64,
    vm: Option<Vec<u8>>,
    gic: Option<gic::State>,
    vcpu: VcpuState,
    probe: ProbeState,
    ram: Vec<u8>,
}

fn load(ram: &memory::Memory, address: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    ram.write_slice(&bytes, GuestAddress(address)).unwrap();
}

/// A process holds one VM at a time.
fn run(controller: Controller, saved: Option<Saved>) -> (Stop, Saved) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let clock = Arc::new(Clock::paused_at(saved.as_ref().map_or(0, |s| s.clock)));
    let mmio = Arc::new(Bus::default());
    let (interrupts, granule, gic) = match controller {
        Controller::Kernel
        | Controller::Nested
        | Controller::Sleeper
        | Controller::Starter { .. }
        | Controller::StrayHypervisor
        | Controller::Suspender { kernel: true } => (
            Interrupts::Kernel {
                distributor: DISTRIBUTOR,
                redistributors: REDISTRIBUTORS,
            },
            if Host::probe().granule_4k {
                Granule::K4
            } else {
                Granule::K16
            },
            None,
        ),
        Controller::Emulated | Controller::Stray | Controller::Suspender { kernel: false } => {
            let gic = Gic::new(2, 32).unwrap();
            mmio.insert(DISTRIBUTOR, gic::DISTRIBUTOR_SIZE, gic.distributor())
                .unwrap();
            for index in 0..2 {
                mmio.insert(
                    REDISTRIBUTORS + u64::from(index) * gic::REDISTRIBUTOR_SIZE,
                    gic::REDISTRIBUTOR_SIZE,
                    gic.redistributor(index),
                )
                .unwrap();
            }
            (Interrupts::Emulated(gic.clone()), Granule::K16, Some(gic))
        }
    };
    let vm = Hvf::new(
        Config {
            cpus: 2,
            interrupts,
            granule,
            address_bits: 32,
            cycle_mhz: 0,
            pmu_interrupt: 23,
            el2: matches!(
                controller,
                Controller::Nested
                    | Controller::Sleeper
                    | Controller::Starter { .. }
                    | Controller::StrayHypervisor
            ),
            el1_start: matches!(controller, Controller::Starter { el1: true }),
        },
        Arc::clone(&clock),
    )
    .unwrap();
    let ram = memory::new(&[(RAM, 0x10000)]).unwrap();
    let probe = Arc::new(Probe {
        state: Mutex::default(),
        line: vm.line(SPI).unwrap(),
        stopper: vm.stopper(),
    });
    mmio.insert(PROBE, 0x1000, probe.clone()).unwrap();
    let mut io = Io::new(&mmio, &Arc::default());
    if matches!(controller, Controller::Emulated | Controller::Kernel) {
        io.backdoor = Some(Arc::new(|registers: &mut [u64; 8]| {
            let call = registers[0] as u32 == BACKDOOR_MAGIC;
            registers[1] += u64::from(call);
            call
        }));
    }
    let (created, creation) = mpsc::channel();
    let (finished, finish) = mpsc::channel::<()>();
    let (stopped, second) = mpsc::channel();
    let result = thread::scope(|scope| {
        // Create vCPU 1 before vCPU 0; only the starter runs it.
        let (vm, mmio) = (&vm, &mmio);
        scope.spawn(move || {
            let mut vcpu = vm.vcpu(1).unwrap();
            created.send(()).unwrap();
            if let Controller::Starter { .. } = controller {
                let stop = vcpu.run(&mut Io::new(mmio, &Arc::default())).unwrap();
                vm.stopper().request();
                stopped.send(stop).unwrap();
            }
            finish.recv().ok();
        });
        thread::sleep(Duration::from_millis(50));
        let mut vcpu = vm.vcpu(0).unwrap();
        creation.recv().unwrap();
        match &saved {
            Some(saved) => {
                memory::restore(&ram, &mut saved.ram.as_slice()).unwrap();
                vm.restore(&saved.vm).unwrap();
                if let (Some(gic), Some(state)) = (&gic, &saved.gic) {
                    gic.restore(state.clone()).unwrap();
                }
                vcpu.restore(&saved.vcpu).unwrap();
                assert_eq!(vcpu.save().unwrap(), saved.vcpu);
                probe.restore(saved.probe.clone()).unwrap();
            }
            None if matches!(controller, Controller::Stray | Controller::StrayHypervisor) => {
                let place = |words: &[u32]| match controller {
                    Controller::StrayHypervisor => at_el2(words),
                    _ => words.to_vec(),
                };
                load(&ram, RAM, &place(&STRAY));
                load(&ram, RAM + 0x800 + 0x200, &place(&STRAY_HANDLER));
                vcpu.set_entry(RAM, 0).unwrap();
            }
            None if matches!(controller, Controller::Suspender { .. }) => {
                load(&ram, RAM, &SUSPENDER);
                vcpu.set_entry(RAM, 0).unwrap();
            }
            None if matches!(controller, Controller::Starter { .. }) => {
                load(&ram, RAM, &STARTER);
                load(&ram, RAM + 0x400, &STARTED);
                load(&ram, LOWER_SYNC_VECTOR, &at_el2(&LOWER_SYNC_HANDLER));
                vcpu.set_entry(RAM, 0).unwrap();
            }
            None if matches!(controller, Controller::Sleeper) => {
                load(&ram, RAM, &SLEEPER);
                load(&ram, IRQ_VECTOR, &SLEEPER_IRQ_HANDLER);
                vcpu.set_entry(RAM, 0).unwrap();
            }
            None if matches!(controller, Controller::Nested) => {
                load(&ram, RAM, &HYPERVISOR);
                load(&ram, LOWER_SYNC_VECTOR, &HYPERVISOR_SYNC);
                load(&ram, RAM + 0x1000, &NESTED_GUEST);
                load(&ram, RAM + 0x1800 + 0x280, &NESTED_IRQ_HANDLER);
                load(&ram, RAM + 0x2000, &STAGE2);
                vcpu.set_entry(RAM, 0).unwrap();
            }
            None => {
                load(&ram, RAM, &PROGRAM);
                load(&ram, IRQ_VECTOR, &IRQ_HANDLER);
                load(&ram, LOWER_SYNC_VECTOR, &LOWER_SYNC_HANDLER);
                vcpu.set_entry(RAM, 0).unwrap();
            }
        }
        vm.map(&ram, Access::ReadWrite).unwrap();
        if let Controller::Suspender { .. } = controller {
            let (sleep, stopper, restored) = (vm.sleep(), vm.stopper(), saved.is_some());
            thread::spawn(move || {
                while !sleep.asleep() {
                    thread::sleep(Duration::from_millis(1));
                }
                if restored {
                    assert!(sleep.wake());
                } else {
                    stopper.request();
                }
            });
        }
        let watchdog = vm.stopper();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
            watchdog.request();
        });
        clock.resume();
        let mut stop = vcpu.run(&mut io).unwrap();
        if let Controller::Starter { .. } = controller {
            vm.stopper().request();
            let other = second.recv().unwrap();
            if stop == Stop::Requested {
                stop = other;
            }
        }
        clock.pause();
        let mut bytes = Vec::new();
        memory::save(&ram, &mut bytes).unwrap();
        let state = Saved {
            clock: clock.now(),
            vm: vm.save().unwrap(),
            gic: gic.map(|gic| gic.save()),
            vcpu: vcpu.save().unwrap(),
            probe: probe.save(),
            ram: bytes,
        };
        drop(finished);
        (stop, state)
    });
    drop(vm);
    // A frame can reach the old adapter while a reset tears it down.
    probe.line.set(true);
    result
}

/// What the first program records by its end: its checks before the save,
/// then the interrupt pending at the save, SIMD state, the timer's
/// interrupt, TDCC, both backdoor calls and the comms channel trap's class.
const RESUMED: [u32; 14] = [
    0,
    0,
    0,
    0b1010,
    1,
    1,
    42,
    SPI,
    0x5a5a_5a5a,
    gic::VIRTUAL_TIMER,
    1,
    1,
    2,
    0x18,
];

#[test]
fn guest_resumes_from_saved_state() {
    let mut controllers = vec![Controller::Emulated];
    if Host::probe().kernel_gic {
        controllers.push(Controller::Kernel);
    }
    for controller in controllers {
        let (stop, saved) = run(controller, None);
        assert_eq!(stop, Stop::Requested, "{controller:?}");
        assert_eq!(
            saved.probe.written,
            [0, 0, 0, 0b1010, 1, 1, 42],
            "{controller:?}"
        );
        let saved = snapshot::decode(&snapshot::encode(&saved).unwrap()).unwrap();
        let (stop, finished) = run(controller, Some(saved));
        assert_eq!(stop, Stop::PowerOff, "{controller:?}");
        assert_eq!(finished.probe.written, RESUMED, "{controller:?}");
    }
}

/// What the nested program records by its end: its level, the guest's
/// first interrupt before the save and its second after it, the HVC's
/// class, then a data abort from below at the unmapped 2 GiB.
const NESTED: [u32; 6] = [2 << 2, 42, 43, 0x16, 0x24, 0x80_0000];

#[test]
fn a_guest_hypervisor_runs_its_guest_across_a_save() {
    if !Host::probe().el2 {
        return;
    }
    let (stop, saved) = run(Controller::Nested, None);
    assert_eq!(stop, Stop::Requested);
    assert_eq!(saved.probe.written, [2 << 2, 42]);
    let saved = snapshot::decode(&snapshot::encode(&saved).unwrap()).unwrap();
    let (stop, finished) = run(Controller::Nested, Some(saved));
    assert_eq!(stop, Stop::PowerOff);
    assert_eq!(finished.probe.written, NESTED);
}

#[test]
fn a_sleeping_hypervisor_wakes_after_a_restore() {
    if !Host::probe().el2 {
        return;
    }
    let (stop, saved) = run(Controller::Sleeper, None);
    assert_eq!(stop, Stop::Requested);
    let saved = snapshot::decode(&snapshot::encode(&saved).unwrap()).unwrap();
    let (stop, finished) = run(Controller::Sleeper, Some(saved));
    assert_eq!(stop, Stop::PowerOff);
    assert_eq!(finished.probe.written, [26]);
}

#[test]
fn accesses_nothing_decodes_take_external_aborts() {
    let mut controllers = vec![Controller::Stray];
    if Host::probe().el2 {
        controllers.push(Controller::StrayHypervisor);
    }
    for controller in controllers {
        let (stop, finished) = run(controller, None);
        assert_eq!(stop, Stop::PowerOff, "{controller:?}");
        // A data abort from the same level for the load, the store and the
        // pair, then an instruction abort, each a synchronous external one.
        assert_eq!(
            finished.probe.written,
            [
                0x9600_0010,
                0x0a00_0000,
                0x9600_0050,
                0x0a00_0008,
                0x9600_0010,
                0x0a00_0000,
                0x8600_0010,
                0x5000_0000
            ],
            "{controller:?}"
        );
    }
}

#[test]
fn a_processor_starts_where_its_machine_says() {
    if !Host::probe().el2 {
        return;
    }
    // Its level and affinity when started from EL2, then from EL1: there a
    // machine that follows the caller enters it at EL1, where its HVC
    // reaches the caller's vectors.
    for (el1, written) in [
        (false, &[2 << 2, 1, 2 << 2, 1][..]),
        (true, &[2 << 2, 1, 1 << 2, 1, 0x16]),
    ] {
        let (stop, finished) = run(Controller::Starter { el1 }, None);
        assert_eq!(stop, Stop::PowerOff, "{el1}");
        assert_eq!(finished.probe.written, written, "{el1}");
    }
}

#[test]
fn a_suspended_machine_sleeps_across_a_save_and_wakes_at_its_entry() {
    let mut controllers = vec![Controller::Suspender { kernel: false }];
    if Host::probe().kernel_gic {
        controllers.push(Controller::Suspender { kernel: true });
    }
    for controller in controllers {
        let (stop, saved) = run(controller, None);
        assert_eq!(stop, Stop::Requested, "{controller:?}");
        assert_eq!(saved.probe.written, [1], "{controller:?}");
        let saved = snapshot::decode(&snapshot::encode(&saved).unwrap()).unwrap();
        let (stop, finished) = run(controller, Some(saved));
        assert_eq!(stop, Stop::PowerOff, "{controller:?}");
        assert_eq!(finished.probe.written, [1, 0x77], "{controller:?}");
    }
}

fn format_1(controller: Controller, name: &str) -> Saved {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/formats/1/hvf")
        .join(name);
    if std::env::var_os("THUFUR_WRITE_FIXTURES").is_some() {
        let (stop, saved) = run(controller, None);
        assert_eq!(stop, Stop::Requested, "{controller:?}");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut stream = zstd::stream::Encoder::new(fs::File::create(&path).unwrap(), 19).unwrap();
        stream.include_checksum(true).unwrap();
        stream
            .write_all(&snapshot::encode(&saved).unwrap())
            .unwrap();
        stream.finish().unwrap();
    }
    let state = zstd::stream::decode_all(fs::File::open(&path).unwrap()).unwrap();
    let (stop, finished) = run(controller, Some(snapshot::decode(&state).unwrap()));
    assert_eq!(stop, Stop::PowerOff, "{controller:?}");
    finished
}

/// In-kernel GIC state is Hypervisor.framework's opaque blob; failure on a
/// later macOS means cross-version restore broke.
#[test]
fn a_format_1_guest_continues_on_the_kernel_gic() {
    if !Host::probe().kernel_gic {
        eprintln!("skipped: this host has no in-kernel GIC");
        return;
    }
    assert_eq!(
        format_1(Controller::Kernel, "gic.state").probe.written,
        RESUMED
    );
}

#[test]
fn a_format_1_guest_hypervisor_continues() {
    if !Host::probe().el2 {
        eprintln!("skipped: this host has no virtual EL2");
        return;
    }
    assert_eq!(
        format_1(Controller::Nested, "el2.state").probe.written,
        NESTED
    );
}
