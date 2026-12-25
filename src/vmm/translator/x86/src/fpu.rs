//! The x87 and SSE state: XMM0 to XMM15 and MXCSR, and the x87 registers
//! with their control, status and tag words. MXCSR's rounding control and
//! flush to zero are the environment generated code runs in, and the
//! exceptions it raises collect in MXCSR's flags. FXSAVE, FXRSTOR, XSAVE and
//! XRSTOR are system operations, so they see the flags so far. LDMXCSR and
//! STMXCSR, which 64-bit Windows runs at every system call, leave the block
//! only to collect flags or for a new value, which applies from the next
//! block. CR0.EM, CR0.TS, CR0.MP and CR4.OSFXSR are in the mode key and raise
//! #UD or #NM at translation; [`x87`](crate::x87) has the x87 instructions.
use crate::{
    CHANGE_MXCSR, CR0_TS, CR4_OSXSAVE, EMULATION, EXTENDED_CONTROL, FXRSTOR, FXSAVE, FXSR, Lower,
    MONITOR, State, TASK_SWITCHED, V3, XRSTOR, XSAVE, segment,
    system::{self, GENERAL_PROTECTION, INVALID_OPCODE, Raise, Raised, Walked},
};
use iced_x86::{CpuidFeature, Instruction, Mnemonic};
use serde::{Deserialize, Serialize};
use std::mem::offset_of;
use thufur_translator::{
    Access, DENORMAL, DIVIDE, Environment, INEXACT, INVALID, Memory, OVERFLOW, Rounding, UNDERFLOW,
    ir::{Binary, Condition, Exit, Type},
};

pub const DEVICE_NOT_AVAILABLE: u64 = 7;
/// MXCSR's exception flags, which nothing translated depends on.
const MXCSR_FLAGS: u64 = 0x3f;

const CR4_OSXMMEXCPT: u64 = 1 << 10;

/// MXCSR's bits that FXRSTOR and LDMXCSR accept, its denormals-are-zero
/// and flush-to-zero bits and its reset value.
pub const MXCSR_MASK: u64 = 0xffff;
pub(crate) const DENORMALS_ARE_ZERO: u64 = 1 << 6;
const FLUSH_TO_ZERO: u64 = 1 << 15;
const MXCSR: u64 = 0x1f80;
/// The x87 control word's reset value.
const FCW: u64 = 0x37f;

/// A 128-bit register as its low and high halves.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Xmm(pub [u64; 2]);

#[repr(C)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Fpu {
    /// XMM0 to XMM15, then the scratch registers where the IR keeps an
    /// operand from memory, a shift's count and intermediate results.
    pub xmm: [Xmm; REGISTERS],
    pub mxcsr: u64,
    /// The x87 control and status words, the abridged tag word FXSAVE
    /// stores, the last opcode and the last instruction's and operand's
    /// addresses.
    pub fcw: u64,
    pub fsw: u64,
    pub ftw: u64,
    pub fop: u64,
    pub fip: u64,
    pub fdp: u64,
    /// R0 to R7, 80 bits each in the low ten bytes.
    pub st: [Xmm; 8],
    /// The status and tag words an x87 store commits once it has stored.
    pub stored: [u64; 2],
    /// Whether FERR# was asserted for the pending exception, with CR0.NE
    /// clear.
    pub ferr: u64,
}

impl Default for Fpu {
    fn default() -> Self {
        Self {
            xmm: [Xmm::default(); REGISTERS],
            mxcsr: MXCSR,
            fcw: FCW,
            fsw: 0,
            ftw: 0,
            fop: 0,
            fip: 0,
            fdp: 0,
            st: [Xmm::default(); 8],
            stored: [0; 2],
            ferr: 0,
        }
    }
}

pub(crate) const fn xmm_offset(index: usize) -> u32 {
    (offset_of!(State, fpu.xmm) + size_of::<Xmm>() * index) as u32
}

const SCRATCHES: usize = 6;
pub(crate) const REGISTERS: usize = 16 + SCRATCHES;

/// The upper half of the register whose lower half is `field`.
pub(crate) const fn upper(field: u32) -> u32 {
    field - xmm_offset(0) + offset_of!(State, extended.upper) as u32
}

/// The field of scratch register `index`.
pub(crate) const fn scratch(index: usize) -> u32 {
    xmm_offset(16 + index)
}

/// The scratch register that keeps a register a trapping instruction may
/// have to leave unchanged.
pub(crate) const UNDO: u32 = scratch(SCRATCHES - 1);

/// The scratch register memory operands load into.
pub(crate) const SCRATCH: u32 = scratch(0);

/// The environment MXCSR sets: its rounding control, DAZ and FTZ, with
/// x86's alternate handling.
pub(crate) fn environment(state: &State) -> Environment {
    let rounding = match state.fpu.mxcsr >> 13 & 3 {
        0 => Rounding::Nearest,
        1 => Rounding::Down,
        2 => Rounding::Up,
        _ => Rounding::Zero,
    };
    Environment {
        rounding,
        flush_inputs: state.fpu.mxcsr & DENORMALS_ARE_ZERO != 0,
        flush_results: state.fpu.mxcsr & FLUSH_TO_ZERO != 0,
        default_nan: false,
        alternate: true,
    }
}

/// What a block in the mode that traps SIMD exceptions left to check.
pub(crate) fn check_simd(state: &mut State) -> Option<u64> {
    let raised = std::mem::take(&mut state.simd_raised);
    let guarded = std::mem::take(&mut state.simd_undo);
    let masks = state.fpu.mxcsr >> 7 & 0x3f;
    if guarded == 0 || raised & !masks == 0 {
        return None;
    }
    let register = guarded as usize - 1;
    state.fpu.xmm[register] = state.fpu.xmm[REGISTERS - 1];
    state.extended.upper[register] = state.extended.upper[REGISTERS - 1];
    state.rip = state.simd_ip;
    Some(match state.cr4 & CR4_OSXMMEXCPT {
        0 => INVALID_OPCODE,
        _ => system::SIMD_FAULT,
    })
}

pub(crate) fn traps(state: &State) -> bool {
    state.fpu.mxcsr >> 7 & 0x3f != 0x3f
}

/// Raises exceptions in MXCSR's layout.
pub(crate) fn raise(state: &mut State, flags: u64) {
    state.fpu.mxcsr |= flags;
    state.simd_raised |= flags;
}

pub(crate) fn raised(state: &mut State, exceptions: u32) {
    let flags = [
        (INVALID, 1),
        (DENORMAL, 1 << 1),
        (DIVIDE, 1 << 2),
        (OVERFLOW, 1 << 3),
        (UNDERFLOW, 1 << 4),
        (INEXACT, 1 << 5),
    ];
    for (exception, flag) in flags {
        if exceptions & exception != 0 {
            raise(state, flag);
        }
    }
}

fn general() -> Raised {
    Raised::Fault(system::fault(GENERAL_PROTECTION, 0), 0)
}

pub(crate) fn load_mxcsr(state: &mut State, value: u64) -> Raise<()> {
    if value & !MXCSR_MASK != 0 {
        return Err(general());
    }
    state.fpu.mxcsr = value;
    Ok(())
}

/// The 32 bytes FXSAVE stores before the registers, in its 64-bit format
/// or with 32-bit addresses and null selectors.
fn header(state: &State, wide: bool) -> [u64; 4] {
    let fpu = &state.fpu;
    let words = fpu.fcw | fpu.fsw << 16 | (fpu.ftw & 0xff) << 32 | (fpu.fop & 0x7ff) << 48;
    let (ip, dp) = match wide {
        true => (fpu.fip, fpu.fdp),
        false => (fpu.fip & 0xffff_ffff, fpu.fdp & 0xffff_ffff),
    };
    [words, ip, dp, fpu.mxcsr | MXCSR_MASK << 32]
}

/// The physical x87 register of stack register ST(`index`).
fn physical(state: &State, index: usize) -> usize {
    (state.fpu.fsw as usize >> 11 & 7).wrapping_add(index) & 7
}

/// How many XMM registers the state's mode reaches.
fn reachable(state: &State) -> usize {
    if segment::long(state) { 16 } else { 8 }
}

fn store_image(
    state: &State,
    memory: &Memory,
    walked: &mut Walked,
    address: u64,
    image: impl Iterator<Item = u64>,
) -> Raise<()> {
    for (index, word) in image.enumerate() {
        walked.write(state, memory, address + 8 * index as u64, word, 8)?;
    }
    Ok(())
}

/// The x87 registers in stack order, as FXSAVE stores them.
fn stack(state: &State) -> impl Iterator<Item = u64> {
    (0..8).flat_map(|index| {
        let [low, high] = state.fpu.st[physical(state, index)].0;
        [low, high & 0xffff]
    })
}

fn halves(registers: &[Xmm]) -> impl Iterator<Item = u64> {
    registers.iter().flat_map(|register| register.0)
}

fn load_registers(
    state: &State,
    memory: &Memory,
    walked: &mut Walked,
    address: u64,
    registers: &mut [Xmm],
) -> Raise<()> {
    for (index, register) in registers.iter_mut().enumerate() {
        for (half, value) in register.0.iter_mut().enumerate() {
            let at = address + 16 * index as u64 + 8 * half as u64;
            *value = walked.read(state, memory, at, 8)?;
        }
    }
    Ok(())
}

/// Raises an area's fault on either page before anything is written.
fn probe(state: &State, memory: &Memory, address: u64, bytes: u64) -> Raise<()> {
    for at in [address, address + bytes - 1] {
        system::walk(state, memory, at, Access::Write).map_err(|fault| Raised::Fault(fault, at))?;
    }
    Ok(())
}

pub(crate) fn fxsave(state: &State, memory: &Memory, address: u64, wide: bool) -> Raise<()> {
    if address & 15 != 0 {
        return Err(general());
    }
    let xmm = &state.fpu.xmm[..reachable(state)];
    probe(state, memory, address, XSAVE_XMM + 16 * xmm.len() as u64)?;
    let image = header(state, wide)
        .into_iter()
        .chain(stack(state))
        .chain(halves(xmm));
    store_image(state, memory, &mut Walked::default(), address, image)
}

/// Sets the x87 state from an area's first 24 bytes and registers.
fn load_x87(state: &mut State, [words, ip, dp]: [u64; 3], wide: bool, registers: &[Xmm; 8]) {
    let fpu = &mut state.fpu;
    (fpu.fcw, fpu.fsw, fpu.ftw, fpu.fop) = (
        words & 0xffff,
        words >> 16 & 0xffff,
        words >> 32 & 0xff,
        words >> 48 & 0x7ff,
    );
    let mask = if wide { u64::MAX } else { 0xffff_ffff };
    (fpu.fip, fpu.fdp) = (ip & mask, dp & mask);
    for (index, Xmm([low, high])) in registers.iter().enumerate() {
        let register = physical(state, index);
        state.fpu.st[register] = Xmm([*low, high & 0xffff]);
    }
}

pub(crate) fn fxrstor(state: &mut State, memory: &Memory, address: u64, wide: bool) -> Raise<()> {
    if address & 15 != 0 {
        return Err(general());
    }
    let mut walked = Walked::default();
    let mut words = [Xmm::default(); 2];
    let mut st = [Xmm::default(); 8];
    let mut xmm = state.fpu.xmm;
    let xmm = &mut xmm[..reachable(state)];
    load_registers(state, memory, &mut walked, address, &mut words)?;
    load_registers(state, memory, &mut walked, address + XSAVE_ST, &mut st)?;
    load_registers(state, memory, &mut walked, address + XSAVE_XMM, xmm)?;
    let [Xmm([control, ip]), Xmm([dp, mxcsr])] = words;
    load_mxcsr(state, mxcsr & 0xffff_ffff)?;
    load_x87(state, [control, ip, dp], wide, &st);
    state.fpu.xmm[..xmm.len()].copy_from_slice(xmm);
    Ok(())
}

pub(crate) const XCR0_X87: u64 = 1;
const XCR0_SSE: u64 = 1 << 1;
const XCR0_AVX: u64 = 1 << 2;
pub(crate) const XCR0_BITS: u64 = XCR0_X87 | XCR0_SSE | XCR0_AVX;
/// Offsets in the area, whose first 512 bytes are FXSAVE's too.
const XSAVE_ST: u64 = 32;
const XSAVE_XMM: u64 = 160;
const XSAVE_HEADER: u64 = 512;
pub(crate) const XSAVE_YMM: u32 = 576;
pub(crate) const XSAVE_YMM_SIZE: u32 = 256;

pub(crate) fn xsave_size(xcr0: u64) -> u32 {
    match xcr0 & XCR0_AVX {
        0 => XSAVE_YMM,
        _ => XSAVE_YMM + XSAVE_YMM_SIZE,
    }
}

pub(crate) fn avx(state: &State) -> bool {
    state.cr4 & CR4_OSXSAVE != 0
        && state.extended.xcr0 & (XCR0_SSE | XCR0_AVX) == XCR0_SSE | XCR0_AVX
}

/// XSETBV with `write`, else XGETBV.
pub(crate) fn extended_control(state: &mut State, write: bool) -> Raise<()> {
    if state.cr4 & CR4_OSXSAVE == 0 {
        return Err(system::invalid());
    }
    let value = state.regs[2] << 32 | state.regs[0] & 0xffff_ffff;
    let valid = value & XCR0_X87 != 0
        && value & !XCR0_BITS == 0
        && value & (XCR0_SSE | XCR0_AVX) != XCR0_AVX;
    if state.regs[1] as u32 != 0 || (write && (segment::cpl(state) != 0 || !valid)) {
        return Err(general());
    }
    if write {
        state.extended.xcr0 = value;
    } else {
        (state.regs[0], state.regs[2]) = (state.extended.xcr0, 0);
    }
    Ok(())
}

/// The components an XSAVE or XRSTOR at `address` takes.
fn requested(state: &State, address: u64) -> Raise<u64> {
    if state.cr4 & CR4_OSXSAVE == 0 {
        return Err(system::invalid());
    }
    if state.cr0 & CR0_TS != 0 {
        let fault = system::exception(DEVICE_NOT_AVAILABLE);
        return Err(Raised::Fault(fault, 0));
    }
    if address & 63 != 0 {
        return Err(general());
    }
    Ok(state.extended.xcr0 & (state.regs[2] << 32 | state.regs[0] & 0xffff_ffff))
}

pub(crate) fn xsave(state: &State, memory: &Memory, address: u64, wide: bool) -> Raise<()> {
    let requested = requested(state, address)?;
    let bytes = xsave_size(requested);
    probe(state, memory, address, bytes.into())?;
    let count = reachable(state);
    let mut walked = Walked::default();
    let mut store = |at: u64, image: &mut dyn Iterator<Item = u64>| {
        store_image(state, memory, &mut walked, address + at, image)
    };
    let [words, ip, dp, mxcsr] = header(state, wide);
    if requested & XCR0_X87 != 0 {
        store(0, &mut [words, ip, dp].into_iter())?;
        store(XSAVE_ST, &mut stack(state))?;
    }
    if requested & (XCR0_SSE | XCR0_AVX) != 0 {
        store(24, &mut std::iter::once(mxcsr))?;
    }
    if requested & XCR0_SSE != 0 {
        store(XSAVE_XMM, &mut halves(&state.fpu.xmm[..count]))?;
    }
    let upper = &state.extended.upper[..count];
    if requested & XCR0_AVX != 0 {
        store(XSAVE_YMM.into(), &mut halves(upper))?;
    }
    // The initial state of the upper halves is zero.
    let mut used = requested;
    if upper.iter().all(|register| *register == Xmm::default()) {
        used &= !XCR0_AVX;
    }
    let old = walked.read(state, memory, address + XSAVE_HEADER, 8)?;
    let present = old & !requested | used;
    walked.write(state, memory, address + XSAVE_HEADER, present, 8)
}

pub(crate) fn xrstor(state: &mut State, memory: &Memory, address: u64, wide: bool) -> Raise<()> {
    let requested = requested(state, address)?;
    let mut walked = Walked::default();
    let mut load = |at: u64, registers: &mut [Xmm]| {
        load_registers(state, memory, &mut walked, address + at, registers)
    };
    let mut words = [Xmm::default(); 2];
    let mut header = [Xmm::default(); 2];
    load(0, &mut words)?;
    load(XSAVE_HEADER, &mut header)?;
    let [Xmm([present, compacted]), Xmm([reserved, _])] = header;
    if present & !state.extended.xcr0 != 0 || compacted != 0 || reserved != 0 {
        return Err(general());
    }
    let count = reachable(state);
    let loaded = requested & present;
    let (mut st, mut xmm, mut upper) = (
        [Xmm::default(); 8],
        [Xmm::default(); 16],
        [Xmm::default(); 16],
    );
    if loaded & XCR0_X87 != 0 {
        load(XSAVE_ST, &mut st)?;
    }
    if loaded & XCR0_SSE != 0 {
        load(XSAVE_XMM, &mut xmm[..count])?;
    }
    if loaded & XCR0_AVX != 0 {
        load(XSAVE_YMM.into(), &mut upper[..count])?;
    }
    let [Xmm([control, ip]), Xmm([dp, mxcsr])] = words;
    if requested & (XCR0_SSE | XCR0_AVX) != 0 {
        load_mxcsr(state, mxcsr & 0xffff_ffff)?;
    }
    if requested & XCR0_X87 != 0 {
        let words = match loaded & XCR0_X87 {
            0 => [FCW, 0, 0],
            _ => [control, ip, dp],
        };
        load_x87(state, words, wide, &st);
    }
    if requested & XCR0_SSE != 0 {
        state.fpu.xmm[..count].copy_from_slice(&xmm[..count]);
    }
    if requested & XCR0_AVX != 0 {
        state.extended.upper[..count].copy_from_slice(&upper[..count]);
    }
    Ok(())
}

/// Whether an instruction is an x87, MMX, SSE to SSE4.2 or FXSR one, which
/// [`Lower::available`] checks.
pub(crate) fn uses(instruction: &Instruction) -> bool {
    instruction.mnemonic() == Mnemonic::Wait
        || instruction.cpuid_features().iter().any(|feature| {
            matches!(
                feature,
                CpuidFeature::FPU
                    | CpuidFeature::FPU287
                    | CpuidFeature::FPU387
                    | CpuidFeature::MMX
                    | CpuidFeature::SSE
                    | CpuidFeature::SSE2
                    | CpuidFeature::SSE3
                    | CpuidFeature::SSSE3
                    | CpuidFeature::SSE4_1
                    | CpuidFeature::SSE4_2
                    | CpuidFeature::AES
                    | CpuidFeature::PCLMULQDQ
                    | CpuidFeature::FXSR
            )
        })
}

impl Lower<'_> {
    /// Raises #UD or #NM at an x87 or SSE instruction the mode key
    /// disables, ending the block; returns whether it did not.
    pub(crate) fn available(&mut self, instruction: &Instruction) -> bool {
        let set = |bit: u64| self.mode & bit != 0;
        let (em, ts) = (set(EMULATION), set(TASK_SWITCHED));
        // FISTTP, an SSE3 instruction, is an x87 one.
        let x87 = instruction.mnemonic() == Mnemonic::Fisttp;
        let sse = !x87
            && instruction.cpuid_features().iter().any(|feature| {
                matches!(
                    feature,
                    CpuidFeature::SSE
                        | CpuidFeature::SSE2
                        | CpuidFeature::SSE3
                        | CpuidFeature::SSSE3
                        | CpuidFeature::SSE4_1
                        | CpuidFeature::SSE4_2
                        | CpuidFeature::AES
                        | CpuidFeature::PCLMULQDQ
                )
            });
        let mmx = self.is_mmx(instruction);
        let cipher = instruction
            .cpuid_features()
            .iter()
            .any(|feature| matches!(feature, CpuidFeature::AES | CpuidFeature::PCLMULQDQ));
        let vector = match instruction.mnemonic() {
            Mnemonic::Wait => (ts && set(MONITOR)).then_some(DEVICE_NOT_AVAILABLE),
            _ if mmx && em => Some(INVALID_OPCODE),
            _ if cipher && !set(V3) => Some(INVALID_OPCODE),
            _ if sse && (em || !set(FXSR)) => Some(INVALID_OPCODE),
            _ if ts || (em && !sse) => Some(DEVICE_NOT_AVAILABLE),
            _ => None,
        };
        if let Some(vector) = vector {
            let at = self.ip(instruction);
            self.finish(Exit::Raise(system::exception(vector), at));
        }
        vector.is_none()
    }

    /// Runs the instruction again after the dispatcher takes the exceptions
    /// generated code raised, if it raised any.
    fn collect_exceptions(&mut self) {
        let raised = self.block.raised();
        self.block.check(raised, system::exception(crate::RETRY));
    }

    /// XSAVE, XRSTOR, XGETBV and XSETBV, whose operation raises what CR4, CR0
    /// and the CPL ask for.
    pub(crate) fn extended_state(&mut self, instruction: &Instruction) -> Option<()> {
        (self.mode & V3 != 0).then_some(())?;
        let (operation, detail) = match instruction.mnemonic() {
            Mnemonic::Xgetbv => (EXTENDED_CONTROL, 0),
            Mnemonic::Xsetbv => (EXTENDED_CONTROL, 1),
            Mnemonic::Xsave => (XSAVE, 0),
            Mnemonic::Xsave64 => (XSAVE, 1),
            Mnemonic::Xrstor => (XRSTOR, 0),
            _ => (XRSTOR, 1),
        };
        let address = match operation {
            EXTENDED_CONTROL => None,
            _ => Some(self.address(instruction)?),
        };
        self.system(instruction, operation | detail << 16, address);
        Some(())
    }

    pub(crate) fn fpu(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        match mnemonic {
            Mnemonic::Ldmxcsr => {
                self.collect_exceptions();
                let address = self.address(instruction)?;
                let value = self.block.load(Type::I32, address);
                let value = self.block.zext(Type::I64, value);
                // 64-bit Windows loads one at every system call and its
                // return, which differ in their flags at most; any other
                // change leaves the block, and the instruction runs again.
                let field = offset_of!(State, fpu.mxcsr) as u32;
                let held = self.block.get(Type::I64, field);
                let difference = self.block.binary(Binary::Xor, value, held);
                let control = self.block.constant(Type::I64, !MXCSR_FLAGS);
                let difference = self.block.binary(Binary::And, difference, control);
                let zero = self.block.constant(Type::I64, 0);
                let changed = self.block.compare(Condition::Ne, difference, zero);
                self.block.set(offset_of!(State, operand) as u32, value);
                self.block.check(changed, system::exception(CHANGE_MXCSR));
                self.block.set(field, value);
            }
            Mnemonic::Stmxcsr => {
                self.collect_exceptions();
                let address = self.address(instruction)?;
                let field = offset_of!(State, fpu.mxcsr) as u32;
                let value = self.block.get(Type::I32, field);
                self.block.store(address, value);
            }
            Mnemonic::Fxsave | Mnemonic::Fxsave64 | Mnemonic::Fxrstor | Mnemonic::Fxrstor64 => {
                let address = self.address(instruction)?;
                let operation = match mnemonic {
                    Mnemonic::Fxsave | Mnemonic::Fxsave64 => FXSAVE,
                    _ => FXRSTOR,
                };
                let wide = matches!(mnemonic, Mnemonic::Fxsave64 | Mnemonic::Fxrstor64);
                self.system(
                    instruction,
                    operation | u64::from(wide) << 16,
                    Some(address),
                );
            }
            _ => return None,
        }
        Some(())
    }
}
