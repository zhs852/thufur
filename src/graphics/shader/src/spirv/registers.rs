use super::{Emitter, failure};
use crate::bytecode::{
    COMPUTE_INPUT, CONTROL_POINT_INPUT, CONTROL_POINT_OUTPUT, COVERAGE_INPUT, COVERAGE_OUTPUT,
    Error, GEOMETRY_INPUT, IMMEDIATE, IMMEDIATE_BUFFER, INDEXABLE, INTERFACE_TABLE, Instruction,
    Opcode, Operand as Register, PATCH_CONSTANT, PRIMITIVE_ID, Stage, TESS_SYSTEM, THIS,
};
use rspirv::spirv::{self, Decoration, StorageClass, Word};
use std::collections::BTreeMap;

const INPUTS: u32 = 16;
const CONSTANTS: i32 = 256;

const BLOCK_CLIP: u32 = 0;
const BLOCK_CONTROL: u32 = 1;
const BLOCK_INTEGERS: u32 = 2;
const BLOCK_CONSTANTS: u32 = 3;

const SATURATE: u32 = 0x0010_0000;

#[derive(Default)]
pub(super) struct Registers {
    temps: BTreeMap<usize, Word>,
    pub inputs: Word,
    pub input_count: u32,
    pub outputs: Word,
    pub output_count: u32,
    pub colors: [Word; 8],
    pub depth: Word,
    address: Word,
    pub loop_counter: Word,
    predicate: Word,
    pub killed: Word,
    pub colored: Word,
    block: Word,
    pub samplers: BTreeMap<u8, (Word, Word, u8)>,
    coord: Option<Word>,
    front: Option<Word>,
    pub indexables: BTreeMap<usize, (Word, u32)>,
    pub coverage_in: Option<Word>,
    pub coverage: Word,
}

impl Emitter<'_> {
    pub(super) fn declare(&mut self) -> Result<(), Error> {
        let p = self.p;
        let zero = self.vec4([0.; 4]);
        self.declare_temporaries();
        self.declare_inputs(INPUTS);
        if p.stage == Stage::Vertex {
            self.r.output_count = p
                .outputs
                .keys()
                .next_back()
                .map_or(1, |&r| u32::from(r) + 1);
            let colored = self.vec4([0., 0., 0., 1.]);
            let elements: Vec<Word> = (0..self.r.output_count)
                .map(|r| {
                    if p.major == 2 && matches!(r, 1 | 2) {
                        colored
                    } else {
                        zero
                    }
                })
                .collect();
            let count = self.uint(self.r.output_count);
            let outputs = self.b.type_array(self.t.vec4, count);
            let initial = self.b.constant_composite(outputs, elements);
            self.r.outputs = self.private(outputs, initial);
        } else {
            let black = self.vec4([0., 0., 0., 1.]);
            self.r.colors = [0; 8].map(|_| self.private(self.t.vec4, black));
            self.r.depth = self.private(self.t.vec4, zero);
            let no = self.boolean(false);
            self.r.killed = self.private(self.t.boolean, no);
            self.r.colored = self.private(self.t.boolean, no);
        }
        let origin = self.int(0);
        let address = self.vector(self.t.ivec4, [origin; 4]);
        self.r.address = self.private(self.t.ivec4, address);
        self.r.loop_counter = self.private(self.t.int, origin);
        let no = self.boolean(false);
        let none = self.vector(self.t.bvec4, [no; 4]);
        self.r.predicate = self.private(self.t.bvec4, none);
        self.declare_block();
        for &unit in &p.samplers {
            let kind = p.sampler_types[usize::from(unit)];
            let dim = match kind {
                2 => spirv::Dim::Dim2D,
                3 => spirv::Dim::DimCube,
                4 => spirv::Dim::Dim3D,
                _ => return Err(failure()),
            };
            let compared = self.compared & 1 << unit != 0;
            if compared && kind == 4 {
                return Err(failure());
            }
            let image = self.b.type_image(
                self.t.float,
                dim,
                u32::from(compared),
                0,
                0,
                1,
                spirv::ImageFormat::Unknown,
                None,
            );
            let sampled = self.b.type_sampled_image(image);
            let variable = self.global(sampled, StorageClass::UniformConstant, None);
            let first = if p.stage == Stage::Vertex {
                super::VERTEX_SAMPLERS
            } else {
                super::PIXEL_SAMPLERS
            };
            self.decorate(variable, Decoration::DescriptorSet, &[0]);
            self.decorate(variable, Decoration::Binding, &[first + u32::from(unit)]);
            self.r.samplers.insert(unit, (variable, sampled, kind));
        }
        Ok(())
    }

    pub(super) fn declare_temporaries(&mut self) {
        let zero = self.vec4([0.; 4]);
        for &r in &self.p.temporaries {
            let variable = self.private(self.t.vec4, zero);
            self.r.temps.insert(r, variable);
        }
    }

    pub(super) fn declare_inputs(&mut self, count: u32) {
        let zero = self.vec4([0.; 4]);
        let length = self.uint(count);
        let inputs = self.b.type_array(self.t.vec4, length);
        let initial = self
            .b
            .constant_composite(inputs, vec![zero; count as usize]);
        self.r.inputs = self.private(inputs, initial);
        self.r.input_count = count;
    }

    pub(super) fn declare_block(&mut self) {
        // DX uses the space of both the legacy integer registers and
        // the fixed-function state for resource bindings.
        let indexed = if super::dx::indexed_views(self.p) {
            super::dx::SRVS as usize
        } else {
            0
        };
        let length = self.uint((super::dx::INDEXED_BASE / 4 + indexed) as u32);
        let integers = self.b.id();
        self.b.type_array_id(Some(integers), self.t.ivec4, length);
        let slots = self.p.dx.as_ref().map_or(0, |b| b.linkage.slots());
        let count = self.uint(self.uniforms.len().max(1) as u32 + slots);
        let constants = self.b.id();
        self.b.type_array_id(Some(constants), self.t.vec4, count);
        for array in [integers, constants] {
            self.decorate(array, Decoration::ArrayStride, &[16]);
        }
        let block = self
            .b
            .type_struct([self.t.vec4, self.t.uvec4, integers, constants]);
        self.decorate(block, Decoration::Block, &[]);
        for (member, offset) in [
            super::BLOCK_CLIP,
            super::BLOCK_CONTROL,
            super::BLOCK_INTEGERS,
            super::BLOCK_CONSTANTS + 16 * indexed,
        ]
        .into_iter()
        .enumerate()
        {
            self.b.member_decorate(
                block,
                member as u32,
                Decoration::Offset,
                [rspirv::dr::Operand::LiteralBit32(offset as u32)],
            );
        }
        self.r.block = self.global(block, StorageClass::Uniform, None);
        // A compute shader's pipeline has the vertex stage's places.
        let binding = match self.p.stage {
            Stage::Fragment => super::PIXEL_BLOCK,
            Stage::Geometry => super::GEOMETRY_BLOCK,
            Stage::Hull => super::HULL_BLOCK,
            Stage::Domain => super::DOMAIN_BLOCK,
            _ => super::VERTEX_BLOCK,
        };
        self.decorate(self.r.block, Decoration::DescriptorSet, &[0]);
        self.decorate(self.r.block, Decoration::Binding, &[binding]);
    }

    pub(super) fn clip(&mut self) -> Result<Word, Error> {
        let member = self.uint(BLOCK_CLIP);
        let pointer = self.chain(self.t.vec4, StorageClass::Uniform, self.r.block, &[member])?;
        self.load(self.t.vec4, pointer)
    }

    pub(super) fn fixed(&mut self, index: usize) -> Result<Word, Error> {
        let bits = self.integer_register(16 + index)?;
        self.b
            .bitcast(self.t.vec4, None, bits)
            .map_err(|_| failure())
    }

    pub(super) fn control(&mut self, word: u32) -> Result<Word, Error> {
        let member = self.uint(BLOCK_CONTROL);
        let lane = self.uint(word);
        let pointer = self.chain(
            self.t.uint,
            StorageClass::Uniform,
            self.r.block,
            &[member, lane],
        )?;
        self.load(self.t.uint, pointer)
    }

    pub(super) fn control_bits(&mut self, word: u32, bits: u32) -> Result<Word, Error> {
        let value = self.control(word)?;
        self.bits_set(value, bits)
    }

    pub(super) fn bits_set(&mut self, value: Word, bits: u32) -> Result<Word, Error> {
        let bits = self.uint(bits);
        let masked = self
            .b
            .bitwise_and(self.t.uint, None, value, bits)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        self.b
            .i_not_equal(self.t.boolean, None, masked, zero)
            .map_err(|_| failure())
    }

    fn compute_input(&mut self, index: usize) -> Result<Word, Error> {
        use spirv::BuiltIn::*;
        let (builtin, flat) = match index {
            0 => (GlobalInvocationId, false),
            1 => (WorkgroupId, false),
            2 => (LocalInvocationId, false),
            3 => (LocalInvocationIndex, true),
            _ => return Err(failure()),
        };
        let ty = if flat { self.t.uint } else { self.uvec3() };
        let variable = match self.dx.compute[index] {
            Some(variable) => variable,
            None => {
                let variable = self.builtin(ty, StorageClass::Input, builtin);
                *self.dx.compute.get_mut(index).ok_or_else(failure)? = Some(variable);
                variable
            }
        };
        let value = self.load(ty, variable)?;
        let zero = self.uint(0);
        let lanes = if flat {
            [value; 4]
        } else {
            let lane = |e: &mut Self, k| e.lane(e.t.uint, value, k);
            [lane(self, 0)?, lane(self, 1)?, lane(self, 2)?, zero]
        };
        let value = self
            .b
            .composite_construct(self.t.uvec4, None, lanes)
            .map_err(|_| failure())?;
        self.b
            .bitcast(self.t.vec4, None, value)
            .map_err(|_| failure())
    }

    fn uvec3(&mut self) -> Word {
        self.b.type_vector(self.t.uint, 3)
    }

    pub(super) fn integer_bits(&mut self, word: u32) -> Result<Word, Error> {
        let (vector, lane) = (self.uint(word / 4), self.uint(word % 4));
        self.integer_lane(vector, lane)
    }

    pub(super) fn integer_at(&mut self, base: u32, offset: Word) -> Result<Word, Error> {
        let (first, four) = (self.uint(base), self.uint(4));
        let at = self
            .b
            .i_add(self.t.uint, None, first, offset)
            .map_err(|_| failure())?;
        let vector = self
            .b
            .u_div(self.t.uint, None, at, four)
            .map_err(|_| failure())?;
        let lane = self
            .b
            .u_mod(self.t.uint, None, at, four)
            .map_err(|_| failure())?;
        self.integer_lane(vector, lane)
    }

    pub(super) fn indexed_view(&mut self, index: Word) -> Result<Word, Error> {
        let member = self.uint(BLOCK_INTEGERS);
        let base = self.uint((super::dx::INDEXED_BASE / 4) as u32);
        let at = self
            .b
            .i_add(self.t.uint, None, base, index)
            .map_err(|_| failure())?;
        let pointer = self.chain(
            self.t.ivec4,
            StorageClass::Uniform,
            self.r.block,
            &[member, at],
        )?;
        let row = self.load(self.t.ivec4, pointer)?;
        self.b
            .bitcast(self.t.uvec4, None, row)
            .map_err(|_| failure())
    }

    fn integer_lane(&mut self, vector: Word, lane: Word) -> Result<Word, Error> {
        let member = self.uint(BLOCK_INTEGERS);
        let pointer = self.chain(
            self.t.int,
            StorageClass::Uniform,
            self.r.block,
            &[member, vector, lane],
        )?;
        let bits = self.load(self.t.int, pointer)?;
        self.b
            .bitcast(self.t.uint, None, bits)
            .map_err(|_| failure())
    }

    /// Class instances follow the constants, one table ID and its packed
    /// resource offsets per vector.
    fn class_instance(&mut self, a: Register) -> Result<Word, Error> {
        let count = self.p.dx.as_ref().ok_or_else(failure)?.linkage.slots();
        let (index, valid) = match a.relative {
            Some(token) => self.indexed(a.index(), token, count as i32)?,
            None if a.index() < count as usize => (self.int(a.index() as i32), self.boolean(true)),
            None => return Err(failure()),
        };
        let first = self.int(self.uniforms.len().max(1) as i32);
        let at = self
            .b
            .i_add(self.t.int, None, first, index)
            .map_err(|_| failure())?;
        let member = self.uint(BLOCK_CONSTANTS);
        let pointer = self.chain(
            self.t.vec4,
            StorageClass::Uniform,
            self.r.block,
            &[member, at],
        )?;
        let row = self.load(self.t.vec4, pointer)?;
        let row = self
            .b
            .bitcast(self.t.uvec4, None, row)
            .map_err(|_| failure())?;
        if a.kind() == INTERFACE_TABLE {
            let table = self.lane(self.t.uint, row, 0)?;
            let none = self.uint(u32::MAX);
            let table = self.select(self.t.uint, valid, table, none)?;
            let table = self
                .b
                .bitcast(self.t.float, None, table)
                .map_err(|_| failure())?;
            return self.splat(self.t.vec4, table);
        }
        let data = self.lane(self.t.uint, row, 1)?;
        let zero = self.uint(0);
        let data = self.select(self.t.uint, valid, data, zero)?;
        let mut parts = Vec::new();
        for (offset, bits) in [(12, 4), (0, 12), (20, 7), (16, 4)] {
            let (offset, bits) = (self.uint(offset), self.uint(bits));
            parts.push(
                self.b
                    .bit_field_u_extract(self.t.uint, None, data, offset, bits)
                    .map_err(|_| failure())?,
            );
        }
        let parts = self
            .b
            .composite_construct(self.t.uvec4, None, parts)
            .map_err(|_| failure())?;
        self.b
            .bitcast(self.t.vec4, None, parts)
            .map_err(|_| failure())
    }

    fn boolean_register(&mut self, r: usize) -> Result<Word, Error> {
        if let Some(defined) = self
            .p
            .code
            .iter()
            .find(|i| i.op == Opcode::DefB && i.operands[0].index() == r)
        {
            return Ok(self.boolean(defined.operands[1].token != 0));
        }
        self.control_bits(0, 1 << r)
    }

    pub(super) fn integer_register(&mut self, r: usize) -> Result<Word, Error> {
        if let Some(defined) = self
            .p
            .code
            .iter()
            .find(|i| i.op == Opcode::DefI && i.operands[0].index() == r)
        {
            let lanes = [1, 2, 3, 4].map(|k| defined.operands[k].token as i32);
            let lanes = lanes.map(|v| self.int(v));
            return Ok(self.vector(self.t.ivec4, lanes));
        }
        let (member, index) = (self.uint(BLOCK_INTEGERS), self.uint(r as u32));
        let pointer = self.chain(
            self.t.ivec4,
            StorageClass::Uniform,
            self.r.block,
            &[member, index],
        )?;
        self.load(self.t.ivec4, pointer)
    }

    pub(super) fn condition(&mut self, a: Register) -> Result<Word, Error> {
        let value = if a.kind() == 14 {
            self.boolean_register(a.index())?
        } else {
            let predicate = self.load(self.t.bvec4, self.r.predicate)?;
            self.lane(self.t.boolean, predicate, a.swizzle() & 3)?
        };
        if (a.token >> 24) & 15 == 13 {
            self.b
                .logical_not(self.t.boolean, None, value)
                .map_err(|_| failure())
        } else {
            Ok(value)
        }
    }

    pub(super) fn guard(&mut self, i: &Instruction) -> Result<Option<Word>, Error> {
        let Some(a) = i.predicate.filter(|_| i.op != Opcode::Nop) else {
            return Ok(None);
        };
        let predicate = self.load(self.t.bvec4, self.r.predicate)?;
        let lanes: Vec<u32> = (0..4).map(|k| (a.swizzle() >> (2 * k)) & 3).collect();
        let mut guard = self.shuffle(self.t.bvec4, predicate, predicate, &lanes)?;
        if (a.token >> 24) & 15 == 13 {
            guard = self
                .b
                .logical_not(self.t.bvec4, None, guard)
                .map_err(|_| failure())?;
        }
        Ok(Some(self.restrict(guard, i.predicate_mask())?))
    }

    fn restrict(&mut self, lanes: Word, mask: u8) -> Result<Word, Error> {
        if mask == 15 {
            return Ok(lanes);
        }
        let no = self.boolean(false);
        let none = self.vector(self.t.bvec4, [no; 4]);
        let pick: Vec<u32> = (0..4)
            .map(|k| if mask & (1 << k) != 0 { k } else { 4 + k })
            .collect();
        self.shuffle(self.t.bvec4, lanes, none, &pick)
    }

    pub(super) fn address(&mut self, token: u32) -> Result<Word, Error> {
        if self.p.dx.is_some() {
            let value = self.source(Register::from(token))?;
            let x = self.lane(self.t.float, value, 0)?;
            self.b.bitcast(self.t.int, None, x).map_err(|_| failure())
        } else if token == 0xf0e4_0800 {
            self.load(self.t.int, self.r.loop_counter)
        } else {
            let address = self.load(self.t.ivec4, self.r.address)?;
            self.lane(self.t.int, address, (token >> 16) & 3)
        }
    }

    fn indexed(&mut self, base: usize, token: u32, count: i32) -> Result<(Word, Word), Error> {
        let address = self.address(token)?;
        let base = self.int(base as i32);
        let at = self
            .b
            .i_add(self.t.int, None, base, address)
            .map_err(|_| failure())?;
        let (zero, last) = (self.int(0), self.int(count - 1));
        let low = self
            .b
            .s_greater_than_equal(self.t.boolean, None, at, zero)
            .map_err(|_| failure())?;
        let high = self
            .b
            .s_less_than_equal(self.t.boolean, None, at, last)
            .map_err(|_| failure())?;
        let inside = self
            .b
            .logical_and(self.t.boolean, None, low, high)
            .map_err(|_| failure())?;
        let clamped = self.glsl(self.t.int, spirv::GlslStd450Op::SClamp, &[at, zero, last])?;
        Ok((clamped, inside))
    }

    fn relative_read(
        &mut self,
        class: StorageClass,
        base: Word,
        prefix: &[Word],
        index: usize,
        token: u32,
        count: i32,
    ) -> Result<Word, Error> {
        let (at, inside) = self.indexed(index, token, count)?;
        let mut indexes = prefix.to_vec();
        indexes.push(at);
        let pointer = self.chain(self.t.vec4, class, base, &indexes)?;
        let value = self.load(self.t.vec4, pointer)?;
        let zero = self.vec4([0.; 4]);
        let inside = self
            .b
            .composite_construct(self.t.bvec4, None, [inside; 4])
            .map_err(|_| failure())?;
        self.select(self.t.vec4, inside, value, zero)
    }

    pub(super) fn source(&mut self, a: Register) -> Result<Word, Error> {
        self.operand(a, false)
    }

    pub(super) fn operand(&mut self, a: Register, integer: bool) -> Result<Word, Error> {
        let index = a.index();
        let base = match a.kind() {
            0 => {
                let &variable = self.r.temps.get(&index).ok_or_else(failure)?;
                self.load(self.t.vec4, variable)?
            }
            1 => {
                if let Some(token) = a.relative {
                    let inputs = self.r.inputs;
                    self.relative_read(
                        StorageClass::Private,
                        inputs,
                        &[],
                        index,
                        token,
                        self.r.input_count as i32,
                    )?
                } else {
                    let at = self.int(index as i32);
                    let pointer =
                        self.chain(self.t.vec4, StorageClass::Private, self.r.inputs, &[at])?;
                    self.load(self.t.vec4, pointer)?
                }
            }
            2 => {
                let member = self.uint(BLOCK_CONSTANTS);
                let block = self.r.block;
                if let Some(token) = a.relative.filter(|_| self.p.dx.is_some()) {
                    self.relative_constant(index, token)?
                } else if let Some(token) = a.relative {
                    if !self.p.relative_constants {
                        return Err(failure());
                    }
                    self.relative_read(
                        StorageClass::Uniform,
                        block,
                        &[member],
                        index,
                        token,
                        CONSTANTS,
                    )?
                } else {
                    let packed = self
                        .uniforms
                        .iter()
                        .position(|&r| usize::from(r) == index)
                        .ok_or_else(failure)?;
                    let at = self.int(packed as i32);
                    let pointer =
                        self.chain(self.t.vec4, StorageClass::Uniform, block, &[member, at])?;
                    self.load(self.t.vec4, pointer)?
                }
            }
            IMMEDIATE => {
                let bits = *self.p.immediates.get(&index).ok_or_else(failure)?;
                let lanes = bits.map(|b| self.scalar(self.t.float, b));
                self.vector(self.t.vec4, lanes)
            }
            INDEXABLE | IMMEDIATE_BUFFER => self.indexable(a)?,
            THIS | INTERFACE_TABLE => self.class_instance(a)?,
            COMPUTE_INPUT => self.compute_input(index)?,
            GEOMETRY_INPUT if self.p.stage == Stage::Geometry => self.geometry_input(index)?,
            PRIMITIVE_ID
                if matches!(self.p.stage, Stage::Geometry | Stage::Hull | Stage::Domain) =>
            {
                self.primitive_input(index)?
            }
            CONTROL_POINT_INPUT | CONTROL_POINT_OUTPUT | PATCH_CONSTANT | TESS_SYSTEM
                if matches!(self.p.stage, Stage::Hull | Stage::Domain) =>
            {
                self.tessellation_input(a)?
            }
            COVERAGE_INPUT => {
                let mask = self.coverage_mask()?;
                let mask = self
                    .b
                    .bitcast(self.t.float, None, mask)
                    .map_err(|_| failure())?;
                self.splat(self.t.vec4, mask)?
            }
            // D3D9 VPOS uses integer centers.
            17 if index == 0 && self.p.stage == Stage::Fragment => {
                let coord = self.coord()?;
                let xy = self.shuffle(self.t.vec2, coord, coord, &[0, 1])?;
                let floor = self.glsl(self.t.vec2, spirv::GlslStd450Op::Floor, &[xy])?;
                let zero = self.vec4([0.; 4]);
                self.shuffle(self.t.vec4, floor, zero, &[0, 1, 2, 3])?
            }
            17 if index == 1 && self.p.stage == Stage::Fragment => {
                let front = match self.r.front {
                    Some(front) => front,
                    None => {
                        let front = self.builtin(
                            self.t.boolean,
                            StorageClass::Input,
                            spirv::BuiltIn::FrontFacing,
                        );
                        self.r.front = Some(front);
                        front
                    }
                };
                let front = self.load(self.t.boolean, front)?;
                let (one, minus) = (self.vec4([1.; 4]), self.vec4([-1.; 4]));
                let front = self
                    .b
                    .composite_construct(self.t.bvec4, None, [front; 4])
                    .map_err(|_| failure())?;
                self.select(self.t.vec4, front, one, minus)?
            }
            _ => return Err(failure()),
        };
        let lanes: Vec<u32> = (0..4).map(|k| (a.swizzle() >> (2 * k)) & 3).collect();
        let value = if lanes == [0, 1, 2, 3] {
            base
        } else {
            self.shuffle(self.t.vec4, base, base, &lanes)?
        };
        let negate =
            |e: &mut Self, value| e.b.f_negate(e.t.vec4, None, value).map_err(|_| failure());
        match (a.token >> 24) & 15 {
            0 => Ok(value),
            1 if integer && self.p.dx.is_some() => {
                let bits = self
                    .b
                    .bitcast(self.t.ivec4, None, value)
                    .map_err(|_| failure())?;
                let negated = self
                    .b
                    .s_negate(self.t.ivec4, None, bits)
                    .map_err(|_| failure())?;
                self.b
                    .bitcast(self.t.vec4, None, negated)
                    .map_err(|_| failure())
            }
            1 => negate(self, value),
            11 => self.glsl(self.t.vec4, spirv::GlslStd450Op::FAbs, &[value]),
            12 => {
                let absolute = self.glsl(self.t.vec4, spirv::GlslStd450Op::FAbs, &[value])?;
                negate(self, absolute)
            }
            _ => Err(failure()),
        }
    }

    fn relative_constant(&mut self, index: usize, token: u32) -> Result<Word, Error> {
        let bindings = &self.p.dx.as_ref().ok_or_else(failure)?.constants;
        let [buffer, vector] = bindings.get(index).copied().flatten().ok_or_else(failure)?;
        let first = bindings
            .iter()
            .position(|v| *v == Some([buffer, 0]))
            .ok_or_else(failure)?;
        let count = bindings
            .iter()
            .filter(|v| v.is_some_and(|v| v[0] == buffer))
            .count();
        let packed = self
            .uniforms
            .iter()
            .position(|&r| usize::from(r) == first)
            .ok_or_else(failure)?;
        let contiguous = (0..count)
            .all(|k| self.uniforms.get(packed + k).map(|&r| usize::from(r)) == Some(first + k));
        if !contiguous {
            return Err(failure());
        }
        let (block, member) = (self.r.block, self.uint(BLOCK_CONSTANTS));
        let (at, inside) = self.indexed(vector as usize, token, count as i32)?;
        let base = self.int(packed as i32);
        let at = self
            .b
            .i_add(self.t.int, None, at, base)
            .map_err(|_| failure())?;
        let pointer = self.chain(self.t.vec4, StorageClass::Uniform, block, &[member, at])?;
        let value = self.load(self.t.vec4, pointer)?;
        let zero = self.vec4([0.; 4]);
        let inside = self
            .b
            .composite_construct(self.t.bvec4, None, [inside; 4])
            .map_err(|_| failure())?;
        self.select(self.t.vec4, inside, value, zero)
    }

    fn indexable_element(&mut self, a: Register) -> Result<(Word, Word, Word), Error> {
        let (array, count, offset) = if a.kind() == IMMEDIATE_BUFFER {
            let (array, count) = self.dx.immediate.ok_or_else(failure)?;
            (array, count, a.index())
        } else {
            let (first, _) = self.p.indexable(a.index()).ok_or_else(failure)?;
            let &(array, count) = self.r.indexables.get(&first).ok_or_else(failure)?;
            (array, count, a.index() - first)
        };
        let (at, inside) = match a.relative {
            Some(token) => self.indexed(offset, token, count as i32)?,
            None => (self.int(offset as i32), self.boolean(true)),
        };
        Ok((array, at, inside))
    }

    fn indexable(&mut self, a: Register) -> Result<Word, Error> {
        let (array, at, inside) = self.indexable_element(a)?;
        let pointer = self.chain(self.t.vec4, StorageClass::Private, array, &[at])?;
        let value = self.load(self.t.vec4, pointer)?;
        let zero = self.vec4([0.; 4]);
        let inside = self
            .b
            .composite_construct(self.t.bvec4, None, [inside; 4])
            .map_err(|_| failure())?;
        self.select(self.t.vec4, inside, value, zero)
    }

    fn coverage_mask(&mut self) -> Result<Word, Error> {
        if let Some(forced) = self.dx.forced {
            return self.load(self.t.uint, forced);
        }
        let variable = match self.r.coverage_in {
            Some(variable) => variable,
            None => {
                let one = self.uint(1);
                let array = self.b.type_array(self.t.uint, one);
                let variable = self.builtin(array, StorageClass::Input, spirv::BuiltIn::SampleMask);
                self.r.coverage_in = Some(variable);
                variable
            }
        };
        let zero = self.int(0);
        let pointer = self.chain(self.t.uint, StorageClass::Input, variable, &[zero])?;
        self.load(self.t.uint, pointer)
    }

    pub(super) fn coord(&mut self) -> Result<Word, Error> {
        let coord = match self.r.coord {
            Some(coord) => coord,
            None => {
                let coord =
                    self.builtin(self.t.vec4, StorageClass::Input, spirv::BuiltIn::FragCoord);
                self.r.coord = Some(coord);
                coord
            }
        };
        self.load(self.t.vec4, coord)
    }

    pub(super) fn masked_store(
        &mut self,
        ty: Word,
        pointer: Word,
        value: Word,
        mask: u8,
        guard: Option<Word>,
    ) -> Result<(), Error> {
        if mask == 15 && guard.is_none() {
            return self.store(pointer, value);
        }
        let old = self.load(ty, pointer)?;
        let merged = if let Some(guard) = guard {
            let lanes = self.restrict(guard, mask)?;
            self.select(ty, lanes, value, old)?
        } else {
            let pick: Vec<u32> = (0..4)
                .map(|k| if mask & (1 << k) != 0 { 4 + k } else { k })
                .collect();
            self.shuffle(ty, old, value, &pick)?
        };
        self.store(pointer, merged)
    }

    pub(super) fn write(
        &mut self,
        i: &Instruction,
        mut value: Word,
        guard: Option<Word>,
    ) -> Result<(), Error> {
        let a = i.operands[0];
        if a.token & SATURATE != 0 {
            let (zero, one) = (self.vec4([0.; 4]), self.vec4([1.; 4]));
            value = self.glsl(
                self.t.vec4,
                spirv::GlslStd450Op::FClamp,
                &[value, zero, one],
            )?;
        }
        let index = a.index();
        let (pointer, mask) = match a.kind() {
            0 => (*self.r.temps.get(&index).ok_or_else(failure)?, a.mask()),
            INDEXABLE => {
                let (array, at, inside) = self.indexable_element(a)?;
                return self.when(inside, |e| {
                    let pointer = e.chain(e.t.vec4, StorageClass::Private, array, &[at])?;
                    e.masked_store(e.t.vec4, pointer, value, a.mask(), guard)
                });
            }
            PATCH_CONSTANT if self.p.stage == Stage::Hull => {
                return self.patch_write(a, value, guard);
            }
            6 if matches!(
                self.p.stage,
                Stage::Vertex | Stage::Geometry | Stage::Hull | Stage::Domain
            ) =>
            {
                let count = self.r.output_count as i32;
                if let Some(token) = a.relative {
                    let (at, inside) = self.indexed(index, token, count)?;
                    let outputs = self.r.outputs;
                    return self.when(inside, |e| {
                        let pointer = e.chain(e.t.vec4, StorageClass::Private, outputs, &[at])?;
                        e.masked_store(e.t.vec4, pointer, value, a.mask(), guard)
                    });
                }
                if index as i32 >= count {
                    return Err(failure());
                }
                let at = self.int(index as i32);
                let outputs = self.r.outputs;
                (
                    self.chain(self.t.vec4, StorageClass::Private, outputs, &[at])?,
                    a.mask(),
                )
            }
            8 if self.p.stage == Stage::Fragment && index < 8 => {
                if index == 0 && self.p.dx.is_none() {
                    self.mark_colored(a.mask(), guard)?;
                }
                (self.r.colors[index], a.mask())
            }
            9 if self.p.stage == Stage::Fragment => (self.r.depth, 1),
            COVERAGE_OUTPUT if self.p.stage == Stage::Fragment => (self.r.coverage, 1),
            _ => return Err(failure()),
        };
        self.masked_store(self.t.vec4, pointer, value, mask, guard)
    }

    fn mark_colored(&mut self, mask: u8, guard: Option<Word>) -> Result<(), Error> {
        let written = if let Some(guard) = guard {
            let lanes = self.restrict(guard, mask)?;
            let any = self
                .b
                .any(self.t.boolean, None, lanes)
                .map_err(|_| failure())?;
            let before = self.load(self.t.boolean, self.r.colored)?;
            self.b
                .logical_or(self.t.boolean, None, before, any)
                .map_err(|_| failure())?
        } else {
            self.boolean(true)
        };
        self.store(self.r.colored, written)
    }

    pub(super) fn predicate_store(
        &mut self,
        value: Word,
        mask: u8,
        guard: Option<Word>,
    ) -> Result<(), Error> {
        let predicate = self.r.predicate;
        self.masked_store(self.t.bvec4, predicate, value, mask, guard)
    }

    pub(super) fn address_store(
        &mut self,
        value: Word,
        mask: u8,
        guard: Option<Word>,
    ) -> Result<(), Error> {
        let address = self.r.address;
        self.masked_store(self.t.ivec4, address, value, mask, guard)
    }
}
