//! The VEX-encoded instructions of x86-64-v3 on XMM and YMM registers. Those
//! with a legacy form lower as it does, in [`sse`](crate::sse) and
//! [`sse4`](crate::sse4); here are the ones AVX, AVX2, FMA and F16C add. A
//! 256-bit operation is two of 128 bits, and a 128-bit one clears its
//! destination's upper half, once in a block for a register that stays so.
//! Masked moves and gathers are system operations, whose elements fault one
//! by one, and conversions of half precision are helpers on the state.
use crate::{
    AVX, ELEMENTS, LONG_MODE, Lower, PROTECTED, State, TASK_SWITCHED, V3, VIRTUAL,
    extended::{self, Control},
    fpu::{self, scratch, upper, xmm_offset},
    segment,
    sse::vector_index,
    sse4::{pick, registers, set_register},
    system::{self, Raise, Raised},
};
use iced_x86::{CpuidFeature, Instruction, Mnemonic, OpKind, Register};
use std::{collections::HashMap, sync::LazyLock};
use thufur_translator::{
    Access, Memory,
    ir::{Accumulate, Exit, Indices, Lanes, Precision, Type, Value, Vector, VectorSize},
};

/// The mnemonic each VEX one adds a V to, by its number.
static LEGACY: LazyLock<Vec<Option<Mnemonic>>> = LazyLock::new(|| {
    let names: HashMap<String, Mnemonic> = Mnemonic::values()
        .map(|mnemonic| (format!("{mnemonic:?}").to_lowercase(), mnemonic))
        .collect();
    Mnemonic::values()
        .map(|mnemonic| {
            let name = format!("{mnemonic:?}");
            names.get(name.strip_prefix('V')?).copied()
        })
        .collect()
});

struct Fused {
    /// The operands multiplied and the one added.
    factors: [u32; 2],
    addend: u32,
    precision: Precision,
    scalar: bool,
    neg_product: bool,
    /// Whether the addend is negated in the even lanes and in the odd ones.
    neg_addend: [bool; 2],
}

impl Fused {
    fn new(mnemonic: Mnemonic) -> Option<Self> {
        let name = format!("{mnemonic:?}");
        let digit = name.find(|c: char| c.is_ascii_digit())?;
        let (operation, rest) = name.split_at(digit);
        let (order, form) = rest.split_at_checked(3)?;
        let (neg_product, neg_addend) = match operation {
            "Vfmadd" => (false, [false, false]),
            "Vfmsub" => (false, [true, true]),
            "Vfnmadd" => (true, [false, false]),
            "Vfnmsub" => (true, [true, true]),
            "Vfmaddsub" => (false, [true, false]),
            "Vfmsubadd" => (false, [false, true]),
            _ => return None,
        };
        let (factors, addend) = match order {
            "132" => ([0, 2], 1),
            "213" => ([1, 0], 2),
            "231" => ([1, 2], 0),
            _ => return None,
        };
        let (scalar, precision) = match form {
            "ps" => (false, Precision::Single),
            "pd" => (false, Precision::Double),
            "ss" => (true, Precision::Single),
            "sd" => (true, Precision::Double),
            _ => return None,
        };
        Some(Self {
            factors,
            addend,
            precision,
            scalar,
            neg_product,
            neg_addend,
        })
    }
}

/// What a masked move or a gather does, as its system operation's detail.
#[derive(Clone, Copy, Default)]
struct Elements {
    store: bool,
    /// Whether elements, and a gather's indices, have 8 bytes, not 4.
    wide: bool,
    wide_index: bool,
    /// The register that holds the indices, of the elements in turn if none.
    index: Option<usize>,
    scale: u32,
    count: usize,
    data: usize,
    mask: usize,
    segment: usize,
    address_bytes: usize,
}

impl Elements {
    fn detail(self) -> u64 {
        let index = self.index.map_or(0, |index| index as u64 | 1 << 4);
        u64::from(self.store)
            | u64::from(self.wide) << 1
            | u64::from(self.wide_index) << 2
            | index << 3
            | u64::from(self.scale) << 8
            | (self.count as u64) << 10
            | (self.data as u64) << 14
            | (self.mask as u64) << 18
            | (self.segment as u64) << 22
            | (self.address_bytes as u64) << 25
    }

    fn new(detail: u64) -> Self {
        let field = |at: u32, bits: u32| (detail >> at & ((1 << bits) - 1)) as usize;
        Self {
            store: field(0, 1) != 0,
            wide: field(1, 1) != 0,
            wide_index: field(2, 1) != 0,
            index: (field(7, 1) != 0).then(|| field(3, 4)),
            scale: field(8, 2) as u32,
            count: field(10, 4),
            data: field(14, 4),
            mask: field(18, 4),
            segment: field(22, 3),
            address_bytes: field(25, 4),
        }
    }
}

/// Element `index` of a YMM register, of 8 bytes if `wide`, else 4.
fn element(state: &State, register: usize, index: usize, wide: bool) -> u64 {
    let half = |half: usize| match half {
        0 => state.fpu.xmm[register].0,
        _ => state.extended.upper[register].0,
    };
    match wide {
        true => half(index / 2)[index % 2],
        false => half(index / 4)[index / 2 % 2] >> (32 * (index % 2)) & 0xffff_ffff,
    }
}

fn set_element(state: &mut State, register: usize, index: usize, wide: bool, value: u64) {
    let word = if wide { index } else { index / 2 };
    let half = match word / 2 {
        0 => &mut state.fpu.xmm[register],
        _ => &mut state.extended.upper[register],
    };
    let word = &mut half.0[word % 2];
    *word = match (wide, index % 2) {
        (true, _) => value,
        (false, 0) => *word & !0xffff_ffff | value,
        (false, _) => *word & 0xffff_ffff | value << 32,
    };
}

/// A masked move or a gather, which where it faults has loaded the elements
/// before and cleared their masks.
pub(crate) fn elements(state: &mut State, memory: &Memory, detail: u64) -> Raise<()> {
    let elements = Elements::new(detail);
    let Elements { wide, mask, .. } = elements;
    let size = if wide { 8 } else { 4 };
    let sign = 8 * size as u32 - 1;
    let base = state.operand;
    let address = |state: &State, element_index: usize| {
        let displacement = match elements.index {
            None => (size * element_index) as u64,
            Some(register) => {
                let index = element(state, register, element_index, elements.wide_index);
                let index = match elements.wide_index {
                    true => index,
                    false => index as i32 as u64,
                };
                index << elements.scale
            }
        };
        let offset = base.wrapping_add(displacement);
        let offset = offset & (u64::MAX >> (64 - 8 * elements.address_bytes));
        segment::linear(state, elements.segment, offset, size as u64, elements.store)
    };
    let taken = |state: &State, index| element(state, mask, index, wide) >> sign != 0;
    if elements.store {
        let mut writes = Vec::with_capacity(elements.count);
        for index in (0..elements.count).filter(|&index| taken(state, index)) {
            let at = address(state, index)?;
            for at in [at, at.wrapping_add(size as u64 - 1)] {
                system::walk(state, memory, at, Access::Write)
                    .map_err(|fault| Raised::Fault(fault, at))?;
            }
            writes.push((at, element(state, elements.data, index, wide)));
        }
        for (at, value) in writes {
            system::write(state, memory, at, value, size)?;
        }
        return Ok(());
    }
    if elements.index.is_some() {
        for index in 0..elements.count {
            if taken(state, index) {
                let at = address(state, index)?;
                let value = system::read(state, memory, at, size)?;
                set_element(state, elements.data, index, wide, value);
            }
            set_element(state, mask, index, wide, 0);
        }
        for index in elements.count..32 / size {
            set_element(state, elements.data, index, wide, 0);
        }
        (state.fpu.xmm[mask], state.extended.upper[mask]) = Default::default();
        return Ok(());
    }
    let mut values = [0; 8];
    for index in (0..elements.count).filter(|&index| taken(state, index)) {
        let at = address(state, index)?;
        values[index] = system::read(state, memory, at, size)?;
    }
    for (index, value) in values.into_iter().take(32 / size).enumerate() {
        set_element(state, elements.data, index, wide, value);
    }
    Ok(())
}

/// VCVTPH2PS of the source's four low halves, or the high ones with `high`.
extern "C" fn widen_halves(state: *mut u8, operands: u64, high: u64) -> u64 {
    let [_, _, source] = registers(state, operands);
    let mut raised = 0;
    let mut result = [0; 16];
    let halves = source[8 * high as usize..].as_chunks().0;
    for (half, out) in halves.iter().zip(result.as_chunks_mut().0) {
        let half = extended::from_ieee(u16::from_le_bytes(*half).into(), 10, 5);
        let (single, ..) = extended::to_ieee(half.value, 23, 8, Control::new(0));
        *out = (single as u32).to_le_bytes();
        // A denormal half raises nothing.
        raised |= half.flags & extended::INVALID;
    }
    set_register(state, operands, result);
    // SAFETY: Generated code passes the vCPU's state.
    fpu::raise(unsafe { &mut *state.cast::<State>() }, raised.into());
    0
}

/// VCVTPS2PH into the four low halves.
extern "C" fn narrow_singles(state: *mut u8, operands: u64, imm: u64) -> u64 {
    let [_, _, source] = registers(state, operands);
    // SAFETY: Generated code passes the vCPU's state.
    let mxcsr = unsafe { &*state.cast::<State>() }.fpu.mxcsr;
    let rounding = if imm & 4 != 0 { mxcsr >> 13 } else { imm } & 3;
    let control = Control {
        rounding: rounding as u16,
        precision: 64,
        masks: (mxcsr >> 7 & 0x3f) as u16,
    };
    let mut raised = 0;
    let mut result = [0; 16];
    for (single, out) in source.as_chunks().0.iter().zip(result.as_chunks_mut().0) {
        let mut single = u32::from_le_bytes(*single);
        if mxcsr & fpu::DENORMALS_ARE_ZERO != 0 && single & 0x7f80_0000 == 0 {
            single &= 1 << 31;
        }
        let single = extended::from_ieee(single.into(), 23, 8);
        let (half, flags, _) = extended::to_ieee(single.value, 10, 5, control);
        *out = (half as u16).to_le_bytes();
        raised |= single.flags | flags;
    }
    set_register(state, operands, result);
    // SAFETY: As above.
    fpu::raise(unsafe { &mut *state.cast::<State>() }, raised.into());
    0
}

impl Lower<'_> {
    /// `None` if the frontend or the mode lacks the instruction.
    pub(crate) fn vex(&mut self, instruction: &Instruction) -> Option<()> {
        let set = |bits: u64| self.mode & bits == bits;
        if !set(V3 | PROTECTED) || set(VIRTUAL) {
            return None;
        }
        let features = instruction.cpuid_features();
        let has = |feature| features.contains(&feature);
        if has(CpuidFeature::BMI1) || has(CpuidFeature::BMI2) {
            return self.bit_manipulation(instruction);
        }
        let known = features.iter().all(|feature| {
            matches!(
                feature,
                CpuidFeature::AVX
                    | CpuidFeature::AVX2
                    | CpuidFeature::FMA
                    | CpuidFeature::F16C
                    | CpuidFeature::AES
                    | CpuidFeature::PCLMULQDQ
            )
        });
        if !known || !set(AVX) {
            return None;
        }
        if set(TASK_SWITCHED) {
            let at = self.ip(instruction);
            let fault = system::exception(fpu::DEVICE_NOT_AVAILABLE);
            self.finish(Exit::Raise(fault, at));
            return Some(());
        }
        self.guard_simd(instruction);
        let mnemonic = instruction.mnemonic();
        if self.avx(instruction, mnemonic).is_none() {
            let legacy = LEGACY.get(mnemonic as usize).copied().flatten()?;
            self.simd(instruction, legacy)?;
        }
        if self.block.exited() {
            return Some(());
        }
        let written = match mnemonic {
            Mnemonic::Vcomiss
            | Mnemonic::Vcomisd
            | Mnemonic::Vucomiss
            | Mnemonic::Vucomisd
            | Mnemonic::Vptest
            | Mnemonic::Vtestps
            | Mnemonic::Vtestpd
            | Mnemonic::Vpcmpestri
            | Mnemonic::Vpcmpestri64
            | Mnemonic::Vpcmpistri => None,
            Mnemonic::Vpcmpestrm | Mnemonic::Vpcmpestrm64 | Mnemonic::Vpcmpistrm => {
                Some(Register::XMM0)
            }
            _ if instruction.op0_kind() == OpKind::Register => Some(instruction.op0_register()),
            _ => None,
        };
        if let Some(register) = written
            && let Some(index) = vector_index(register)
        {
            if register.is_ymm() {
                self.cleared &= !(1 << index);
            } else if self.cleared >> index & 1 == 0 {
                self.block.clear(upper(xmm_offset(index)), 1);
                self.cleared |= 1 << index;
            }
        }
        Some(())
    }

    /// The instructions without a legacy form.
    fn avx(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        use Mnemonic as M;
        let imm = instruction.immediate8();
        match mnemonic {
            M::Vzeroupper | M::Vzeroall => {
                let count = if self.mode & LONG_MODE != 0 { 16 } else { 8 };
                if mnemonic == M::Vzeroall {
                    self.block.clear(xmm_offset(0), count);
                }
                self.block.clear(upper(xmm_offset(0)), count);
                self.cleared = !0;
            }
            M::Vbroadcastss | M::Vpbroadcastd => self.broadcast(instruction, 4)?,
            M::Vbroadcastsd | M::Vpbroadcastq => self.broadcast(instruction, 8)?,
            M::Vpbroadcastb => self.broadcast(instruction, 1)?,
            M::Vpbroadcastw => self.broadcast(instruction, 2)?,
            M::Vbroadcastf128 | M::Vbroadcasti128 => {
                let dst = self.xmm(instruction, 0)?;
                let src = self.source(instruction, 1, true)?;
                self.copy(dst, src);
                self.copy(upper(dst), src);
            }
            M::Vinsertf128 | M::Vinserti128 => {
                let (dst, a) = (self.xmm(instruction, 0)?, self.xmm(instruction, 1)?);
                let b = self.source(instruction, 2, true)?;
                if imm & 1 != 0 {
                    self.copy(upper(dst), b);
                    self.copy(dst, a);
                } else {
                    self.copy(upper(dst), upper(a));
                    self.copy(dst, b);
                }
            }
            M::Vextractf128 | M::Vextracti128 => {
                let mut src = self.xmm(instruction, 1)?;
                if imm & 1 != 0 {
                    src = upper(src);
                }
                match self.xmm(instruction, 0) {
                    Some(dst) => self.copy(dst, src),
                    None => {
                        let address = self.address(instruction)?;
                        self.store_from(address, src, 16);
                    }
                }
            }
            M::Vperm2f128 | M::Vperm2i128 => {
                let (dst, a) = (self.xmm(instruction, 0)?, self.xmm(instruction, 1)?);
                let b = self.source(instruction, 2, true)?;
                let halves = [a, upper(a), b, upper(b)];
                for (half, into) in [(imm, scratch(1)), (imm >> 4, upper(dst))] {
                    match half & 8 {
                        0 => self.copy(into, halves[usize::from(half & 3)]),
                        _ => self.block.clear(into, 1),
                    }
                }
                self.copy(dst, scratch(1));
            }
            M::Vpermq | M::Vpermpd => {
                let dst = self.xmm(instruction, 0)?;
                let src = self.source(instruction, 1, true)?;
                let lanes = |imm: u8| pick(8, |i| Some(usize::from(imm >> (2 * i) & 3)));
                let low = scratch(1);
                self.block.shuffle(low, src, upper(src), lanes(imm));
                self.block
                    .shuffle(upper(dst), src, upper(src), lanes(imm >> 4));
                self.copy(dst, low);
            }
            M::Vpermd | M::Vpermps => {
                let (dst, control) = (self.xmm(instruction, 0)?, self.xmm(instruction, 1)?);
                let src = self.source(instruction, 2, true)?;
                let (low, high) = (scratch(1), scratch(2));
                self.word_indices(low, control, 7);
                self.word_indices(high, upper(control), 7);
                let rows = [src, upper(src)];
                for indices in [low, high] {
                    let field = Indices::Field {
                        offset: indices,
                        keep: false,
                    };
                    self.block.table(indices, &rows, field);
                }
                self.copy(dst, low);
                self.copy(upper(dst), high);
            }
            M::Vpermilps | M::Vpermilpd => self.permute_lanes(instruction, mnemonic)?,
            M::Vpblendd => self.lanes(instruction, M::Blendps)?,
            M::Vblendvps | M::Vblendvpd | M::Vpblendvb => {
                let lanes = match mnemonic {
                    M::Vblendvps => Lanes::S,
                    M::Vblendvpd => Lanes::D,
                    _ => Lanes::B,
                };
                let (dst, a) = (self.xmm(instruction, 0)?, self.xmm(instruction, 1)?);
                let mask = self.xmm(instruction, 3)?;
                let b = self.source(instruction, 2, true)?;
                self.each_half(
                    instruction,
                    [dst, a, b, mask],
                    |lower, [dst, a, b, mask]| {
                        lower.select_lanes(lanes, mask, [dst, a, b]);
                    },
                );
            }
            M::Vpsllvd | M::Vpsllvq | M::Vpsrlvd | M::Vpsrlvq | M::Vpsravd => {
                let (dst, a) = (self.xmm(instruction, 0)?, self.xmm(instruction, 1)?);
                let b = self.source(instruction, 2, true)?;
                self.each_half(instruction, [dst, a, b], |lower, fields| {
                    lower.shift_each(mnemonic, fields);
                });
            }
            M::Vtestps => self.test(instruction, 0x8000_0000_8000_0000)?,
            M::Vtestpd => self.test(instruction, 1 << 63)?,
            M::Vmaskmovps
            | M::Vmaskmovpd
            | M::Vpmaskmovd
            | M::Vpmaskmovq
            | M::Vgatherdps
            | M::Vgatherdpd
            | M::Vgatherqps
            | M::Vgatherqpd
            | M::Vpgatherdd
            | M::Vpgatherdq
            | M::Vpgatherqd
            | M::Vpgatherqq => self.elements(instruction, mnemonic)?,
            M::Vcvtph2ps => {
                let dst = self.xmm(instruction, 0)?;
                let src = self.source(instruction, 1, true)?;
                if instruction.op0_register().is_ymm() {
                    self.helper(widen_halves, [upper(dst), src, src], 0, 1);
                }
                self.helper(widen_halves, [dst, src, src], 0, 0);
            }
            M::Vcvtps2ph => {
                let src = self.xmm(instruction, 1)?;
                let (low, high) = (scratch(1), scratch(2));
                self.helper(narrow_singles, [low, src, src], 0, imm);
                let wide = instruction.op1_register().is_ymm();
                if wide {
                    self.helper(narrow_singles, [high, src, upper(src)], 0, imm);
                    let halves = pick(8, |i| Some(2 * i));
                    self.block.shuffle(low, low, high, halves);
                }
                match self.xmm(instruction, 0) {
                    Some(dst) => self.copy(dst, low),
                    None => {
                        let address = self.address(instruction)?;
                        self.store_from(address, low, if wide { 16 } else { 8 });
                    }
                }
            }
            _ if instruction.cpuid_features().contains(&CpuidFeature::FMA) => {
                self.fused(instruction, &Fused::new(mnemonic)?)?;
            }
            _ => return None,
        }
        Some(())
    }

    /// `lower` on the registers at `fields`, for a 256-bit operation on their
    /// upper halves first.
    fn each_half<const N: usize>(
        &mut self,
        instruction: &Instruction,
        fields: [u32; N],
        lower: impl Fn(&mut Self, [u32; N]),
    ) {
        if instruction.op0_register().is_ymm() {
            lower(self, fields.map(upper));
        }
        lower(self, fields);
    }

    fn store_from(&mut self, address: Value, src: u32, bytes: u32) {
        let words = [src, src + 8].map(|field| self.block.get(Type::I64, field));
        for (at, word) in (0..bytes).step_by(8).zip(words) {
            let address = self.after(address, at);
            self.block.store(address, word);
        }
    }

    fn broadcast(&mut self, instruction: &Instruction, bytes: usize) -> Option<()> {
        let dst = self.xmm(instruction, 0)?;
        let src = self.source(instruction, 1, true)?;
        self.block.shuffle(dst, src, src, pick(bytes, |_| Some(0)));
        if instruction.op0_register().is_ymm() {
            self.copy(upper(dst), dst);
        }
        Some(())
    }

    fn fill(&mut self, field: u32, half: u64) {
        let value = self.block.constant(Type::I64, half);
        self.block.set(field, value);
        self.block.set(field + 8, value);
    }

    /// The byte indices of the 32-bit elements that each lane of `control`,
    /// masked, names.
    fn word_indices(&mut self, dst: u32, control: u32, mask: u64) {
        let constant = scratch(3);
        self.fill(constant, mask << 32 | mask);
        self.block.vector(Vector::And, dst, control, constant);
        self.fill(constant, 0x0404_0404_0404_0404);
        self.block
            .vector(Vector::Mul(Lanes::S, Accumulate::None), dst, dst, constant);
        self.fill(constant, 0x0302_0100_0302_0100);
        self.block.vector(Vector::Add(Lanes::B), dst, dst, constant);
    }

    fn permute_lanes(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        let double = mnemonic == Mnemonic::Vpermilpd;
        let dst = self.xmm(instruction, 0)?;
        if instruction.op_kind(2) == OpKind::Immediate8 {
            let src = self.source(instruction, 1, true)?;
            let imm = usize::from(instruction.immediate8());
            let lanes = |imm: usize| match double {
                true => pick(8, |i| Some(imm >> i & 1)),
                false => pick(4, |i| Some(imm >> (2 * i) & 3)),
            };
            if instruction.op0_register().is_ymm() {
                let imm = if double { imm >> 2 } else { imm };
                self.block
                    .shuffle(upper(dst), upper(src), upper(src), lanes(imm));
            }
            self.block.shuffle(dst, src, src, lanes(imm));
            return Some(());
        }
        let a = self.xmm(instruction, 1)?;
        let control = self.source(instruction, 2, true)?;
        self.each_half(
            instruction,
            [dst, a, control],
            |lower, [dst, a, control]| {
                if double {
                    let (mask, low, high) = (scratch(2), scratch(3), scratch(4));
                    let shift = Vector::ShiftLeft(Lanes::D, 62);
                    lower.block.vector(shift, mask, control, control);
                    lower.block.shuffle(low, a, a, pick(8, |_| Some(0)));
                    lower.block.shuffle(high, a, a, pick(8, |_| Some(1)));
                    lower.select_lanes(Lanes::D, mask, [dst, low, high]);
                } else {
                    lower.word_indices(scratch(1), control, 3);
                    lower.block.vector(Vector::Lookup, dst, a, scratch(1));
                }
            },
        );
        Some(())
    }

    fn shift_each(&mut self, mnemonic: Mnemonic, [dst, a, b]: [u32; 3]) {
        let (count, limit, over) = (scratch(1), scratch(2), scratch(3));
        let (lanes, last) = match mnemonic {
            Mnemonic::Vpsllvq | Mnemonic::Vpsrlvq => (Lanes::D, 63),
            _ => (Lanes::S, 31 << 32 | 31),
        };
        let signed = mnemonic == Mnemonic::Vpsravd;
        self.fill(limit, last);
        let mut by = b;
        if signed {
            self.block
                .vector(Vector::Min(Lanes::S, false), count, b, limit);
            by = count;
        } else {
            self.block
                .vector(Vector::Greater(lanes, false), over, b, limit);
        }
        if !matches!(mnemonic, Mnemonic::Vpsllvd | Mnemonic::Vpsllvq) {
            self.block.clear(limit, 1);
            self.block.vector(Vector::Sub(lanes), count, limit, by);
            by = count;
        }
        let shift = Vector::ShiftEach {
            lanes,
            size: VectorSize::Full,
            signed,
            round: false,
            saturate: false,
        };
        if signed {
            return self.block.vector(shift, dst, a, by);
        }
        self.block.vector(shift, count, a, by);
        self.block.vector(Vector::AndNot, dst, over, count);
    }

    fn elements(&mut self, instruction: &Instruction, mnemonic: Mnemonic) -> Option<()> {
        let register = |operand| vector_index(instruction.op_register(operand));
        let bytes = |operand| instruction.op_register(operand).size();
        let mut moved = *instruction;
        let mut elements = Elements {
            segment: self.segment_of(instruction),
            ..Elements::default()
        };
        if instruction.is_vsib() {
            let vector = instruction.memory_index();
            elements.wide_index = instruction.is_vsib64();
            elements.wide = matches!(
                mnemonic,
                Mnemonic::Vgatherdpd
                    | Mnemonic::Vgatherqpd
                    | Mnemonic::Vpgatherdq
                    | Mnemonic::Vpgatherqq
            );
            let index = vector_index(vector)?;
            (elements.data, elements.mask) = (register(0)?, register(2)?);
            if index == elements.data || index == elements.mask || elements.data == elements.mask {
                return None;
            }
            elements.index = Some(index);
            elements.scale = instruction.memory_index_scale().trailing_zeros();
            let size = |wide| if wide { 8 } else { 4 };
            elements.count =
                (bytes(0) / size(elements.wide)).min(vector.size() / size(elements.wide_index));
            moved.set_memory_index(Register::None);
        } else {
            elements.store = instruction.op0_kind() == OpKind::Memory;
            elements.wide = matches!(mnemonic, Mnemonic::Vmaskmovpd | Mnemonic::Vpmaskmovq);
            elements.mask = register(1)?;
            elements.data = register(if elements.store { 2 } else { 0 })?;
            elements.count = bytes(1) / if elements.wide { 8 } else { 4 };
        }
        elements.address_bytes = Self::address_bytes(&moved);
        let offset = self.effective(&moved)?;
        self.system(
            instruction,
            ELEMENTS | elements.detail() << 16,
            Some(offset),
        );
        Some(())
    }

    fn fused(&mut self, instruction: &Instruction, fused: &Fused) -> Option<()> {
        let source = self.source(instruction, 2, true)?;
        let operands = [self.xmm(instruction, 0)?, self.xmm(instruction, 1)?, source];
        let [a, b] = fused.factors.map(|operand| operands[operand as usize]);
        let fields = [operands[0], a, b, operands[fused.addend as usize]];
        self.each_half(instruction, fields, |lower, fields| {
            lower.fused_half(fused, fields);
        });
        Some(())
    }

    fn fused_half(&mut self, fused: &Fused, [dst, a, b, addend]: [u32; 4]) {
        let op = |neg_addend| Vector::MulAdd {
            precision: fused.precision,
            scalar: fused.scalar,
            neg_product: fused.neg_product,
            neg_addend,
        };
        let [even, odd] = fused.neg_addend;
        if even != odd {
            let bytes = match fused.precision {
                Precision::Single => 4,
                Precision::Double => 8,
            };
            return self.by_parity(bytes, dst, [a, b, addend], |parity| {
                op(fused.neg_addend[parity])
            });
        }
        if addend == dst {
            return self.block.vector(op(even), dst, a, b);
        }
        let sum = scratch(1);
        self.copy(sum, addend);
        self.block.vector(op(even), sum, a, b);
        self.copy_result(dst, sum, fused.precision, fused.scalar);
    }
}
