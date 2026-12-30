use super::{Emitter, failure, flow::Frame};
use crate::bytecode::{Error, Instruction, Opcode, Stage};
use rspirv::dr::Operand;
use rspirv::spirv::{FunctionControl, GlslStd450Op as GLOp, ImageOperands, Word};
use std::collections::BTreeMap;

impl Emitter<'_> {
    pub(super) fn compare(
        &mut self,
        ty: Word,
        control: u32,
        a: Word,
        b: Word,
    ) -> Result<Word, Error> {
        let builder = &mut self.b;
        match control {
            1 => builder.f_ord_greater_than(ty, None, a, b),
            2 => builder.f_ord_equal(ty, None, a, b),
            3 => builder.f_ord_greater_than_equal(ty, None, a, b),
            4 => builder.f_ord_less_than(ty, None, a, b),
            5 => builder.f_unord_not_equal(ty, None, a, b),
            6 => builder.f_ord_less_than_equal(ty, None, a, b),
            _ => return Err(failure()),
        }
        .map_err(|_| failure())
    }

    pub(super) fn routine_ids(&mut self) -> BTreeMap<usize, Word> {
        self.p
            .routines
            .labels
            .keys()
            .map(|&label| (label, self.b.id()))
            .collect()
    }

    pub(super) fn begin_routine(&mut self, id: Word, procedure: Word) -> Result<(), Error> {
        self.b
            .begin_function(self.t.void, Some(id), FunctionControl::NONE, procedure)
            .map_err(|_| failure())?;
        self.b.begin_block(None).map_err(|_| failure())?;
        Ok(())
    }

    pub(super) fn end_routine(&mut self) -> Result<(), Error> {
        self.b.ret().map_err(|_| failure())?;
        self.b.end_function().map_err(|_| failure())
    }

    pub(super) fn subroutines(
        &mut self,
        procedure: Word,
        routines: &BTreeMap<usize, Word>,
    ) -> Result<(), Error> {
        for (label, range) in &self.p.routines.labels {
            self.begin_routine(routines[label], procedure)?;
            self.body(&self.p.code[range.clone()], routines)?;
            self.end_routine()?;
        }
        Ok(())
    }

    pub(super) fn body(
        &mut self,
        code: &[Instruction],
        routines: &BTreeMap<usize, Word>,
    ) -> Result<(), Error> {
        use Opcode::*;
        let mut frames: Vec<Frame> = Vec::new();
        for (n, i) in code.iter().enumerate() {
            if matches!(i.op, Nop | Dcl | Def | DefI | DefB | Ret | Label) {
                continue;
            }
            let guard = self.guard(i)?;
            let mut sources = [None; 5];
            if !matches!(i.op, If | BreakP | Call | CallNz | Loop | Rep | TexKill) {
                for (k, source) in sources.iter_mut().enumerate().take(i.count) {
                    if i.value_source(k) && i.operands[k].kind() != 10 {
                        *source = Some(self.read(i, k)?);
                    }
                }
            }
            if !self.flow(i, &sources, &mut frames, routines, &code[n + 1..])? {
                self.instruction(i, &sources, guard)?;
            }
        }
        if frames.is_empty() {
            Ok(())
        } else {
            Err(failure())
        }
    }

    fn read(&mut self, i: &Instruction, k: usize) -> Result<Word, Error> {
        let mut a = i.operands[k];
        // A packed half's sign is its bit 15, not the register's bit 31.
        let half = i.op == Opcode::F16ToF32 && (a.token >> 24) & 15 == 1;
        if half {
            a.token &= !0x0f00_0000;
        }
        let value = self.operand(a, i.op.signed_sources())?;
        if !half {
            return Ok(value);
        }
        let sign = self.uint(0x8000);
        let sign = self.vector(self.t.uvec4, [sign; 4]);
        let bits = self
            .b
            .bitcast(self.t.uvec4, None, value)
            .map_err(|_| failure())?;
        let flipped = self
            .b
            .bitwise_xor(self.t.uvec4, None, bits, sign)
            .map_err(|_| failure())?;
        self.b
            .bitcast(self.t.vec4, None, flipped)
            .map_err(|_| failure())
    }

    fn instruction(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
        guard: Option<Word>,
    ) -> Result<(), Error> {
        use Opcode::*;
        let mask = i.operands[0].mask();
        match i.op {
            SetP => {
                let (s1, s2) = (
                    sources[1].ok_or_else(failure)?,
                    sources[2].ok_or_else(failure)?,
                );
                let value = self.compare(self.t.bvec4, (i.token >> 16) & 7, s1, s2)?;
                self.predicate_store(value, mask, guard)
            }
            MovA => {
                let value = self.address_value(sources[1].ok_or_else(failure)?)?;
                self.address_store(value, mask, guard)
            }
            TexKill => self.texture_kill(i, guard),
            RawStore | StructuredStore | TypedStore if self.p.dx.is_some() => {
                self.memory_store(i, sources)
            }
            ImageStore if self.p.dx.is_some() => self.image_store(i, sources),
            Barrier if self.p.dx.is_some() => self.memory_barrier(i),
            Emit | Cut if self.p.stage == Stage::Geometry => self.geometry_emit(i),
            _ => {
                let value = self.expression(i, sources)?;
                self.write(i, value, guard)?;
                match i.status {
                    Some(status) => self.write_status(i, status, guard),
                    None => Ok(()),
                }
            }
        }
    }

    /// `thufur_address`: rounded away from zero, or 512 out of range.
    fn address_value(&mut self, value: Word) -> Result<Word, Error> {
        let (low, high) = (self.vec4([-256.; 4]), self.vec4([256.; 4]));
        let above = self
            .b
            .f_ord_greater_than_equal(self.t.bvec4, None, value, low)
            .map_err(|_| failure())?;
        let below = self
            .b
            .f_ord_less_than_equal(self.t.bvec4, None, value, high)
            .map_err(|_| failure())?;
        let inside = self
            .b
            .logical_and(self.t.bvec4, None, above, below)
            .map_err(|_| failure())?;
        let magnitude = self.glsl(self.t.vec4, GLOp::FAbs, &[value])?;
        let half = self.vec4([0.5; 4]);
        let magnitude = self.add(magnitude, half)?;
        let magnitude = self.glsl(self.t.vec4, GLOp::Floor, &[magnitude])?;
        let sign = self.glsl(self.t.vec4, GLOp::FSign, &[value])?;
        let rounded = self.multiply(magnitude, sign)?;
        let integer = self
            .b
            .convert_f_to_s(self.t.ivec4, None, rounded)
            .map_err(|_| failure())?;
        let far = self.int(512);
        let far = self.vector(self.t.ivec4, [far; 4]);
        self.select(self.t.ivec4, inside, integer, far)
    }

    /// TEXKILL marks the fragment if any of its XYZ is negative; the kill
    /// waits for the end, after derivatives and sampling.
    fn texture_kill(&mut self, i: &Instruction, guard: Option<Word>) -> Result<(), Error> {
        let mut operand = i.operands[0];
        operand.token = (operand.token & !0x00ff_0000) | 0x00e4_0000;
        operand.index = None;
        let value = self.source(operand)?;
        let zero = self.vec4([0.; 4]);
        let negative = self
            .b
            .f_ord_less_than(self.t.bvec4, None, value, zero)
            .map_err(|_| failure())?;
        let negative = match guard {
            Some(guard) => self
                .b
                .logical_and(self.t.bvec4, None, negative, guard)
                .map_err(|_| failure())?,
            None => negative,
        };
        let no = self.boolean(false);
        let none = self.vector(self.t.bvec4, [no; 4]);
        let xyz = self.shuffle(self.t.bvec4, negative, none, &[0, 1, 2, 4])?;
        let any = self
            .b
            .any(self.t.boolean, None, xyz)
            .map_err(|_| failure())?;
        let killed = self.load(self.t.boolean, self.r.killed)?;
        let killed = self
            .b
            .logical_or(self.t.boolean, None, killed, any)
            .map_err(|_| failure())?;
        self.store(self.r.killed, killed)
    }

    pub(super) fn add(&mut self, a: Word, b: Word) -> Result<Word, Error> {
        self.b.f_add(self.t.vec4, None, a, b).map_err(|_| failure())
    }

    pub(super) fn multiply(&mut self, a: Word, b: Word) -> Result<Word, Error> {
        self.b.f_mul(self.t.vec4, None, a, b).map_err(|_| failure())
    }

    fn x(&mut self, value: Word) -> Result<Word, Error> {
        self.lane(self.t.float, value, 0)
    }

    fn choose(&mut self, condition: Word, value: Word, other: Word) -> Result<Word, Error> {
        self.select(self.t.float, condition, value, other)
    }

    fn is_zero(&mut self, value: Word) -> Result<Word, Error> {
        let zero = self.float(0.);
        self.b
            .f_ord_equal(self.t.boolean, None, value, zero)
            .map_err(|_| failure())
    }

    fn dot(&mut self, ty: Word, a: Word, b: Word, lanes: &[u32]) -> Result<Word, Error> {
        let a = self.shuffle(ty, a, a, lanes)?;
        let b = self.shuffle(ty, b, b, lanes)?;
        self.b.dot(self.t.float, None, a, b).map_err(|_| failure())
    }

    fn step(&mut self, ones: Word) -> Result<Word, Error> {
        let (zero, one) = (self.vec4([0.; 4]), self.vec4([1.; 4]));
        self.select(self.t.vec4, ones, one, zero)
    }

    fn expression(&mut self, i: &Instruction, sources: &[Option<Word>; 5]) -> Result<Word, Error> {
        use Opcode::*;
        let source = |k: usize| sources[k].ok_or_else(failure);
        let vec4 = self.t.vec4;
        let float = self.t.float;
        Ok(match i.op {
            Mov => source(1)?,
            Add => self.add(source(1)?, source(2)?)?,
            Mul => self.multiply(source(1)?, source(2)?)?,
            Dp2Add => {
                let dot = self.dot(self.t.vec2, source(1)?, source(2)?, &[0, 1])?;
                let z = self.x(source(3)?)?;
                let value = self.b.f_add(float, None, dot, z).map_err(|_| failure())?;
                self.splat(vec4, value)?
            }
            Dp3 => {
                let dot = self.dot(self.t.vec3, source(1)?, source(2)?, &[0, 1, 2])?;
                self.splat(vec4, dot)?
            }
            Dp4 => {
                let dot = self
                    .b
                    .dot(float, None, source(1)?, source(2)?)
                    .map_err(|_| failure())?;
                self.splat(vec4, dot)?
            }
            Frc => self.glsl(vec4, GLOp::Fract, &[source(1)?])?,
            _ if self.p.dx.is_some() => return self.dx_expression(i, sources),
            Sub => self
                .b
                .f_sub(vec4, None, source(1)?, source(2)?)
                .map_err(|_| failure())?,
            Mad => {
                let product = self.multiply(source(1)?, source(2)?)?;
                self.add(product, source(3)?)?
            }
            Rcp | Rsq => {
                let x = self.x(source(1)?)?;
                let zero = self.is_zero(x)?;
                let value = if i.op == Rcp {
                    let one = self.float(1.);
                    self.b.f_div(float, None, one, x).map_err(|_| failure())?
                } else {
                    let magnitude = self.glsl(float, GLOp::FAbs, &[x])?;
                    self.glsl(float, GLOp::InverseSqrt, &[magnitude])?
                };
                let infinity = self.float(f32::INFINITY);
                let value = self.choose(zero, infinity, value)?;
                self.splat(vec4, value)?
            }
            Min => self.glsl(vec4, GLOp::FMin, &[source(1)?, source(2)?])?,
            Max => self.glsl(vec4, GLOp::FMax, &[source(1)?, source(2)?])?,
            Slt | Sge => {
                let control = if i.op == Slt { 4 } else { 3 };
                let ones = self.compare(self.t.bvec4, control, source(1)?, source(2)?)?;
                self.step(ones)?
            }
            SinCos => {
                let x = self.x(source(1)?)?;
                let cos = self.glsl(float, GLOp::Cos, &[x])?;
                let sin = self.glsl(float, GLOp::Sin, &[x])?;
                let zero = self.float(0.);
                self.b
                    .composite_construct(vec4, None, [cos, sin, zero, zero])
                    .map_err(|_| failure())?
            }
            Abs => self.glsl(vec4, GLOp::FAbs, &[source(1)?])?,
            Lrp => self.glsl(vec4, GLOp::FMix, &[source(3)?, source(2)?, source(1)?])?,
            Exp | ExpP => {
                let x = self.x(source(1)?)?;
                let value = self.glsl(float, GLOp::Exp2, &[x])?;
                self.splat(vec4, value)?
            }
            Log | LogP => {
                let x = self.x(source(1)?)?;
                let magnitude = self.glsl(float, GLOp::FAbs, &[x])?;
                let zero = self.is_zero(magnitude)?;
                let log = self.glsl(float, GLOp::Log2, &[magnitude])?;
                let lowest = self.float(-f32::MAX);
                let value = self.choose(zero, lowest, log)?;
                self.splat(vec4, value)?
            }
            Lit => self.lit(source(1)?)?,
            Dst => {
                let (s1, s2) = (source(1)?, source(2)?);
                let y1 = self.lane(float, s1, 1)?;
                let y2 = self.lane(float, s2, 1)?;
                let y = self.b.f_mul(float, None, y1, y2).map_err(|_| failure())?;
                let z = self.lane(float, s1, 2)?;
                let w = self.lane(float, s2, 3)?;
                let one = self.float(1.);
                self.b
                    .composite_construct(vec4, None, [one, y, z, w])
                    .map_err(|_| failure())?
            }
            Pow => {
                let x = self.x(source(1)?)?;
                let y = self.x(source(2)?)?;
                let magnitude = self.glsl(float, GLOp::FAbs, &[x])?;
                let value = self.glsl(float, GLOp::Pow, &[magnitude, y])?;
                self.splat(vec4, value)?
            }
            Crs => {
                let vec3 = self.t.vec3;
                let (s1, s2) = (source(1)?, source(2)?);
                let a = self.shuffle(vec3, s1, s1, &[0, 1, 2])?;
                let b = self.shuffle(vec3, s2, s2, &[0, 1, 2])?;
                let cross = self.glsl(vec3, GLOp::Cross, &[a, b])?;
                let zero = self.vec4([0.; 4]);
                self.shuffle(vec4, cross, zero, &[0, 1, 2, 3])?
            }
            Sgn => self.glsl(vec4, GLOp::FSign, &[source(1)?])?,
            Nrm => {
                let s1 = source(1)?;
                let squared = self.dot(self.t.vec3, s1, s1, &[0, 1, 2])?;
                let zero = self.is_zero(squared)?;
                let inverse = self.glsl(float, GLOp::InverseSqrt, &[squared])?;
                let largest = self.float(f32::MAX);
                let scale = self.choose(zero, largest, inverse)?;
                self.b
                    .vector_times_scalar(vec4, None, s1, scale)
                    .map_err(|_| failure())?
            }
            Cmp => {
                let zero = self.vec4([0.; 4]);
                let chosen = self
                    .b
                    .f_ord_greater_than_equal(self.t.bvec4, None, source(1)?, zero)
                    .map_err(|_| failure())?;
                self.select(vec4, chosen, source(2)?, source(3)?)?
            }
            Dsx | Dsy if self.p.stage == Stage::Fragment => if i.op == Dsx {
                self.b.d_pdx(vec4, None, source(1)?)
            } else {
                self.b.d_pdy(vec4, None, source(1)?)
            }
            .map_err(|_| failure())?,
            TexLd | TexLdl | TexLdd => self.sample(i, sources)?,
            _ => return Err(failure()),
        })
    }

    fn lit(&mut self, value: Word) -> Result<Word, Error> {
        let float = self.t.float;
        let x = self.x(value)?;
        let y = self.lane(float, value, 1)?;
        let w = self.lane(float, value, 3)?;
        let (zero, one) = (self.float(0.), self.float(1.));
        let lit = self
            .b
            .f_ord_greater_than(self.t.boolean, None, x, zero)
            .map_err(|_| failure())?;
        let lit_y = self
            .b
            .f_ord_greater_than(self.t.boolean, None, y, zero)
            .map_err(|_| failure())?;
        let specular = self
            .b
            .logical_and(self.t.boolean, None, lit, lit_y)
            .map_err(|_| failure())?;
        let (low, high) = (self.float(-127.9961), self.float(127.9961));
        let exponent = self.glsl(float, GLOp::FClamp, &[w, low, high])?;
        let power = self.glsl(float, GLOp::Pow, &[y, exponent])?;
        let diffuse = self.choose(lit, x, zero)?;
        let specular = self.choose(specular, power, zero)?;
        self.b
            .composite_construct(self.t.vec4, None, [one, diffuse, specular, one])
            .map_err(|_| failure())
    }

    fn sample(&mut self, i: &Instruction, sources: &[Option<Word>; 5]) -> Result<Word, Error> {
        let a = i.operands;
        let unit = u8::try_from(a[2].index()).map_err(|_| failure())?;
        let &(variable, sampled, kind) = self.r.samplers.get(&unit).ok_or_else(failure)?;
        let image = self.load(sampled, variable)?;
        let s1 = sources[1].ok_or_else(failure)?;
        let float = self.t.float;
        let (ty, lanes): (Word, &[u32]) = if kind == 2 {
            (self.t.vec2, &[0, 1])
        } else {
            (self.t.vec3, &[0, 1, 2])
        };
        let control = if i.op == Opcode::TexLd {
            (i.token >> 16) & 255
        } else {
            0
        };
        let w = self.lane(float, s1, 3)?;
        let coordinates = match control {
            0 | 2 => s1,
            1 => {
                let w = self.splat(self.t.vec4, w)?;
                self.b
                    .f_div(self.t.vec4, None, s1, w)
                    .map_err(|_| failure())?
            }
            _ => return Err(failure()),
        };
        let reference = if self.compared & 1 << unit != 0 {
            let z = self.lane(float, coordinates, 2)?;
            let (zero, one) = (self.float(0.), self.float(1.));
            Some(self.glsl(float, GLOp::FClamp, &[z, zero, one])?)
        } else {
            None
        };
        let coordinates = self.shuffle(ty, coordinates, coordinates, lanes)?;
        let vec4 = self.t.vec4;
        let (operands, arguments): (Option<ImageOperands>, Vec<Word>) = match i.op {
            Opcode::TexLdl => (Some(ImageOperands::LOD), vec![w]),
            Opcode::TexLdd => {
                let (s3, s4) = (
                    sources[3].ok_or_else(failure)?,
                    sources[4].ok_or_else(failure)?,
                );
                let dx = self.shuffle(ty, s3, s3, lanes)?;
                let dy = self.shuffle(ty, s4, s4, lanes)?;
                (Some(ImageOperands::GRAD), vec![dx, dy])
            }
            _ if self.p.stage != Stage::Fragment => {
                (Some(ImageOperands::LOD), vec![self.float(0.)])
            }
            _ if control == 2 => (Some(ImageOperands::BIAS), vec![w]),
            _ => (None, Vec::new()),
        };
        let explicit = operands.is_some_and(|o| o != ImageOperands::BIAS);
        let arguments = arguments.into_iter().map(Operand::IdRef);
        let value = match (reference, explicit) {
            (None, true) => self.b.image_sample_explicit_lod(
                vec4,
                None,
                image,
                coordinates,
                operands.unwrap_or(ImageOperands::NONE),
                arguments,
            ),
            (None, false) => self.b.image_sample_implicit_lod(
                vec4,
                None,
                image,
                coordinates,
                operands,
                arguments,
            ),
            (Some(reference), true) => self.b.image_sample_dref_explicit_lod(
                float,
                None,
                image,
                coordinates,
                reference,
                operands.unwrap_or(ImageOperands::NONE),
                arguments,
            ),
            (Some(reference), false) => self.b.image_sample_dref_implicit_lod(
                float,
                None,
                image,
                coordinates,
                reference,
                operands,
                arguments,
            ),
        }
        .map_err(|_| failure())?;
        let value = if reference.is_some() {
            let one = self.float(1.);
            self.b
                .composite_construct(vec4, None, [value, value, value, one])
                .map_err(|_| failure())?
        } else {
            value
        };
        let swizzle: Vec<u32> = (0..4).map(|k| (a[2].swizzle() >> (2 * k)) & 3).collect();
        self.shuffle(vec4, value, value, &swizzle)
    }
}
