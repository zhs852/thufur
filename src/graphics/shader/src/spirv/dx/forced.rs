//! Target-independent rasterization: D3D rasterizes at a forced sample
//! count, shades each pixel a primitive touches once and blends that once
//! into single-sample targets. Vulkan has no such mode, so a generated
//! geometry shader enlarges each triangle by half a pixel, which gives
//! every touched pixel a fragment, and passes the triangle's vertices in
//! fixed point; the pixel shader tests D3D's standard sample positions
//! against the edges, discards a pixel none is inside and reads the rest
//! as its coverage. Fixed-function blending then applies once per pixel.
use super::super::blit::{global, module};
use crate::bytecode::Error;
use crate::program::Program;
use crate::spirv::{Emitter, Linkage, failure};
use rspirv::{
    binary::Assemble,
    dr::{Builder, Operand},
    spirv::{
        self, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel, GlslStd450Op,
        StorageClass, Word,
    },
};

/// The byte offset of the geometry shader's push constants: the viewport's
/// x, y, width and height as Vulkan takes them.
pub const FORCED_VIEWPORT: u32 = 16;

/// Fixed-point steps of a pixel, as D3D snaps vertices.
const STEPS: f32 = 256.;

/// D3D's standard sample positions, in sixteenths of a pixel from its
/// center.
pub(super) fn positions(samples: u32) -> Option<&'static [(i64, i64)]> {
    Some(match samples {
        2 => &[(4, 4), (-4, -4)],
        4 => &[(-2, -6), (6, -2), (-6, 2), (2, 6)],
        8 => &[
            (1, -3),
            (-1, 3),
            (5, 1),
            (-3, -5),
            (-5, 5),
            (-7, -1),
            (3, 7),
            (7, -7),
        ],
        16 => &[
            (1, 1),
            (-1, -3),
            (-3, 2),
            (4, -1),
            (-5, -2),
            (2, 5),
            (5, 3),
            (3, -5),
            (-2, 6),
            (0, -7),
            (-4, -6),
            (-6, 4),
            (-8, 0),
            (7, -4),
            (6, 7),
            (-7, -8),
        ],
        _ => return None,
    })
}

pub(super) fn declare(e: &mut Emitter) {
    let zero = e.uint(0);
    e.dx.forced = Some(e.private(e.t.uint, zero));
}

/// Clip distances follow the two vectors of corners, one scalar per plane.
fn clip_location(b: &mut Builder, variable: Word, location: u32, plane: u32) {
    b.decorate(
        variable,
        Decoration::Location,
        [Operand::LiteralBit32(location + 2 + plane / 4)],
    );
    b.decorate(
        variable,
        Decoration::Component,
        [Operand::LiteralBit32(plane % 4)],
    );
}

pub(super) fn coverage(e: &mut Emitter, linkage: &Linkage, samples: u32) -> Result<(), Error> {
    let location = linkage.varyings.len() as u32;
    let positions = positions(samples).ok_or_else(failure)?;
    let variable = e.dx.forced.ok_or_else(failure)?;
    e.b.capability(Capability::Int64);
    let long = e.b.type_int(64, 1);
    let constant = |e: &mut Emitter, value: i64| e.b.constant_bit64(long, value as u64);
    let mut corners = Vec::new();
    for (k, lanes) in [(0, 4), (1, 2)] {
        let input = e.interface(e.t.uvec4, StorageClass::Input);
        e.decorate(input, Decoration::Location, &[location + k]);
        e.decorate(input, Decoration::Flat, &[]);
        let value = e.load(e.t.uvec4, input)?;
        for lane in 0..lanes {
            let word = e.lane(e.t.uint, value, lane)?;
            let word = e.b.bitcast(e.t.int, None, word).map_err(|_| failure())?;
            corners.push(e.b.s_convert(long, None, word).map_err(|_| failure())?);
        }
    }
    let coord = e.coord()?;
    let mut center = Vec::new();
    for lane in 0..2 {
        let value = e.lane(e.t.float, coord, lane)?;
        let value = e.glsl(e.t.float, GlslStd450Op::Floor, &[value])?;
        let value =
            e.b.convert_f_to_s(e.t.int, None, value)
                .map_err(|_| failure())?;
        let value = e.b.s_convert(long, None, value).map_err(|_| failure())?;
        let steps = constant(e, STEPS as i64);
        let value = e.b.i_mul(long, None, value, steps).map_err(|_| failure())?;
        let half = constant(e, STEPS as i64 / 2);
        center.push(e.b.i_add(long, None, value, half).map_err(|_| failure())?);
    }
    let vertices = [
        [corners[0], corners[1]],
        [corners[2], corners[3]],
        [corners[4], corners[5]],
    ];
    let sub =
        |e: &mut Emitter, a: Word, b: Word| e.b.i_sub(long, None, a, b).map_err(|_| failure());
    let mul =
        |e: &mut Emitter, a: Word, b: Word| e.b.i_mul(long, None, a, b).map_err(|_| failure());
    // Twice the signed area: a negative one reverses every edge, so that
    // inside is positive whichever way the triangle winds.
    let cross = |e: &mut Emitter, from: [Word; 2], to: [Word; 2], at: [Word; 2]| {
        let (dx, dy) = (sub(e, to[0], from[0])?, sub(e, to[1], from[1])?);
        let (px, py) = (sub(e, at[0], from[0])?, sub(e, at[1], from[1])?);
        let (a, b) = (mul(e, dx, py)?, mul(e, dy, px)?);
        sub(e, a, b)
    };
    let area = cross(e, vertices[0], vertices[1], vertices[2])?;
    let zero = constant(e, 0);
    let negative =
        e.b.s_less_than(e.t.boolean, None, area, zero)
            .map_err(|_| failure())?;
    let empty =
        e.b.i_equal(e.t.boolean, None, area, zero)
            .map_err(|_| failure())?;
    let mut edges = Vec::new();
    for k in 0..3 {
        let (from, to) = (vertices[k], vertices[(k + 1) % 3]);
        let mut direction = Vec::new();
        for lane in 0..2 {
            let d = sub(e, to[lane], from[lane])?;
            let flipped = e.b.s_negate(long, None, d).map_err(|_| failure())?;
            direction.push(e.select(long, negative, flipped, d)?);
        }
        let (dx, dy) = (direction[0], direction[1]);
        let (px, py) = (sub(e, center[0], from[0])?, sub(e, center[1], from[1])?);
        let (a, b) = (mul(e, dx, py)?, mul(e, dy, px)?);
        let at_center = sub(e, a, b)?;
        // D3D's top-left rule, y down: a sample on an edge is inside when
        // the edge is a left edge or a top one.
        let up =
            e.b.s_less_than(e.t.boolean, None, dy, zero)
                .map_err(|_| failure())?;
        let flat =
            e.b.i_equal(e.t.boolean, None, dy, zero)
                .map_err(|_| failure())?;
        let right =
            e.b.s_greater_than(e.t.boolean, None, dx, zero)
                .map_err(|_| failure())?;
        let top =
            e.b.logical_and(e.t.boolean, None, flat, right)
                .map_err(|_| failure())?;
        let tie =
            e.b.logical_or(e.t.boolean, None, up, top)
                .map_err(|_| failure())?;
        edges.push((dx, dy, at_center, tie));
    }
    // Fixed-function clipping would test the enlarged triangle only at
    // the pixel center, losing partially covered pixels at clip planes.
    let mut clips = Vec::new();
    if linkage.distances[0] != 0 {
        e.b.capability(Capability::InterpolationFunction);
        for plane in 0..linkage.distances[0] {
            let input = e.interface(e.t.float, StorageClass::Input);
            clip_location(&mut e.b, input, location, plane);
            clips.push(input);
        }
    }
    let mut mask = e.uint(0);
    for (i, &(sx, sy)) in positions.iter().enumerate() {
        let mut inside = e.boolean(true);
        if !clips.is_empty() {
            let xy = [sx, sy].map(|v| e.float(v as f32 / 16.));
            let offset = e.b.constant_composite(e.t.vec2, xy);
            let zero = e.float(0.);
            for &input in &clips {
                let distance = e.glsl(
                    e.t.float,
                    GlslStd450Op::InterpolateAtOffset,
                    &[input, offset],
                )?;
                let kept =
                    e.b.f_ord_greater_than_equal(e.t.boolean, None, distance, zero)
                        .map_err(|_| failure())?;
                inside =
                    e.b.logical_and(e.t.boolean, None, inside, kept)
                        .map_err(|_| failure())?;
            }
        }
        let step = STEPS as i64 / 16;
        let (sx, sy) = (constant(e, sx * step), constant(e, sy * step));
        for &(dx, dy, at_center, tie) in &edges {
            let (a, b) = (mul(e, dx, sy)?, mul(e, dy, sx)?);
            let offset = sub(e, a, b)?;
            let value =
                e.b.i_add(long, None, at_center, offset)
                    .map_err(|_| failure())?;
            let positive =
                e.b.s_greater_than(e.t.boolean, None, value, zero)
                    .map_err(|_| failure())?;
            let on =
                e.b.i_equal(e.t.boolean, None, value, zero)
                    .map_err(|_| failure())?;
            let on =
                e.b.logical_and(e.t.boolean, None, on, tie)
                    .map_err(|_| failure())?;
            let edge =
                e.b.logical_or(e.t.boolean, None, positive, on)
                    .map_err(|_| failure())?;
            inside =
                e.b.logical_and(e.t.boolean, None, inside, edge)
                    .map_err(|_| failure())?;
        }
        let (bit, none) = (e.uint(1 << i), e.uint(0));
        let bit = e.select(e.t.uint, inside, bit, none)?;
        mask =
            e.b.bitwise_or(e.t.uint, None, mask, bit)
                .map_err(|_| failure())?;
    }
    let none = e.uint(0);
    let mask = e.select(e.t.uint, empty, none, mask)?;
    e.store(variable, mask)?;
    let uncovered =
        e.b.i_equal(e.t.boolean, None, mask, none)
            .map_err(|_| failure())?;
    e.kill_when(uncovered)
}

pub fn forced_geometry(linkage: &Linkage, pixel: &Program) -> Result<Vec<u32>, Error> {
    let modes = linkage
        .varyings
        .iter()
        .map(|&s| {
            let d = pixel.inputs.values().flatten().find(|d| d.semantic == s);
            match d {
                Some(d) if d.flat => Mode::Flat,
                Some(d) if d.noperspective => Mode::Linear,
                _ => Mode::Perspective,
            }
        })
        .collect::<Vec<_>>();
    Ok(Geometry::new().emit(&modes, linkage.distances))
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Perspective,
    Linear,
    Flat,
}

struct Geometry {
    b: Builder,
    glsl: Word,
    boolean: Word,
    float: Word,
    int: Word,
    uint: Word,
    vec2: Word,
    vec3: Word,
    vec4: Word,
    uvec4: Word,
    bvec3: Word,
}

/// A vertex of the clipped polygon, as weights of the three inputs.
type Weights = Word;

impl Geometry {
    fn new() -> Self {
        let (mut b, glsl) = module();
        b.capability(Capability::Geometry);
        let boolean = b.type_bool();
        let float = b.type_float(32, None);
        let int = b.type_int(32, 1);
        let uint = b.type_int(32, 0);
        Self {
            glsl,
            boolean,
            float,
            int,
            uint,
            vec2: b.type_vector(float, 2),
            vec3: b.type_vector(float, 3),
            vec4: b.type_vector(float, 4),
            uvec4: b.type_vector(uint, 4),
            bvec3: b.type_vector(boolean, 3),
            b,
        }
    }

    fn f(&mut self, value: f32) -> Word {
        self.b.constant_bit32(self.float, value.to_bits())
    }

    fn u(&mut self, value: u32) -> Word {
        self.b.constant_bit32(self.uint, value)
    }

    fn add(&mut self, ty: Word, a: Word, b: Word) -> Word {
        self.b.f_add(ty, None, a, b).unwrap()
    }

    fn sub(&mut self, ty: Word, a: Word, b: Word) -> Word {
        self.b.f_sub(ty, None, a, b).unwrap()
    }

    fn mul(&mut self, a: Word, b: Word) -> Word {
        self.b.f_mul(self.float, None, a, b).unwrap()
    }

    fn div(&mut self, a: Word, b: Word) -> Word {
        self.b.f_div(self.float, None, a, b).unwrap()
    }

    fn scale(&mut self, ty: Word, v: Word, s: Word) -> Word {
        self.b.vector_times_scalar(ty, None, v, s).unwrap()
    }

    fn lane(&mut self, ty: Word, v: Word, lane: u32) -> Word {
        self.b.composite_extract(ty, None, v, [lane]).unwrap()
    }

    fn glsl(&mut self, ty: Word, op: GlslStd450Op, args: &[Word]) -> Word {
        let glsl = self.glsl;
        self.b
            .ext_inst(
                ty,
                None,
                glsl,
                op as u32,
                args.iter().map(|&a| Operand::IdRef(a)),
            )
            .unwrap()
    }

    fn combine(&mut self, ty: Word, weights: Word, values: [Word; 3]) -> Word {
        let mut sum = None;
        for (i, value) in values.into_iter().enumerate() {
            let weight = self.lane(self.float, weights, i as u32);
            let term = self.scale(ty, value, weight);
            sum = Some(match sum {
                Some(sum) => self.add(ty, sum, term),
                None => term,
            });
        }
        sum.unwrap()
    }

    fn cross(&mut self, from: Word, to: Word, at: Word) -> Word {
        let d = self.sub(self.vec2, to, from);
        let p = self.sub(self.vec2, at, from);
        let (dx, dy) = (self.lane(self.float, d, 0), self.lane(self.float, d, 1));
        let (px, py) = (self.lane(self.float, p, 0), self.lane(self.float, p, 1));
        let (a, b) = (self.mul(dx, py), self.mul(dy, px));
        self.sub(self.float, a, b)
    }

    fn emit(mut self, modes: &[Mode], [clip, cull]: [u32; 2]) -> Vec<u32> {
        let b = &mut self.b;
        let three = b.constant_bit32(self.uint, 3);
        let points = b.type_array(self.vec4, three);
        let positions = global(b, points, StorageClass::Input);
        b.decorate(
            positions,
            Decoration::BuiltIn,
            [Operand::BuiltIn(BuiltIn::Position)],
        );
        let primitive_in = global(b, self.int, StorageClass::Input);
        b.decorate(
            primitive_in,
            Decoration::BuiltIn,
            [Operand::BuiltIn(BuiltIn::PrimitiveId)],
        );
        let position = global(b, self.vec4, StorageClass::Output);
        b.decorate(
            position,
            Decoration::BuiltIn,
            [Operand::BuiltIn(BuiltIn::Position)],
        );
        let primitive = global(b, self.int, StorageClass::Output);
        b.decorate(
            primitive,
            Decoration::BuiltIn,
            [Operand::BuiltIn(BuiltIn::PrimitiveId)],
        );
        let mut interface = vec![positions, primitive_in, position, primitive];
        let mut varyings = Vec::new();
        for (location, &mode) in modes.iter().enumerate() {
            let input = global(b, points, StorageClass::Input);
            let output = global(b, self.vec4, StorageClass::Output);
            for variable in [input, output] {
                b.decorate(
                    variable,
                    Decoration::Location,
                    [Operand::LiteralBit32(location as u32)],
                );
            }
            interface.extend([input, output]);
            varyings.push((input, output, mode));
        }
        let mut edges = [0; 2];
        for (k, edge) in edges.iter_mut().enumerate() {
            *edge = global(b, self.uvec4, StorageClass::Output);
            let location = (modes.len() + k) as u32;
            b.decorate(
                *edge,
                Decoration::Location,
                [Operand::LiteralBit32(location)],
            );
            b.decorate(*edge, Decoration::Flat, []);
            interface.push(*edge);
        }
        let block = b.type_struct([self.vec4]);
        b.decorate(block, Decoration::Block, []);
        b.member_decorate(
            block,
            0,
            Decoration::Offset,
            [Operand::LiteralBit32(FORCED_VIEWPORT)],
        );
        let push = global(b, block, StorageClass::PushConstant);
        let void = b.type_void();
        let function = b.type_function(void, []);
        let main = b
            .begin_function(void, None, spirv::FunctionControl::NONE, function)
            .unwrap();
        b.begin_block(None).unwrap();

        let mut vertices = [0; 3];
        let vec4_input = self.b.type_pointer(None, StorageClass::Input, self.vec4);
        for (i, vertex) in vertices.iter_mut().enumerate() {
            let index = self.u(i as u32);
            let at = self
                .b
                .access_chain(vec4_input, None, positions, [index])
                .unwrap();
            *vertex = self.b.load(self.vec4, None, at, None, []).unwrap();
        }
        let mut attributes = Vec::new();
        for &(input, output, mode) in &varyings {
            let values: [Word; 3] = std::array::from_fn(|i| {
                let index = self.u(i as u32);
                let at = self
                    .b
                    .access_chain(vec4_input, None, input, [index])
                    .unwrap();
                self.b.load(self.vec4, None, at, None, []).unwrap()
            });
            attributes.push((values, output, mode));
        }
        let vec4_push = self
            .b
            .type_pointer(None, StorageClass::PushConstant, self.vec4);
        let zero = self.u(0);
        let at = self.b.access_chain(vec4_push, None, push, [zero]).unwrap();
        let viewport = self.b.load(self.vec4, None, at, None, []).unwrap();
        let primitive_id = self.b.load(self.int, None, primitive_in, None, []).unwrap();

        // Cull distances reject the original primitive as a whole. Clip
        // distances instead travel to the fragment like smooth varyings.
        let mut clips = Vec::new();
        let mut visible = self.b.constant_true(self.boolean);
        for (count, builtin, capability) in [
            (clip, BuiltIn::ClipDistance, Capability::ClipDistance),
            (cull, BuiltIn::CullDistance, Capability::CullDistance),
        ] {
            if count == 0 {
                continue;
            }
            self.b.capability(capability);
            let length = self.u(count);
            let planes = self.b.type_array(self.float, length);
            let array = self.b.type_array(planes, three);
            let input = global(&mut self.b, array, StorageClass::Input);
            self.b
                .decorate(input, Decoration::BuiltIn, [Operand::BuiltIn(builtin)]);
            interface.push(input);
            let pointer = self.b.type_pointer(None, StorageClass::Input, self.float);
            for plane in 0..count {
                let index = self.u(plane);
                let values: [Word; 3] = std::array::from_fn(|i| {
                    let vertex = self.u(i as u32);
                    let at = self
                        .b
                        .access_chain(pointer, None, input, [vertex, index])
                        .unwrap();
                    self.b.load(self.float, None, at, None, []).unwrap()
                });
                let values = self.b.composite_construct(self.vec3, None, values).unwrap();
                if builtin == BuiltIn::ClipDistance {
                    let output = global(&mut self.b, self.float, StorageClass::Output);
                    clip_location(&mut self.b, output, modes.len() as u32, plane);
                    interface.push(output);
                    clips.push((values, output));
                } else {
                    let zero = self.b.constant_null(self.vec3);
                    let outside = self
                        .b
                        .f_ord_less_than(self.bvec3, None, values, zero)
                        .unwrap();
                    let reject = self.b.all(self.boolean, None, outside).unwrap();
                    let keep = self.b.logical_not(self.boolean, None, reject).unwrap();
                    visible = self
                        .b
                        .logical_and(self.boolean, None, visible, keep)
                        .unwrap();
                }
            }
        }

        // Clipping to W past a small epsilon keeps every vertex in front;
        // a polygon of up to four vertices results, as weights.
        let epsilon = self.f(1e-6);
        let distances: [Word; 3] = std::array::from_fn(|i| {
            let w = self.lane(self.float, vertices[i], 3);
            self.sub(self.float, w, epsilon)
        });
        let fzero = self.f(0.);
        let inside: [Word; 3] = std::array::from_fn(|i| {
            self.b
                .f_ord_greater_than(self.boolean, None, distances[i], fzero)
                .unwrap()
        });
        let units: [Word; 3] = std::array::from_fn(|i| {
            let lanes = [0, 1, 2].map(|k| if k == i { 1. } else { 0. });
            let lanes = lanes.map(|v| self.f(v));
            self.b.constant_composite(self.vec3, lanes)
        });
        let mut polygon = [units[0]; 4];
        let mut count = self.u(0);
        for k in 0..3 {
            let (i, j) = (k, (k + 1) % 3);
            let difference = self.sub(self.float, distances[i], distances[j]);
            let t = self.div(distances[i], difference);
            let one = self.f(1.);
            let s = self.sub(self.float, one, t);
            let (a, b) = (
                self.scale(self.vec3, units[i], s),
                self.scale(self.vec3, units[j], t),
            );
            let crossing = self.add(self.vec3, a, b);
            let crosses = self
                .b
                .logical_not_equal(self.boolean, None, inside[i], inside[j])
                .unwrap();
            for (keep, weights) in [(inside[i], units[i]), (crosses, crossing)] {
                for (slot, entry) in polygon.iter_mut().enumerate() {
                    let index = self.u(slot as u32);
                    let here = self.b.i_equal(self.boolean, None, count, index).unwrap();
                    let here = self.b.logical_and(self.boolean, None, here, keep).unwrap();
                    let here = self
                        .b
                        .composite_construct(self.bvec3, None, [here; 3])
                        .unwrap();
                    *entry = self
                        .b
                        .select(self.vec3, None, here, weights, *entry)
                        .unwrap();
                }
                let (one, none) = (self.u(1), self.u(0));
                let step = self.b.select(self.uint, None, keep, one, none).unwrap();
                count = self.b.i_add(self.uint, None, count, step).unwrap();
            }
        }
        let context = Context {
            vertices,
            attributes: &attributes,
            clips: &clips,
            viewport,
            primitive_id,
            position,
            primitive,
            edges,
        };
        for (triangle, least) in [([0, 1, 2], 3), ([0, 2, 3], 4)] {
            let least = self.u(least);
            let enough = self
                .b
                .u_greater_than_equal(self.boolean, None, count, least)
                .unwrap();
            let enough = self
                .b
                .logical_and(self.boolean, None, enough, visible)
                .unwrap();
            let (yes, merge) = (self.b.id(), self.b.id());
            self.b
                .selection_merge(merge, spirv::SelectionControl::NONE)
                .unwrap();
            self.b.branch_conditional(enough, yes, merge, []).unwrap();
            self.b.begin_block(Some(yes)).unwrap();
            self.triangle(&context, triangle.map(|k| polygon[k]));
            self.b.branch(merge).unwrap();
            self.b.begin_block(Some(merge)).unwrap();
        }
        self.b.ret().unwrap();
        self.b.end_function().unwrap();
        self.b
            .entry_point(ExecutionModel::Geometry, main, "main", interface);
        self.b.execution_mode(main, ExecutionMode::Triangles, []);
        self.b
            .execution_mode(main, ExecutionMode::OutputTriangleStrip, []);
        self.b
            .execution_mode(main, ExecutionMode::OutputVertices, [6]);
        self.b.execution_mode(main, ExecutionMode::Invocations, [1]);
        self.b.module().assemble()
    }

    fn triangle(&mut self, c: &Context, weights: [Weights; 3]) {
        let clip: [Word; 3] = weights.map(|w| self.combine(self.vec4, w, c.vertices));
        let origin = self
            .b
            .vector_shuffle(self.vec2, None, c.viewport, c.viewport, [0, 1])
            .unwrap();
        let size = self
            .b
            .vector_shuffle(self.vec2, None, c.viewport, c.viewport, [2, 3])
            .unwrap();
        let half = self.f(0.5);
        let half_size = self.scale(self.vec2, size, half);
        let limit = self.f((1 << 21) as f32);
        let lower = self.f(-((1 << 21) as f32));
        let limits = self
            .b
            .composite_construct(self.vec2, None, [limit; 2])
            .unwrap();
        let lowers = self
            .b
            .composite_construct(self.vec2, None, [lower; 2])
            .unwrap();
        let one = self.f(1.);
        let ones = self
            .b
            .composite_construct(self.vec2, None, [one; 2])
            .unwrap();
        // Window coordinates, kept to a guard band fixed point holds.
        let window: [Word; 3] = clip.map(|v| {
            let xy = self
                .b
                .vector_shuffle(self.vec2, None, v, v, [0, 1])
                .unwrap();
            let w = self.lane(self.float, v, 3);
            let reciprocal = self.div(one, w);
            let ndc = self.scale(self.vec2, xy, reciprocal);
            let shifted = self.add(self.vec2, ndc, ones);
            let scaled = self.b.f_mul(self.vec2, None, shifted, half_size).unwrap();
            let at = self.add(self.vec2, origin, scaled);
            self.glsl(self.vec2, GlslStd450Op::FClamp, &[at, lowers, limits])
        });
        let area = self.cross(window[0], window[1], window[2]);
        let fzero = self.f(0.);
        let solid = self
            .b
            .f_ord_not_equal(self.boolean, None, area, fzero)
            .unwrap();
        let (yes, merge) = (self.b.id(), self.b.id());
        self.b
            .selection_merge(merge, spirv::SelectionControl::NONE)
            .unwrap();
        self.b.branch_conditional(solid, yes, merge, []).unwrap();
        self.b.begin_block(Some(yes)).unwrap();

        let steps = self.f(STEPS);
        let snapped: [Word; 3] = window.map(|q| {
            let scaled = self.scale(self.vec2, q, steps);
            let rounded = self.glsl(self.vec2, GlslStd450Op::RoundEven, &[scaled]);
            let ivec2 = self.b.type_vector(self.int, 2);
            let fixed = self.b.convert_f_to_s(ivec2, None, rounded).unwrap();
            let uvec2 = self.b.type_vector(self.uint, 2);
            self.b.bitcast(uvec2, None, fixed).unwrap()
        });
        let uvec2 = self.b.type_vector(self.uint, 2);
        let first = self
            .b
            .vector_shuffle(self.uvec4, None, snapped[0], snapped[1], [0, 1, 2, 3])
            .unwrap();
        let unused = self.u(0);
        let unused = self
            .b
            .composite_construct(uvec2, None, [unused; 2])
            .unwrap();
        let second = self
            .b
            .vector_shuffle(self.uvec4, None, snapped[2], unused, [0, 1, 2, 3])
            .unwrap();

        // Each edge as a line, positive inside, moved out by half a pixel
        // and a little more for the snapping.
        let sign = self.glsl(self.float, GlslStd450Op::FSign, &[area]);
        let lines: [Word; 3] = std::array::from_fn(|k| {
            let (a, b) = (window[k], window[(k + 1) % 3]);
            let (ax, ay) = (self.lane(self.float, a, 0), self.lane(self.float, a, 1));
            let (bx, by) = (self.lane(self.float, b, 0), self.lane(self.float, b, 1));
            let x = self.sub(self.float, ay, by);
            let y = self.sub(self.float, bx, ax);
            let (p, q) = (self.mul(ax, by), self.mul(bx, ay));
            let z = self.sub(self.float, p, q);
            self.b
                .composite_construct(self.vec3, None, [x, y, z])
                .unwrap()
        });
        let outward = self.f(0.5 + 1. / 64.);
        let moved: [Word; 3] = lines.map(|line| {
            let line = self.scale(self.vec3, line, sign);
            let (x, y) = (
                self.lane(self.float, line, 0),
                self.lane(self.float, line, 1),
            );
            let x = self.glsl(self.float, GlslStd450Op::FAbs, &[x]);
            let y = self.glsl(self.float, GlslStd450Op::FAbs, &[y]);
            let reach = self.add(self.float, x, y);
            let reach = self.mul(reach, outward);
            let z = self.lane(self.float, line, 2);
            let z = self.add(self.float, z, reach);
            self.b
                .composite_insert(self.vec3, None, z, line, [2])
                .unwrap()
        });
        let reciprocal_area = self.div(one, area);
        for k in 0..3 {
            // The enlarged corner where the edges either side of vertex k
            // meet, and its barycentric weights in the triangle: an edge's
            // line at a point is the area of that point and the edge.
            let corner = self.glsl(
                self.vec3,
                GlslStd450Op::Cross,
                &[moved[(k + 2) % 3], moved[k]],
            );
            let z = self.lane(self.float, corner, 2);
            let reciprocal = self.div(one, z);
            let corner = self.scale(self.vec3, corner, reciprocal);
            let corner = self
                .b
                .composite_insert(self.vec3, None, one, corner, [2])
                .unwrap();
            let screen: [Word; 3] = std::array::from_fn(|i| {
                let line = lines[(i + 1) % 3];
                let value = self.b.dot(self.float, None, line, corner).unwrap();
                self.mul(value, reciprocal_area)
            });
            let screen = self.b.composite_construct(self.vec3, None, screen).unwrap();
            // Perspective weights divide by each vertex's W.
            let over: [Word; 3] = std::array::from_fn(|i| {
                let weight = self.lane(self.float, screen, i as u32);
                let w = self.lane(self.float, clip[i], 3);
                self.div(weight, w)
            });
            let total = self.add(self.float, over[0], over[1]);
            let total = self.add(self.float, total, over[2]);
            let normal = self.div(one, total);
            let perspective = self.b.composite_construct(self.vec3, None, over).unwrap();
            let perspective = self.scale(self.vec3, perspective, normal);
            let inputs = self.combine(self.vec3, perspective, weights);
            let linear = self.combine(self.vec3, screen, weights);
            let at = self.combine(self.vec4, inputs, c.vertices);
            self.b.store(c.position, at, None, []).unwrap();
            self.b.store(c.primitive, c.primitive_id, None, []).unwrap();
            for &(values, output) in c.clips {
                let value = self.b.dot(self.float, None, inputs, values).unwrap();
                self.b.store(output, value, None, []).unwrap();
            }
            for &(values, output, mode) in c.attributes {
                let value = match mode {
                    Mode::Perspective => self.combine(self.vec4, inputs, values),
                    Mode::Linear => self.combine(self.vec4, linear, values),
                    Mode::Flat => values[0],
                };
                self.b.store(output, value, None, []).unwrap();
            }
            self.b.store(c.edges[0], first, None, []).unwrap();
            self.b.store(c.edges[1], second, None, []).unwrap();
            self.b.emit_vertex().unwrap();
        }
        self.b.end_primitive().unwrap();
        self.b.branch(merge).unwrap();
        self.b.begin_block(Some(merge)).unwrap();
    }
}

struct Context<'a> {
    vertices: [Word; 3],
    attributes: &'a [([Word; 3], Word, Mode)],
    clips: &'a [(Word, Word)],
    viewport: Word,
    primitive_id: Word,
    position: Word,
    primitive: Word,
    edges: [Word; 2],
}
