//! Shader resource views and samplers: each texture argument is an image or
//! texel buffer of its own, and each sampler slot a separate sampler, so the
//! pipeline's samplers carry D3D's filtering, addressing, border, level
//! clamps and comparison. A 1D view is a 2D image one texel high.
use super::{IMAGES, Numeric, SAMPLER_COUNT, SAMPLERS, SETS, TEXEL_BUFFERS};
use crate::bytecode::{
    COMPARISON, DX_SAMPLER_SHIFT, Error, GATHER_COMPONENT_SHIFT, Instruction, Opcode,
    Operand as Register, ResourceShape, Stage,
};
use crate::dx::root::{ELEMENT_BITS, RangeKind};
use crate::program::Program;
use crate::spirv::{Emitter, failure};
use rspirv::dr::Operand;
use rspirv::spirv::{self, Decoration, Dim, ImageOperands, StorageClass, Word};
use std::collections::BTreeMap;
use thufur_driver_protocol::dx12::{descriptor, view_class};

/// How a texture argument's view is declared.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Shape {
    Buffer,
    /// 2D, or 1D one texel high.
    Texture2D,
    Texture2DArray,
    Texture3D,
    Cube,
    CubeArray,
    Texture2DMs,
    Texture2DMsArray,
}

impl Shape {
    /// A binding and presence bit for each indexed view type.
    pub fn variant(self, numeric: Numeric) -> u32 {
        self as u32 * 3 + numeric as u32
    }

    /// Whether a D3D12 reserved texture may be of the shape, and so a
    /// fetch from it may find tiles unmapped.
    fn reservable(self) -> bool {
        matches!(
            self,
            Self::Texture2D | Self::Texture2DArray | Self::Cube | Self::CubeArray
        )
    }

    fn new(shape: ResourceShape) -> Option<Self> {
        Some(match shape.dimension {
            1 => Self::Buffer,
            2 | 3 => Self::Texture2D,
            4 => Self::Texture2DMs,
            5 => Self::Texture3D,
            6 => Self::Cube,
            7 | 8 => Self::Texture2DArray,
            9 => Self::Texture2DMsArray,
            10 => Self::CubeArray,
            _ => return None,
        })
    }

    pub(super) fn dim(self) -> Dim {
        match self {
            Self::Buffer => Dim::DimBuffer,
            Self::Texture3D => Dim::Dim3D,
            Self::Cube | Self::CubeArray => Dim::DimCube,
            _ => Dim::Dim2D,
        }
    }

    pub(super) fn arrayed(self, heap: bool) -> bool {
        matches!(
            self,
            Self::Texture2DArray | Self::CubeArray | Self::Texture2DMsArray
        ) || heap && self.size_lanes() == 2
    }

    fn multisampled(self) -> bool {
        matches!(self, Self::Texture2DMs | Self::Texture2DMsArray)
    }

    /// The lanes of a size query: an image's dimensions, then its layers.
    fn size_lanes(self) -> u32 {
        match self {
            Self::Buffer => 1,
            Self::Texture2D | Self::Cube | Self::Texture2DMs => 2,
            _ => 3,
        }
    }
}

/// How a stage uses a texture argument.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Sampled or loaded through a view.
    View,
    /// A UAV's image, read and written as storage in its view's format.
    Storage,
    /// A UAV's image that atomics also update, all of it as 32-bit
    /// unsigned words through an `R32_UINT` view.
    Atomic,
}

/// A texture argument of a stage, which the pipeline binds at
/// `IMAGES + argument`, or `TEXEL_BUFFERS + argument` for a buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Resource {
    pub argument: usize,
    pub indexed: bool,
    pub shape: Shape,
    pub numeric: Numeric,
    /// The sampler slots it is sampled through with a depth comparison,
    /// which a depth view takes in hardware and the shader computes for a
    /// color one.
    pub compared: u16,
    pub access: Access,
}

impl Resource {
    /// Indexed SRVs cover the first 128 slots once for each type the
    /// shader uses. The remaining slots still name individual UAVs.
    pub fn binding(self) -> u32 {
        let first = if self.shape == Shape::Buffer {
            TEXEL_BUFFERS
        } else {
            IMAGES
        };
        first
            + if self.indexed {
                self.shape.variant(self.numeric)
            } else {
                self.argument as u32
            }
    }

    pub fn count(self) -> u32 {
        if self.indexed { super::SRVS } else { 1 }
    }
}

fn numeric(returns: u8) -> Numeric {
    match returns {
        0 => Numeric::Float,
        1 => Numeric::Unsigned,
        _ => Numeric::Signed,
    }
}

/// A UAV image argument's shape and numeric type, as its declaration
/// gives them; a 1D image is 2D one texel high.
fn storage(p: &Program, argument: usize, atomic: bool) -> Option<(Shape, Numeric, Access)> {
    let shape = match p.sampler_types.get(argument)? & 15 {
        2 => Shape::Texture2D,
        4 => Shape::Texture3D,
        5 => Shape::Texture2DArray,
        _ => return None,
    };
    Some(if atomic {
        (shape, Numeric::Unsigned, Access::Atomic)
    } else {
        let returns = *p.sampler_returns.get(argument)?;
        (shape, numeric(returns), Access::Storage)
    })
}

fn uav(p: &Program, argument: usize) -> bool {
    p.dx.as_ref()
        .and_then(|b| b.resources.get(argument))
        .is_some_and(|r| r.index >= 128)
}

/// A shader's texture arguments, and the sampler slots it samples with.
pub fn resources(p: &Program) -> Result<(Vec<Resource>, u16), Error> {
    // Under a root signature an argument is a register of the space, whose
    // descriptors may view any shape.
    let rooted = p.dx.as_ref().is_some_and(|b| b.root.is_some());
    let mut resources: BTreeMap<(usize, Option<(Shape, Numeric)>), Resource> = BTreeMap::new();
    let mut samplers = 0u16;
    // A 64-bit atomic takes the R64_UINT view beside the storage one.
    let atomic: Vec<usize> = (p.code.iter())
        .filter(|i| {
            i.op.atomic() && !matches!(i.op, Opcode::WideAtomic | Opcode::WideAtomicCompareExchange)
        })
        .filter_map(|i| Some(i.operands[i.resource_operand()?].index()))
        .collect();
    for i in &p.code {
        let Some(at) = i.resource_operand() else {
            continue;
        };
        let argument = i.operands[at].index();
        let (shape, numeric, access) = match i.resource_shape {
            Some(_) if i.op == Opcode::TexInfo && uav(p, argument) => {
                storage(p, argument, atomic.contains(&argument)).ok_or_else(failure)?
            }
            Some(shape) => (
                Shape::new(shape).ok_or_else(failure)?,
                numeric(shape.returns),
                Access::View,
            ),
            None if matches!(i.op, Opcode::ImageLoad | Opcode::ImageStore) || i.op.atomic() => {
                storage(p, argument, atomic.contains(&argument)).ok_or_else(failure)?
            }
            None => return Err(failure()),
        };
        use Opcode::*;
        let comparison = match i.op {
            TexLd | TexLdl | TexLdd => Some(i.token & COMPARISON != 0),
            Gather4Compare | Gather4OffsetCompare => Some(true),
            Gather4 | Gather4Offset | TexLod => Some(false),
            _ => None,
        };
        let compared = if comparison == Some(true) {
            1 << sampler(i)
        } else {
            0
        };
        let indexed = !rooted
            && argument < super::SRVS as usize
            && p.dx.as_ref().is_some_and(|b| b.indexed_shapes != 0);
        let argument = if indexed { 0 } else { argument };
        let resource = Resource {
            argument,
            indexed,
            shape,
            numeric,
            compared,
            access,
        };
        let key = (argument, (rooted || indexed).then_some((shape, numeric)));
        let declared = resources.entry(key).or_insert(resource);
        let compared = resource.compared;
        let resource = Resource {
            compared: declared.compared,
            ..resource
        };
        if *declared != resource {
            return Err(failure());
        }
        declared.compared |= compared;
        if comparison.is_some() {
            samplers |= if i.sampler_relative.is_some() {
                u16::MAX
            } else {
                1 << sampler(i)
            };
        }
    }
    Ok((resources.into_values().collect(), samplers))
}

fn sampler(i: &Instruction) -> u32 {
    (i.token >> DX_SAMPLER_SHIFT) & (SAMPLER_COUNT - 1)
}

/// A declared view: its variable, image type and how it was declared.
#[derive(Clone, Copy)]
pub(in crate::spirv) struct Image {
    pub(super) variable: Word,
    pub(super) ty: Word,
    pub(super) shape: Shape,
    pub(super) numeric: Numeric,
    /// A D3D12 argument's view class and whether it is a storage view:
    /// `variable` is then its view array until `resolved` picks the entry.
    pub(super) heap: Option<(u32, bool)>,
    /// The resolved heap entry's flags, including its comparison precision.
    pub(super) flags: Option<Word>,
    pub(super) entry: Option<Word>,
}

impl Image {
    /// A heap's single layers and cubes share the array view. Their
    /// coordinates carry an extra zero, omitted from GetDimensions.
    pub(super) fn single_layer(self) -> bool {
        self.entry.is_some() && self.shape.size_lanes() == 2
    }

    pub(super) fn size_lanes(self) -> u32 {
        self.shape.size_lanes() + u32::from(self.single_layer())
    }
}

/// The `view_class` of a shape a D3D12 view may have.
fn heap_class(shape: Shape) -> Option<u32> {
    Some(match shape {
        Shape::Texture2D => view_class::PLANE,
        Shape::Texture2DArray => view_class::ARRAY,
        Shape::Texture3D => view_class::VOLUME,
        Shape::Texture2DMs => view_class::MULTISAMPLE,
        Shape::Texture2DMsArray => view_class::MULTISAMPLE_ARRAY,
        Shape::Cube | Shape::CubeArray => view_class::CUBE_ARRAY,
        _ => return None,
    })
}

impl Emitter<'_> {
    pub(in crate::spirv) fn declare_resources(&mut self) -> Result<(), Error> {
        let set = match self.p.stage {
            Stage::Vertex | Stage::Compute => SETS[0],
            Stage::Fragment => SETS[1],
            Stage::Geometry => SETS[2],
            Stage::Hull => SETS[3],
            Stage::Domain => SETS[4],
        };
        let (resources, samplers) = resources(self.p)?;
        if resources.iter().any(|r| r.access != Access::View) {
            for capability in [
                spirv::Capability::StorageImageReadWithoutFormat,
                spirv::Capability::StorageImageWriteWithoutFormat,
                spirv::Capability::ImageQuery,
            ] {
                self.b.capability(capability);
            }
        }
        for r in resources {
            let scalar = match r.numeric {
                Numeric::Float => self.t.float,
                Numeric::Unsigned => self.t.uint,
                Numeric::Signed => self.t.int,
            };
            let heap = self.root().is_some();
            match r.shape {
                Shape::Buffer => self.b.capability(spirv::Capability::SampledBuffer),
                Shape::Cube if heap => self.b.capability(spirv::Capability::SampledCubeArray),
                Shape::CubeArray => self.b.capability(spirv::Capability::SampledCubeArray),
                _ => {}
            }
            let (sampled, format) = match r.access {
                Access::View => (1, spirv::ImageFormat::Unknown),
                Access::Storage => (2, spirv::ImageFormat::Unknown),
                Access::Atomic => (2, spirv::ImageFormat::R32ui),
            };
            let ty = self.b.type_image(
                scalar,
                r.shape.dim(),
                0,
                u32::from(r.shape.arrayed(heap)),
                u32::from(r.shape.multisampled()),
                sampled,
                format,
                None,
            );
            if heap {
                // A typed buffer's descriptor holds its address and layout,
                // which a load decodes.
                if r.shape == Shape::Buffer {
                    continue;
                }
                let shape = heap_class(r.shape).ok_or_else(failure)?;
                let storage = r.access != Access::View;
                let returns = if storage {
                    u32::from(*self.p.sampler_returns.get(r.argument).ok_or_else(failure)?)
                } else {
                    r.numeric as u32
                };
                let image = Image {
                    variable: self.heap_array(ty, storage)?,
                    ty,
                    shape: r.shape,
                    numeric: r.numeric,
                    flags: None,
                    entry: None,
                    heap: Some((shape | returns << view_class::RETURNS_SHIFT, storage)),
                };
                self.dx
                    .images
                    .insert((r.argument, r.shape, r.numeric), image);
                continue;
            }
            let declared = if r.indexed {
                if r.shape == Shape::Buffer {
                    self.b.extension("SPV_EXT_descriptor_indexing");
                    self.b
                        .capability(spirv::Capability::UniformTexelBufferArrayDynamicIndexing);
                } else {
                    self.b
                        .capability(spirv::Capability::SampledImageArrayDynamicIndexing);
                }
                let count = self.uint(r.count());
                self.b.type_array(ty, count)
            } else {
                ty
            };
            let variable = self.global(declared, StorageClass::UniformConstant, None);
            self.decorate(variable, Decoration::DescriptorSet, &[set]);
            self.decorate(variable, Decoration::Binding, &[r.binding()]);
            let image = Image {
                variable,
                ty,
                shape: r.shape,
                numeric: r.numeric,
                flags: None,
                entry: None,
                heap: None,
            };
            self.dx
                .images
                .insert((r.argument, r.shape, r.numeric), image);
        }
        if self.root().is_some() {
            return self.declare_memory(set);
        }
        let ty = self.b.type_sampler();
        if super::indexed_samplers(self.p) {
            self.b
                .capability(spirv::Capability::SampledImageArrayDynamicIndexing);
            let count = self.uint(SAMPLER_COUNT);
            let array = self.b.type_array(ty, count);
            let variable = self.global(array, StorageClass::UniformConstant, None);
            self.decorate(variable, Decoration::DescriptorSet, &[set]);
            self.decorate(variable, Decoration::Binding, &[SAMPLERS]);
            self.dx.sampler_array = Some(variable);
        } else {
            for slot in (0..SAMPLER_COUNT).filter(|s| samplers & (1 << s) != 0) {
                let variable = self.global(ty, StorageClass::UniformConstant, None);
                self.decorate(variable, Decoration::DescriptorSet, &[set]);
                self.decorate(variable, Decoration::Binding, &[SAMPLERS + slot]);
                self.dx.samplers.insert(slot as u8, variable);
            }
        }
        self.declare_memory(set)
    }

    /// SAMPLE_INFO and SAMPLE_POS query either the rasterizer or an MS view.
    pub(super) fn sample_query(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let raster = matches!(i.op, Opcode::RasterInfo | Opcode::RasterPos);
        let argument = i.operands[1];
        let zero = self.uint(0);
        let (count, swizzle, flags) = if raster {
            (self.control(crate::spirv::DX_SAMPLES)?, i.token >> 24, None)
        } else {
            let image = self.view_image(argument, i.resource_shape.ok_or_else(failure)?)?;
            let view = self.load(image.ty, image.variable)?;
            self.b.capability(spirv::Capability::ImageQuery);
            let samples = self
                .b
                .image_query_samples(self.t.uint, None, view)
                .map_err(|_| failure())?;
            let bound = self.bound(image, argument.index())?;
            (
                self.select(self.t.uint, bound, samples, zero)?,
                argument.swizzle(),
                image.flags,
            )
        };
        let value = if matches!(i.op, Opcode::SamplePos | Opcode::RasterPos) {
            let sample = sources[if raster { 1 } else { 2 }].ok_or_else(failure)?;
            let index = self.unsigned_x(sample)?;
            let centered = if raster {
                self.control_bits(crate::spirv::DX_CENTERED, 1)?
            } else if self.root().is_some() {
                self.boolean(false)
            } else if let Some(flags) = flags {
                self.bits_set(flags, super::VIEW_CENTERED)?
            } else {
                self.view_bit(super::CENTERED, argument.index())?
            };
            let count = self.select(self.t.uint, centered, zero, count)?;
            self.sample_position(count, index)?
        } else {
            let counts = self
                .b
                .composite_construct(self.t.uvec4, None, [count, zero, zero, zero])
                .map_err(|_| failure())?;
            if i.token & (1 << 16) != 0 {
                self.bits(counts)?
            } else {
                self.b
                    .convert_u_to_f(self.t.vec4, None, counts)
                    .map_err(|_| failure())?
            }
        };
        let lanes: [u32; 4] = std::array::from_fn(|k| swizzle >> (2 * k) & 3);
        self.shuffle(self.t.vec4, value, value, &lanes)
    }

    /// Each power-of-two pattern starts at its sample count. Zero and one
    /// are the center, also returned for out-of-range indices.
    pub(super) fn sample_position(&mut self, count: Word, index: Word) -> Result<Word, Error> {
        let table = if let Some(table) = self.dx.positions {
            table
        } else {
            let mut entries = vec![self.vec4([0.; 4]); 2];
            for n in [2, 4, 8, 16] {
                for &(x, y) in super::forced::positions(n).ok_or_else(failure)? {
                    entries.push(self.vec4([x as f32 / 16., y as f32 / 16., 0., 0.]));
                }
            }
            let length = self.uint(entries.len() as u32);
            let ty = self.b.type_array(self.t.vec4, length);
            let initial = self.b.constant_composite(ty, entries);
            let table = self.private(ty, initial);
            self.dx.positions = Some(table);
            table
        };
        let within = self.below(index, count, 1)?;
        let slot = self
            .b
            .i_add(self.t.uint, None, count, index)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        let slot = self.select(self.t.uint, within, slot, zero)?;
        let address = self.chain(self.t.vec4, StorageClass::Private, table, &[slot])?;
        self.load(self.t.vec4, address)
    }

    /// A sample, load or size query of a texture argument, swizzled as the
    /// argument says.
    pub(in crate::spirv) fn dx_resource(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let a = i.operands;
        let shape = i.resource_shape.ok_or_else(failure)?;
        if i.op == Opcode::BufferLoad && self.root().is_some() {
            let element = self.unsigned_x(sources[1].ok_or_else(failure)?)?;
            let value = self.typed_view_load(a[2], element)?;
            let lanes: Vec<u32> = (0..4).map(|k| (a[2].swizzle() >> (2 * k)) & 3).collect();
            return self.shuffle(self.t.vec4, value, value, &lanes);
        }
        let image = if i.op == Opcode::TexInfo && uav(self.p, a[2].index()) {
            self.storage_image(a[2])?
        } else {
            self.view_image(a[2], shape)?
        };
        let source = |k: usize| sources[k].ok_or_else(failure);
        let value = match i.op {
            Opcode::TexInfo => self.info(i, image, shape, source(1)?)?,
            Opcode::TexLoad | Opcode::BufferLoad | Opcode::TexLoadMs => {
                self.load_texel(i, image, shape, sources)?
            }
            _ => self.sample_view(i, image, shape, sources)?,
        };
        let lanes: Vec<u32> = (0..4).map(|k| (a[2].swizzle() >> (2 * k)) & 3).collect();
        self.shuffle(self.t.vec4, value, value, &lanes)
    }

    /// The texel of a sparse fetch `fetch` makes as a struct of the given
    /// type, keeping whether it found its tiles for the instruction's status.
    fn resident(
        &mut self,
        texel: Word,
        fetch: impl FnOnce(&mut rspirv::dr::Builder, Word) -> Result<Word, rspirv::dr::Error>,
    ) -> Result<Word, Error> {
        self.b.capability(spirv::Capability::SparseResidency);
        let ty = self.b.type_struct([self.t.uint, texel]);
        let pair = fetch(&mut self.b, ty).map_err(|_| failure())?;
        let code = self
            .b
            .composite_extract(self.t.uint, None, pair, [0])
            .map_err(|_| failure())?;
        let resident = self
            .b
            .image_sparse_texels_resident(self.t.boolean, None, code)
            .map_err(|_| failure())?;
        self.dx.resident = Some(resident);
        self.b
            .composite_extract(texel, None, pair, [1])
            .map_err(|_| failure())
    }

    /// Writes whether a feedback instruction's fetch found its tiles: as
    /// its sparse form said, or mapped where it has none, as a fetch from
    /// what cannot be reserved and a load from memory are.
    pub(in crate::spirv) fn write_status(
        &mut self,
        i: &Instruction,
        status: Register,
        guard: Option<Word>,
    ) -> Result<(), Error> {
        let one = self.uint(1);
        let value = match self.dx.resident.take() {
            Some(resident) => {
                let zero = self.uint(0);
                self.select(self.t.uint, resident, one, zero)?
            }
            None => one,
        };
        let value = self.splat(self.t.uvec4, value)?;
        let value = self.cast(self.t.vec4, value)?;
        let mut written = *i;
        written.operands[0] = status;
        self.write(&written, value, guard)
    }

    /// Picks `lanes` of a float vector into a vector of `count` lanes.
    fn narrow(&mut self, value: Word, lanes: &[u32]) -> Result<Word, Error> {
        let ty = match lanes.len() {
            1 => return self.lane(self.t.float, value, lanes[0]),
            2 => self.t.vec2,
            3 => self.t.vec3,
            _ => return Ok(value),
        };
        self.shuffle(ty, value, value, lanes)
    }

    /// `value`'s lanes with `y` in lane 1 and the rest moved up by one,
    /// for a 1D view's row: X, Y, then layer.
    fn row(&mut self, value: Word, y: Word, lanes: u32) -> Result<Word, Error> {
        let ty = if lanes == 2 { self.t.vec2 } else { self.t.vec3 };
        let x = self.lane(self.t.float, value, 0)?;
        let mut parts = vec![x, y];
        if lanes == 3 {
            parts.push(self.lane(self.t.float, value, 1)?);
        }
        self.b
            .composite_construct(ty, None, parts)
            .map_err(|_| failure())
    }

    fn sample_view(
        &mut self,
        i: &Instruction,
        image: Image,
        shape: ResourceShape,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        use Opcode::*;
        let gather = matches!(
            i.op,
            Gather4 | Gather4Compare | Gather4Offset | Gather4OffsetCompare
        );
        if (image.numeric != Numeric::Float && !gather) || image.shape.multisampled() {
            return Err(failure());
        }
        let source = |k: usize| sources[k].ok_or_else(failure);
        let sampler_type = self.b.type_sampler();
        let (sampling, unnormalized) = if self.root().is_some() {
            let element = match i.sampler_relative {
                Some(relative) => {
                    let value = self.source(relative)?;
                    let x = self.unsigned_x(value)?;
                    let last = self.uint((1 << ELEMENT_BITS) - 1);
                    self.glsl(self.t.uint, spirv::GlslStd450Op::UMin, &[x, last])?
                }
                None => self.uint(0),
            };
            let (sampling, shadow) = self.heap_sampler(sampler(i), element)?;
            (sampling, Some(shadow))
        } else if let Some(array) = self.dx.sampler_array {
            let mut slot = self.uint(sampler(i));
            if let Some(relative) = i.sampler_relative {
                let value = self.source(relative)?;
                let offset = self.unsigned_x(value)?;
                slot = self.add_u(slot, offset)?;
                let mask = self.uint(SAMPLER_COUNT - 1);
                slot = self
                    .b
                    .bitwise_and(self.t.uint, None, slot, mask)
                    .map_err(|_| failure())?;
            }
            let pointer =
                self.chain(sampler_type, StorageClass::UniformConstant, array, &[slot])?;
            (self.load(sampler_type, pointer)?, None)
        } else {
            let &sampling = self
                .dx
                .samplers
                .get(&(sampler(i) as u8))
                .ok_or_else(failure)?;
            (self.load(sampler_type, sampling)?, None)
        };
        let view = self.load(image.ty, image.variable)?;
        let sampled_type = self.b.type_sampled_image(image.ty);
        let sampled = self
            .b
            .sampled_image(sampled_type, None, view, sampling)
            .map_err(|_| failure())?;
        let one_dimensional = shape.one_dimensional();
        let lanes: &[u32] = match image.shape {
            Shape::Texture2D => &[0, 1],
            Shape::CubeArray => &[0, 1, 2, 3],
            _ => &[0, 1, 2],
        };
        let half = self.float(0.5);
        let coordinates = if one_dimensional {
            self.row(source(1)?, half, lanes.len() as u32)?
        } else {
            self.narrow(source(1)?, lanes)?
        };
        let coordinates = match unnormalized {
            Some(shadow) => self.normalized(image, view, shadow, coordinates, lanes.len())?,
            None => coordinates,
        };
        let coordinates = if image.single_layer() {
            let ty = if lanes.len() == 2 {
                self.t.vec3
            } else {
                self.t.vec4
            };
            let zero = self.float(0.);
            self.b
                .composite_construct(ty, None, [coordinates, zero])
                .map_err(|_| failure())?
        } else {
            coordinates
        };
        if gather {
            return self.gather(i, image, sampled, coordinates, sources);
        }
        // Gradients span the image's axes, without its layer.
        let axes: &[u32] = match image.shape {
            Shape::Texture3D | Shape::Cube | Shape::CubeArray => &[0, 1, 2],
            _ => &[0, 1],
        };
        let zero = self.float(0.);
        if i.op == TexLod {
            self.b.capability(spirv::Capability::ImageQuery);
            let position = self.narrow(coordinates, axes)?;
            let lod = self
                .b
                .image_query_lod(self.t.vec2, None, sampled, position)
                .map_err(|_| failure())?;
            return self
                .b
                .composite_construct(self.t.vec4, None, [lod, zero, zero])
                .map_err(|_| failure());
        }
        let gradient = |e: &mut Self, value: Word| {
            if one_dimensional {
                e.row(value, zero, 2)
            } else {
                e.narrow(value, axes)
            }
        };
        let comparison = i.token & COMPARISON != 0;
        let mut operands = ImageOperands::NONE;
        let mut arguments = Vec::new();
        let level = |e: &mut Self| e.lane(e.t.float, source(3)?, 0);
        let reference = if comparison {
            Some(self.depth_reference(image, i.operands[2].index(), source(3)?)?)
        } else {
            None
        };
        match i.op {
            TexLd if !comparison && (i.token >> 16) & 255 == 2 => {
                operands |= ImageOperands::BIAS;
                arguments.push(level(self)?);
            }
            TexLd => {}
            TexLdl => {
                operands |= ImageOperands::LOD;
                arguments.push(if comparison { zero } else { level(self)? });
            }
            TexLdd => {
                operands |= ImageOperands::GRAD;
                let dx = gradient(self, source(3)?)?;
                let dy = gradient(self, source(4)?)?;
                arguments.extend([dx, dy]);
            }
            _ => return Err(failure()),
        }
        let mut offset_word = None;
        if i.texel_offset != [0; 3] {
            let [x, y, z] = i.texel_offset.map(|o| self.int(i32::from(o)));
            let offset = if axes.len() == 3 {
                let ty = self.b.type_vector(self.t.int, 3);
                self.b.constant_composite(ty, [x, y, z])
            } else {
                let ty = self.b.type_vector(self.t.int, 2);
                self.b.constant_composite(ty, [x, y])
            };
            operands |= ImageOperands::CONST_OFFSET;
            arguments.push(offset);
            offset_word = Some(offset);
        }
        if let Some(reference) = reference
            && self.computes_comparison(i.operands[2].index())
        {
            let slot = sampler(i);
            let offset = offset_word.map(|offset| (ImageOperands::CONST_OFFSET, offset));
            return self.computed_comparison(image, sampled, coordinates, reference, slot, offset);
        }
        if let Some(clamp) = i.lod_clamp {
            if operands.contains(ImageOperands::LOD) {
                return Err(failure());
            }
            self.b.capability(spirv::Capability::MinLod);
            let clamp = self.source(clamp)?;
            operands |= ImageOperands::MIN_LOD;
            arguments.push(self.lane(self.t.float, clamp, 0)?);
        }
        let explicit = operands.intersects(ImageOperands::LOD | ImageOperands::GRAD);
        let options = (!operands.is_empty()).then_some(operands);
        let arguments = arguments.into_iter().map(Operand::IdRef);
        let (vec4, float) = (self.t.vec4, self.t.float);
        if i.status.is_some() && image.shape.reservable() {
            let texel = if reference.is_some() { float } else { vec4 };
            let value = self.resident(texel, |b, ty| match (reference, explicit) {
                (None, true) => b.image_sparse_sample_explicit_lod(
                    ty,
                    None,
                    sampled,
                    coordinates,
                    operands,
                    arguments,
                ),
                (None, false) => b.image_sparse_sample_implicit_lod(
                    ty,
                    None,
                    sampled,
                    coordinates,
                    options,
                    arguments,
                ),
                (Some(reference), true) => b.image_sparse_sample_dref_explicit_lod(
                    ty,
                    None,
                    sampled,
                    coordinates,
                    reference,
                    operands,
                    arguments,
                ),
                (Some(reference), false) => b.image_sparse_sample_dref_implicit_lod(
                    ty,
                    None,
                    sampled,
                    coordinates,
                    reference,
                    options,
                    arguments,
                ),
            })?;
            return if comparison {
                self.splat(vec4, value)
            } else {
                Ok(value)
            };
        }
        let value = match (reference, explicit) {
            (None, true) => self.b.image_sample_explicit_lod(
                vec4,
                None,
                sampled,
                coordinates,
                operands,
                arguments,
            ),
            (None, false) => self.b.image_sample_implicit_lod(
                vec4,
                None,
                sampled,
                coordinates,
                options,
                arguments,
            ),
            (Some(reference), true) => self.b.image_sample_dref_explicit_lod(
                float,
                None,
                sampled,
                coordinates,
                reference,
                operands,
                arguments,
            ),
            (Some(reference), false) => self.b.image_sample_dref_implicit_lod(
                float,
                None,
                sampled,
                coordinates,
                reference,
                options,
                arguments,
            ),
        }
        .map_err(|_| failure())?;
        if comparison {
            self.splat(vec4, value)
        } else {
            Ok(value)
        }
    }

    /// The four texels around the coordinates of the component the
    /// instruction selects, or their comparisons with a reference.
    fn gather(
        &mut self,
        i: &Instruction,
        image: Image,
        sampled: Word,
        coordinates: Word,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        use Opcode::*;
        let source = |k: usize| sources[k].ok_or_else(failure);
        let programmable = matches!(i.op, Gather4Offset | Gather4OffsetCompare);
        let comparison = matches!(i.op, Gather4Compare | Gather4OffsetCompare);
        let ivec2 = self.b.type_vector(self.t.int, 2);
        let offset = if programmable {
            // D3D reads an offset's low six bits as a signed number.
            self.b.capability(spirv::Capability::ImageGatherExtended);
            let raw = self.cast(self.t.ivec4, source(3)?)?;
            let raw = self.shuffle(ivec2, raw, raw, &[0, 1])?;
            let six = self.int(26);
            let shift = self.b.constant_composite(ivec2, [six, six]);
            let raised = self
                .b
                .shift_left_logical(ivec2, None, raw, shift)
                .map_err(|_| failure())?;
            let offset = self
                .b
                .shift_right_arithmetic(ivec2, None, raised, shift)
                .map_err(|_| failure())?;
            Some((ImageOperands::OFFSET, offset))
        } else if i.texel_offset != [0; 3] {
            let [x, y, _] = i.texel_offset.map(|o| self.int(i32::from(o)));
            let offset = self.b.constant_composite(ivec2, [x, y]);
            Some((ImageOperands::CONST_OFFSET, offset))
        } else {
            None
        };
        let reference = if comparison {
            if image.numeric != Numeric::Float {
                return Err(failure());
            }
            let reference = source(if programmable { 4 } else { 3 })?;
            Some(self.depth_reference(image, i.operands[2].index(), reference)?)
        } else {
            None
        };
        if let Some(reference) = reference
            && self.computes_comparison(i.operands[2].index())
        {
            if !matches!(image.shape, Shape::Texture2D | Shape::Texture2DArray) {
                return Err(failure());
            }
            return self.compared_texels(sampled, coordinates, reference, sampler(i), offset);
        }
        let (operands, arguments) = match offset {
            Some((operands, offset)) => (Some(operands), Some(Operand::IdRef(offset))),
            None => (None, None),
        };
        let result = match (reference, image.numeric) {
            (Some(_), _) | (None, Numeric::Float) => self.t.vec4,
            (None, Numeric::Unsigned) => self.t.uvec4,
            (None, Numeric::Signed) => self.t.ivec4,
        };
        let component = self.uint((i.token >> GATHER_COMPONENT_SHIFT) & 3);
        if i.status.is_some() && image.shape.reservable() {
            let value = self.resident(result, |b, ty| match reference {
                Some(reference) => b.image_sparse_dref_gather(
                    ty,
                    None,
                    sampled,
                    coordinates,
                    reference,
                    operands,
                    arguments,
                ),
                None => b.image_sparse_gather(
                    ty,
                    None,
                    sampled,
                    coordinates,
                    component,
                    operands,
                    arguments,
                ),
            })?;
            return self.cast(self.t.vec4, value);
        }
        let value = match reference {
            Some(reference) => self.b.image_dref_gather(
                self.t.vec4,
                None,
                sampled,
                coordinates,
                reference,
                operands,
                arguments,
            ),
            None => self.b.image_gather(
                result,
                None,
                sampled,
                coordinates,
                component,
                operands,
                arguments,
            ),
        }
        .map_err(|_| failure())?;
        self.cast(self.t.vec4, value)
    }

    /// Texel coordinates in normalized ones where a D3D12 sampler's
    /// parameters, word `shadow`, say it takes them unnormalized, as DDI
    /// 0102 asks: the axes divided by the base level's size.
    fn normalized(
        &mut self,
        image: Image,
        view: Word,
        shadow: Word,
        coordinates: Word,
        count: usize,
    ) -> Result<Word, Error> {
        self.b.capability(spirv::Capability::ImageQuery);
        let axes = if image.shape == Shape::Texture3D {
            3
        } else {
            2
        };
        let lanes = image.size_lanes();
        let ty = self.integer_vector(lanes);
        let zero = self.int(0);
        let size = self
            .b
            .image_query_size_lod(ty, None, view, zero)
            .map_err(|_| failure())?;
        let float = self.t.float;
        let mut parts = Vec::new();
        for lane in 0..count as u32 {
            let value = if count == 1 {
                coordinates
            } else {
                self.lane(float, coordinates, lane)?
            };
            parts.push(if lane < axes {
                let extent = if lanes == 1 {
                    size
                } else {
                    self.lane(self.t.int, size, lane)?
                };
                let extent = self
                    .b
                    .convert_s_to_f(float, None, extent)
                    .map_err(|_| failure())?;
                self.b
                    .f_div(float, None, value, extent)
                    .map_err(|_| failure())?
            } else {
                value
            });
        }
        let normalized = if count == 1 {
            parts[0]
        } else {
            let ty = self.b.type_vector(float, count as u32);
            self.b
                .composite_construct(ty, None, parts)
                .map_err(|_| failure())?
        };
        let flag = self.uint(1 << 28);
        let set = self
            .b
            .bitwise_and(self.t.uint, None, shadow, flag)
            .map_err(|_| failure())?;
        let none = self.uint(0);
        let set = self
            .b
            .i_not_equal(self.t.boolean, None, set, none)
            .map_err(|_| failure())?;
        let ty = if count == 1 {
            float
        } else {
            self.b.type_vector(float, count as u32)
        };
        let set = if count == 1 {
            set
        } else {
            let bvec = self.b.type_vector(self.t.boolean, count as u32);
            self.b
                .composite_construct(bvec, None, vec![set; count])
                .map_err(|_| failure())?
        };
        self.select(ty, set, normalized, coordinates)
    }

    fn integer_vector(&mut self, lanes: u32) -> Word {
        match lanes {
            1 => self.t.int,
            4 => self.t.ivec4,
            n => self.b.type_vector(self.t.int, n),
        }
    }

    /// Whether every lane of the unsigned `value` is below `limit`'s.
    pub(super) fn below(&mut self, value: Word, limit: Word, lanes: u32) -> Result<Word, Error> {
        let ty = match lanes {
            1 => self.t.boolean,
            n => self.b.type_vector(self.t.boolean, n),
        };
        let below = self
            .b
            .u_less_than(ty, None, value, limit)
            .map_err(|_| failure())?;
        if lanes == 1 {
            Ok(below)
        } else {
            self.b
                .all(self.t.boolean, None, below)
                .map_err(|_| failure())
        }
    }

    /// `ld`: a texel by integer address, zero outside the view, its level
    /// or, for a multisampled view, its samples.
    fn load_texel(
        &mut self,
        i: &Instruction,
        image: Image,
        shape: ResourceShape,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        self.b.capability(spirv::Capability::ImageQuery);
        let source = |k: usize| sources[k].ok_or_else(failure);
        let int = self.t.int;
        let mut address = self.cast(self.t.ivec4, source(1)?)?;
        if i.op == Opcode::TexLoad && i.count == 4 {
            let offset = self.cast(self.t.ivec4, source(3)?)?;
            address = self
                .b
                .i_add(self.t.ivec4, None, address, offset)
                .map_err(|_| failure())?;
        }
        let view = self.load(image.ty, image.variable)?;
        let lanes = image.size_lanes();
        let ty = self.integer_vector(lanes);
        let zero = self.int(0);
        // A 1D address is X, then a layer; its row is 0.
        let coordinates = match (lanes, shape.one_dimensional()) {
            (1, _) => self.lane(int, address, 0)?,
            (_, row) if image.single_layer() => {
                let x = self.lane(int, address, 0)?;
                let y = if row {
                    zero
                } else {
                    self.lane(int, address, 1)?
                };
                self.b
                    .composite_construct(ty, None, [x, y, zero])
                    .map_err(|_| failure())?
            }
            (_, true) => {
                let x = self.lane(int, address, 0)?;
                let mut parts = vec![x, zero];
                if lanes == 3 {
                    parts.push(self.lane(int, address, 1)?);
                }
                self.b
                    .composite_construct(ty, None, parts)
                    .map_err(|_| failure())?
            }
            (n, false) => {
                let lanes: Vec<u32> = (0..n).collect();
                self.shuffle(ty, address, address, &lanes)?
            }
        };
        let (inside, operands, argument) = if image.shape == Shape::Buffer {
            let size = self
                .b
                .image_query_size(int, None, view)
                .map_err(|_| failure())?;
            let inside = self.below(coordinates, size, 1)?;
            (inside, None, None)
        } else if image.shape.multisampled() {
            let size = self
                .b
                .image_query_size(ty, None, view)
                .map_err(|_| failure())?;
            let samples = self
                .b
                .image_query_samples(int, None, view)
                .map_err(|_| failure())?;
            let sample = self.cast(self.t.ivec4, source(3)?)?;
            let sample = self.lane(int, sample, 0)?;
            let within = self.below(coordinates, size, lanes)?;
            let counted = self.below(sample, samples, 1)?;
            let inside = self
                .b
                .logical_and(self.t.boolean, None, within, counted)
                .map_err(|_| failure())?;
            let sample = self.select(int, inside, sample, zero)?;
            (inside, Some(ImageOperands::SAMPLE), Some(sample))
        } else {
            let level = self.lane(int, address, 3)?;
            let levels = self
                .b
                .image_query_levels(int, None, view)
                .map_err(|_| failure())?;
            let leveled = self.below(level, levels, 1)?;
            let level = self.select(int, leveled, level, zero)?;
            let size = self
                .b
                .image_query_size_lod(ty, None, view, level)
                .map_err(|_| failure())?;
            let within = self.below(coordinates, size, lanes)?;
            let inside = self
                .b
                .logical_and(self.t.boolean, None, leveled, within)
                .map_err(|_| failure())?;
            let level = self.select(int, inside, level, zero)?;
            (inside, Some(ImageOperands::LOD), Some(level))
        };
        let origin = match lanes {
            1 => zero,
            n => self
                .b
                .constant_composite(ty, (0..n).map(|_| zero).collect::<Vec<_>>()),
        };
        let within = match lanes {
            1 => inside,
            n => {
                let ty = self.b.type_vector(self.t.boolean, n);
                self.b
                    .composite_construct(ty, None, (0..n).map(|_| inside).collect::<Vec<_>>())
                    .map_err(|_| failure())?
            }
        };
        let coordinates = self.select(ty, within, coordinates, origin)?;
        let result = match image.numeric {
            Numeric::Float => self.t.vec4,
            Numeric::Unsigned => self.t.uvec4,
            Numeric::Signed => self.t.ivec4,
        };
        let arguments = argument.map(Operand::IdRef);
        let texel = if i.status.is_some() && image.shape.reservable() {
            self.resident(result, |b, ty| {
                b.image_sparse_fetch(ty, None, view, coordinates, operands, arguments)
            })?
        } else {
            self.b
                .image_fetch(result, None, view, coordinates, operands, arguments)
                .map_err(|_| failure())?
        };
        let texel = self.cast(self.t.vec4, texel)?;
        let nothing = self.vec4([0.; 4]);
        // A typed buffer load fills missing channels even when the index
        // is out of bounds. An unbound view still reads all zeros.
        let nothing = if image.shape == Shape::Buffer {
            let missing = match image.flags {
                Some(flags) => self.bits_set(flags, super::VIEW_ALPHA)?,
                None => self.view_bit(super::BUFFER_DEFAULT_ALPHA, i.operands[2].index())?,
            };
            let alpha = match image.numeric {
                Numeric::Float => 1.,
                Numeric::Signed | Numeric::Unsigned => f32::from_bits(1),
            };
            let default = self.vec4([0., 0., 0., alpha]);
            let missing = self.splat(self.t.bvec4, missing)?;
            self.select(self.t.vec4, missing, default, nothing)?
        } else {
            nothing
        };
        let inside = self.splat(self.t.bvec4, inside)?;
        self.select(self.t.vec4, inside, texel, nothing)
    }

    /// The value an argument's relative register holds, which selects a
    /// D3D12 array's element: zero for any other argument. Only a rooted
    /// program has one.
    pub(super) fn element(&mut self, argument: Register) -> Result<Word, Error> {
        let Some(token) = argument.relative else {
            return Ok(self.uint(0));
        };
        if self.root().is_none() {
            return Err(failure());
        }
        let value = self.source(Register::from(token))?;
        let value = self.cast(self.t.uvec4, value)?;
        self.lane(self.t.uint, value, 0)
    }

    /// The view a sampling or load operand names. Under a root signature
    /// with dynamic SRV arrays, every SRV register is an index into them.
    fn view_image(&mut self, a: Register, shape: ResourceShape) -> Result<Image, Error> {
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        let indexed = bindings.indexed_shapes != 0
            && bindings.resources.get(a.index()).ok_or_else(failure)?.index < 128;
        let table = indexed && self.root().is_none();
        let key = (
            if table { 0 } else { a.index() },
            Shape::new(shape).ok_or_else(failure)?,
            numeric(shape.returns),
        );
        let image = *self.dx.images.get(&key).ok_or_else(failure)?;
        if table {
            let (slot, row) = self.stage_view(a)?;
            let variable = self.chain(
                image.ty,
                StorageClass::UniformConstant,
                image.variable,
                &[slot],
            )?;
            let shapes = self.lane(self.t.uint, row, 0)?;
            let flags = self.lane(self.t.uint, row, 1)?;
            let valid = self.bits_set(shapes, 1 << image.shape.variant(image.numeric))?;
            let zero = self.uint(0);
            let flags = self.select(self.t.uint, valid, flags, zero)?;
            return Ok(Image {
                variable,
                flags: Some(flags),
                ..image
            });
        }
        if !indexed {
            if a.relative.is_some() {
                return Err(failure());
            }
            let zero = self.uint(0);
            return self.resolved(a.index(), image, zero);
        }
        let Some((class, storage)) = image.heap else {
            return Err(failure());
        };
        let raw = self.packed_raw(a)?;
        let index = self.packed_index(raw, RangeKind::Srv, true)?;
        let (entry, flags) = self.view_entry(descriptor::SRV_IMAGE, index, class, storage)?;
        let variable = self.heap_entry(image.variable, image.ty, entry)?;
        Ok(Image {
            variable,
            flags: Some(flags),
            entry: Some(entry),
            heap: None,
            ..image
        })
    }

    /// An indexed SRV and its metadata, all zeros outside the stage's table.
    pub(super) fn stage_view(&mut self, a: Register) -> Result<(Word, Word), Error> {
        let mut slot = self.uint(a.index() as u32);
        if let Some(token) = a.relative {
            let address = self.address(token)?;
            let offset = self.cast(self.t.uint, address)?;
            slot = self.add_u(slot, offset)?;
        }
        let (limit, zero) = (self.uint(super::SRVS), self.uint(0));
        let inside = self.less(slot, limit)?;
        let slot = self.select(self.t.uint, inside, slot, zero)?;
        let view = self.indexed_view(slot)?;
        let inside = self.splat(self.t.bvec4, inside)?;
        let none = self.vector(self.t.uvec4, [zero; 4]);
        Ok((slot, self.select(self.t.uvec4, inside, view, none)?))
    }

    /// A dynamic array index as the rewriter leaves it: the operand's
    /// register plus the value its relative register holds.
    pub(super) fn packed_raw(&mut self, a: Register) -> Result<Word, Error> {
        let element = self.element(a)?;
        let slot = self.uint(a.index() as u32);
        (self.b)
            .i_add(self.t.uint, None, slot, element)
            .map_err(|_| failure())
    }

    pub(super) fn resolved(
        &mut self,
        argument: usize,
        image: Image,
        element: Word,
    ) -> Result<Image, Error> {
        let Some((class, storage)) = image.heap else {
            return Ok(image);
        };
        let (entry, flags) = self.heap_view(argument, class, storage, element)?;
        let variable = self.heap_entry(image.variable, image.ty, entry)?;
        Ok(Image {
            variable,
            flags: Some(flags),
            entry: Some(entry),
            heap: None,
            ..image
        })
    }

    /// Heap flags are zero for a null view. Stage bindings use the integer registers.
    pub(super) fn bound(&mut self, image: Image, argument: usize) -> Result<Word, Error> {
        match image.flags {
            Some(flags) => self.bits_set(flags, 1),
            None => self.view_bit(0, argument),
        }
    }

    pub(super) fn view_bit(&mut self, base: u32, argument: usize) -> Result<Word, Error> {
        let word = self.integer_bits(base + argument as u32 / 32)?;
        self.bits_set(word, 1 << (argument % 32))
    }

    /// `resinfo`: a view's size at a level and its levels, zero when the
    /// view is unbound or the level past its last; as floats, their
    /// reciprocals (infinite for zero), or unsigned integers.
    fn info(
        &mut self,
        i: &Instruction,
        image: Image,
        shape: ResourceShape,
        level: Word,
    ) -> Result<Word, Error> {
        self.b.capability(spirv::Capability::ImageQuery);
        let (int, uint, uvec4) = (self.t.int, self.t.uint, self.t.uvec4);
        let view = self.load(image.ty, image.variable)?;
        let bound = self.bound(image, i.operands[2].index())?;
        let (zero, one) = (self.uint(0), self.uint(1));
        let single = image.shape.multisampled() || uav(self.p, i.operands[2].index());
        let levels = if single {
            one
        } else {
            let levels = self
                .b
                .image_query_levels(int, None, view)
                .map_err(|_| failure())?;
            self.cast(uint, levels)?
        };
        let levels = self.select(uint, bound, levels, zero)?;
        let level = self.cast(self.t.uvec4, level)?;
        let level = self.lane(uint, level, 0)?;
        let inside = self.below(level, levels, 1)?;
        let ty = self.integer_vector(image.size_lanes());
        let size = if single {
            self.b.image_query_size(ty, None, view)
        } else {
            let first = self.int(0);
            let level = self.cast(int, level)?;
            let level = self.select(int, inside, level, first)?;
            self.b.image_query_size_lod(ty, None, view, level)
        }
        .map_err(|_| failure())?;
        let mut parts: Vec<Word> = (0..image.shape.size_lanes())
            .map(|k| {
                let lane = self.lane(int, size, k)?;
                self.cast(uint, lane)
            })
            .collect::<Result<_, _>>()?;
        // A 1D view's row is not a dimension; its layers follow its width.
        if shape.one_dimensional() {
            parts.remove(1);
        }
        parts.resize(3, zero);
        for part in &mut parts {
            *part = self.select(uint, inside, *part, zero)?;
        }
        parts.push(levels);
        let size = self
            .b
            .composite_construct(uvec4, None, parts)
            .map_err(|_| failure())?;
        let mode = (i.token >> 16) & 3;
        if mode == 2 {
            return self.cast(self.t.vec4, size);
        }
        let value = self
            .b
            .convert_u_to_f(self.t.vec4, None, size)
            .map_err(|_| failure())?;
        if mode != 1 {
            return Ok(value);
        }
        // The reciprocals of the dimensions, not of the layers.
        let dimensions = match (image.shape, shape.one_dimensional()) {
            (_, true) => 1,
            (Shape::Texture3D, _) => 3,
            _ => 2,
        };
        let one = self.vec4([1.; 4]);
        let reciprocal = self
            .b
            .f_div(self.t.vec4, None, one, value)
            .map_err(|_| failure())?;
        let empty = self.zero_lanes(size)?;
        let infinity = self.vec4([f32::INFINITY; 4]);
        let reciprocal = self.select(self.t.vec4, empty, infinity, reciprocal)?;
        let pick: Vec<u32> = (0..4)
            .map(|k| if k < dimensions { 4 + k } else { k })
            .collect();
        self.shuffle(self.t.vec4, value, reciprocal, &pick)
    }
}
