//! CPUID of the two models, which report the features this frontend
//! implements: the vendor Windows accepts, the machine's brand string, the
//! x87, MMX, the TSC, CMPXCHG8B, CMOV, FXSAVE, MSRs, the memory-type
//! registers, PSE, PAE, global pages, SYSENTER, SSE and the local APIC while
//! IA32_APIC_BASE enables it; the x86-64 model adds x86-64-v3, AES-NI and
//! PCLMULQDQ (x86-64-v2 on a machine saved before them), the TSC at a
//! constant rate and its deadline timer, 1 GiB pages, PREFETCHW, SYSCALL,
//! no-execute pages, long mode and IA32_ARCH_CAPABILITIES, which clears it of
//! the speculative-execution flaws since nothing it runs speculates (a guest
//! that suspects Meltdown switches page tables on every system call, and each
//! switch empties the TLBs and the jump cache), with the vCPUs as the cores
//! of one package: Windows licenses packages, and a package each leaves all
//! but two of them idle. A leaf beyond the highest gives the highest basic
//! leaf, as Intel's do.
use crate::{CR4_OSXSAVE, State, apic, fpu};

/// The processor a machine's CPUID describes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Model {
    /// A Pentium III, the P6 family with SSE.
    P6,
    #[default]
    X86_64,
}

/// Leaf 7's EBX.
const BMI1: u32 = 1 << 3;
const AVX2: u32 = 1 << 5;
const BMI2: u32 = 1 << 8;
/// Leaf 7's EDX.
const ARCH_CAPABILITIES: u32 = 1 << 29;
const VENDOR: &[u8; 12] = b"GenuineIntel";
/// Leaf 1's ECX and EDX.
const SSE3: u32 = 1;
const PCLMULQDQ: u32 = 1 << 1;
pub const VMX: u32 = 1 << 5;
const SSSE3: u32 = 1 << 9;
const FMA: u32 = 1 << 12;
const CX16: u32 = 1 << 13;
const SSE4_1: u32 = 1 << 19;
const SSE4_2: u32 = 1 << 20;
pub const X2APIC: u32 = 1 << 21;
const MOVBE: u32 = 1 << 22;
const POPCNT: u32 = 1 << 23;
pub const TSC_DEADLINE: u32 = 1 << 24;
const AES: u32 = 1 << 25;
const XSAVE: u32 = 1 << 26;
const OSXSAVE: u32 = 1 << 27;
const AVX: u32 = 1 << 28;
const F16C: u32 = 1 << 29;
const FPU: u32 = 1;
const DE: u32 = 1 << 2;
const PSE: u32 = 1 << 3;
const TSC: u32 = 1 << 4;
const MSR: u32 = 1 << 5;
const PAE: u32 = 1 << 6;
const MCE: u32 = 1 << 7;
const CX8: u32 = 1 << 8;
const APIC: u32 = 1 << 9;
const SEP: u32 = 1 << 11;
const MTRR: u32 = 1 << 12;
const PGE: u32 = 1 << 13;
const MCA: u32 = 1 << 14;
const CMOV: u32 = 1 << 15;
const PAT: u32 = 1 << 16;
const PSE36: u32 = 1 << 17;
const CLFSH: u32 = 1 << 19;
const MMX: u32 = 1 << 23;
const FXSR: u32 = 1 << 24;
const SSE: u32 = 1 << 25;
const SSE2: u32 = 1 << 26;
const HTT: u32 = 1 << 28;
/// Leaf 0x8000_0001's ECX and EDX.
const LAHF: u32 = 1;
pub const SVM: u32 = 1 << 2;
const LZCNT: u32 = 1 << 5;
const PREFETCHW: u32 = 1 << 8;
const SYSCALL: u32 = 1 << 11;
const NX: u32 = 1 << 20;
const PAGE_1G: u32 = 1 << 26;
const LM: u32 = 1 << 29;
/// Leaf 0x8000_0007's EDX: the TSC counts at a constant rate.
const INVARIANT_TSC: u32 = 1 << 8;
/// The physical and linear address widths.
const ADDRESSES: u32 = 40 | 48 << 8;
/// Leaf 4's caches, each a core's own: its type and level, ways and sets of
/// 64-byte lines.
const CACHES: [(u32, u32, u32, u32); 3] = [(1, 1, 8, 64), (2, 1, 8, 64), (3, 2, 16, 4096)];
const LINE: u32 = 64;

fn word(bytes: &[u8], index: usize) -> u32 {
    let mut word = [0; 4];
    for (offset, byte) in word.iter_mut().enumerate() {
        *byte = bytes.get(4 * index + offset).copied().unwrap_or(0);
    }
    u32::from_le_bytes(word)
}

/// A brand leaf, 0x8000_0002 to 0x8000_0004, of the 48-byte processor name
/// with its trailing NUL.
fn brand_leaf(leaf: u32, brand: &[u8]) -> [u32; 4] {
    let brand = &brand[..brand.len().min(47)];
    let first = 4 * (leaf - 0x8000_0002) as usize;
    std::array::from_fn(|index| word(brand, first + index))
}

/// The features both models share in leaf 1's EDX.
const COMMON: u32 = FPU
    | DE
    | PSE
    | TSC
    | MSR
    | PAE
    | CX8
    | APIC
    | SEP
    | MTRR
    | PGE
    | CMOV
    | PAT
    | PSE36
    | MMX
    | FXSR
    | SSE;

impl Model {
    /// Family 6: a Pentium III is model 7, the x86-64 model is model 15,
    /// stepping 1.
    pub(crate) const fn signature(self) -> u32 {
        match self {
            Self::P6 => 0x673,
            Self::X86_64 => 0x6f1,
        }
    }

    /// EAX, EBX, ECX and EDX of `leaf` and its `index`, with the brand
    /// string `brand`, in a package of `cores`.
    fn leaf(self, leaf: u32, index: u32, brand: &[u8], cores: u32, v3: bool) -> [u32; 4] {
        match self {
            Self::P6 => leaf_p6(leaf, brand),
            Self::X86_64 if v3 => leaf_v3(leaf, index, brand, cores),
            Self::X86_64 => leaf_x86_64(leaf, index, brand, cores),
        }
    }
}

/// The whole P6 table before the per-CPU APIC ID is set. A hardware
/// backend needs the same leaves without any later host extensions.
pub fn p6_leaves(brand: &[u8]) -> impl Iterator<Item = (u32, [u32; 4])> {
    [0, 0x8000_0000]
        .into_iter()
        .flat_map(move |base| base..=leaf_p6(base, brand)[0])
        .map(move |leaf| (leaf, leaf_p6(leaf, brand)))
}

pub fn leaf_p6(leaf: u32, brand: &[u8]) -> [u32; 4] {
    match leaf {
        0 => [2, word(VENDOR, 0), word(VENDOR, 2), word(VENDOR, 1)],
        1 => [Model::P6.signature(), 0, 0, COMMON],
        2 => [0x0303_0201, 0, 0, 0x0c04_0843],
        0x8000_0000 => [0x8000_0004, 0, 0, 0],
        0x8000_0002..=0x8000_0004 => brand_leaf(leaf, brand),
        _ => [0; 4],
    }
}

/// A native CPU keeps its features but belongs to one package with one thread per core.
pub fn native_leaf(
    leaf: u32,
    index: u32,
    [mut a, mut b, mut c, mut d]: [u32; 4],
    brand: &[u8],
    cores: u32,
    id: u32,
) -> [u32; 4] {
    let shift = cores.next_power_of_two().trailing_zeros();
    match leaf {
        1 => {
            b = b & 0xffff | cores << 16 | id << 24;
            c |= 1 << 31;
            d = (d & !HTT) | if cores > 1 { HTT } else { 0 };
        }
        4 | 0x8000_001d if a & 31 != 0 => a = a & 0x3fff | (cores - 1).min(63) << 26,
        0xb | 0x1f => {
            let (bits, count, kind) = match index {
                0 => (0, 1, 1),
                1 => (shift, cores, 2),
                _ => (0, 0, 0),
            };
            return [bits, count, kind << 8 | index & 255, id];
        }
        0x8000_0002..=0x8000_0004 => return brand_leaf(leaf, brand),
        0x8000_0008 => c = (c & !0xf0ff) | shift << 12 | (cores - 1),
        0x8000_001e => return [id, id, 0, 0],
        _ => {}
    }
    [a, b, c, d]
}

const BASIC: u32 = 7;
const EXTENDED: u32 = 0x8000_0008;

fn leaf_x86_64(leaf: u32, index: u32, brand: &[u8], cores: u32) -> [u32; 4] {
    let ids = cores.next_power_of_two();
    match leaf {
        0 => [BASIC, word(VENDOR, 0), word(VENDOR, 2), word(VENDOR, 1)],
        1 => [
            Model::X86_64.signature(),
            8 << 8 | ids << 16,
            SSE3 | SSSE3 | CX16 | SSE4_1 | SSE4_2 | POPCNT | TSC_DEADLINE,
            // 64-bit Windows refuses a processor without MCE and MCA.
            COMMON | MCE | MCA | CLFSH | SSE2 | if cores > 1 { HTT } else { 0 },
        ],
        4 => cache(index, ids),
        7 if index == 0 => [0, 0, 0, ARCH_CAPABILITIES],
        0x8000_0000 => [EXTENDED, 0, 0, 0],
        0x8000_0001 => [0, 0, LAHF | PREFETCHW, SYSCALL | NX | PAGE_1G | LM],
        0x8000_0002..=0x8000_0004 => brand_leaf(leaf, brand),
        0x8000_0007 => [0, 0, 0, INVARIANT_TSC],
        0x8000_0008 => [ADDRESSES, 0, 0, 0],
        2..=BASIC | 0x8000_0005..=EXTENDED => [0; 4],
        _ => leaf_x86_64(BASIC, index, brand, cores),
    }
}

const BASIC_V3: u32 = 0xd;

/// [`leaf_x86_64`] with what x86-64-v3, AES-NI and PCLMULQDQ add.
fn leaf_v3(leaf: u32, index: u32, brand: &[u8], cores: u32) -> [u32; 4] {
    let [mut a, mut b, mut c, d] = match leaf {
        8..=BASIC_V3 => [0; 4],
        0..=EXTENDED => leaf_x86_64(leaf, index, brand, cores),
        _ => return leaf_v3(BASIC_V3, index, brand, cores),
    };
    match leaf {
        0 => a = BASIC_V3,
        1 => c |= PCLMULQDQ | FMA | MOVBE | AES | XSAVE | AVX | F16C,
        7 if index == 0 => b |= BMI1 | AVX2 | BMI2,
        0xd => {
            let (offset, size) = (fpu::XSAVE_YMM, fpu::XSAVE_YMM_SIZE);
            match index {
                0 => (a, c) = (fpu::XCR0_BITS as u32, offset + size),
                2 => (a, b) = (size, offset),
                _ => {}
            }
        }
        0x8000_0001 => c |= LZCNT,
        _ => {}
    }
    [a, b, c, d]
}

/// Leaf 4's cache `index` of a package with room for `ids` cores, none past
/// the last.
fn cache(index: u32, ids: u32) -> [u32; 4] {
    let Some(&(kind, level, ways, sets)) = CACHES.get(index as usize) else {
        return [0; 4];
    };
    [
        kind | level << 5 | 1 << 8 | (ids - 1) << 26,
        (LINE - 1) | (ways - 1) << 22,
        sets - 1,
        0,
    ]
}

/// CPUID: the leaf EAX and ECX name into EAX, EBX, ECX and EDX, on a machine
/// of `cpus` vCPUs.
pub(crate) fn cpuid(state: &mut State, brand: &[u8], model: Model, cpus: u32) {
    let (leaf, index) = (state.regs[0] as u32, state.regs[1] as u32);
    let v3 = state.extended.v3;
    let mut values = model.leaf(leaf, index, brand, cpus, v3);
    match leaf {
        1 => {
            values[1] |= state.apic.id << 24;
            if state.apic.base & apic::ENABLE == 0 {
                values[3] &= !APIC;
            }
            if state.cr4 & CR4_OSXSAVE != 0 {
                values[2] |= OSXSAVE;
            }
        }
        0xd if v3 && index == 0 => values[1] = fpu::xsave_size(state.extended.xcr0),
        _ => {}
    }
    for (register, value) in [0, 3, 1, 2].into_iter().zip(values) {
        state.regs[register] = value.into();
    }
}
