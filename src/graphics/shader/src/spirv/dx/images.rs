//! Unbound UAV arguments share one empty image so out-of-bounds and unbound
//! accesses read zero and write nothing.
use super::Numeric;
use super::resources::{Image, Shape};
use crate::bytecode::{Error, Instruction, Opcode, Operand as Register};
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{Scope, StorageClass, Word};

impl Emitter<'_> {
    fn declared_image(&self, texture: Register) -> Result<Image, Error> {
        let argument = texture.index();
        let (_, &image) = (self
            .dx
            .images
            .range((argument, Shape::Buffer, Numeric::Float)..))
        .next()
        .filter(|((at, ..), _)| *at == argument)
        .ok_or_else(failure)?;
        Ok(image)
    }

    pub(super) fn storage_image(&mut self, texture: Register) -> Result<Image, Error> {
        let image = self.declared_image(texture)?;
        let element = self.element(texture)?;
        self.resolved(texture.index(), image, element)
    }

    pub(super) fn texel(
        &mut self,
        image: Image,
        argument: usize,
        address: Word,
    ) -> Result<(Word, Word), Error> {
        let one_dimensional = (self.p.dx.as_ref())
            .and_then(|b| b.resources.get(argument))
            .ok_or_else(failure)?
            .one_dimensional;
        let address = self.cast(self.t.uvec4, address)?;
        let mut lanes = [0; 3];
        for (lane, value) in lanes.iter_mut().enumerate() {
            *value = self.lane(self.t.uint, address, lane as u32)?;
        }
        let [x, y, z] = lanes;
        let zero = self.uint(0);
        let mut bound = self.bound(image, argument)?;
        let mut parts = match (image.shape, one_dimensional) {
            (Shape::Texture2D, true) => vec![x, zero],
            (Shape::Texture2D, false) => vec![x, y],
            (Shape::Texture2DArray, true) => vec![x, zero, y],
            (Shape::Texture2DArray, false) => vec![x, y, z],
            (Shape::Texture3D, _) => {
                let slices = match image.entry {
                    Some(entry) => self.entry_param(entry, bound, 1)?,
                    None => self.integer_bits(
                        super::volume_slices(self.p, argument).ok_or_else(failure)?,
                    )?,
                };
                let width = self.uint(16);
                let first = self
                    .b
                    .bit_field_u_extract(self.t.uint, None, slices, zero, width)
                    .map_err(|_| failure())?;
                let layers = self
                    .b
                    .shift_right_logical(self.t.uint, None, slices, width)
                    .map_err(|_| failure())?;
                let inside = self.less(z, layers)?;
                bound = self.all(&[bound, inside])?;
                vec![x, y, self.add_u(z, first)?]
            }
            _ => return Err(failure()),
        };
        if image.single_layer() {
            parts.push(zero);
        }
        let count = parts.len() as u32;
        let ty = self.b.type_vector(self.t.uint, count);
        let coordinate = self
            .b
            .composite_construct(ty, None, parts)
            .map_err(|_| failure())?;
        let view = self.load(image.ty, image.variable)?;
        let size = self
            .b
            .image_query_size(ty, None, view)
            .map_err(|_| failure())?;
        let inside = self.below(coordinate, size, count)?;
        Ok((coordinate, self.all(&[inside, bound])?))
    }

    pub(super) fn texel_type(&self, numeric: Numeric) -> Word {
        match numeric {
            Numeric::Float => self.t.vec4,
            Numeric::Unsigned => self.t.uvec4,
            Numeric::Signed => self.t.ivec4,
        }
    }

    pub(in crate::spirv) fn image_load(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let texture = i.operands[2];
        let image = self.storage_image(texture)?;
        let address = sources[1].ok_or_else(failure)?;
        let (coordinate, valid) = self.texel(image, texture.index(), address)?;
        let zero = self.vec4([0.; 4]);
        let found = self.private(self.t.vec4, zero);
        let ty = self.texel_type(image.numeric);
        self.when(valid, |e| {
            let view = e.load(image.ty, image.variable)?;
            let texel =
                e.b.image_read(ty, None, view, coordinate, None, [])
                    .map_err(|_| failure())?;
            let texel = match image.numeric {
                Numeric::Float => texel,
                _ => e.cast(e.t.vec4, texel)?,
            };
            e.store(found, texel)
        })?;
        let value = self.load(self.t.vec4, found)?;
        let lanes: Vec<u32> = (0..4).map(|k| (texture.swizzle() >> (2 * k)) & 3).collect();
        self.shuffle(self.t.vec4, value, value, &lanes)
    }

    pub(in crate::spirv) fn image_store(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<(), Error> {
        let texture = i.operands[0];
        let image = self.storage_image(texture)?;
        let source = |k: usize| sources[k].ok_or_else(failure);
        let (coordinate, valid) = self.texel(image, texture.index(), source(1)?)?;
        let value = match image.numeric {
            Numeric::Float => source(2)?,
            numeric => {
                let ty = self.texel_type(numeric);
                self.cast(ty, source(2)?)?
            }
        };
        self.when(valid, |e| {
            let view = e.load(image.ty, image.variable)?;
            e.b.image_write(view, coordinate, value, None, [])
                .map_err(|_| failure())
        })
    }

    pub(in crate::spirv) fn image_atomic(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let texture = i.operands[1];
        let image = self.storage_image(texture)?;
        let source = |k: usize| sources[k].ok_or_else(failure);
        let (coordinate, valid) = self.texel(image, texture.index(), source(2)?)?;
        let value = self.unsigned_x(source(3)?)?;
        let exchange = if i.op == Opcode::AtomicCompareExchange {
            Some(self.unsigned_x(source(4)?)?)
        } else {
            None
        };
        let zero = self.uint(0);
        let found = self.private(self.t.uint, zero);
        self.when(valid, |e| {
            let ty = e.b.type_pointer(None, StorageClass::Image, e.t.uint);
            let sample = e.uint(0);
            let pointer =
                e.b.image_texel_pointer(ty, None, image.variable, coordinate, sample)
                    .map_err(|_| failure())?;
            let result = e.atomic_word(i.op, pointer, Scope::Device, value, exchange)?;
            e.store(found, result)
        })?;
        let found = self.load(self.t.uint, found)?;
        let found = self.splat(self.t.uvec4, found)?;
        self.cast(self.t.vec4, found)
    }
}
