use crate::bytecode::{Error, ErrorKind, Stage};
use crate::program::{Program, Semantic};
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{self, Decoration, StorageClass, Word};
use std::collections::BTreeMap;

mod blit;
pub mod dx;
mod fixed;
mod flow;
mod indirect;
mod operations;
mod registers;
mod samples;
mod stages;

pub use blit::{BLIT_CONSTANTS, BLIT_SOURCE, blit_fragment, blit_vertex};
pub use indirect::{
    DISPATCH_ARGUMENTS, DISPATCH_CONSTANTS, DISPATCH_COUNT, DISPATCH_SOURCE, dispatch_arguments,
};
pub use samples::{SAMPLE_CONSTANTS, Samples, sample_read, sample_write};

/// The descriptor bindings both stages share: one uniform block per stage,
/// then the combined image samplers of each stage's units.
pub const VERTEX_BLOCK: u32 = 0;
pub const PIXEL_BLOCK: u32 = 1;
pub const VERTEX_SAMPLERS: u32 = 2;
pub const PIXEL_SAMPLERS: u32 = 8;
/// The uniform blocks of DX geometry, hull and domain shaders.
pub const GEOMETRY_BLOCK: u32 = PIXEL_SAMPLERS + 16;
pub const HULL_BLOCK: u32 = GEOMETRY_BLOCK + 1;
pub const DOMAIN_BLOCK: u32 = GEOMETRY_BLOCK + 2;

/// The uniform block's layout in bytes: the vertex adaptation, the control
/// words, the integer registers, the fixed-function state, then the packed
/// float constants.
pub const BLOCK_CLIP: usize = 0;
pub const BLOCK_CONTROL: usize = 16;
pub const BLOCK_INTEGERS: usize = 32;
pub const BLOCK_CONSTANTS: usize = BLOCK_INTEGERS + dx::INDEXED_BASE * 4;

/// The fixed-function vectors of the vertex block: six clip planes, then
/// the point state (default size, minimum, maximum, and 1 where points
/// outside the depth range are clipped).
pub const FIXED_PLANES: usize = 0;
pub const FIXED_POINT: usize = 6;
/// The fixed-function vectors of the pixel block: the fog color, whose
/// alpha enables fog, the fog parameters (mode, start, end, density), then
/// the fog matrix's rows.
pub const FIXED_FOG_COLOR: usize = 0;
pub const FIXED_FOG: usize = 1;
pub const FIXED_FOG_MATRIX: usize = 2;

/// The vertex stage's push constants for each run of primitives a draw
/// records: the run's first vertex, and `RUN_*` flags.
pub const PUSH_BYTES: u32 = 8;
/// Each six vertices of the run are one point's copies, drawn as a quad.
pub const RUN_POINTS: u32 = 1;
/// The quads' texture coordinates span point sprites.
pub const RUN_SPRITES: u32 = 2;
/// The run's depth takes no constant bias.
pub const RUN_UNBIASED: u32 = 4;
/// Each vertex is a line's end, drawn as a point on the pixel holding it.
pub const RUN_LAST_PIXEL: u32 = 8;

/// Control word three of the vertex block: clamp legacy colors and fog.
pub const VERTEX_CLAMP: u32 = 1;
/// Control word three of the pixel block: clamp color 0 for a normalized
/// target, and which fragments a conditional color discards. Words one and
/// two are the alpha test's comparison and reference; word zero of either
/// block holds the boolean registers.
pub const PIXEL_CLAMP: u32 = 1;
pub const PIXEL_DISCARD_UNCOLORED: u32 = 2;
pub const PIXEL_DISCARD_COLORED: u32 = 4;
/// The control word of a DX vertex block that holds the targets' layers.
pub const DX_LAYERS: u32 = 0;
/// Rasterizer state queried by DX shaders, including stages before the pixel shader.
pub const DX_SAMPLES: u32 = 1;
pub const DX_CENTERED: u32 = 2;
pub const DX_VERTEX_BASE: u32 = 3;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Linkage {
    pub varyings: Vec<Semantic>,
    /// Clip and cull plane counts at the input of the forced-sample geometry shader.
    pub distances: [u32; 2],
    pub targets: u8,
    /// Colors take the provoking vertex's value.
    pub flat: bool,
    /// The vertex stage writes a clip distance for each plane.
    pub clip: bool,
    /// A DX geometry or hull shader follows, which reads each output
    /// register, position included, at the register's location, as D3D
    /// links stages by register.
    pub registers: bool,
}

impl Linkage {
    pub fn new(
        vertex: &Program,
        pixel: &Program,
        stream: u32,
        flat: bool,
        clip: bool,
        targets: u8,
    ) -> Self {
        // Distances and the original layer index pass through varyings.
        let generated = |s: Semantic| {
            pixel.dx.is_some()
                && (s == Semantic::Position
                    || s.system() && !s.distance() && s != Semantic::Usage(14, 9))
        };
        let outputs = match &vertex.dx {
            // A stream the shader cannot emit fails its translation.
            Some(dx) if vertex.stage == Stage::Geometry => {
                dx.rasterized(vertex.major, stream).unwrap_or_default()
            }
            _ => vertex.outputs.clone(),
        };
        let written = |s: Semantic| {
            s != Semantic::PointSize
                && !generated(s)
                && outputs.values().flatten().any(|d| d.semantic == s)
        };
        let mut varyings: Vec<Semantic> = pixel
            .inputs
            .values()
            .flatten()
            .map(|d| d.semantic)
            .filter(|&s| written(s))
            .collect();
        varyings.dedup();
        let mut distances = [0; 2];
        for d in outputs.values().flatten().filter(|d| d.semantic.distance()) {
            distances[usize::from(!d.semantic.clip_distance())] += d.mask.count_ones();
        }
        Self {
            varyings,
            distances,
            targets,
            flat,
            clip,
            registers: false,
        }
    }

    fn fixed(&self, k: u32) -> u32 {
        self.varyings.len() as u32 + k
    }

    fn location(&self, semantic: Semantic) -> Option<u32> {
        self.varyings
            .iter()
            .position(|&s| s == semantic)
            .map(|at| at as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Constant {
    Register(u16),
    Literal([f32; 4]),
}

/// The uniform block's float constants, in packed order: the registers a
/// program reads and its DEFs, or with relative addressing every register.
pub fn constants(p: &Program) -> Vec<Constant> {
    let mut registers = p.uniforms.clone();
    registers.extend(p.literals.keys().copied());
    registers
        .into_iter()
        .map(|r| match p.literals.get(&r) {
            Some(bits) => Constant::Literal(bits.map(f32::from_bits)),
            None => Constant::Register(r),
        })
        .collect()
}

/// A vertex program's inputs: each one's attribute slot and location.
pub fn attributes(p: &Program) -> Option<Vec<(u32, u32)>> {
    p.inputs
        .values()
        .flatten()
        .map(|d| Some((d.semantic.slot()?, u32::from(d.register))))
        .collect()
}

fn failure() -> Error {
    Error {
        offset: 0,
        kind: ErrorKind::Domain,
    }
}

/// Samplers with their bit set in `compared` sample depth images by comparing
/// Z with the texel, as D3D9 samples a shadow map.
pub fn translate(p: &Program, linkage: &Linkage, compared: u16) -> Result<Vec<u32>, Error> {
    if p.dx.is_some() || p.major >= 4 || !matches!(p.stage, Stage::Vertex | Stage::Fragment) {
        return Err(failure());
    }
    let mut uniforms = p.uniforms.clone();
    uniforms.extend(p.literals.keys().copied());
    let mut e = Emitter::new(p, uniforms.into_iter().collect());
    e.compared = compared;
    stages::translate(&mut e, linkage)?;
    use rspirv::binary::Assemble;
    Ok(e.b.module().assemble())
}

struct Types {
    void: Word,
    boolean: Word,
    float: Word,
    int: Word,
    uint: Word,
    vec2: Word,
    vec3: Word,
    vec4: Word,
    bvec4: Word,
    ivec4: Word,
    uvec4: Word,
}

pub(crate) struct Emitter<'a> {
    p: &'a Program,
    b: Builder,
    glsl: Word,
    t: Types,
    uniforms: Vec<u16>,
    compared: u16,
    scalars: BTreeMap<(Word, u32), Word>,
    interface: Vec<Word>,
    r: registers::Registers,
    dx: dx::State,
}

impl<'a> Emitter<'a> {
    fn new(p: &'a Program, uniforms: Vec<u16>) -> Self {
        let mut b = Builder::new();
        b.set_version(1, 0);
        b.capability(spirv::Capability::Shader);
        let glsl = b.ext_inst_import("GLSL.std.450");
        b.memory_model(spirv::AddressingModel::Logical, spirv::MemoryModel::GLSL450);
        let boolean = b.type_bool();
        let float = b.type_float(32, None);
        let int = b.type_int(32, 1);
        let uint = b.type_int(32, 0);
        let t = Types {
            void: b.type_void(),
            boolean,
            float,
            int,
            uint,
            vec2: b.type_vector(float, 2),
            vec3: b.type_vector(float, 3),
            vec4: b.type_vector(float, 4),
            bvec4: b.type_vector(boolean, 4),
            ivec4: b.type_vector(int, 4),
            uvec4: b.type_vector(uint, 4),
        };
        Self {
            p,
            b,
            glsl,
            t,
            uniforms,
            compared: 0,
            scalars: BTreeMap::new(),
            interface: Vec::new(),
            r: registers::Registers::default(),
            dx: dx::State::default(),
        }
    }

    fn scalar(&mut self, ty: Word, bits: u32) -> Word {
        if let Some(&id) = self.scalars.get(&(ty, bits)) {
            return id;
        }
        let id = if ty == self.t.boolean {
            if bits != 0 {
                self.b.constant_true(ty)
            } else {
                self.b.constant_false(ty)
            }
        } else {
            self.b.constant_bit32(ty, bits)
        };
        self.scalars.insert((ty, bits), id);
        id
    }

    fn float(&mut self, value: f32) -> Word {
        self.scalar(self.t.float, value.to_bits())
    }

    fn int(&mut self, value: i32) -> Word {
        self.scalar(self.t.int, value as u32)
    }

    fn uint(&mut self, value: u32) -> Word {
        self.scalar(self.t.uint, value)
    }

    fn boolean(&mut self, value: bool) -> Word {
        self.scalar(self.t.boolean, u32::from(value))
    }

    fn vector(&mut self, ty: Word, lanes: [Word; 4]) -> Word {
        self.b.constant_composite(ty, lanes)
    }

    fn vec4(&mut self, values: [f32; 4]) -> Word {
        let lanes = values.map(|v| self.float(v));
        self.vector(self.t.vec4, lanes)
    }

    fn pointer(&mut self, class: StorageClass, ty: Word) -> Word {
        self.b.type_pointer(None, class, ty)
    }

    /// A module-scope variable, also while a block is open, where the
    /// builder would place it in the block.
    fn global(&mut self, ty: Word, class: StorageClass, initial: Option<Word>) -> Word {
        let pointer = self.pointer(class, ty);
        let id = self.b.id();
        let mut operands = vec![Operand::StorageClass(class)];
        operands.extend(initial.map(Operand::IdRef));
        self.b
            .module_mut()
            .types_global_values
            .push(rspirv::dr::Instruction::new(
                spirv::Op::Variable,
                Some(pointer),
                Some(id),
                operands,
            ));
        id
    }

    fn private(&mut self, ty: Word, initial: Word) -> Word {
        self.global(ty, StorageClass::Private, Some(initial))
    }

    fn interface(&mut self, ty: Word, class: StorageClass) -> Word {
        let variable = self.global(ty, class, None);
        self.interface.push(variable);
        variable
    }

    fn decorate(&mut self, target: Word, decoration: Decoration, values: &[u32]) {
        self.b.decorate(
            target,
            decoration,
            values.iter().map(|&v| Operand::LiteralBit32(v)),
        );
    }

    fn builtin(&mut self, ty: Word, class: StorageClass, builtin: spirv::BuiltIn) -> Word {
        let variable = self.interface(ty, class);
        self.b
            .decorate(variable, Decoration::BuiltIn, [Operand::BuiltIn(builtin)]);
        variable
    }

    fn load(&mut self, ty: Word, pointer: Word) -> Result<Word, Error> {
        self.b
            .load(ty, None, pointer, None, [])
            .map_err(|_| failure())
    }

    fn store(&mut self, pointer: Word, value: Word) -> Result<(), Error> {
        self.b
            .store(pointer, value, None, [])
            .map_err(|_| failure())
    }

    fn chain(
        &mut self,
        ty: Word,
        class: StorageClass,
        base: Word,
        indexes: &[Word],
    ) -> Result<Word, Error> {
        let pointer = self.pointer(class, ty);
        self.b
            .access_chain(pointer, None, base, indexes.iter().copied())
            .map_err(|_| failure())
    }

    fn glsl(
        &mut self,
        ty: Word,
        op: rspirv::spirv::GlslStd450Op,
        args: &[Word],
    ) -> Result<Word, Error> {
        let glsl = self.glsl;
        self.b
            .ext_inst(
                ty,
                None,
                glsl,
                op as u32,
                args.iter().map(|&a| Operand::IdRef(a)),
            )
            .map_err(|_| failure())
    }

    fn lane(&mut self, ty: Word, vector: Word, lane: u32) -> Result<Word, Error> {
        self.b
            .composite_extract(ty, None, vector, [lane])
            .map_err(|_| failure())
    }

    fn shuffle(&mut self, ty: Word, a: Word, b: Word, lanes: &[u32]) -> Result<Word, Error> {
        self.b
            .vector_shuffle(ty, None, a, b, lanes.iter().copied())
            .map_err(|_| failure())
    }

    fn splat(&mut self, ty: Word, value: Word) -> Result<Word, Error> {
        self.b
            .composite_construct(ty, None, [value; 4])
            .map_err(|_| failure())
    }

    fn select(&mut self, ty: Word, condition: Word, yes: Word, no: Word) -> Result<Word, Error> {
        self.b
            .select(ty, None, condition, yes, no)
            .map_err(|_| failure())
    }

    fn block(&mut self, label: Word) -> Result<(), Error> {
        self.b.begin_block(Some(label)).map_err(|_| failure())?;
        Ok(())
    }

    fn branch(&mut self, label: Word) -> Result<(), Error> {
        self.b.branch(label).map_err(|_| failure())
    }

    fn when(
        &mut self,
        condition: Word,
        then: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (yes, merge) = (self.b.id(), self.b.id());
        self.b
            .selection_merge(merge, spirv::SelectionControl::NONE)
            .map_err(|_| failure())?;
        self.b
            .branch_conditional(condition, yes, merge, [])
            .map_err(|_| failure())?;
        self.block(yes)?;
        then(self)?;
        self.branch(merge)?;
        self.block(merge)
    }

    fn kill_when(&mut self, condition: Word) -> Result<(), Error> {
        let (yes, merge) = (self.b.id(), self.b.id());
        self.b
            .selection_merge(merge, spirv::SelectionControl::NONE)
            .map_err(|_| failure())?;
        self.b
            .branch_conditional(condition, yes, merge, [])
            .map_err(|_| failure())?;
        self.block(yes)?;
        self.b.kill().map_err(|_| failure())?;
        self.block(merge)
    }
}
