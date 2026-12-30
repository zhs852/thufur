//! Depth comparisons through color views, such as an `R32_FLOAT` view of a
//! shadow map, which Vulkan's samplers compare only for depth formats. The
//! shader gathers the 2x2 texels at the base level, compares each with the
//! reference by the sampler's function and filters the results as the
//! sampler does, both of which the uniform block carries, since the
//! pipeline binds the sampler without its comparison.
use super::resources::{Image, Shape};
use super::{COMPARE_D16, COMPARE_FUNCTIONS, COMPARE_LINEAR};
use crate::bytecode::Error;
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{GlslStd450Op as GLOp, ImageOperands, Word};

impl Emitter<'_> {
    pub(super) fn computes_comparison(&self, argument: usize) -> bool {
        argument < u128::BITS as usize && self.dx.computed & 1 << argument != 0
    }

    // A Vulkan depth sampler may compare the full float even on a D16
    // view. Round before filtering, including when the sampler is shared.
    pub(super) fn depth_reference(
        &mut self,
        image: Image,
        argument: usize,
        value: Word,
    ) -> Result<Word, Error> {
        let reference = self.lane(self.t.float, value, 0)?;
        if self.computes_comparison(argument) {
            return Ok(reference);
        }
        let d16 = match image.flags {
            Some(flags) => self.bits_set(flags, super::VIEW_D16)?,
            None => self.view_bit(COMPARE_D16, argument)?,
        };
        let steps = self.float(65535.);
        let rounded = self.unorm16(reference, steps)?;
        let depth = self
            .b
            .f_div(self.t.float, None, rounded, steps)
            .map_err(|_| failure())?;
        self.select(self.t.float, d16, depth, reference)
    }

    fn unorm16(&mut self, reference: Word, steps: Word) -> Result<Word, Error> {
        let float = self.t.float;
        let (zero, one) = (self.float(0.), self.float(1.));
        let rounded = self.glsl(float, GLOp::FClamp, &[reference, zero, one])?;
        let rounded = self
            .b
            .f_mul(float, None, rounded, steps)
            .map_err(|_| failure())?;
        self.glsl(float, GLOp::RoundEven, &[rounded])
    }

    pub(super) fn computed_comparison(
        &mut self,
        image: Image,
        sampled: Word,
        coordinates: Word,
        reference: Word,
        slot: u32,
        offset: Option<(ImageOperands, Word)>,
    ) -> Result<Word, Error> {
        if !matches!(image.shape, Shape::Texture2D | Shape::Texture2DArray) {
            return Err(failure());
        }
        let results = self.compared_texels(sampled, coordinates, reference, slot, offset)?;
        let (float, vec2, vec4) = (self.t.float, self.t.vec2, self.t.vec4);
        let red = self.uint(0);

        self.b.capability(rspirv::spirv::Capability::ImageQuery);
        let view = self.load(image.ty, image.variable)?;
        let lanes = image.size_lanes();
        let ivec = self.b.type_vector(self.t.int, lanes);
        let level = self.int(0);
        let size = self
            .b
            .image_query_size_lod(ivec, None, view, level)
            .map_err(|_| failure())?;
        let size = if lanes == 2 {
            size
        } else {
            let ivec2 = self.b.type_vector(self.t.int, 2);
            self.shuffle(ivec2, size, size, &[0, 1])?
        };
        let size = self
            .b
            .convert_s_to_f(vec2, None, size)
            .map_err(|_| failure())?;
        let uv = if lanes == 2 {
            coordinates
        } else {
            self.shuffle(vec2, coordinates, coordinates, &[0, 1])?
        };
        let at = self.b.f_mul(vec2, None, uv, size).map_err(|_| failure())?;
        let half = self.float(0.5);
        let halves = self
            .b
            .composite_construct(vec2, None, [half, half])
            .map_err(|_| failure())?;
        let at = self
            .b
            .f_sub(vec2, None, at, halves)
            .map_err(|_| failure())?;
        let weights = self.glsl(vec2, GLOp::Fract, &[at])?;
        // A point sampler takes the texel holding the coordinates: weights
        // of 0 or 1.
        let nearest = self.glsl(vec2, GLOp::Step, &[halves, weights])?;
        let linear = self.integer_bits(COMPARE_LINEAR)?;
        let bit = self.uint(1 << slot);
        let linear = self
            .b
            .bitwise_and(self.t.uint, None, linear, bit)
            .map_err(|_| failure())?;
        let linear = self
            .b
            .i_not_equal(self.t.boolean, None, linear, red)
            .map_err(|_| failure())?;
        let bvec2 = self.b.type_vector(self.t.boolean, 2);
        let linear = self
            .b
            .composite_construct(bvec2, None, [linear, linear])
            .map_err(|_| failure())?;
        let weights = self.select(vec2, linear, weights, nearest)?;

        let [x, y] = [0, 1].map(|lane| self.lane(float, weights, lane));
        let (x, y) = (x?, y?);
        let mut corners = [0; 4];
        for (lane, corner) in corners.iter_mut().enumerate() {
            *corner = self.lane(float, results, lane as u32)?;
        }
        let [i0j1, i1j1, i1j0, i0j0] = corners;
        let top = self.glsl(float, GLOp::FMix, &[i0j0, i1j0, x])?;
        let bottom = self.glsl(float, GLOp::FMix, &[i0j1, i1j1, x])?;
        let passed = self.glsl(float, GLOp::FMix, &[top, bottom, y])?;
        self.splat(vec4, passed)
    }

    pub(super) fn compared_texels(
        &mut self,
        sampled: Word,
        coordinates: Word,
        reference: Word,
        slot: u32,
        offset: Option<(ImageOperands, Word)>,
    ) -> Result<Word, Error> {
        let (float, vec4, bvec4) = (self.t.float, self.t.vec4, self.t.bvec4);
        let red = self.uint(0);
        let (operands, arguments) = match offset {
            Some((operands, offset)) => (Some(operands), vec![offset]),
            None => (None, Vec::new()),
        };
        let arguments = arguments.into_iter().map(rspirv::dr::Operand::IdRef);
        // Lanes (i0, j1), (i1, j1), (i1, j0) and (i0, j0).
        let texels = self
            .b
            .image_gather(vec4, None, sampled, coordinates, red, operands, arguments)
            .map_err(|_| failure())?;

        let function = self.integer_bits(COMPARE_FUNCTIONS + slot / 8)?;
        let shift = self.uint(4 * (slot % 8));
        let function = self
            .b
            .shift_right_logical(self.t.uint, None, function, shift)
            .map_err(|_| failure())?;
        let unorm = self.uint(8);
        let unorm = self
            .b
            .bitwise_and(self.t.uint, None, function, unorm)
            .map_err(|_| failure())?;
        let unorm = self
            .b
            .i_not_equal(self.t.boolean, None, unorm, red)
            .map_err(|_| failure())?;
        // Compared in steps of the format, which neither side's float
        // conversion can put a rounding apart.
        let steps = self.float(65535.);
        let rounded = self.unorm16(reference, steps)?;
        let reference = self.select(float, unorm, rounded, reference)?;
        let all_steps = self.splat(vec4, steps)?;
        let stepped = self
            .b
            .f_mul(vec4, None, texels, all_steps)
            .map_err(|_| failure())?;
        let stepped = self.glsl(vec4, GLOp::RoundEven, &[stepped])?;
        let unorms = self.splat(bvec4, unorm)?;
        let texels = self.select(vec4, unorms, stepped, texels)?;
        let mut passes = Vec::new();
        let references = self.splat(vec4, reference)?;
        for (bit, relation) in [1, 2, 4].into_iter().zip(0..) {
            let mask = self.uint(bit);
            let set = self
                .b
                .bitwise_and(self.t.uint, None, function, mask)
                .map_err(|_| failure())?;
            let set = self
                .b
                .i_not_equal(self.t.boolean, None, set, red)
                .map_err(|_| failure())?;
            let set = self.splat(bvec4, set)?;
            let holds = match relation {
                0 => self.b.f_ord_less_than(bvec4, None, references, texels),
                1 => self.b.f_ord_equal(bvec4, None, references, texels),
                _ => self.b.f_ord_greater_than(bvec4, None, references, texels),
            }
            .map_err(|_| failure())?;
            let pass = self
                .b
                .logical_and(bvec4, None, set, holds)
                .map_err(|_| failure())?;
            passes.push(pass);
        }
        let mut pass = passes[0];
        for &other in &passes[1..] {
            pass = self
                .b
                .logical_or(bvec4, None, pass, other)
                .map_err(|_| failure())?;
        }
        let (one, zero) = (self.vec4([1.; 4]), self.vec4([0.; 4]));
        self.select(vec4, pass, one, zero)
    }
}
