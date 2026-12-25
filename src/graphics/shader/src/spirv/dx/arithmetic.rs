//! SM4 and SM5 arithmetic on float vectors whose integers are their bits,
//! with the D3D results the Metal emitter gives (metal/arithmetic.rs):
//! saturating float to integer conversions, shifts by the low five bits,
//! all ones from an unsigned division by zero and from comparisons.
use crate::bytecode::{Error, Instruction, Opcode, Stage};
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{Capability, GlslStd450Op as GLOp, Word};

impl Emitter<'_> {
    pub(in crate::spirv::dx) fn cast(&mut self, ty: Word, value: Word) -> Result<Word, Error> {
        self.b.bitcast(ty, None, value).map_err(|_| failure())
    }

    fn unsigned(&mut self, value: Word) -> Result<Word, Error> {
        self.cast(self.t.uvec4, value)
    }

    fn signed(&mut self, value: Word) -> Result<Word, Error> {
        self.cast(self.t.ivec4, value)
    }

    pub(super) fn bits(&mut self, value: Word) -> Result<Word, Error> {
        self.cast(self.t.vec4, value)
    }

    pub(super) fn uvec(&mut self, value: u32) -> Word {
        let lane = self.uint(value);
        self.vector(self.t.uvec4, [lane; 4])
    }

    /// All ones where `condition` holds, else zero, as float bits.
    pub(super) fn mask(&mut self, condition: Word) -> Result<Word, Error> {
        let (all, none) = (self.uvec(u32::MAX), self.uvec(0));
        let value = self.select(self.t.uvec4, condition, all, none)?;
        self.bits(value)
    }

    /// The low five bits of each lane, a shift's or a bit field's.
    fn five(&mut self, value: Word) -> Result<Word, Error> {
        let low = self.uvec(31);
        self.b
            .bitwise_and(self.t.uvec4, None, value, low)
            .map_err(|_| failure())
    }

    pub(in crate::spirv::dx) fn zero_lanes(&mut self, value: Word) -> Result<Word, Error> {
        let zero = self.uvec(0);
        self.b
            .i_equal(self.t.bvec4, None, value, zero)
            .map_err(|_| failure())
    }

    /// `ftoi` and `ftou`: NaN gives 0, and values past the range its ends.
    fn float_to_integer(&mut self, value: Word, signed: bool) -> Result<Word, Error> {
        let vec4 = self.t.vec4;
        let nan = self
            .b
            .is_nan(self.t.bvec4, None, value)
            .map_err(|_| failure())?;
        let zero = self.vec4([0.; 4]);
        let value = self.select(vec4, nan, zero, value)?;
        // The largest floats below 2^31 and 2^32.
        let (low, high, top) = if signed {
            (-2_147_483_648., 2_147_483_520., i32::MAX as u32)
        } else {
            (0., 4_294_967_040., u32::MAX)
        };
        let (low, high) = (self.vec4([low; 4]), self.vec4([high; 4]));
        let clamped = self.glsl(vec4, GLOp::FClamp, &[value, low, high])?;
        let converted = if signed {
            let value = self
                .b
                .convert_f_to_s(self.t.ivec4, None, clamped)
                .map_err(|_| failure())?;
            self.unsigned(value)?
        } else {
            self.b
                .convert_f_to_u(self.t.uvec4, None, clamped)
                .map_err(|_| failure())?
        };
        let past = self
            .b
            .f_ord_greater_than(self.t.bvec4, None, value, high)
            .map_err(|_| failure())?;
        let top = self.uvec(top);
        let value = self.select(self.t.uvec4, past, top, converted)?;
        self.bits(value)
    }

    /// Each lane through `op`, a scalar operation on its unsigned bits.
    fn lanes(
        &mut self,
        value: Word,
        mut op: impl FnMut(&mut Self, Word) -> Result<Word, Error>,
    ) -> Result<Word, Error> {
        let bits = self.unsigned(value)?;
        let mut lanes = [0; 4];
        for (k, lane) in lanes.iter_mut().enumerate() {
            let x = self.lane(self.t.uint, bits, k as u32)?;
            *lane = op(self, x)?;
        }
        let value = self
            .b
            .composite_construct(self.t.uvec4, None, lanes)
            .map_err(|_| failure())?;
        self.bits(value)
    }

    /// The zero bits above each lane's highest one, all ones for 0.
    fn leading_zeros(&mut self, value: Word) -> Result<Word, Error> {
        let msb = self.glsl(self.t.ivec4, GLOp::FindUMsb, &[value])?;
        let msb = self.unsigned(msb)?;
        let top = self.uvec(31);
        let count = self
            .b
            .i_sub(self.t.uvec4, None, top, msb)
            .map_err(|_| failure())?;
        let zero = self.zero_lanes(value)?;
        let none = self.uvec(u32::MAX);
        let value = self.select(self.t.uvec4, zero, none, count)?;
        self.bits(value)
    }

    fn bit_field(&mut self, op: Opcode, s: [Word; 4]) -> Result<Word, Error> {
        let uvec4 = self.t.uvec4;
        let width = self.unsigned(s[0])?;
        let width = self.five(width)?;
        let offset = self.unsigned(s[1])?;
        let offset = self.five(offset)?;
        let value = self.unsigned(s[2])?;
        let one = self.uvec(1);
        let ones = self
            .b
            .shift_left_logical(uvec4, None, one, width)
            .map_err(|_| failure())?;
        let ones = self
            .b
            .i_sub(uvec4, None, ones, one)
            .map_err(|_| failure())?;
        let result = match op {
            Opcode::Ubfe => {
                let shifted = self
                    .b
                    .shift_right_logical(uvec4, None, value, offset)
                    .map_err(|_| failure())?;
                self.b
                    .bitwise_and(uvec4, None, shifted, ones)
                    .map_err(|_| failure())?
            }
            Opcode::Ibfe => {
                let ivec4 = self.t.ivec4;
                let thirty_two = self.uvec(32);
                let end = self
                    .b
                    .i_add(uvec4, None, width, offset)
                    .map_err(|_| failure())?;
                let left = self
                    .b
                    .i_sub(uvec4, None, thirty_two, end)
                    .map_err(|_| failure())?;
                let right = self
                    .b
                    .i_sub(uvec4, None, thirty_two, width)
                    .map_err(|_| failure())?;
                // Shifted in range only where the field ends below bit 32.
                let inside = self
                    .b
                    .u_less_than(self.t.bvec4, None, end, thirty_two)
                    .map_err(|_| failure())?;
                let zero = self.uvec(0);
                let left = self.select(uvec4, inside, left, zero)?;
                let right = self.select(uvec4, inside, right, offset)?;
                let raised = self
                    .b
                    .shift_left_logical(uvec4, None, value, left)
                    .map_err(|_| failure())?;
                let raised = self.signed(raised)?;
                let field = self
                    .b
                    .shift_right_arithmetic(ivec4, None, raised, right)
                    .map_err(|_| failure())?;
                let field = self.unsigned(field)?;
                let empty = self.zero_lanes(width)?;
                self.select(uvec4, empty, zero, field)?
            }
            _ => {
                let mask = self
                    .b
                    .shift_left_logical(uvec4, None, ones, offset)
                    .map_err(|_| failure())?;
                let base = self.unsigned(s[3])?;
                let kept = self.b.not(uvec4, None, mask).map_err(|_| failure())?;
                let kept = self
                    .b
                    .bitwise_and(uvec4, None, base, kept)
                    .map_err(|_| failure())?;
                let inserted = self
                    .b
                    .shift_left_logical(uvec4, None, value, offset)
                    .map_err(|_| failure())?;
                let inserted = self
                    .b
                    .bitwise_and(uvec4, None, inserted, mask)
                    .map_err(|_| failure())?;
                self.b
                    .bitwise_or(uvec4, None, kept, inserted)
                    .map_err(|_| failure())?
            }
        };
        self.bits(result)
    }

    /// GLSL interpolation takes a pointer to a varying, so evaluate each
    /// member of an indexed input range before selecting the requested one.
    fn evaluate(
        &mut self,
        i: &Instruction,
        value: Word,
        control: Option<Word>,
    ) -> Result<Word, Error> {
        self.b.capability(Capability::InterpolationFunction);
        let input = i.operands[1];
        let relative = input.relative.map(|t| self.address(t)).transpose()?;
        let (op, argument) = match i.op {
            Opcode::EvalCentroid => (GLOp::InterpolateAtCentroid, None),
            Opcode::EvalSampleIndex => {
                let index = self.unsigned_x(control.ok_or_else(failure)?)?;
                if self.dx.forced.is_some() {
                    // The pass itself has one sample.
                    let count = self.control(crate::spirv::DX_SAMPLES)?;
                    let position = self.sample_position(count, index)?;
                    let offset = self.shuffle(self.t.vec2, position, position, &[0, 1])?;
                    (GLOp::InterpolateAtOffset, Some(offset))
                } else {
                    (GLOp::InterpolateAtSample, Some(index))
                }
            }
            _ => {
                // Snapped offsets are signed four-bit sixteenths of a pixel.
                let raw = self.signed(control.ok_or_else(failure)?)?;
                let (zero, four) = (self.int(0), self.int(4));
                let xy = self
                    .b
                    .bit_field_s_extract(self.t.ivec4, None, raw, zero, four)
                    .map_err(|_| failure())?;
                let xy = self
                    .b
                    .convert_s_to_f(self.t.vec4, None, xy)
                    .map_err(|_| failure())?;
                let scale = self.float(1. / 16.);
                let xy = self.shuffle(self.t.vec2, xy, xy, &[0, 1])?;
                let offset = self
                    .b
                    .vector_times_scalar(self.t.vec2, None, xy, scale)
                    .map_err(|_| failure())?;
                (GLOp::InterpolateAtOffset, Some(offset))
            }
        };
        let p = self.p;
        let range = p.dx.as_ref().ok_or_else(failure)?.evaluation_range(input);
        let mut result = self.vec4([0.; 4]);
        for register in range {
            let mut selected = value;
            for d in p.inputs.get(&register).ok_or_else(failure)? {
                if d.flat || d.mask & i.read_mask(1, &p.sampler_types) == 0 {
                    continue;
                }
                let Some(&variable) = self.dx.varyings.get(&(register, d.mask)) else {
                    continue;
                };
                let args = [variable, argument.unwrap_or(0)];
                let interpolated = self.glsl(
                    self.t.vec4,
                    op,
                    &args[..1 + usize::from(argument.is_some())],
                )?;
                let lanes: [u32; 4] = std::array::from_fn(|k| {
                    let lane = (input.swizzle() >> (2 * k)) & 3;
                    if d.mask & (1 << lane) != 0 {
                        lane
                    } else {
                        4 + k as u32
                    }
                });
                selected = self.shuffle(self.t.vec4, interpolated, selected, &lanes)?;
            }
            let Some(relative) = relative else {
                return Ok(selected);
            };
            let offset = self.int(i32::from(register) - input.index() as i32);
            let equal = self
                .b
                .i_equal(self.t.boolean, None, relative, offset)
                .map_err(|_| failure())?;
            let equal = self.splat(self.t.bvec4, equal)?;
            result = self.select(self.t.vec4, equal, selected, result)?;
        }
        Ok(result)
    }

    pub(in crate::spirv) fn dx_expression(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        use Opcode::*;
        let source = |k: usize| sources[k].ok_or_else(failure);
        let (vec4, bvec4, uvec4, ivec4) = (self.t.vec4, self.t.bvec4, self.t.uvec4, self.t.ivec4);
        Ok(match i.op {
            EvalCentroid | EvalSampleIndex | EvalSnapped => {
                self.evaluate(i, source(1)?, sources[2])?
            }
            GeometryInputLoad if self.p.stage == Stage::Geometry => {
                self.geometry_input_load(sources)?
            }
            ControlPointLoad if matches!(self.p.stage, Stage::Hull | Stage::Domain) => {
                self.control_point_load(i, sources)?
            }
            Div => self
                .b
                .f_div(vec4, None, source(1)?, source(2)?)
                .map_err(|_| failure())?,
            Mad => self.glsl(vec4, GLOp::Fma, &[source(1)?, source(2)?, source(3)?])?,
            Min => self.glsl(vec4, GLOp::NMin, &[source(1)?, source(2)?])?,
            Max => self.glsl(vec4, GLOp::NMax, &[source(1)?, source(2)?])?,
            Exp4 => self.glsl(vec4, GLOp::Exp2, &[source(1)?])?,
            Log4 => self.glsl(vec4, GLOp::Log2, &[source(1)?])?,
            Sqrt => self.glsl(vec4, GLOp::Sqrt, &[source(1)?])?,
            Rsq4 => self.glsl(vec4, GLOp::InverseSqrt, &[source(1)?])?,
            Rcp4 => {
                let one = self.vec4([1.; 4]);
                self.b
                    .f_div(vec4, None, one, source(1)?)
                    .map_err(|_| failure())?
            }
            Sin4 => self.glsl(vec4, GLOp::Sin, &[source(1)?])?,
            Cos4 => self.glsl(vec4, GLOp::Cos, &[source(1)?])?,
            Round => self.glsl(vec4, GLOp::RoundEven, &[source(1)?])?,
            Floor => self.glsl(vec4, GLOp::Floor, &[source(1)?])?,
            Ceil => self.glsl(vec4, GLOp::Ceil, &[source(1)?])?,
            Trunc => self.glsl(vec4, GLOp::Trunc, &[source(1)?])?,
            Dsx | Dsy | DsxCoarse | DsxFine | DsyCoarse | DsyFine
                if matches!(self.p.stage, Stage::Fragment | Stage::Compute) =>
            {
                if !matches!(i.op, Dsx | Dsy) {
                    self.b.capability(Capability::DerivativeControl);
                }
                let value = source(1)?;
                match i.op {
                    Dsx => self.b.d_pdx(vec4, None, value),
                    Dsy => self.b.d_pdy(vec4, None, value),
                    DsxCoarse => self.b.d_pdx_coarse(vec4, None, value),
                    DsxFine => self.b.d_pdx_fine(vec4, None, value),
                    DsyCoarse => self.b.d_pdy_coarse(vec4, None, value),
                    _ => self.b.d_pdy_fine(vec4, None, value),
                }
                .map_err(|_| failure())?
            }
            MovC | SwapInverse => {
                let condition = self.unsigned(source(1)?)?;
                let zero = self.zero_lanes(condition)?;
                let chosen = self
                    .b
                    .logical_not(bvec4, None, zero)
                    .map_err(|_| failure())?;
                if i.op == MovC {
                    self.select(vec4, chosen, source(2)?, source(3)?)?
                } else {
                    self.select(vec4, chosen, source(3)?, source(2)?)?
                }
            }
            Eq | Ge | Lt | Ne => {
                let (a, b) = (source(1)?, source(2)?);
                let control = match i.op {
                    Eq => 2,
                    Ge => 3,
                    Lt => 4,
                    _ => 5,
                };
                let holds = self.compare(bvec4, control, a, b)?;
                self.mask(holds)?
            }
            IEq | INe | IGe | ILt | UGe | ULt => {
                let signed = matches!(i.op, IGe | ILt);
                let ty = if signed { ivec4 } else { uvec4 };
                let a = self.cast(ty, source(1)?)?;
                let b = self.cast(ty, source(2)?)?;
                let builder = &mut self.b;
                let holds = match i.op {
                    IEq => builder.i_equal(bvec4, None, a, b),
                    INe => builder.i_not_equal(bvec4, None, a, b),
                    IGe => builder.s_greater_than_equal(bvec4, None, a, b),
                    ILt => builder.s_less_than(bvec4, None, a, b),
                    UGe => builder.u_greater_than_equal(bvec4, None, a, b),
                    _ => builder.u_less_than(bvec4, None, a, b),
                }
                .map_err(|_| failure())?;
                self.mask(holds)?
            }
            IAdd | ISub | IMul | And | Or | Xor => {
                let a = self.unsigned(source(1)?)?;
                let b = self.unsigned(source(2)?)?;
                let builder = &mut self.b;
                let value = match i.op {
                    IAdd => builder.i_add(uvec4, None, a, b),
                    ISub => builder.i_sub(uvec4, None, a, b),
                    IMul => builder.i_mul(uvec4, None, a, b),
                    And => builder.bitwise_and(uvec4, None, a, b),
                    Or => builder.bitwise_or(uvec4, None, a, b),
                    _ => builder.bitwise_xor(uvec4, None, a, b),
                }
                .map_err(|_| failure())?;
                self.bits(value)?
            }
            IMad | UMad => {
                let a = self.unsigned(source(1)?)?;
                let b = self.unsigned(source(2)?)?;
                let c = self.unsigned(source(3)?)?;
                let product = self.b.i_mul(uvec4, None, a, b).map_err(|_| failure())?;
                let value = self
                    .b
                    .i_add(uvec4, None, product, c)
                    .map_err(|_| failure())?;
                self.bits(value)?
            }
            IMulHi | UMulHi => {
                let signed = i.op == IMulHi;
                let ty = if signed { ivec4 } else { uvec4 };
                let a = self.cast(ty, source(1)?)?;
                let b = self.cast(ty, source(2)?)?;
                let pair = self.b.type_struct([ty, ty]);
                let product = if signed {
                    self.b.s_mul_extended(pair, None, a, b)
                } else {
                    self.b.u_mul_extended(pair, None, a, b)
                }
                .map_err(|_| failure())?;
                let high = self
                    .b
                    .composite_extract(ty, None, product, [1])
                    .map_err(|_| failure())?;
                self.bits(high)?
            }
            UDiv | URem => {
                let a = self.unsigned(source(1)?)?;
                let b = self.unsigned(source(2)?)?;
                let zero = self.zero_lanes(b)?;
                // Divide by one where D3D gives all ones, never by zero.
                let one = self.uvec(1);
                let divisor = self.select(uvec4, zero, one, b)?;
                let value = if i.op == UDiv {
                    self.b.u_div(uvec4, None, a, divisor)
                } else {
                    self.b.u_mod(uvec4, None, a, divisor)
                }
                .map_err(|_| failure())?;
                let none = self.uvec(u32::MAX);
                let value = self.select(uvec4, zero, none, value)?;
                self.bits(value)?
            }
            UAddCarry | USubBorrow => {
                let a = self.unsigned(source(1)?)?;
                let b = self.unsigned(source(2)?)?;
                let pair = self.b.type_struct([uvec4, uvec4]);
                let result = if i.op == UAddCarry {
                    self.b.i_add_carry(pair, None, a, b)
                } else {
                    self.b.i_sub_borrow(pair, None, a, b)
                }
                .map_err(|_| failure())?;
                let carry = self
                    .b
                    .composite_extract(uvec4, None, result, [1])
                    .map_err(|_| failure())?;
                self.bits(carry)?
            }
            INeg => {
                let a = self.signed(source(1)?)?;
                let value = self.b.s_negate(ivec4, None, a).map_err(|_| failure())?;
                self.bits(value)?
            }
            Not => {
                let a = self.unsigned(source(1)?)?;
                let value = self.b.not(uvec4, None, a).map_err(|_| failure())?;
                self.bits(value)?
            }
            IMax | IMin | UMax | UMin => {
                let signed = matches!(i.op, IMax | IMin);
                let ty = if signed { ivec4 } else { uvec4 };
                let a = self.cast(ty, source(1)?)?;
                let b = self.cast(ty, source(2)?)?;
                let op = match i.op {
                    IMax => GLOp::SMax,
                    IMin => GLOp::SMin,
                    UMax => GLOp::UMax,
                    _ => GLOp::UMin,
                };
                let value = self.glsl(ty, op, &[a, b])?;
                self.bits(value)?
            }
            Shl | UShr | IShr => {
                let amount = self.unsigned(source(2)?)?;
                let amount = self.five(amount)?;
                let value = match i.op {
                    Shl => {
                        let a = self.unsigned(source(1)?)?;
                        self.b.shift_left_logical(uvec4, None, a, amount)
                    }
                    UShr => {
                        let a = self.unsigned(source(1)?)?;
                        self.b.shift_right_logical(uvec4, None, a, amount)
                    }
                    _ => {
                        let a = self.signed(source(1)?)?;
                        self.b.shift_right_arithmetic(ivec4, None, a, amount)
                    }
                }
                .map_err(|_| failure())?;
                self.bits(value)?
            }
            IToF => {
                let a = self.signed(source(1)?)?;
                self.b
                    .convert_s_to_f(vec4, None, a)
                    .map_err(|_| failure())?
            }
            UToF => {
                let a = self.unsigned(source(1)?)?;
                self.b
                    .convert_u_to_f(vec4, None, a)
                    .map_err(|_| failure())?
            }
            FToI | FToU => self.float_to_integer(source(1)?, i.op == FToI)?,
            F32ToF16 => self.lanes(source(1)?, |e, x| {
                let x = e.cast(e.t.float, x)?;
                let zero = e.float(0.);
                let pair =
                    e.b.composite_construct(e.t.vec2, None, [x, zero])
                        .map_err(|_| failure())?;
                e.glsl(e.t.uint, GLOp::PackHalf2x16, &[pair])
            })?,
            F16ToF32 => self.lanes(source(1)?, |e, x| {
                let pair = e.glsl(e.t.vec2, GLOp::UnpackHalf2x16, &[x])?;
                let x = e.lane(e.t.float, pair, 0)?;
                e.cast(e.t.uint, x)
            })?,
            CountBits => {
                let a = self.unsigned(source(1)?)?;
                let value = self.b.bit_count(uvec4, None, a).map_err(|_| failure())?;
                self.bits(value)?
            }
            Bfrev => {
                let a = self.unsigned(source(1)?)?;
                let value = self.b.bit_reverse(uvec4, None, a).map_err(|_| failure())?;
                self.bits(value)?
            }
            FirstBitLo => {
                // FindILsb gives -1, all ones, for 0, as D3D does.
                let a = self.unsigned(source(1)?)?;
                let value = self.glsl(ivec4, GLOp::FindILsb, &[a])?;
                self.bits(value)?
            }
            FirstBitHi => {
                let a = self.unsigned(source(1)?)?;
                self.leading_zeros(a)?
            }
            FirstBitShi => {
                // Counted to the first bit that differs from the sign.
                let a = self.signed(source(1)?)?;
                let thirty_one = self.uvec(31);
                let sign = self
                    .b
                    .shift_right_arithmetic(ivec4, None, a, thirty_one)
                    .map_err(|_| failure())?;
                let value = self
                    .b
                    .bitwise_xor(ivec4, None, a, sign)
                    .map_err(|_| failure())?;
                let value = self.unsigned(value)?;
                self.leading_zeros(value)?
            }
            Ubfe | Ibfe | Bfi => {
                let fourth = sources[4].unwrap_or(source(3)?);
                self.bit_field(i.op, [source(1)?, source(2)?, source(3)?, fourth])?
            }
            TexLd | TexLdl | TexLdd | TexLod | TexLoad | TexLoadMs | BufferLoad | TexInfo
            | Gather4 | Gather4Compare | Gather4Offset | Gather4OffsetCompare => {
                self.dx_resource(i, sources)?
            }
            SampleInfo | RasterInfo | SamplePos | RasterPos => self.sample_query(i, sources)?,
            ConstantLoad => self.constant_load(i, sources)?,
            ConstantLoadIndexed => self.constant_load_indexed(sources)?,
            RawLoad | StructuredLoad | TypedLoad => self.memory_load(i, sources)?,
            ImageLoad => self.image_load(i, sources)?,
            BufferInfo => self.memory_info(i)?,
            AtomicAdd
            | AtomicAnd
            | AtomicOr
            | AtomicXor
            | AtomicExchange
            | AtomicCompareExchange
            | AtomicIMin
            | AtomicIMax
            | AtomicUMin
            | AtomicUMax => self.memory_atomic(i, sources)?,
            CounterAllocate | CounterConsume => self.memory_counter(i)?,
            WideAtomic | WideAtomicCompareExchange => self.wide_atomic(i, sources)?,
            op if op.wave() => self.wave(i, sources)?,
            _ => return Err(failure()),
        })
    }
}
