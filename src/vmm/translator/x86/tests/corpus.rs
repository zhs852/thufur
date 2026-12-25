//! The differential corpus. A seeded generator keeps the random encodings
//! whose result does not depend on the machine: integer, flag, x87, MMX and
//! SSE instructions on random registers, flags and memory, in real,
//! virtual-8086, compatibility and 64-bit mode. Protected mode's 16- and
//! 32-bit code translates as real mode's and compatibility mode's does.
//! Programs of [`Level::V3`] add the instructions of x86-64-v3, AES-NI and
//! PCLMULQDQ in the last two.
//! Each image enters its mode from real mode, runs its sequences and writes
//! the registers, flags, memory and FXSAVE image after each to the debug
//! port. Their digests, without what the manuals leave undefined, are the
//! expected results in `corpus.txt`, `V3`'s from Bochs.
#[path = "../../../protocol/tests/support/random.rs"]
mod random;
use iced_x86::{
    CpuidFeature, Decoder, DecoderOptions, EncodingKind, FlowControl, Instruction,
    InstructionInfoFactory, Mnemonic, OpAccess, OpKind, Register, RflagsBits,
};
use random::XorShift;
use thufur_translator::{Devices, Ram, Translator};
use thufur_x86::{HALT, PORTS, SHUTDOWN_STOP, X86};

const IMAGE: u64 = 0x10000;
const GDTR: u64 = 0xf0;
const GDT: u64 = 0x100;
const VIRTUAL_ENTRY: u64 = 0x800;
const TSS: u64 = 0x1000;
const PML4: u64 = 0x4000;
const PDPT: u64 = 0x5000;
const BODY: u64 = 0x6000;
const DATA: u64 = 0x80000;
/// Offsets in the data segment: random memory, what the pointer registers
/// hold, the results and the stack.
const RANDOM: u64 = 0x60;
const POINTERS: [(u8, u64); 3] = [(3, 0x00), (6, 0x20), (7, 0x30)];
const REGISTERS: u64 = 0xc0;
const FLAGS: u64 = 0x140;
const FX: u64 = 0x160;
const END: u64 = 0x360;
/// The upper halves of YMM0 to YMM7, which programs of [`Level::V3`] write
/// after the others' results.
const UPPER: u64 = 0x80;
const STACK: u64 = 0x500;
const TESTS: usize = 64;
/// The programs' seeds: the first eight, two whose blocks hold many values
/// at once in 16- and 32-bit modes, with views of them narrowed, and the
/// two of [`DOUBLE`].
const SEEDS: [u64; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 23, 30, 40, 63];
const V3_SEEDS: std::ops::RangeInclusive<u64> = 1..=16;
/// Seeds whose tests run the x87 at double precision, rounding to nearest
/// with every exception masked, where its arithmetic is lowered: rounding a
/// tie the wrong way changes their results.
const DOUBLE: [u64; 2] = [40, 63];
/// The x87 registers each test loads.
const LOADED: i32 = 6;
const CONSOLE: u16 = 0xe9;
const EXIT: u8 = 0xf4;
/// The arithmetic flags and DF in RFLAGS's layout.
const COMPARED: u64 = 0xcd5 | 1 << 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Real,
    Virtual,
    Compatibility,
    Long,
}

const MODES: [Mode; 4] = [Mode::Real, Mode::Virtual, Mode::Compatibility, Mode::Long];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Level {
    V2,
    V3,
}

impl Level {
    fn output(self) -> u64 {
        match self {
            Self::V2 => END,
            Self::V3 => END + UPPER,
        }
    }
}

impl Mode {
    fn bits(self) -> u32 {
        match self {
            Self::Real | Self::Virtual => 16,
            Self::Compatibility => 32,
            Self::Long => 64,
        }
    }

    /// An offset in the data segment as the mode's code names it.
    fn at(self, offset: u64) -> u64 {
        match self.bits() {
            16 => offset,
            _ => DATA + offset,
        }
    }

    fn general_registers(self) -> u8 {
        if self == Self::Long { 16 } else { 8 }
    }
}

impl XorShift {
    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    /// A byte whose bits do not follow from the last one's, as the low bits'
    /// do, so that every opcode comes up.
    fn mixed(&mut self) -> u8 {
        (self.next().wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
    }

    /// Makes random `bytes` more likely an instruction of [`Level::V3`].
    fn extend(&mut self, bytes: &mut [u8; 15], bits: u32) {
        let odds = self.mixed();
        // No first source, as conversions and moves need.
        let sources = if odds & 0x80 != 0 { 0x78 } else { 0 };
        let operands = match odds % 8 {
            0..=2 => {
                bytes[0] = 0xc5;
                bytes[1] |= sources;
                3
            }
            3..=6 => {
                bytes[0] = 0xc4;
                bytes[1] = bytes[1] & 0xe0 | (1 + self.mixed() % 3);
                bytes[2] |= sources;
                if bits != 64 {
                    // Registers 8 to 15, which only 64-bit mode names.
                    bytes[1] |= 0xe0;
                    bytes[2] |= 0x40;
                }
                4
            }
            _ => {
                let prefix = [0x66, 0xf3, 0xf2][usize::from(self.mixed() % 3)];
                bytes[..2].copy_from_slice(&[prefix, 0x0f]);
                match self.mixed() % 4 {
                    0 => bytes[2] = 0x38,
                    1 => bytes[2] = 0x3a,
                    _ => return,
                }
                4
            }
        };
        if odds & 0x60 == 0 {
            // At one of the pointers.
            let pointer = [3, 6, 7][usize::from(self.mixed() % 3)];
            bytes[operands] = bytes[operands] & 0x38 | pointer;
        }
    }

    /// A value with the edges flags turn on as likely as the middle.
    fn value(&mut self) -> u64 {
        match self.below(6) {
            0 => 0,
            1 => u64::MAX,
            2 => 1 << self.below(64),
            3 => self.below(0x100),
            _ => self.next(),
        }
    }
}

/// The filter the generator applies to a random encoding.
struct Filter {
    mode: Mode,
    level: Level,
    info: InstructionInfoFactory,
    /// The flags the sequence so far left undefined.
    undefined: u32,
    /// Whether a string instruction moved the pointers it uses.
    moved: bool,
    /// How many x87 registers hold values, and whether MMX took them over:
    /// stack faults and exponents of MMX writes are left out.
    depth: i32,
    mmx: bool,
}

fn denied(mnemonic: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        mnemonic,
        M::Div
            | M::Idiv
            | M::Bound
            | M::Into
            | M::Rdtsc
            | M::Rdtscp
            | M::Rdpmc
            | M::Cpuid
            | M::Popf
            | M::Popfd
            | M::Popfq
            | M::Cli
            | M::Sti
            | M::Enter
            | M::Leave
            | M::Fxsave
            | M::Fxsave64
            | M::Fxrstor
            | M::Fxrstor64
            | M::Fnsave
            | M::Fsave
            | M::Fnstenv
            | M::Fstenv
            | M::Fldenv
            | M::Frstor
            | M::Fldcw
            | M::Ldmxcsr
            | M::Fsin
            | M::Fcos
            | M::Fsincos
            | M::Fptan
            | M::Fpatan
            | M::F2xm1
            | M::Fyl2x
            | M::Fyl2xp1
            | M::Reservednop
            | M::Rcpps
            | M::Rcpss
            | M::Rsqrtps
            | M::Rsqrtss
            | M::Ffree
            | M::Ffreep
            | M::Fincstp
            | M::Fdecstp
            | M::Fneni
            | M::Feni
            | M::Fndisi
            | M::Fdisi
            | M::Fnsetpm
            | M::Fsetpm
            | M::Frstpm
            | M::Vrcpps
            | M::Vrcpss
            | M::Vrsqrtps
            | M::Vrsqrtss
            | M::Vldmxcsr
            | M::Vmaskmovdqu
            | M::Sysenter
            | M::Sysexit
            | M::Syscall
            | M::Sysret
            | M::Lds
            | M::Les
            | M::Lfs
            | M::Lgs
            | M::Lss
            | M::Lar
            | M::Lsl
            | M::Verr
            | M::Verw
            | M::Arpl
            | M::Sldt
            | M::Str
            | M::Smsw
            | M::Sgdt
            | M::Sidt
            | M::Prefetchw
            | M::Maskmovq
            | M::Maskmovdqu
            | M::Swapgs
            | M::Xlatb
    )
}

fn feature_allowed(feature: CpuidFeature, level: Level) -> bool {
    use CpuidFeature as F;
    let added = matches!(
        feature,
        F::AES
            | F::PCLMULQDQ
            | F::AVX
            | F::AVX2
            | F::FMA
            | F::F16C
            | F::BMI1
            | F::BMI2
            | F::LZCNT
            | F::MOVBE
    );
    (added && level == Level::V3)
        || matches!(
            feature,
            F::INTEL8086
                | F::INTEL8086_ONLY
                | F::INTEL186
                | F::INTEL286
                | F::INTEL386
                | F::INTEL486
                | F::X64
                | F::CMOV
                | F::CX8
                | F::CMPXCHG16B
                | F::FPU
                | F::FPU287
                | F::FPU387
                | F::MMX
                | F::SSE
                | F::SSE2
                | F::SSE3
                | F::SSSE3
                | F::SSE4_1
                | F::SSE4_2
                | F::POPCNT
                | F::FXSR
                | F::CLFSH
                | F::MULTIBYTENOP
        )
}

fn is_string(instruction: &Instruction) -> bool {
    (0..instruction.op_count()).any(|operand| {
        matches!(
            instruction.op_kind(operand),
            OpKind::MemorySegSI
                | OpKind::MemorySegESI
                | OpKind::MemorySegRSI
                | OpKind::MemoryESDI
                | OpKind::MemoryESEDI
                | OpKind::MemoryESRDI
        )
    })
}

impl Filter {
    /// Whether the instruction keeps the x87 stack free of faults, updating
    /// the stack's depth if so.
    fn stack_fits(&mut self, instruction: &Instruction) -> bool {
        let registers = (0..instruction.op_count())
            .filter(|&operand| instruction.op_kind(operand) == OpKind::Register)
            .map(|operand| instruction.op_register(operand));
        let mut named = 0;
        let mut mmx = instruction.mnemonic() == Mnemonic::Emms;
        for register in registers {
            if register.is_st() {
                named = named.max(register as i32 - Register::ST0 as i32 + 1);
            }
            mmx |= register.is_mm();
        }
        let x87 = instruction
            .cpuid_features()
            .iter()
            .any(|feature| matches!(feature, CpuidFeature::FPU | CpuidFeature::FPU387));
        if mmx {
            if self.depth != LOADED {
                return false;
            }
            self.mmx = true;
            return true;
        }
        if !x87 {
            return true;
        }
        if self.mmx {
            return false;
        }
        if matches!(instruction.mnemonic(), Mnemonic::Fninit | Mnemonic::Finit) {
            self.depth = 0;
            return true;
        }
        let change = instruction.fpu_stack_increment_info().increment();
        let depth = self.depth - change;
        if self.depth < 2 || named > self.depth || !(0..=8).contains(&depth) {
            return false;
        }
        self.depth = depth;
        true
    }

    fn memory_allowed(&self, instruction: &Instruction) -> bool {
        let base = instruction.memory_base();
        let pointer = matches!(
            base.full_register(),
            Register::RBX | Register::RSI | Register::RDI
        );
        let displacement = instruction.memory_displacement64();
        let size = instruction.memory_size().size() as u64;
        let bytes = base.size() as u32;
        let width_fits = match self.mode.bits() {
            16 => bytes >= 2,
            _ => bytes >= 4,
        };
        let register_offset = matches!(
            instruction.mnemonic(),
            Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc
        ) && instruction.op1_kind() == OpKind::Register;
        let aligned = match instruction.encoding() {
            EncodingKind::Legacy => size == 16,
            _ => matches!(
                instruction.mnemonic(),
                Mnemonic::Vmovaps
                    | Mnemonic::Vmovapd
                    | Mnemonic::Vmovdqa
                    | Mnemonic::Vmovntps
                    | Mnemonic::Vmovntpd
                    | Mnemonic::Vmovntdq
                    | Mnemonic::Vmovntdqa
            ),
        };
        let base_aligned = match base.full_register() {
            Register::RBX => true,
            Register::RDI => !self.moved && size == 16,
            _ => !self.moved,
        };
        pointer
            && width_fits
            && !register_offset
            && instruction.memory_index() == Register::None
            && !instruction.is_ip_rel_memory_operand()
            && displacement < 0x40
            && (!aligned || (displacement.is_multiple_of(size) && base_aligned))
            && instruction.memory_segment() != Register::CS
    }

    /// Whether the instruction may join the sequence, updating the
    /// undefined flags if so.
    fn accepts(&mut self, instruction: &Instruction) -> bool {
        let mnemonic = instruction.mnemonic();
        if instruction.is_invalid()
            || !(instruction.encoding() == EncodingKind::Legacy
                || (self.level == Level::V3 && instruction.encoding() == EncodingKind::VEX))
            || instruction.flow_control() != FlowControl::Next
            || instruction.is_privileged()
            || denied(mnemonic)
            || !instruction
                .cpuid_features()
                .iter()
                .all(|&feature| feature_allowed(feature, self.level))
            // Below V3 they run as BSF and BSR.
            || (self.level == Level::V2 && matches!(mnemonic, Mnemonic::Tzcnt | Mnemonic::Lzcnt))
        {
            return false;
        }
        if mnemonic == Mnemonic::Aam && instruction.immediate8() == 0 {
            return false;
        }
        if matches!(mnemonic, Mnemonic::Aam | Mnemonic::Aad) && instruction.immediate8() >= 0x80 {
            // Left out: a base of 0x80 and above.
            return false;
        }
        if mnemonic == Mnemonic::Bswap && instruction.op0_register().size() == 2 {
            return false;
        }
        let string = is_string(instruction);
        if string && (instruction.has_rep_prefix() || instruction.has_repne_prefix()) {
            return false;
        }
        if matches!(
            mnemonic,
            Mnemonic::Insb
                | Mnemonic::Insw
                | Mnemonic::Insd
                | Mnemonic::Outsb
                | Mnemonic::Outsw
                | Mnemonic::Outsd
        ) {
            return false;
        }
        let lockable = instruction.op0_kind() == OpKind::Memory
            && matches!(
                mnemonic,
                Mnemonic::Add
                    | Mnemonic::Adc
                    | Mnemonic::And
                    | Mnemonic::Btc
                    | Mnemonic::Btr
                    | Mnemonic::Bts
                    | Mnemonic::Cmpxchg
                    | Mnemonic::Cmpxchg8b
                    | Mnemonic::Cmpxchg16b
                    | Mnemonic::Dec
                    | Mnemonic::Inc
                    | Mnemonic::Neg
                    | Mnemonic::Not
                    | Mnemonic::Or
                    | Mnemonic::Sbb
                    | Mnemonic::Sub
                    | Mnemonic::Xadd
                    | Mnemonic::Xchg
                    | Mnemonic::Xor
            );
        if instruction.has_lock_prefix() && !lockable {
            return false;
        }
        // A 16-bit SHLD or SHRD by more than the width is undefined.
        let narrow = match instruction.op0_kind() {
            OpKind::Register => instruction.op0_register().size() == 2,
            _ => instruction.memory_size().size() == 2,
        };
        if matches!(mnemonic, Mnemonic::Shld | Mnemonic::Shrd) && narrow {
            return false;
        }
        // Left out: from memory, these make no MMX transition.
        if matches!(mnemonic, Mnemonic::Cvtpi2ps | Mnemonic::Cvtpi2pd)
            && instruction.op1_kind() == OpKind::Memory
        {
            return false;
        }
        let memory = (0..instruction.op_count())
            .any(|operand| instruction.op_kind(operand) == OpKind::Memory);
        if memory
            && !matches!(mnemonic, Mnemonic::Lea | Mnemonic::Nop)
            && !self.memory_allowed(instruction)
        {
            return false;
        }
        for operand in 0..instruction.op_count() {
            if instruction.op_kind(operand) == OpKind::Register {
                let register = instruction.op_register(operand);
                if register.is_segment_register() || register.is_cr() || register.is_dr() {
                    return false;
                }
            }
        }
        let stack = instruction.is_stack_instruction()
            && (instruction.op0_kind() != OpKind::Register
                || instruction.op0_register().full_register() != Register::RSP);
        let info = self.info.info(instruction);
        let writes = info.used_registers().iter().any(|used| {
            let register = used.register().full_register();
            let written = matches!(
                used.access(),
                OpAccess::Write
                    | OpAccess::ReadWrite
                    | OpAccess::CondWrite
                    | OpAccess::ReadCondWrite
            );
            written
                && match register {
                    Register::RBX => true,
                    Register::RSI | Register::RDI => !string,
                    Register::RSP => !stack,
                    _ => false,
                }
        });
        if writes {
            return false;
        }
        if matches!(mnemonic, Mnemonic::Pushad | Mnemonic::Pusha) {
            return false;
        }
        let reads_flags = matches!(
            mnemonic,
            Mnemonic::Pushf | Mnemonic::Pushfd | Mnemonic::Pushfq | Mnemonic::Lahf
        );
        if instruction.rflags_read() & self.undefined != 0 || (reads_flags && self.undefined != 0) {
            return false;
        }
        if !self.stack_fits(instruction) {
            return false;
        }
        self.moved |= string;
        let written = instruction.rflags_modified() & !instruction.rflags_undefined();
        self.undefined = self.undefined & !written | instruction.rflags_undefined();
        true
    }
}

/// RFLAGS's bits of iced's flags.
fn flag_mask(flags: u32) -> u64 {
    [
        (RflagsBits::CF, 1 << 0),
        (RflagsBits::PF, 1 << 2),
        (RflagsBits::AF, 1 << 4),
        (RflagsBits::ZF, 1 << 6),
        (RflagsBits::SF, 1 << 7),
        (RflagsBits::OF, 1 << 11),
        (RflagsBits::DF, 1 << 10),
    ]
    .into_iter()
    .filter(|&(bit, _)| flags & bit != 0)
    .fold(0, |mask, (_, bit)| mask | bit)
}

/// A generated sequence: its code and the flags it leaves undefined.
struct Sequence {
    code: Vec<u8>,
    undefined: u64,
    mmx: bool,
    /// Whether the x87's C0, C2 and C3 are left out after it: undefined, or
    /// FPREM's quotient bits.
    conditions: bool,
}

fn sequence(rng: &mut XorShift, mode: Mode, level: Level) -> Sequence {
    let mut filter = Filter {
        mode,
        level,
        info: InstructionInfoFactory::new(),
        undefined: 0,
        moved: false,
        depth: LOADED,
        mmx: false,
    };
    let bits = mode.bits();
    let mut code = Vec::new();
    let mut instructions = Vec::new();
    let length = 2 + rng.below(8);
    while (instructions.len() as u64) < length {
        let mut bytes = [0u8; 15];
        for byte in &mut bytes {
            *byte = match level {
                Level::V2 => rng.next() as u8,
                Level::V3 => rng.mixed(),
            };
        }
        // Prefixes, and maps the plain bytes reach too seldom.
        match rng.below(8) {
            _ if level == Level::V3 => rng.extend(&mut bytes, bits),
            0 => bytes[0] = 0x0f,
            1 => bytes[0] = 0x66,
            2 => bytes[..2].copy_from_slice(&[0x66, 0x0f]),
            3 => bytes[..2].copy_from_slice(&[0xf3, 0x0f]),
            4 => bytes[0] = 0xd8 + rng.below(8) as u8,
            _ => {}
        }
        let mut decoder = Decoder::with_ip(bits, &bytes, 0, DecoderOptions::NONE);
        let instruction = decoder.decode();
        let left_out = match instruction.mnemonic() {
            // Behind prefixes.
            Mnemonic::Cmpxchg8b => bytes[0] != 0x0f,
            // W, which 32-bit code ignores, is invalid in Bochs.
            Mnemonic::Vcvtsi2ss
            | Mnemonic::Vcvtsi2sd
            | Mnemonic::Vcvtss2si
            | Mnemonic::Vcvtsd2si
            | Mnemonic::Vcvttss2si
            | Mnemonic::Vcvttsd2si
            | Mnemonic::Vmovd
            | Mnemonic::Vpinsrd
            | Mnemonic::Vpextrd => bits != 64 && bytes[0] == 0xc4 && bytes[2] >> 7 != 0,
            // Which of several NaN products a lane becomes.
            Mnemonic::Dpps | Mnemonic::Dppd | Mnemonic::Vdpps | Mnemonic::Vdppd => {
                level == Level::V3
            }
            _ => false,
        };
        if !left_out && filter.accepts(&instruction) {
            code.extend_from_slice(&bytes[..instruction.len()]);
            instructions.push(instruction);
        }
    }
    Sequence {
        code,
        undefined: flag_mask(filter.undefined),
        mmx: filter.mmx,
        conditions: instructions.iter().any(|instruction| {
            matches!(
                instruction.mnemonic(),
                Mnemonic::Fsqrt | Mnemonic::Fprem | Mnemonic::Fprem1
            )
        }),
    }
}

/// Writes machine code at the mode's width.
struct Emitter {
    code: Vec<u8>,
    bits: u32,
    /// Whether the tests run the x87 at double precision.
    double: bool,
}

impl Emitter {
    fn bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// The prefix of a 32-bit operand.
    fn wide(&mut self) {
        if self.bits == 16 {
            self.code.push(0x66);
        }
    }

    /// A ModRM byte of an absolute address, and the address.
    fn absolute(&mut self, register: u8, address: u64) {
        match self.bits {
            16 => {
                self.code.push(register << 3 | 6);
                self.bytes(&(address as u16).to_le_bytes());
            }
            32 => {
                self.code.push(register << 3 | 5);
                self.bytes(&(address as u32).to_le_bytes());
            }
            _ => {
                self.bytes(&[register << 3 | 4, 0x25]);
                self.bytes(&(address as u32).to_le_bytes());
            }
        }
    }

    fn move_immediate(&mut self, register: u8, value: u64) {
        if self.bits == 64 {
            self.code.push(0x48 | register >> 3);
            self.code.push(0xb8 | register & 7);
            self.bytes(&value.to_le_bytes());
        } else {
            self.wide();
            self.code.push(0xb8 | register);
            self.bytes(&(value as u32).to_le_bytes());
        }
    }

    fn store_immediate(&mut self, address: u64, value: u32) {
        self.wide();
        self.code.push(0xc7);
        self.absolute(0, address);
        self.bytes(&value.to_le_bytes());
    }

    fn store_register(&mut self, register: u8, address: u64) {
        if self.bits == 64 {
            self.code.push(0x48 | (register >> 3) << 2);
        } else {
            self.wide();
        }
        self.code.push(0x89);
        self.absolute(register & 7, address);
    }

    fn set_flags(&mut self, flags: u32) {
        self.wide();
        self.code.push(0x68);
        self.bytes(&flags.to_le_bytes());
        self.wide();
        self.code.push(0x9d);
    }

    fn store_flags(&mut self, address: u64) {
        self.wide();
        self.code.push(0x9c);
        self.wide();
        self.code.push(0x8f);
        self.absolute(0, address);
    }

    fn dump(&mut self, mode: Mode, level: Level) {
        self.store_flags(mode.at(FLAGS));
        for register in 0..mode.general_registers() {
            let slot = REGISTERS + 8 * u64::from(register);
            self.store_register(register, mode.at(slot));
        }
        self.bytes(&[0x0f, 0xae]);
        self.absolute(0, mode.at(FX));
        if level == Level::V3 {
            // VEXTRACTF128 of each upper half.
            for register in 0..8 {
                self.bytes(&[0xc4, 0xe3, 0x7d, 0x19]);
                self.absolute(register, mode.at(END + 16 * u64::from(register)));
                self.code.push(1);
            }
        }
        // CLD, so that the output and what follows run forward.
        self.code.push(0xfc);
        self.move_immediate(6, mode.at(0));
        self.move_immediate(1, level.output());
        self.move_immediate(2, CONSOLE.into());
        self.bytes(&[0xf3, 0x6e]);
        // Clears the stack, which holds the undefined flags pushed above.
        self.move_immediate(7, mode.at(STACK - 0x40));
        self.move_immediate(1, 0x40);
        self.move_immediate(0, 0);
        self.wide();
        self.bytes(&[0xf3, 0xab]);
    }

    fn test(&mut self, mode: Mode, level: Level, rng: &mut XorShift, sequence: &Sequence) {
        for offset in (0..RANDOM).step_by(4) {
            self.store_immediate(mode.at(offset), rng.value() as u32);
        }
        self.bytes(&[0xdb, 0xe3]);
        if self.double {
            // FLDCW of 0x27f from the random memory's last word.
            self.store_immediate(mode.at(RANDOM - 4), 0x27f);
            self.code.push(0xd9);
            self.absolute(5, mode.at(RANDOM - 4));
        }
        // FLD QWORD from the random memory; XMM0 to XMM3 from it,
        // or YMM0 to YMM3.
        for offset in 0..LOADED as u64 {
            self.code.push(0xdd);
            self.absolute(0, mode.at(8 * offset));
        }
        for register in 0..4 {
            match level {
                Level::V2 => self.bytes(&[0x0f, 0x10]),
                Level::V3 => self.bytes(&[0xc5, 0xfc, 0x10]),
            }
            self.absolute(register, mode.at(16 * u64::from(register)));
        }
        for register in 0..mode.general_registers() {
            if !matches!(register, 3 | 4 | 6 | 7) {
                self.move_immediate(register, rng.value());
            }
        }
        for (register, offset) in POINTERS {
            self.move_immediate(register, mode.at(offset));
        }
        self.move_immediate(4, mode.at(STACK));
        self.set_flags((rng.next() as u32 & 0x8d5) | 2);
        self.bytes(&sequence.code);
        self.dump(mode, level);
    }
}

/// The far JMP of real-mode code to `selector`:`offset`, with a 32-bit
/// offset.
fn far_jump(code: &mut Vec<u8>, selector: u16, offset: u32) {
    code.extend_from_slice(&[0x66, 0xea]);
    code.extend_from_slice(&offset.to_le_bytes());
    code.extend_from_slice(&selector.to_le_bytes());
}

/// Real-mode code at the image's start that enters the mode's body.
fn entry(mode: Mode, level: Level) -> Vec<u8> {
    let mut code = vec![
        0xfa, // CLI
        0x8c, 0xc8, // MOV AX, CS
        0x8e, 0xd8, // MOV DS, AX
    ];
    // LGDT [GDTR]
    code.extend_from_slice(&[0x0f, 0x01, 0x16, GDTR as u8, 0]);
    // CR0: EM clear, MP set. CR4: OSFXSR, OSXMMEXCPT and PAE.
    code.extend_from_slice(&[0x0f, 0x20, 0xc0]); // MOV EAX, CR0
    code.extend_from_slice(&[0x66, 0x83, 0xe0, 0xfb]); // AND EAX, ~4
    code.extend_from_slice(&[0x66, 0x83, 0xc8, 0x02]); // OR EAX, 2
    code.extend_from_slice(&[0x0f, 0x22, 0xc0]); // MOV CR0, EAX
    let extended = u8::from(level == Level::V3) << 2; // OSXSAVE
    code.extend_from_slice(&[0x66, 0xb8, 0x20, 0x06, extended, 0]); // MOV EAX, 0x620
    code.extend_from_slice(&[0x0f, 0x22, 0xe0]); // MOV CR4, EAX
    if level == Level::V3 {
        code.extend_from_slice(&[0x66, 0x31, 0xc9]); // XOR ECX, ECX
        code.extend_from_slice(&[0x66, 0x31, 0xd2]); // XOR EDX, EDX
        code.extend_from_slice(&[0x66, 0xb8, 7, 0, 0, 0]); // MOV EAX, 7
        code.extend_from_slice(&[0x0f, 0x01, 0xd1]); // XSETBV
    }
    let set_protection = [
        0x0f, 0x20, 0xc0, // MOV EAX, CR0
        0x66, 0x83, 0xc8, 0x01, // OR EAX, 1
        0x0f, 0x22, 0xc0, // MOV CR0, EAX
    ];
    match mode {
        Mode::Real => {
            code.extend_from_slice(&[0xb8, 0, 0x80]); // MOV AX, 0x8000
            for segment in [0xc0u8, 0xd0, 0xd8, 0xe0, 0xe8] {
                code.extend_from_slice(&[0x8e, segment]);
            }
            code.push(0xe9); // JMP BODY
            let next = code.len() as u16 + 2;
            code.extend_from_slice(&(BODY as u16).wrapping_sub(next).to_le_bytes());
        }
        Mode::Virtual => {
            code.extend_from_slice(&set_protection);
            far_jump(&mut code, 0x08, (IMAGE + VIRTUAL_ENTRY) as u32);
        }
        Mode::Compatibility | Mode::Long => {
            // MOV EAX, PML4; MOV CR3, EAX
            code.extend_from_slice(&[0x66, 0xb8]);
            code.extend_from_slice(&((IMAGE + PML4) as u32).to_le_bytes());
            code.extend_from_slice(&[0x0f, 0x22, 0xd8]);
            // MOV ECX, EFER; RDMSR; OR AX, LME; WRMSR
            code.extend_from_slice(&[0x66, 0xb9, 0x80, 0, 0, 0xc0]);
            code.extend_from_slice(&[0x0f, 0x32, 0x0d, 0, 1, 0x0f, 0x30]);
            // MOV EAX, CR0; OR EAX, PG | PE; MOV CR0, EAX
            code.extend_from_slice(&[0x0f, 0x20, 0xc0]);
            code.extend_from_slice(&[0x66, 0x0d, 1, 0, 0, 0x80]);
            code.extend_from_slice(&[0x0f, 0x22, 0xc0]);
            match mode {
                Mode::Long => far_jump(&mut code, 0x20, (IMAGE + BODY) as u32),
                _ => far_jump(&mut code, 0x08, (IMAGE + BODY) as u32),
            }
        }
    }
    code
}

/// 32-bit code that enters virtual-8086 mode at the body.
fn virtual_entry() -> Vec<u8> {
    let mut code = vec![
        0x66, 0xb8, 0x10, 0, // MOV AX, 0x10
        0x8e, 0xd8, // MOV DS, AX
        0x8e, 0xc0, // MOV ES, AX
        0x8e, 0xd0, // MOV SS, AX
        0xbc, // MOV ESP, ...
    ];
    code.extend_from_slice(&((DATA + 0x7f0) as u32).to_le_bytes());
    code.extend_from_slice(&[0x66, 0xb8, 0x30, 0, 0x0f, 0x00, 0xd8]); // LTR 0x30
    for value in [
        0x8000,
        0x8000,
        0x8000,
        0x8000,
        0x8000,
        STACK as u32,
        1 << 17 | 3 << 12 | 2,
        (IMAGE >> 4) as u32,
        BODY as u32,
    ] {
        code.push(0x68); // PUSH imm32
        code.extend_from_slice(&u32::to_le_bytes(value));
    }
    code.push(0xcf); // IRETD
    code
}

/// The start of a body: the data segments.
fn body_start(mode: Mode, emitter: &mut Emitter) {
    let selector = match mode {
        Mode::Real | Mode::Virtual => return,
        _ => 0x10u16,
    };
    if mode.bits() != 16 {
        emitter.code.push(0x66);
    }
    emitter.code.push(0xb8);
    emitter.bytes(&selector.to_le_bytes());
    for segment in [0xc0u8, 0xd0, 0xd8, 0xe0, 0xe8] {
        emitter.bytes(&[0x8e, segment]);
    }
}

fn place(image: &mut Vec<u8>, at: u64, bytes: &[u8]) {
    let at = at as usize;
    if image.len() < at + bytes.len() {
        image.resize(at + bytes.len(), 0);
    }
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The image of `seed` in `mode`, with the sequences it runs.
fn program(mode: Mode, level: Level, seed: u64) -> (Vec<u8>, Vec<Sequence>) {
    let mut rng = XorShift(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut image = Vec::new();
    place(&mut image, 0, &entry(mode, level));
    let gdtr = [
        &0x3fu16.to_le_bytes()[..],
        &((IMAGE + GDT) as u32).to_le_bytes(),
    ]
    .concat();
    place(&mut image, GDTR, &gdtr);
    let descriptors: [u64; 7] = [
        0,
        0x00cf_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x0000_9b01_0000_ffff,
        0x00af_9b00_0000_ffff,
        0x0000_9308_0000_ffff,
        0x0000_8901_1000_2100,
    ];
    for (index, descriptor) in descriptors.iter().enumerate() {
        place(
            &mut image,
            GDT + 8 * index as u64,
            &descriptor.to_le_bytes(),
        );
    }
    place(&mut image, VIRTUAL_ENTRY, &virtual_entry());
    place(&mut image, TSS + 4, &((DATA + 0x7f0) as u32).to_le_bytes());
    place(&mut image, TSS + 8, &0x10u32.to_le_bytes());
    place(&mut image, TSS + 0x66, &0x68u16.to_le_bytes());
    place(&mut image, TSS + 0x68 + 0x2000, &[0xff]);
    place(&mut image, PML4, &((IMAGE + PDPT) | 3).to_le_bytes());
    place(&mut image, PDPT, &0x83u64.to_le_bytes());
    let mut emitter = Emitter {
        code: Vec::new(),
        bits: mode.bits(),
        double: level == Level::V2 && DOUBLE.contains(&seed),
    };
    body_start(mode, &mut emitter);
    let sequences: Vec<Sequence> = (0..TESTS)
        .map(|_| sequence(&mut rng, mode, level))
        .collect();
    for sequence in &sequences {
        emitter.test(mode, level, &mut rng, sequence);
    }
    // OUT EXIT, AL; HLT
    emitter.bytes(&[0xe6, EXIT, 0xf4]);
    place(&mut image, BODY, &emitter.code);
    assert!(image.len() < if mode.bits() == 16 { 0x10000 } else { 0x70000 });
    (image, sequences)
}

/// The debug port's bytes.
#[derive(Default)]
struct Console(Vec<u8>);

impl Devices for Console {
    fn read(&mut self, _: u32, _: u64, data: &mut [u8]) {
        data.fill(0xff);
    }

    fn write(&mut self, space: u32, address: u64, data: &[u8]) {
        if space == PORTS && address == CONSOLE.into() {
            self.0.extend_from_slice(data);
        }
    }
}

fn translated(image: &[u8]) -> Vec<u8> {
    let mut ram = Ram::new(2 << 20).unwrap();
    ram.as_mut_slice()[IMAGE as usize..][..image.len()].copy_from_slice(image);
    let translator = Translator::new(X86::default(), 32 << 20).unwrap();
    // SAFETY: `ram` is declared first, so it outlives the translator.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    let mut vcpu = translator.vcpu();
    vcpu.state.start_at(IMAGE);
    let mut console = Console::default();
    // A run that hangs stops here.
    let signals = std::sync::Arc::clone(vcpu.signals());
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(30));
        signals.stop();
    });
    let reason = translator.run(&mut vcpu, &mut console).unwrap();
    assert!(
        matches!(reason, HALT | SHUTDOWN_STOP),
        "stopped with {reason} at {:#x} after {} bytes",
        vcpu.state.rip,
        console.0.len()
    );
    console.0
}

fn masked(output: &[u8], sequence: &Sequence) -> Vec<u8> {
    let undefined = sequence.undefined;
    let mut output = output.to_vec();
    let flags_at = FLAGS as usize;
    let flags = u64::from_le_bytes(output[flags_at..flags_at + 8].try_into().unwrap());
    let flags = flags & COMPARED & !undefined;
    output[flags_at..flags_at + 8].copy_from_slice(&flags.to_le_bytes());
    let fx = FX as usize;
    // C1; FOP, FIP and FDP, then the reserved word after MXCSR's mask.
    output[fx + 3] &= !2;
    if sequence.conditions {
        output[fx + 3] &= !0x45;
    }
    // The denormal flag.
    output[fx + 24] &= !2;
    output[fx + 6..fx + 24].fill(0);
    output[fx + 28..fx + 32].fill(0);
    let tags = output[fx + 4];
    output[fx + 5] = 0;
    let top = usize::from(output[fx + 3] >> 3 & 7);
    for index in 0..8 {
        let at = fx + 32 + 16 * index;
        output[at + 10..at + 16].fill(0);
        if sequence.mmx {
            output[at + 8..at + 10].fill(0);
        }
        if tags >> ((top + index) & 7) & 1 == 0 {
            output[at..at + 10].fill(0);
        }
    }
    output[fx + 288..END as usize].fill(0);
    output
}

fn digest(bytes: &[u8], state: u64) -> u64 {
    bytes.iter().fold(state, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn image_digest(output: &[u8], level: Level, sequences: &[Sequence]) -> u64 {
    let size = level.output() as usize;
    sequences
        .iter()
        .zip(output.chunks(size))
        .fold(0xcbf2_9ce4_8422_2325, |hash, (sequence, bytes)| {
            digest(&masked(bytes, sequence), hash)
        })
}

#[test]
fn every_mode_matches_the_corpus() {
    let expected = include_str!("corpus.txt");
    let mut failures = Vec::new();
    let v2 = MODES.map(|mode| (mode, Level::V2, SEEDS.to_vec()));
    let v3 = [Mode::Compatibility, Mode::Long].map(|mode| (mode, Level::V3, V3_SEEDS.collect()));
    for (mode, level, seeds) in v2.into_iter().chain(v3) {
        for seed in seeds {
            let (image, sequences) = program(mode, level, seed);
            let output = translated(&image);
            let name = match level {
                Level::V2 => format!("{mode:?} {seed}"),
                Level::V3 => format!("{mode:?} v3 {seed}"),
            };
            let digest = image_digest(&output, level, &sequences);
            let line = format!("{name} {digest:016x}");
            if !expected.lines().any(|known| known == line) {
                failures.push(format!("{line} is not in the corpus"));
            }
        }
    }
    let shown = failures.len().min(40);
    assert!(
        failures.is_empty(),
        "{} failed:\n{}",
        failures.len(),
        failures[..shown].join("\n")
    );
}
