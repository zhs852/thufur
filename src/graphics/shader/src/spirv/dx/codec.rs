//! Branchless typed-layout codec following D3D data conversion rules
//! (out-of-range integers clamp; NaN normalizes to zero).
use crate::bytecode::Error;
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{GlslStd450Op as GLOp, Word};
use thufur_driver_protocol::dx12::typed;

macro_rules! op {
    ($e:expr) => {
        $e.map_err(|_| failure())?
    };
}

struct Layout {
    encoding: Word,
    bytes: Word,
    count: Word,
    mask: Word,
}

impl Emitter<'_> {
    pub(super) fn element_bytes(&mut self, layout: Word) -> Result<Word, Error> {
        let fields = self.layout(layout)?;
        Ok(op!(self.b.i_mul(
            self.t.uint,
            None,
            fields.bytes,
            fields.count
        )))
    }

    fn layout(&mut self, layout: Word) -> Result<Layout, Error> {
        let uint = self.t.uint;
        let byte = self.uint(255);
        let field = |e: &mut Self, shift: u32| -> Result<Word, Error> {
            let shift = e.uint(shift);
            let value = op!(e.b.shift_right_logical(uint, None, layout, shift));
            Ok(op!(e.b.bitwise_and(uint, None, value, byte)))
        };
        let encoding = field(self, 0)?;
        let bytes = field(self, 8)?;
        let count = field(self, 16)?;
        let eight = self.uint(8);
        let width = op!(self.b.i_mul(uint, None, bytes, eight));
        let all = self.uint(u32::MAX);
        let thirty_two = self.uint(32);
        let unused = op!(self.b.i_sub(uint, None, thirty_two, width));
        let mask = op!(self.b.shift_right_logical(uint, None, all, unused));
        Ok(Layout {
            encoding,
            bytes,
            count,
            mask,
        })
    }

    fn uvec4_of(&mut self, values: [u32; 4]) -> Word {
        let lanes = values.map(|v| self.uint(v));
        self.b.constant_composite(self.t.uvec4, lanes)
    }

    fn is(&mut self, value: Word, wanted: u32) -> Result<Word, Error> {
        let wanted = self.uint(wanted);
        Ok(op!(self.b.i_equal(self.t.boolean, None, value, wanted)))
    }

    /// Each component's first bit, the word holding it, and whether the
    /// layout has it.
    fn placement(&mut self, fields: &Layout) -> Result<(Word, Word, Word), Error> {
        let (uint, uvec4, bvec4) = (self.t.uint, self.t.uvec4, self.t.bvec4);
        let eight = self.uint(8);
        let width = op!(self.b.i_mul(uint, None, fields.bytes, eight));
        let width = self.splat(uvec4, width)?;
        let components = self.uvec4_of([0, 1, 2, 3]);
        let bit = op!(self.b.i_mul(uvec4, None, components, width));
        let five = self.uvec4_of([5; 4]);
        let word = op!(self.b.shift_right_logical(uvec4, None, bit, five));
        let thirty_one = self.uvec4_of([31; 4]);
        let bit = op!(self.b.bitwise_and(uvec4, None, bit, thirty_one));
        let count = self.splat(uvec4, fields.count)?;
        let present = op!(self.b.u_less_than(bvec4, None, components, count));
        Ok((bit, word, present))
    }

    pub(super) fn unpack(&mut self, layout: Word, words: [Word; 4]) -> Result<Word, Error> {
        let (uint, uvec4, ivec4, vec4, bvec4) = (
            self.t.uint,
            self.t.uvec4,
            self.t.ivec4,
            self.t.vec4,
            self.t.bvec4,
        );
        let fields = self.layout(layout)?;
        let (bit, word, present) = self.placement(&fields)?;
        let mut held = self.splat(uvec4, words[0])?;
        for (k, &other) in words.iter().enumerate().skip(1) {
            let k = self.uvec4_of([k as u32; 4]);
            let here = op!(self.b.i_equal(bvec4, None, word, k));
            let other = self.splat(uvec4, other)?;
            held = self.select(uvec4, here, other, held)?;
        }
        let value = op!(self.b.shift_right_logical(uvec4, None, held, bit));
        let mask = self.splat(uvec4, fields.mask)?;
        let value = op!(self.b.bitwise_and(uvec4, None, value, mask));
        let eight = self.uint(8);
        let width = op!(self.b.i_mul(uint, None, fields.bytes, eight));
        let thirty_two = self.uint(32);
        let unused = op!(self.b.i_sub(uint, None, thirty_two, width));
        let unused = self.splat(uvec4, unused)?;
        let raised = op!(self.b.shift_left_logical(uvec4, None, value, unused));
        let raised = self.cast(ivec4, raised)?;
        let signed = op!(self.b.shift_right_arithmetic(ivec4, None, raised, unused));

        let four = self.is(fields.bytes, 4)?;
        let mut halves = [0; 4];
        for (lane, half) in halves.iter_mut().enumerate() {
            let v = self.lane(uint, value, lane as u32)?;
            let pair = self.glsl(self.t.vec2, GLOp::UnpackHalf2x16, &[v])?;
            *half = self.lane(self.t.float, pair, 0)?;
        }
        let halves = op!(self.b.composite_construct(vec4, None, halves));
        let full = self.cast(vec4, value)?;
        let four = self.splat(bvec4, four)?;
        let float = self.select(vec4, four, full, halves)?;
        let range = op!(self.b.convert_u_to_f(self.t.float, None, fields.mask));
        let range = self.splat(vec4, range)?;
        let unorm = op!(self.b.convert_u_to_f(vec4, None, value));
        let unorm = op!(self.b.f_div(vec4, None, unorm, range));
        let one = self.uint(1);
        let half_range = op!(self.b.shift_right_logical(uint, None, fields.mask, one));
        let half_range = op!(self.b.convert_u_to_f(self.t.float, None, half_range));
        let half_range = self.splat(vec4, half_range)?;
        let snorm = op!(self.b.convert_s_to_f(vec4, None, signed));
        let snorm = op!(self.b.f_div(vec4, None, snorm, half_range));
        let low = self.vec4([-1.; 4]);
        let snorm = self.glsl(vec4, GLOp::FMax, &[snorm, low])?;
        let signed = self.cast(uvec4, signed)?;

        let encoding = fields.encoding;
        let chosen = |e: &mut Self, wanted: u32| -> Result<Word, Error> {
            let is = e.is(encoding, wanted)?;
            e.splat(bvec4, is)
        };
        let is_unorm = chosen(self, typed::UNORM)?;
        let is_snorm = chosen(self, typed::SNORM)?;
        let float = self.select(vec4, is_unorm, unorm, float)?;
        let float = self.select(vec4, is_snorm, snorm, float)?;
        let missing = self.vec4([0., 0., 0., 1.]);
        let float = self.select(vec4, present, float, missing)?;
        let float = self.cast(uvec4, float)?;
        let is_uint = chosen(self, typed::UINT)?;
        let integer = self.select(uvec4, is_uint, value, signed)?;
        let missing = self.uvec4_of([0, 0, 0, 1]);
        let integer = self.select(uvec4, present, integer, missing)?;
        let three = self.uint(typed::UINT);
        let integral = op!(self
            .b
            .u_greater_than_equal(self.t.boolean, None, encoding, three));
        let integral = self.splat(bvec4, integral)?;
        let mut result = self.select(uvec4, integral, integer, float)?;

        let whole = self.splat(uvec4, words[0])?;
        let tens = self.unpack_tens(whole)?;
        let small = self.unpack_small_floats(whole)?;
        let shifts = self.uvec4_of([16, 8, 0, 24]);
        let bytes = op!(self.b.shift_right_logical(uvec4, None, whole, shifts));
        let byte = self.uvec4_of([255; 4]);
        let bytes = op!(self.b.bitwise_and(uvec4, None, bytes, byte));
        let bytes = op!(self.b.convert_u_to_f(vec4, None, bytes));
        let scale = self.vec4([255.; 4]);
        let bgra = op!(self.b.f_div(vec4, None, bytes, scale));
        let bgra = self.cast(uvec4, bgra)?;
        let tens_float = op!(self.b.convert_u_to_f(vec4, None, tens));
        let scale = self.vec4([1023., 1023., 1023., 3.]);
        let tens_float = op!(self.b.f_div(vec4, None, tens_float, scale));
        let tens_float = self.cast(uvec4, tens_float)?;
        for (wanted, value) in [
            (typed::R10G10B10A2_UNORM, tens_float),
            (typed::R10G10B10A2_UINT, tens),
            (typed::R11G11B10_FLOAT, small),
            (typed::B8G8R8A8_UNORM, bgra),
        ] {
            let is = chosen(self, wanted)?;
            result = self.select(uvec4, is, value, result)?;
        }
        self.cast(vec4, result)
    }

    fn unpack_tens(&mut self, whole: Word) -> Result<Word, Error> {
        let uvec4 = self.t.uvec4;
        let shifts = self.uvec4_of([0, 10, 20, 30]);
        let masks = self.uvec4_of([1023, 1023, 1023, 3]);
        let fields = op!(self.b.shift_right_logical(uvec4, None, whole, shifts));
        Ok(op!(self.b.bitwise_and(uvec4, None, fields, masks)))
    }

    /// R11G11B10_FLOAT's channels as float bits, denormals flushed, and an
    /// alpha of one.
    fn unpack_small_floats(&mut self, whole: Word) -> Result<Word, Error> {
        let (uvec4, bvec4) = (self.t.uvec4, self.t.bvec4);
        let shifts = self.uvec4_of([0, 11, 22, 0]);
        let masks = self.uvec4_of([63, 63, 31, 0]);
        let mantissa = op!(self.b.shift_right_logical(uvec4, None, whole, shifts));
        let mantissa = op!(self.b.bitwise_and(uvec4, None, mantissa, masks));
        let places = self.uvec4_of([17, 17, 18, 0]);
        let mantissa = op!(self.b.shift_left_logical(uvec4, None, mantissa, places));
        let shifts = self.uvec4_of([6, 17, 27, 0]);
        let masks = self.uvec4_of([31, 31, 31, 0]);
        let exponent = op!(self.b.shift_right_logical(uvec4, None, whole, shifts));
        let exponent = op!(self.b.bitwise_and(uvec4, None, exponent, masks));
        let bias = self.uvec4_of([112; 4]);
        let rebased = op!(self.b.i_add(uvec4, None, exponent, bias));
        let place = self.uvec4_of([23; 4]);
        let rebased = op!(self.b.shift_left_logical(uvec4, None, rebased, place));
        let bits = op!(self.b.bitwise_or(uvec4, None, rebased, mantissa));
        let zero = self.uvec4_of([0; 4]);
        let flushed = op!(self.b.i_equal(bvec4, None, exponent, zero));
        let bits = self.select(uvec4, flushed, zero, bits)?;
        let one = self.uvec4_of([0, 0, 0, 1f32.to_bits()]);
        let alpha = self.vec4_lanes_mask([false, false, false, true])?;
        self.select(uvec4, alpha, one, bits)
    }

    fn vec4_lanes_mask(&mut self, lanes: [bool; 4]) -> Result<Word, Error> {
        let lanes = lanes.map(|lane| self.boolean(lane));
        Ok(self.b.constant_composite(self.t.bvec4, lanes))
    }

    pub(super) fn pack(&mut self, layout: Word, value: Word) -> Result<[Word; 4], Error> {
        let (uint, uvec4, ivec4, vec4, bvec4) = (
            self.t.uint,
            self.t.uvec4,
            self.t.ivec4,
            self.t.vec4,
            self.t.bvec4,
        );
        let fields = self.layout(layout)?;
        let (bit, word, present) = self.placement(&fields)?;
        let bits = self.cast(uvec4, value)?;
        let value = self.cast(vec4, value)?;

        let four = self.is(fields.bytes, 4)?;
        let zero_float = self.float(0.);
        let mut halves = [0; 4];
        for (lane, half) in halves.iter_mut().enumerate() {
            let v = self.lane(self.t.float, value, lane as u32)?;
            let pair = op!(self
                .b
                .composite_construct(self.t.vec2, None, [v, zero_float]));
            *half = self.glsl(uint, GLOp::PackHalf2x16, &[pair])?;
        }
        let halves = op!(self.b.composite_construct(uvec4, None, halves));
        let four = self.splat(bvec4, four)?;
        let float = self.select(uvec4, four, bits, halves)?;
        let (zero, one, minus) = (self.vec4([0.; 4]), self.vec4([1.; 4]), self.vec4([-1.; 4]));
        let range = op!(self.b.convert_u_to_f(self.t.float, None, fields.mask));
        let range = self.splat(vec4, range)?;
        let unorm = self.glsl(vec4, GLOp::NClamp, &[value, zero, one])?;
        let unorm = op!(self.b.f_mul(vec4, None, unorm, range));
        let half = self.vec4([0.5; 4]);
        let unorm = op!(self.b.f_add(vec4, None, unorm, half));
        let unorm = op!(self.b.convert_f_to_u(uvec4, None, unorm));
        let one_bit = self.uint(1);
        let limit = op!(self.b.shift_right_logical(uint, None, fields.mask, one_bit));
        let half_range = op!(self.b.convert_u_to_f(self.t.float, None, limit));
        let half_range = self.splat(vec4, half_range)?;
        let snorm = self.glsl(vec4, GLOp::NClamp, &[value, minus, one])?;
        let snorm = op!(self.b.f_mul(vec4, None, snorm, half_range));
        let snorm = self.glsl(vec4, GLOp::RoundEven, &[snorm])?;
        let snorm = op!(self.b.convert_f_to_s(ivec4, None, snorm));
        let snorm = self.cast(uvec4, snorm)?;
        let mask = self.splat(uvec4, fields.mask)?;
        let unsigned = self.glsl(uvec4, GLOp::UMin, &[bits, mask])?;
        let limit = self.cast(self.t.int, limit)?;
        let low = op!(self.b.not(self.t.int, None, limit));
        let (limit, low) = (self.splat(ivec4, limit)?, self.splat(ivec4, low)?);
        let signed = self.cast(ivec4, bits)?;
        let signed = self.glsl(ivec4, GLOp::SClamp, &[signed, low, limit])?;
        let signed = self.cast(uvec4, signed)?;

        let encoding = fields.encoding;
        let chosen = |e: &mut Self, wanted: u32| -> Result<Word, Error> {
            let is = e.is(encoding, wanted)?;
            e.splat(bvec4, is)
        };
        let mut lanes = float;
        for (wanted, value) in [
            (typed::UNORM, unorm),
            (typed::SNORM, snorm),
            (typed::UINT, unsigned),
            (typed::SINT, signed),
        ] {
            let is = chosen(self, wanted)?;
            lanes = self.select(uvec4, is, value, lanes)?;
        }
        let lanes = op!(self.b.bitwise_and(uvec4, None, lanes, mask));
        let lanes = op!(self.b.shift_left_logical(uvec4, None, lanes, bit));
        let nothing = self.uvec4_of([0; 4]);
        let lanes = self.select(uvec4, present, lanes, nothing)?;
        let zero_word = self.uint(0);
        let mut words = [zero_word; 4];
        for (k, out) in words.iter_mut().enumerate() {
            let k = self.uvec4_of([k as u32; 4]);
            let here = op!(self.b.i_equal(bvec4, None, word, k));
            let mine = self.select(uvec4, here, lanes, nothing)?;
            *out = self.or_lanes(mine)?;
        }

        let whole = self.pack_whole(fields.encoding, value, bits)?;
        let five = self.uint(typed::R10G10B10A2_UNORM);
        let whole_word = op!(self
            .b
            .u_greater_than_equal(self.t.boolean, None, encoding, five));
        words[0] = self.select(uint, whole_word, whole, words[0])?;
        for word in &mut words[1..] {
            *word = self.select(uint, whole_word, zero_word, *word)?;
        }
        Ok(words)
    }

    fn or_lanes(&mut self, value: Word) -> Result<Word, Error> {
        let uint = self.t.uint;
        let mut all = self.lane(uint, value, 0)?;
        for lane in 1..4 {
            let next = self.lane(uint, value, lane)?;
            all = op!(self.b.bitwise_or(uint, None, all, next));
        }
        Ok(all)
    }

    fn pack_whole(&mut self, encoding: Word, value: Word, bits: Word) -> Result<Word, Error> {
        let (uint, uvec4, vec4, bvec4) = (self.t.uint, self.t.uvec4, self.t.vec4, self.t.bvec4);
        let (zero, one) = (self.vec4([0.; 4]), self.vec4([1.; 4]));
        let half = self.vec4([0.5; 4]);
        let unit = self.glsl(vec4, GLOp::NClamp, &[value, zero, one])?;
        let place = |e: &mut Self, fields: Word, shifts: [u32; 4]| -> Result<Word, Error> {
            let shifts = e.uvec4_of(shifts);
            let placed = op!(e.b.shift_left_logical(uvec4, None, fields, shifts));
            e.or_lanes(placed)
        };
        let scale = self.vec4([1023., 1023., 1023., 3.]);
        let tens = op!(self.b.f_mul(vec4, None, unit, scale));
        let tens = op!(self.b.f_add(vec4, None, tens, half));
        let tens = op!(self.b.convert_f_to_u(uvec4, None, tens));
        let tens = place(self, tens, [0, 10, 20, 30])?;
        let limits = self.uvec4_of([1023, 1023, 1023, 3]);
        let tens_uint = self.glsl(uvec4, GLOp::UMin, &[bits, limits])?;
        let tens_uint = place(self, tens_uint, [0, 10, 20, 30])?;
        let scale = self.vec4([255.; 4]);
        let bytes = op!(self.b.f_mul(vec4, None, unit, scale));
        let bytes = op!(self.b.f_add(vec4, None, bytes, half));
        let bytes = op!(self.b.convert_f_to_u(uvec4, None, bytes));
        let bgra = place(self, bytes, [16, 8, 0, 24])?;

        let positive = self.glsl(vec4, GLOp::FMax, &[value, zero])?;
        let f = self.cast(uvec4, positive)?;
        let place23 = self.uvec4_of([23; 4]);
        let exponent = op!(self.b.shift_right_logical(uvec4, None, f, place23));
        let byte = self.uvec4_of([255; 4]);
        let exponent = op!(self.b.bitwise_and(uvec4, None, exponent, byte));
        let bias = self.uvec4_of([112; 4]);
        let rebased = op!(self.b.i_sub(uvec4, None, exponent, bias));
        let widths = self.uvec4_of([6, 6, 5, 0]);
        let rebased = op!(self.b.shift_left_logical(uvec4, None, rebased, widths));
        let cut = self.uvec4_of([17, 17, 18, 0]);
        let mantissa = op!(self.b.shift_right_logical(uvec4, None, f, cut));
        let masks = self.uvec4_of([63, 63, 31, 0]);
        let mantissa = op!(self.b.bitwise_and(uvec4, None, mantissa, masks));
        let small = op!(self.b.bitwise_or(uvec4, None, rebased, mantissa));
        let least = self.uvec4_of([113; 4]);
        let tiny = op!(self.b.u_less_than(bvec4, None, exponent, least));
        let nothing = self.uvec4_of([0; 4]);
        let small = self.select(uvec4, tiny, nothing, small)?;
        let no_alpha = self.vec4_lanes_mask([false, false, false, true])?;
        let small = self.select(uvec4, no_alpha, nothing, small)?;
        let small = place(self, small, [0, 11, 22, 0])?;

        let encoding_of = |e: &mut Self, wanted: u32, yes: Word, no: Word| -> Result<Word, Error> {
            let is = e.is(encoding, wanted)?;
            e.select(uint, is, yes, no)
        };
        let word = encoding_of(self, typed::R10G10B10A2_UINT, tens_uint, tens)?;
        let word = encoding_of(self, typed::R11G11B10_FLOAT, small, word)?;
        encoding_of(self, typed::B8G8R8A8_UNORM, bgra, word)
    }
}
