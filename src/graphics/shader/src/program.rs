//! Semantic register metadata shared by the native shader emitters.
use crate::bytecode::*;
use crate::calls::Routines;
use std::collections::{BTreeMap, BTreeSet};

pub const PIXEL_NO_OUTPUT_COLOR: u32 = 4;
pub const PIXEL_OUTPUT_DEPTH: u32 = 8;
pub const PIXEL_CONDITIONAL_COLOR: u32 = 16;
pub const PIXEL_LEGACY_FOG: u32 = 32;
pub const PIXEL_EARLY_DEPTH_STENCIL: u32 = 64;
pub const PIXEL_SAMPLE_FREQUENCY: u32 = 128;
pub const PIXEL_COLOR_MASK_SHIFT: u32 = 8;
pub const PIXEL_DISCARD: u32 = 1 << 16;

mod color;
use color::conditional_color;

pub(crate) fn integer_uniforms(code: &[Instruction]) -> u32 {
    let mut defined = 0;
    let mut used = 0;
    for i in code {
        let index = match i.op {
            Opcode::DefI | Opcode::Rep => i.operands[0].index(),
            Opcode::Loop => i.operands[1].index(),
            _ => continue,
        };
        if index < 16 {
            if i.op == Opcode::DefI {
                defined |= 1 << index;
            } else {
                used |= 1 << index;
            }
        }
    }
    used & !defined
}

pub(crate) fn comparison_literals(code: &[Instruction]) -> BTreeMap<usize, [u32; 4]> {
    if !code
        .iter()
        .any(|i| i.op == Opcode::IfC && i.uniform_comparison())
    {
        return BTreeMap::new();
    }
    code.iter()
        .filter(|i| i.op == Opcode::Def)
        .map(|i| {
            (
                i.operands[0].index(),
                std::array::from_fn(|at| i.operands[at + 1].token),
            )
        })
        .collect()
}

/// A parsed DX pixel program's profile.
pub fn dx_pixel_profile(p: &Program) -> u32 {
    let flag = |set: bool, bit: u32| if set { bit } else { 0 };
    let discards = p.code.iter().any(|i| {
        matches!(
            i.op,
            Opcode::TexKill | Opcode::DiscardZero | Opcode::DiscardNonzero
        )
    });
    let per_sample = p
        .inputs
        .values()
        .flatten()
        .any(|d| d.sample || d.semantic == Semantic::Usage(14, 8));
    let early = p.dx.as_ref().is_some_and(|b| b.early_depth_stencil);
    flag(p.color_mask == 0, PIXEL_NO_OUTPUT_COLOR)
        | flag(p.depth_written, PIXEL_OUTPUT_DEPTH)
        | flag(p.conditional_color, PIXEL_CONDITIONAL_COLOR)
        | flag(early, PIXEL_EARLY_DEPTH_STENCIL)
        | flag(discards, PIXEL_DISCARD)
        | flag(per_sample, PIXEL_SAMPLE_FREQUENCY)
        | u32::from(p.color_mask) << PIXEL_COLOR_MASK_SHIFT
}

/// Optimization metadata for admitted pixel programs; unknown framing fails closed.
pub fn pixel_profile(bytes: &[u8]) -> Result<u32, Error> {
    if crate::dx::is_program(bytes) {
        return Ok(dx_pixel_profile(&crate::dx::parse(bytes, 1)?));
    }
    let mut decoder = Decoder::new(bytes, Stage::Fragment)?;
    let mut profile = PIXEL_NO_OUTPUT_COLOR;
    if decoder.major == 2 {
        profile |= PIXEL_LEGACY_FOG;
    }
    let mut code = Vec::new();
    while let Some(i) = decoder.read()? {
        code.push(i);
    }
    let code = Routines::new(&code, decoder.major)?
        .simplify(&code)
        .unwrap_or(code);
    let conditional = conditional_color(&code);
    for i in code {
        if i.writes() {
            match i.operands[0].kind() {
                8 => {
                    let index = i.operands[0].index();
                    if index < 4 {
                        profile |= 1 << (PIXEL_COLOR_MASK_SHIFT + index as u32);
                    }
                    if index == 0 {
                        profile &= !PIXEL_NO_OUTPUT_COLOR;
                    }
                }
                9 => profile |= PIXEL_OUTPUT_DEPTH,
                _ => {}
            }
        }
    }
    if conditional && profile & PIXEL_NO_OUTPUT_COLOR == 0 {
        profile |= PIXEL_CONDITIONAL_COLOR;
    }
    Ok(profile)
}

pub fn pack_constants(
    source: &[u32],
    values: &[[f32; 4]],
    literals: &[[f32; 4]],
    output: &mut [std::mem::MaybeUninit<[f32; 4]>],
) {
    for (slot, (&index, out)) in source.iter().zip(output).enumerate() {
        out.write(
            if index & (1 << 31) != 0 {
                literals.get(slot)
            } else {
                values.get(index as usize)
            }
            .copied()
            .unwrap_or([0.; 4]),
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Semantic {
    Position,
    PointSize,
    Fog,
    Normal,
    TexCoord(u8),
    Color(u8),
    Usage(u8, u8),
}

impl Semantic {
    pub fn clip_distance(self) -> bool {
        matches!(self, Self::Usage(14, 4 | 5))
    }

    pub fn distance(self) -> bool {
        matches!(self, Self::Usage(14, 4..=7))
    }

    /// SM4 system values are generated, not linked through varyings.
    pub fn system(self) -> bool {
        matches!(self, Self::Usage(14, 2..))
    }
    pub fn slot(self) -> Option<u32> {
        match self {
            Self::Position => Some(0),
            Self::PointSize => Some(64),
            Self::Fog => None,
            Self::Normal => Some(48),
            Self::TexCoord(n) if n < 32 => Some(80 + u32::from(n)),
            Self::Color(n) if n < 2 => Some(160 + u32::from(n)),
            Self::Usage(usage, index) if usage < 14 && index < 16 => {
                Some(u32::from(usage) * 16 + u32::from(index))
            }
            Self::Usage(14, n @ (0 | 1 | 4..=7 | 9 | 10)) => Some(224 + u32::from(n)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Declaration {
    pub register: u8,
    pub semantic: Semantic,
    pub mask: u8,
    pub centroid: bool,
    pub sample: bool,
    pub noperspective: bool,
    pub flat: bool,
}

impl Declaration {
    pub fn scalar(self) -> bool {
        matches!(
            self.semantic,
            Semantic::Normal | Semantic::TexCoord(_) | Semantic::Usage(_, _)
        )
    }
}

pub struct Program {
    pub stage: Stage,
    pub major: u8,
    pub code: Vec<Instruction>,
    pub(crate) routines: Routines,
    pub inputs: BTreeMap<u8, Vec<Declaration>>,
    pub outputs: BTreeMap<u8, Vec<Declaration>>,
    pub(crate) varying_defined: [u8; 12],
    pub samplers: BTreeSet<u8>,
    pub sampler_types: Vec<u8>,
    pub raw_samplers: u32,
    pub sampler_returns: Vec<u8>,
    pub literals: BTreeMap<u16, [u32; 4]>,
    /// Native immediate bits are emitted in code, outside the bound constant bank.
    pub immediates: BTreeMap<usize, [u32; 4]>,
    pub uniforms: BTreeSet<u16>,
    pub boolean_uniforms: u32,
    pub integer_uniforms: u32,
    pub temporaries: BTreeSet<usize>,
    pub color_mask: u8,
    pub depth_written: bool,
    pub coverage_written: bool,
    pub conditional_color: bool,
    pub relative_constants: bool,
    pub relative_inputs: bool,
    pub loop_register: bool,
    pub misc_inputs: u8,
    pub(crate) gradients: Vec<crate::gradient::Gradient>,
    pub dx: Option<crate::dx::Bindings>,
}

impl Program {
    pub(crate) fn input_semantics(&self) -> [u32; 8] {
        let mut registers = 0u32;
        for i in &self.code {
            for (at, a) in i.operands[..i.count].iter().enumerate() {
                if i.is_source(at) && a.kind() == 1 {
                    registers |= if a.relative.is_some() {
                        u32::MAX
                    } else {
                        1 << a.index()
                    };
                }
            }
        }
        let mut bits = [0; 8];
        for d in self.inputs.values().flatten() {
            if registers & (1 << d.register) != 0
                && let Some(slot) = d.semantic.slot()
            {
                bits[slot as usize / 32] |= 1 << (slot % 32);
            }
        }
        bits
    }
    pub(crate) fn indexables(&self) -> impl Iterator<Item = (usize, usize)> {
        self.code.iter().filter_map(|i| {
            (i.op == Opcode::Dcl && i.operands[1].kind() == INDEXABLE)
                .then_some((i.operands[1].index(), i.operands[0].token as usize))
        })
    }
    pub(crate) fn indexable(&self, index: usize) -> Option<(usize, usize)> {
        self.indexables()
            .find(|&(first, count)| (first..first + count).contains(&index))
    }
    pub fn parse(bytes: &[u8], stage: u32) -> Result<Self, Error> {
        if crate::dx::is_program(bytes) {
            return crate::dx::parse(bytes, stage);
        }
        let varyings = crate::validate::compile(bytes, stage)?;
        let stage = Stage::from_abi(stage).ok_or(Error {
            offset: 0,
            kind: ErrorKind::Version,
        })?;
        let mut decoder = Decoder::new(bytes, stage)?;
        let major = decoder.major;
        let mut code = Vec::new();
        while let Some(i) = decoder.read()? {
            code.extend(i.expand_matrix());
        }
        // Validate all original semantic metadata before removing unreachable
        // instructions, including undeclared reads in an uncalled routine.
        let mut p = Self::from_code(stage, major, code)?;
        if let Some(code) = p.routines.simplify(&p.code) {
            p = Self::from_code(stage, major, code)?;
        }
        if varyings.apply(&mut p.code) {
            p = Self::from_code(stage, major, p.code)?;
        }
        p.varying_defined = varyings.defined;
        Ok(p)
    }

    pub(crate) fn from_code(
        stage: Stage,
        major: u8,
        code: Vec<Instruction>,
    ) -> Result<Self, Error> {
        let routines = Routines::new(&code, major)?;
        let integer_uniforms = integer_uniforms(&code);
        let mut p = Self {
            stage,
            major,
            code,
            routines,
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            varying_defined: [15; 12],
            samplers: BTreeSet::new(),
            sampler_types: vec![
                2;
                if major >= 4 {
                    crate::dx::RESOURCE_BINDINGS
                } else {
                    16
                }
            ],
            raw_samplers: 0,
            sampler_returns: vec![
                0;
                if major >= 4 {
                    crate::dx::RESOURCE_BINDINGS
                } else {
                    16
                }
            ],
            literals: BTreeMap::new(),
            immediates: BTreeMap::new(),
            uniforms: BTreeSet::new(),
            boolean_uniforms: 0,
            integer_uniforms,
            temporaries: BTreeSet::new(),
            color_mask: 0,
            depth_written: false,
            coverage_written: false,
            conditional_color: false,
            relative_constants: false,
            relative_inputs: false,
            loop_register: false,
            misc_inputs: 0,
            gradients: Vec::new(),
            dx: None,
        };
        if major == 2 && stage == Stage::Vertex {
            for register in 1..=10 {
                let semantic = match register {
                    1..=2 => Semantic::Color(register - 1),
                    _ => Semantic::TexCoord(register - 3),
                };
                p.outputs.insert(
                    register,
                    vec![Declaration {
                        register,
                        semantic,
                        mask: 15,
                        centroid: false,
                        sample: false,
                        noperspective: false,
                        flat: false,
                    }],
                );
            }
            for i in &p.code {
                if i.writes() && i.operands[0].kind() == 6 {
                    let register = i.operands[0].index() as u8;
                    let semantic = match register {
                        0 => Semantic::Position,
                        1..=2 => Semantic::Color(register - 1),
                        3..=10 => Semantic::TexCoord(register - 3),
                        11 => Semantic::PointSize,
                        12 => Semantic::Fog,
                        _ => unreachable!(),
                    };
                    p.outputs.entry(register).or_insert_with(|| {
                        vec![Declaration {
                            register,
                            semantic,
                            mask: 15,
                            centroid: false,
                            sample: false,
                            noperspective: false,
                            flat: false,
                        }]
                    });
                }
            }
        }
        let mut executed = false;
        let mut sampler_reads = BTreeSet::new();
        for i in &p.code {
            use Opcode::*;
            p.loop_register |= i.op == Loop;
            let error = Error {
                offset: i.offset,
                kind: ErrorKind::Domain,
            };
            let a = i.operands;
            match i.op {
                Dcl => {
                    if executed {
                        return Err(error);
                    }
                    let r = a[1].index() as u8;
                    match a[1].kind() {
                        1 | 6 => {
                            let usage = a[0].token & 31;
                            let index =
                                ((a[0].token >> 16) & if major >= 4 { 31 } else { 15 }) as u8;
                            let semantic = match usage {
                                0 if index == 0 => Semantic::Position,
                                4 if index == 0 => Semantic::PointSize,
                                3 if index == 0 => Semantic::Normal,
                                5 => Semantic::TexCoord(index),
                                10 if index < 2 => Semantic::Color(index),
                                _ if usage < 14
                                    || major >= 4
                                        && usage == 14
                                        && matches!(
                                            (index, stage, a[1].kind()),
                                            (0 | 1, Stage::Vertex, 1)
                                                | (2 | 3 | 8 | 9 | 10, Stage::Fragment, 1)
                                                | (3 | 9 | 10, Stage::Geometry, 6)
                                                | (9 | 10, Stage::Vertex | Stage::Domain, 6)
                                                | (
                                                    4..=7,
                                                    Stage::Vertex
                                                        | Stage::Geometry
                                                        | Stage::Hull
                                                        | Stage::Domain,
                                                    6
                                                )
                                                | (
                                                    4..=7,
                                                    Stage::Fragment | Stage::Hull | Stage::Domain,
                                                    1
                                                )
                                        ) =>
                                {
                                    if usage == 14 && a[1].kind() == 1 && matches!(index, 2 | 3) {
                                        p.misc_inputs |= if index == 2 { 2 } else { 4 };
                                    }
                                    Semantic::Usage(usage as u8, index)
                                }
                                _ => return Err(error),
                            };
                            let declaration = Declaration {
                                register: r,
                                semantic,
                                mask: a[1].mask(),
                                centroid: p.stage == Stage::Fragment
                                    && (a[1].token & 0x00400000 != 0 || usage == 10),
                                sample: p.stage == Stage::Fragment
                                    && major >= 4
                                    && a[1].token & 0x00100000 != 0,
                                noperspective: p.stage == Stage::Fragment
                                    && major >= 4
                                    && a[1].token & 0x00800000 != 0,
                                flat: p.stage == Stage::Fragment
                                    && major >= 4
                                    && a[1].token & 0x00200000 != 0,
                            };
                            let declarations = if a[1].kind() == 1 {
                                &mut p.inputs
                            } else {
                                &mut p.outputs
                            };
                            if declarations.values().flatten().any(|d| {
                                d.semantic == semantic
                                    || (d.register == r
                                        && (d.mask & declaration.mask != 0
                                            || (p.stage == Stage::Vertex && a[1].kind() == 1)))
                            }) || ((a[1].kind() == 6
                                || (p.stage == Stage::Fragment && major < 4))
                                && matches!(usage, 0 | 4)
                                && declaration.mask != 15)
                            {
                                return Err(error);
                            }
                            declarations.entry(r).or_default().push(declaration);
                        }
                        10 => {
                            if !p.samplers.insert(r) {
                                return Err(error);
                            }
                            p.sampler_types[r as usize] = if major < 4 {
                                if (a[0].token >> 27) & 15 == 5 {
                                    p.raw_samplers |= 1 << r;
                                }
                                sampler_dimension(a[0].token)
                            } else {
                                ((a[0].token >> 27) & 15) as u8
                            };
                            if major >= 4 {
                                p.sampler_returns[r as usize] = ((a[0].token >> 23) & 3) as u8;
                            }
                        }
                        INDEXABLE if major >= 4 => {
                            let count = a[0].token as usize;
                            if count == 0 || a[1].index() + count > crate::dx::TEMP_REGISTERS {
                                return Err(error);
                            }
                        }
                        17 => {
                            p.misc_inputs |= 1 << r;
                        }
                        _ => return Err(error),
                    }
                }
                Def => {
                    let bits = [a[1].token, a[2].token, a[3].token, a[4].token];
                    if a[0].kind() == IMMEDIATE {
                        p.immediates.insert(a[0].index(), bits);
                    } else {
                        p.literals.insert(a[0].index() as u16, bits);
                    }
                }
                DefI | DefB => {}
                _ => {
                    executed = true;
                    if let Some(sampler) = i.sampler_relative {
                        if major != 5 {
                            return Err(error);
                        }
                        if sampler.kind() == 0 {
                            p.temporaries.insert(sampler.index());
                        }
                    }
                    let writes = i.writes();
                    for (index, operand) in a[..i.count].iter().enumerate() {
                        if let Some(token) = operand.relative {
                            let address = Operand::from(token);
                            if address.kind() == 0 {
                                p.temporaries.insert(address.index());
                            }
                        }
                        if !i.value_source(index) {
                            continue;
                        }
                        p.loop_register |= operand.relative == Some(0xf0e40800);
                        match operand.kind() {
                            0 => {
                                p.temporaries.insert(operand.index());
                            }
                            1 => {
                                if operand.relative.is_some() {
                                    if p.inputs.is_empty() {
                                        return Err(error);
                                    }
                                    p.relative_inputs = true;
                                } else {
                                    let Some(declarations) = p.inputs.get(&(operand.index() as u8))
                                    else {
                                        return Err(error);
                                    };
                                    let mask = declarations.iter().fold(0, |mask, d| mask | d.mask);
                                    // SM2 color inputs retain (0, 0, 0, 1) in undeclared lanes.
                                    let defaults = p.major == 2
                                        && declarations
                                            .iter()
                                            .any(|d| matches!(d.semantic, Semantic::Color(_)));
                                    if p.stage == Stage::Fragment
                                        && !defaults
                                        && i.read_mask(index, &p.sampler_types) & !mask != 0
                                    {
                                        return Err(error);
                                    }
                                }
                            }
                            2 => {
                                if operand.relative.is_none() {
                                    p.uniforms.insert(operand.index() as u16);
                                }
                                p.relative_constants |= operand.relative.is_some();
                            }
                            10 => {
                                if !p.samplers.contains(&(operand.index() as u8)) {
                                    return Err(error);
                                }
                                sampler_reads.insert(operand.index() as u8);
                            }
                            17 => {}
                            GEOMETRY_INPUT if stage == Stage::Geometry => {
                                if !p.inputs.contains_key(&((operand.index() % 32) as u8)) {
                                    return Err(error);
                                }
                            }
                            CONTROL_POINT_INPUT | CONTROL_POINT_OUTPUT | PATCH_CONSTANT
                            | TESS_SYSTEM
                                if matches!(stage, Stage::Hull | Stage::Domain) => {}
                            PRIMITIVE_ID
                                if matches!(
                                    stage,
                                    Stage::Geometry | Stage::Hull | Stage::Domain
                                ) => {}
                            COVERAGE_INPUT if major == 5 && stage == Stage::Fragment => {
                                p.misc_inputs |= 8;
                            }
                            COMPUTE_INPUT if stage == Stage::Compute => {}
                            STORAGE | SHARED if major >= 4 => {}
                            IMMEDIATE | IMMEDIATE_BUFFER if major >= 4 => {}
                            THIS | INTERFACE_TABLE if major == 5 => {}
                            INDEXABLE if major >= 4 && p.indexable(operand.index()).is_some() => {}
                            14 if matches!(i.op, If | CallNz) => {
                                p.boolean_uniforms |= 1 << operand.index();
                            }
                            19 if matches!(i.op, If | BreakP | CallNz) => {}
                            _ => return Err(error),
                        }
                    }
                    if writes {
                        p.loop_register |= a[0].relative == Some(0xf0e40800);
                        match a[0].kind() {
                            0 => {
                                p.temporaries.insert(a[0].index());
                            }
                            6 => {
                                if a[0].relative.is_some() {
                                    if p.outputs.is_empty() {
                                        return Err(error);
                                    }
                                    continue;
                                }
                                let mask = p
                                    .outputs
                                    .get(&(a[0].index() as u8))
                                    .map(|d| d.iter().fold(0, |mask, d| mask | d.mask))
                                    .unwrap_or(0);
                                if a[0].mask() & !mask != 0 {
                                    return Err(error);
                                }
                            }
                            PATCH_CONSTANT if stage == Stage::Hull => {}
                            8 if a[0].index() < 8 => {
                                p.color_mask |= 1 << a[0].index();
                            }
                            9 => {
                                p.depth_written = true;
                            }
                            COVERAGE_OUTPUT if major >= 4 && stage == Stage::Fragment => {
                                p.coverage_written = true;
                            }
                            INDEXABLE if major >= 4 && p.indexable(a[0].index()).is_some() => {}
                            3 | 19 => {} // address/predicate definitions are checked by validate.
                            _ => return Err(error),
                        }
                    }
                }
            }
        }
        p.samplers.retain(|slot| sampler_reads.contains(slot));
        if p.stage == Stage::Vertex {
            let point_size = p
                .outputs
                .values()
                .flatten()
                .any(|d| d.semantic == Semantic::PointSize);
            let fog = p.major == 2
                && p.outputs
                    .values()
                    .flatten()
                    .any(|d| matches!(d.semantic, Semantic::Fog | Semantic::Usage(11, 0)));
            if p.outputs.len()
                > if major >= 4 {
                    32
                } else {
                    11 + usize::from(point_size) + usize::from(fog)
                }
            {
                return Err(Error {
                    offset: 0,
                    kind: ErrorKind::Domain,
                });
            }
        }
        p.conditional_color = p.color_mask != 0 && conditional_color(&p.code);
        if p.relative_constants && major < 4 {
            p.uniforms.extend(0..256);
        } else {
            for index in p.literals.keys() {
                p.uniforms.remove(index);
            }
        }
        for i in &p.code {
            if i.op == Opcode::DefB {
                p.boolean_uniforms &= !(1 << i.operands[0].index());
            }
        }
        if p.stage == Stage::Fragment {
            p.gradients = crate::gradient::plan(&p.code, &p.sampler_types);
        }
        Ok(p)
    }
}
