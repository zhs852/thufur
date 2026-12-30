//! D3D9 fixed-function varyings (fog, pre-adaptation position, sprite with
//! W = 1 on sprites); fog matches `thufur_apply_fog` and points match
//! `point_quad`.
use super::{
    Emitter, FIXED_FOG, FIXED_FOG_COLOR, FIXED_FOG_MATRIX, FIXED_PLANES, FIXED_POINT, Linkage,
    RUN_LAST_PIXEL, RUN_POINTS, RUN_SPRITES, RUN_UNBIASED, failure, stages::output,
};
use crate::bytecode::Error;
use crate::program::Semantic;
use rspirv::dr::Operand;
use rspirv::spirv::{BuiltIn, Capability, Decoration, GlslStd450Op as GLOp, StorageClass, Word};

const FOG: u32 = 0;
const POSITION: u32 = 1;
const SPRITE: u32 = 2;

/// A point quad's corners as `point_quad` orders them, Y up.
const CORNERS: [[f32; 2]; 6] = [
    [-1., 1.],
    [1., 1.],
    [1., -1.],
    [-1., 1.],
    [1., -1.],
    [-1., -1.],
];

macro_rules! op {
    ($e:ident . $method:ident ( $($arg:expr),* )) => {
        $e.b.$method($($arg),*).map_err(|_| failure())?
    };
}

impl Emitter<'_> {
    fn fixed_varying(&mut self, linkage: &Linkage, k: u32, class: StorageClass) -> Word {
        let variable = self.interface(self.t.vec4, class);
        self.decorate(variable, Decoration::Location, &[linkage.fixed(k)]);
        variable
    }

    fn uint_bits(&mut self, value: Word, bits: u32) -> Result<Word, Error> {
        let bits = self.uint(bits);
        let masked = op!(self.bitwise_and(self.t.uint, None, value, bits));
        let zero = self.uint(0);
        Ok(op!(self.i_not_equal(self.t.boolean, None, masked, zero)))
    }

    pub(super) fn vertex_fixed(
        &mut self,
        linkage: &Linkage,
        position: Word,
    ) -> Result<(Word, Word), Error> {
        let p = self.p;
        let declarations: Vec<_> = p.outputs.values().flatten().copied().collect();
        let fog = match declarations.iter().find(|d| d.semantic == Semantic::Fog) {
            Some(d) => {
                let pointer = output(self, d.register)?;
                self.load(self.t.vec4, pointer)?
            }
            None => {
                let usages: Vec<_> = declarations
                    .iter()
                    .filter(|d| d.semantic == Semantic::Usage(11, 0))
                    .collect();
                let mut fog = self.vec4(if usages.is_empty() { [1.; 4] } else { [0.; 4] });
                for d in usages {
                    let pointer = output(self, d.register)?;
                    let value = self.load(self.t.vec4, pointer)?;
                    let pick: Vec<u32> = (0..4)
                        .map(|k| if d.mask & (1 << k) != 0 { 4 + k } else { k })
                        .collect();
                    fog = self.shuffle(self.t.vec4, fog, value, &pick)?;
                }
                fog
            }
        };
        let variable = self.fixed_varying(linkage, FOG, StorageClass::Output);
        self.store(variable, fog)?;
        let variable = self.fixed_varying(linkage, POSITION, StorageClass::Output);
        self.store(variable, position)?;
        if linkage.clip {
            self.b.capability(Capability::ClipDistance);
            let six = self.uint(6);
            let distances = self.b.type_array(self.t.float, six);
            let variable = self.builtin(distances, StorageClass::Output, BuiltIn::ClipDistance);
            for plane in 0..6 {
                let value = self.fixed(FIXED_PLANES + plane)?;
                let distance = op!(self.dot(self.t.float, None, position, value));
                let at = self.int(plane as i32);
                let pointer = self.chain(self.t.float, StorageClass::Output, variable, &[at])?;
                self.store(pointer, distance)?;
            }
        }

        let push = self.b.type_struct([self.t.uint, self.t.uint]);
        self.decorate(push, Decoration::Block, &[]);
        for (member, offset) in [0, 4].into_iter().enumerate() {
            self.b.member_decorate(
                push,
                member as u32,
                Decoration::Offset,
                [Operand::LiteralBit32(offset)],
            );
        }
        let push = self.global(push, StorageClass::PushConstant, None);
        let member = |e: &mut Self, index: u32| {
            let index = e.uint(index);
            let pointer = e.chain(e.t.uint, StorageClass::PushConstant, push, &[index])?;
            e.load(e.t.uint, pointer)
        };
        let first = member(self, 0)?;
        let flags = member(self, 1)?;
        let expand = self.uint_bits(flags, RUN_POINTS)?;
        let sprite = self.uint_bits(flags, RUN_SPRITES)?;
        let unbiased = self.uint_bits(flags, RUN_UNBIASED)?;
        let last = self.uint_bits(flags, RUN_LAST_PIXEL)?;
        let index = self.builtin(self.t.int, StorageClass::Input, BuiltIn::VertexIndex);
        let index = self.load(self.t.int, index)?;
        let index = op!(self.bitcast(self.t.uint, None, index));
        let offset = op!(self.i_sub(self.t.uint, None, index, first));
        let six = self.uint(6);
        let corner = op!(self.u_mod(self.t.uint, None, offset, six));
        let corners: Vec<Word> = CORNERS
            .iter()
            .map(|&[u, v]| {
                let (u, v) = (self.float(u), self.float(v));
                self.b.constant_composite(self.t.vec2, [u, v])
            })
            .collect();
        let table = self.b.type_array(self.t.vec2, six);
        let initial = self.b.constant_composite(table, corners);
        let table = self.private(table, initial);
        let pointer = self.chain(self.t.vec2, StorageClass::Private, table, &[corner])?;
        let uv = self.load(self.t.vec2, pointer)?;
        let (u, v) = (
            self.lane(self.t.float, uv, 0)?,
            self.lane(self.t.float, uv, 1)?,
        );

        let point = self.fixed(FIXED_POINT)?;
        let size = match declarations
            .iter()
            .find(|d| d.semantic == Semantic::PointSize)
        {
            Some(d) => {
                let pointer = output(self, d.register)?;
                let value = self.load(self.t.vec4, pointer)?;
                self.lane(self.t.float, value, d.mask.trailing_zeros().min(3))?
            }
            None => self.lane(self.t.float, point, 0)?,
        };
        let minimum = self.lane(self.t.float, point, 1)?;
        let maximum = self.lane(self.t.float, point, 2)?;
        let size = self.glsl(self.t.float, GLOp::FMax, &[size, minimum])?;
        let size = self.glsl(self.t.float, GLOp::FMin, &[size, maximum])?;
        let [x, y, z, w] = [0, 1, 2, 3].map(|k| self.lane(self.t.float, position, k));
        let (x, y, z, w) = (x?, y?, z?, w?);
        let clip = self.clip()?;
        let width = self.lane(self.t.float, clip, 0)?;
        let height_raw = self.lane(self.t.float, clip, 1)?;
        let height = op!(self.f_negate(self.t.float, None, height_raw));
        let corner = |e: &mut Self, value: Word, side: Word, scale: Word| {
            let normalized = op!(e.f_div(e.t.float, None, value, w));
            let half = op!(e.f_mul(e.t.float, None, scale, size));
            let moved = op!(e.f_mul(e.t.float, None, side, half));
            Ok::<_, Error>(op!(e.f_add(e.t.float, None, normalized, moved)))
        };
        let qx = corner(self, x, u, width)?;
        let qy = corner(self, y, v, height)?;
        let qz = op!(self.f_div(self.t.float, None, z, w));
        let one = self.float(1.);
        let quad = op!(self.composite_construct(self.t.vec4, None, [qx, qy, qz, one]));
        // A point whose W is not positive, of no size or, where depth clips,
        // whose center lies outside the depth range draws nothing.
        let zero = self.float(0.);
        let ahead = self.compare(self.t.boolean, 1, w, zero)?;
        let behind = op!(self.logical_not(self.t.boolean, None, ahead));
        let empty = self.compare(self.t.boolean, 2, size, zero)?;
        let depth_clips = self.lane(self.t.float, point, 3)?;
        let depth_clips = self.compare(self.t.boolean, 5, depth_clips, zero)?;
        let near = self.compare(self.t.boolean, 4, z, zero)?;
        let far = self.compare(self.t.boolean, 1, z, w)?;
        let outside = op!(self.logical_or(self.t.boolean, None, near, far));
        let outside = op!(self.logical_and(self.t.boolean, None, depth_clips, outside));
        let culled = op!(self.logical_or(self.t.boolean, None, behind, empty));
        let culled = op!(self.logical_or(self.t.boolean, None, culled, outside));
        let nothing = self.vec4([0., 0., -1., 1.]);
        let culled = self.splat(self.t.bvec4, culled)?;
        let quad = self.select(self.t.vec4, culled, nothing, quad)?;
        let expanding = self.splat(self.t.bvec4, expand)?;
        let adapted = self.select(self.t.vec4, expanding, quad, position)?;

        // A line's last pixel is the one whose D3D9 center, an integer
        // window coordinate, is nearest the end. The point lands on that
        // pixel's Vulkan center, half a pixel on, so no tie rule decides it.
        let half = self.float(0.5);
        let two = self.float(2.);
        let snap = |e: &mut Self, value: Word, scale: Word, flip: bool| {
            let normalized = op!(e.f_div(e.t.float, None, value, w));
            let size = op!(e.f_div(e.t.float, None, one, scale));
            let size = e.glsl(e.t.float, GLOp::FAbs, &[size])?;
            let from = if flip {
                op!(e.f_sub(e.t.float, None, one, normalized))
            } else {
                op!(e.f_add(e.t.float, None, normalized, one))
            };
            let window = op!(e.f_mul(e.t.float, None, from, half));
            let window = op!(e.f_mul(e.t.float, None, window, size));
            let window = op!(e.f_add(e.t.float, None, window, half));
            let pixel = e.glsl(e.t.float, GLOp::Floor, &[window])?;
            let pixel = op!(e.f_add(e.t.float, None, pixel, half));
            let scaled = op!(e.f_mul(e.t.float, None, pixel, two));
            let scaled = op!(e.f_div(e.t.float, None, scaled, size));
            Ok::<_, Error>(if flip {
                op!(e.f_sub(e.t.float, None, one, scaled))
            } else {
                op!(e.f_sub(e.t.float, None, scaled, one))
            })
        };
        let px = snap(self, x, width, false)?;
        let py = snap(self, y, height_raw, true)?;
        let pixel = op!(self.composite_construct(self.t.vec4, None, [px, py, qz, one]));
        let unseen = op!(self.logical_or(self.t.boolean, None, behind, outside));
        let unseen = self.splat(self.t.bvec4, unseen)?;
        let away = self.vec4([2., 2., 0., 1.]);
        let pixel = self.select(self.t.vec4, unseen, away, pixel)?;
        let last = self.splat(self.t.bvec4, last)?;
        let adapted = self.select(self.t.vec4, last, pixel, adapted)?;
        let size = self.builtin(self.t.float, StorageClass::Output, BuiltIn::PointSize);
        self.store(size, one)?;

        let su = op!(self.f_add(self.t.float, None, u, one));
        let su = op!(self.f_mul(self.t.float, None, su, half));
        let sv = op!(self.f_sub(self.t.float, None, one, v));
        let sv = op!(self.f_mul(self.t.float, None, sv, half));
        let coordinate = op!(self.composite_construct(self.t.vec4, None, [su, sv, zero, one]));
        let sprite = op!(self.logical_and(self.t.boolean, None, expand, sprite));
        let sprite = self.splat(self.t.bvec4, sprite)?;
        let none = self.vec4([0.; 4]);
        let coordinate = self.select(self.t.vec4, sprite, coordinate, none)?;
        let variable = self.fixed_varying(linkage, SPRITE, StorageClass::Output);
        self.store(variable, coordinate)?;
        let bias = self.lane(self.t.float, clip, 3)?;
        let bias = self.select(self.t.float, unbiased, zero, bias)?;
        let depth = self.lane(self.t.float, clip, 2)?;
        let clip =
            op!(self.composite_construct(self.t.vec4, None, [width, height_raw, depth, bias]));
        Ok((adapted, clip))
    }

    pub(super) fn point_sprite(&mut self, linkage: &Linkage) -> Result<(), Error> {
        let p = self.p;
        let coordinates: Vec<_> = p
            .inputs
            .values()
            .flatten()
            .filter(|d| matches!(d.semantic, Semantic::TexCoord(_)) && d.mask & 3 != 0)
            .map(|d| (d.register, d.mask))
            .collect();
        if coordinates.is_empty() {
            return Ok(());
        }
        let variable = self.fixed_varying(linkage, SPRITE, StorageClass::Input);
        let sprite = self.load(self.t.vec4, variable)?;
        let w = self.lane(self.t.float, sprite, 3)?;
        let zero = self.float(0.);
        let on = self.compare(self.t.boolean, 5, w, zero)?;
        let on = self.splat(self.t.bvec4, on)?;
        for (r, mask) in coordinates {
            let at = self.int(i32::from(r));
            let pointer = self.chain(self.t.vec4, StorageClass::Private, self.r.inputs, &[at])?;
            let value = self.load(self.t.vec4, pointer)?;
            let pick = [
                if mask & 1 != 0 { 4 } else { 0 },
                if mask & 2 != 0 { 5 } else { 1 },
                2,
                3,
            ];
            let replaced = self.shuffle(self.t.vec4, value, sprite, &pick)?;
            let value = self.select(self.t.vec4, on, replaced, value)?;
            self.store(pointer, value)?;
        }
        Ok(())
    }

    pub(super) fn fog(&mut self, linkage: &Linkage) -> Result<(), Error> {
        let (float, boolean, vec4) = (self.t.float, self.t.boolean, self.t.vec4);
        let variable = self.fixed_varying(linkage, FOG, StorageClass::Input);
        let fog = self.load(vec4, variable)?;
        let variable = self.fixed_varying(linkage, POSITION, StorageClass::Input);
        let position = self.load(vec4, variable)?;
        let window = self.coord()?;
        let window = self.lane(float, window, 2)?;
        let fog_color = self.fixed(FIXED_FOG_COLOR)?;
        let params = self.fixed(FIXED_FOG)?;
        let mode = self.lane(float, params, 0)?;
        let mode = op!(self.convert_f_to_u(self.t.uint, None, mode));
        let [start, end, density] = [1, 2, 3].map(|k| self.lane(float, params, k));
        let (start, end, density) = (start?, end?, density?);

        let given = self.lane(float, fog, 0)?;
        let positioned = self.uint_bits(mode, 32)?;
        let positioned = self.splat(self.t.bvec4, positioned)?;
        let coordinate = self.select(vec4, positioned, position, fog)?;
        let distance = self.lane(float, coordinate, 3)?;
        let windowed = self.uint_bits(mode, 16)?;
        let distance = self.select(float, windowed, window, distance)?;
        let mut rows = Vec::new();
        for row in 0..4 {
            let row = self.fixed(FIXED_FOG_MATRIX + row)?;
            rows.push(op!(self.dot(float, None, coordinate, row)));
        }
        let transformed = op!(self.composite_construct(vec4, None, rows));
        let eye_given = self.uint_bits(mode, 64)?;
        let eye_given = self.splat(self.t.bvec4, eye_given)?;
        let eye = self.select(vec4, eye_given, coordinate, transformed)?;
        let eye_w = self.lane(float, eye, 3)?;
        let eye = self.shuffle(self.t.vec3, eye, eye, &[0, 1, 2])?;
        let eye_w = op!(self.composite_construct(self.t.vec3, None, [eye_w; 3]));
        let eye = op!(self.f_div(self.t.vec3, None, eye, eye_w));
        let ranged = self.glsl(float, GLOp::Length, &[eye])?;
        let range = self.uint_bits(mode, 8)?;
        let distance = self.select(float, range, ranged, distance)?;

        let (zero, one) = (self.float(0.), self.float(1.));
        let undensed = self.compare(boolean, 2, density, zero)?;
        let scaled = op!(self.f_mul(float, None, density, distance));
        let negated = op!(self.f_negate(float, None, scaled));
        let exponential = self.glsl(float, GLOp::Exp, &[negated])?;
        let exponential = self.select(float, undensed, one, exponential)?;
        let squared = op!(self.f_mul(float, None, scaled, scaled));
        let squared = op!(self.f_negate(float, None, squared));
        let squared = self.glsl(float, GLOp::Exp, &[squared])?;
        let squared = self.select(float, undensed, one, squared)?;

        let distance = op!(self.f_div(float, None, distance, density));
        let rising = self.compare(boolean, 1, end, start)?;
        let (high, low) = (
            self.select(float, rising, zero, one)?,
            self.select(float, rising, one, zero)?,
        );
        let low_edge = self.glsl(float, GLOp::FMin, &[start, end])?;
        let high_edge = self.glsl(float, GLOp::FMax, &[start, end])?;
        let span = op!(self.f_sub(float, None, end, start));
        let left = op!(self.f_sub(float, None, end, distance));
        let mut linear = op!(self.f_div(float, None, left, span));
        let beyond = self.compare(boolean, 3, distance, high_edge)?;
        linear = self.select(float, beyond, high, linear)?;
        let before = self.compare(boolean, 6, distance, low_edge)?;
        linear = self.select(float, before, low, linear)?;
        let closer = self.compare(boolean, 4, distance, end)?;
        let step = self.select(float, closer, one, zero)?;
        let level = self.compare(boolean, 2, end, start)?;
        linear = self.select(float, level, step, linear)?;

        let seven = self.uint(7);
        let formula = op!(self.bitwise_and(self.t.uint, None, mode, seven));
        let mut factor = given;
        for (value, result) in [(1, exponential), (2, squared), (3, linear)] {
            let value = self.uint(value);
            let chosen = op!(self.i_equal(boolean, None, formula, value));
            factor = self.select(float, chosen, result, factor)?;
        }
        let factor = self.glsl(float, GLOp::FClamp, &[factor, zero, one])?;
        let color = self.load(vec4, self.r.colors[0])?;
        let factor = op!(self.composite_construct(self.t.vec3, None, [factor; 3]));
        let rgb = self.shuffle(self.t.vec3, color, color, &[0, 1, 2])?;
        let fog_rgb = self.shuffle(self.t.vec3, fog_color, fog_color, &[0, 1, 2])?;
        let mixed = self.glsl(self.t.vec3, GLOp::FMix, &[fog_rgb, rgb, factor])?;
        let fogged = self.shuffle(vec4, mixed, color, &[0, 1, 2, 6])?;
        let alpha = self.lane(float, fog_color, 3)?;
        let enabled = self.compare(boolean, 5, alpha, zero)?;
        let enabled = self.splat(self.t.bvec4, enabled)?;
        let color = self.select(vec4, enabled, fogged, color)?;
        self.store(self.r.colors[0], color)
    }
}
