//! SM4 resource queries, loads and sampling.
use super::storage::ResourceExtension;
use super::*;

#[cfg(test)]
mod tests;

impl Parser<'_> {
    pub(super) fn sample_query(
        &mut self,
        dest: Operand,
        token: u32,
        position: bool,
    ) -> Result<Instruction, Error> {
        let RawOperand {
            kind: resource,
            indices: ri,
            value: texture,
            ..
        } = self.raw_operand()?;
        let mode = (token >> 11) & 3;
        if mode > 1 || texture.token & 0x0f000000 != 0 {
            return Err(self.error(ErrorKind::Operands));
        }
        let mut result = if resource == 14 {
            if texture.relative.is_some() {
                return Err(self.error(ErrorKind::Operands));
            }
            let op = if position {
                Opcode::RasterPos
            } else {
                Opcode::RasterInfo
            };
            let mut result = instruction(op, &[dest], self.at * 4);
            result.token |= texture.swizzle() << 24;
            result
        } else {
            if resource != 7 {
                return Err(self.error(ErrorKind::Domain));
            }
            let (base, texture) = self.resource_index(ri[0], texture)?;
            let shape = self.resource_shape(ri[0], texture, ResourceExtension::default())?;
            if !matches!(shape.kind(), TEXTURE_2D_MS | TEXTURE_2D_MS_ARRAY) {
                return Err(self.error(ErrorKind::Domain));
            }
            let physical = self.texture(base, u8::MAX, Some(shape))?;
            let op = if position {
                Opcode::SamplePos
            } else {
                Opcode::SampleInfo
            };
            let mut selected = operand(10, physical, texture.swizzle());
            selected.relative = texture.relative;
            let mut result = instruction(op, &[dest, selected], self.at * 4);
            result.resource_shape = Some(shape);
            result
        };
        if position {
            let encoded = *self
                .words
                .get(self.at)
                .ok_or(self.error(ErrorKind::Framing))?;
            if encoded & 3 != 1 && !(encoded & 3 == 2 && (encoded >> 2) & 3 == 2) {
                return Err(self.error(ErrorKind::Operands));
            }
            result.operands[result.count] = self.source()?;
            result.count += 1;
            // FXC includes one trailing zero in SAMPLE_POS's instruction length.
            if self.at + 1 == self.end && self.words[self.at] == 0 {
                self.at += 1;
            }
        }
        result.token |= mode << 16;
        Ok(result)
    }

    pub(super) fn info(
        &mut self,
        dest: Operand,
        token: u32,
        extension: ResourceExtension,
    ) -> Result<Instruction, Error> {
        let level = self.source()?;
        let RawOperand {
            kind: resource,
            indices: ri,
            value: texture,
            ..
        } = self.raw_operand()?;
        let mode = (token >> 11) & 3;
        let (base, texture) = if resource == 7 {
            self.resource_index(ri[0], texture)?
        } else {
            (ri[0], texture)
        };
        let index = base + if resource == 30 { 128 } else { 0 };
        if (resource != 7 && !(resource == 30 && self.uav_images.contains_key(&index)))
            || mode == 3
            || texture.token & 0x0f000000 != 0
        {
            return Err(self.error(ErrorKind::Domain));
        }
        // A UAV array's element shares its declared shape.
        let declared = Operand {
            relative: texture.relative.filter(|_| resource == 7),
            ..texture
        };
        let named = if resource == 7 { ri[0] } else { index };
        let shape = self.resource_shape(named, declared, extension)?;
        if shape.dimension == 1 {
            return Err(self.error(ErrorKind::Domain));
        }
        let physical = self.texture(index, u8::MAX, Some(shape))?;
        if resource == 30 && texture.relative.is_some() {
            self.bindings.resources[physical].access |= RESOURCE_INDEXED;
        }
        let mut result = instruction(
            Opcode::TexInfo,
            &[dest, level, operand(10, physical, texture.swizzle())],
            self.at * 4,
        );
        result.token |= mode << 16;
        result.operands[2].relative = texture.relative;
        result.resource_shape = Some(shape);
        Ok(result)
    }

    pub(super) fn image_extension(
        &self,
        extension: ResourceExtension,
        index: u32,
    ) -> Result<(), Error> {
        let ty = self.resources[index as usize];
        let one = self.one_dimensional[index as usize];
        let dimension =
            super::indexing::declared_shape(ty, one).map_or(0, |shape| u32::from(shape.dimension));
        if extension.shape.is_some_and(|shape| shape != [dimension, 0])
            || extension.returns.is_some_and(|returns| {
                ty >> 4
                    != match returns & 15 {
                        3 => 2,
                        4 => 1,
                        _ => 0,
                    }
            })
        {
            return Err(self.error(ErrorKind::Domain));
        }
        Ok(())
    }

    pub(super) fn texture(
        &mut self,
        resource: u32,
        sampler: u8,
        shape: Option<ResourceShape>,
    ) -> Result<usize, Error> {
        let physical = if let Some(slot) = self
            .bindings
            .resources
            .iter()
            .position(|binding| u32::from(binding.index) == resource)
        {
            slot
        } else {
            let slot = self.bindings.resources.len();
            if slot == RESOURCE_BINDINGS {
                return Err(self.error(ErrorKind::Budget));
            }
            self.bindings.resources.push(Resource {
                index: resource as u8,
                samplers: 0,
                one_dimensional: shape.map_or(
                    self.one_dimensional[resource as usize],
                    ResourceShape::one_dimensional,
                ),
                access: self.uav_images.get(&resource).map_or(0, |image| {
                    RESOURCE_WRITE | if image.coherent { RESOURCE_COHERENT } else { 0 }
                }),
            });
            let ty = shape.map_or(self.resources[resource as usize], |shape| {
                shape.kind() | shape.returns << 4
            });
            self.declarations.push(instruction(
                Opcode::Dcl,
                &[
                    Operand {
                        index: None,
                        token: u32::from(if ty & 15 == 6 { 2 } else { ty & 15 }) << 27
                            | u32::from(ty >> 4) << 23,
                        relative: None,
                    },
                    operand(10, slot, 15),
                ],
                self.at * 4,
            ));
            slot
        };
        if sampler != u8::MAX {
            self.bindings.resources[physical].samplers |= 1 << sampler;
            if self.comparison_samplers & (1 << sampler) != 0 {
                self.bindings.comparisons |= 1 << sampler;
            }
        }
        Ok(physical)
    }

    pub(super) fn load(
        &mut self,
        dest: Operand,
        extension: ResourceExtension,
    ) -> Result<Instruction, Error> {
        let coordinate = self.source()?;
        let RawOperand {
            kind: resource,
            indices: ri,
            value: texture,
            ..
        } = self.raw_operand()?;
        if resource != 7 || texture.token & 0x0f000000 != 0 {
            return Err(self.error(ErrorKind::Domain));
        }
        let (base, texture) = self.resource_index(ri[0], texture)?;
        // A packed range element names its range's declared shape.
        let shape = self.resource_shape(ri[0], texture, extension)?;
        if matches!(shape.dimension, 4 | 6 | 9 | 10) {
            return Err(self.error(ErrorKind::Domain));
        }
        let physical = self.texture(base, u8::MAX, Some(shape))?;
        let mut result = instruction(
            if shape.dimension == 1 {
                Opcode::BufferLoad
            } else {
                Opcode::TexLoad
            },
            &[dest, coordinate, operand(10, physical, texture.swizzle())],
            self.at * 4,
        );
        result.operands[2].relative = texture.relative;
        result.resource_shape = Some(shape);
        Ok(result)
    }

    pub(super) fn load_ms(
        &mut self,
        dest: Operand,
        texel_offset: [i32; 3],
        extension: ResourceExtension,
    ) -> Result<Instruction, Error> {
        let mut coordinate = self.source()?;
        let RawOperand {
            kind: resource,
            indices: ri,
            value: texture,
            ..
        } = self.raw_operand()?;
        let token = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        if token & 3 != 1 && !(token & 3 == 2 && (token >> 2) & 3 == 2) {
            return Err(self.error(ErrorKind::Operands));
        }
        let sample = self.source()?;
        if resource != 7 || texel_offset[2] != 0 || texture.token & 0x0f000000 != 0 {
            return Err(self.error(ErrorKind::Domain));
        }
        let (base, texture) = self.resource_index(ri[0], texture)?;
        // A packed range element names its range's declared shape.
        let shape = self.resource_shape(ri[0], texture, extension)?;
        if !matches!(shape.dimension, 4 | 9) {
            return Err(self.error(ErrorKind::Domain));
        }
        if texel_offset != [0; 3] {
            let mask = if shape.dimension == 9 { 7 } else { 3 };
            let shifted = self.scratch_register(mask)?;
            let literal = self.literal([texel_offset[0] as u32, texel_offset[1] as u32, 0, 0])?;
            self.emit(instruction(
                Opcode::IAdd,
                &[shifted, coordinate, operand(IMMEDIATE, literal, 0xe4)],
                self.at * 4,
            ))?;
            coordinate = operand(0, shifted.index(), 0xe4);
        }
        let physical = self.texture(base, u8::MAX, Some(shape))?;
        let mut result = instruction(
            Opcode::TexLoadMs,
            &[
                dest,
                coordinate,
                operand(10, physical, texture.swizzle()),
                sample,
            ],
            self.at * 4,
        );
        result.operands[2].relative = texture.relative;
        result.resource_shape = Some(shape);
        Ok(result)
    }

    /// A D3D12 sampler array's element, which a register or a constant
    /// selects: the range, under 16, and a register holding the element.
    /// Anything else keeps its register and relative operand.
    fn sampler_element(&mut self, index: u32, value: Operand) -> Result<(u32, Option<u32>), Error> {
        let packed = index >> super::root::ELEMENT_BITS;
        if self.bindings.root.is_none() || packed == 0 && value.relative.is_none() {
            return Ok((index, value.relative));
        }
        let (range, element) = if packed == 0 {
            (index, 0)
        } else {
            (packed - 1, index & ((1 << super::root::ELEMENT_BITS) - 1))
        };
        if range >= 16 {
            return Err(self.error(ErrorKind::Domain));
        }
        let address = match value.relative {
            Some(token) => self.range_element(token, element)?,
            None => {
                let address = self.scratch_register(1)?;
                let first = self.literal([element; 4])?;
                self.emit(instruction(
                    Opcode::Mov,
                    &[address, operand(IMMEDIATE, first, 0)],
                    self.at * 4,
                ))?;
                address
            }
        };
        Ok((range, Some(operand(0, address.index(), 0).token)))
    }

    pub(super) fn sample(
        &mut self,
        opcode: u32,
        dest: Operand,
        offset: [i32; 3],
        extension: ResourceExtension,
    ) -> Result<Instruction, Error> {
        let gather = matches!(opcode, 109 | 126..=128);
        let comparison = matches!(opcode, 70 | 71 | 126 | 128);
        let programmable = matches!(opcode, 127 | 128);
        let coordinate = self.source()?;
        let programmable_offset = if programmable {
            let value = self.source()?;
            if value.token & 0x0f00_0000 != 0 {
                return Err(self.error(ErrorKind::Operands));
            }
            Some(value)
        } else {
            None
        };
        let RawOperand {
            kind: resource,
            indices: ri,
            value: texture,
            ..
        } = self.raw_operand()?;
        let RawOperand {
            kind: sampler,
            indices: mut si,
            value: mut sampling,
            ..
        } = self.raw_operand()?;
        if sampler == 6 {
            (si[0], sampling.relative) = self.sampler_element(si[0], sampling)?;
        }
        if resource != 7
            || sampler != 6
            || texture.token & 0x0f000000 != 0
            || sampling.token & 0x0f000000 != 0
            || !gather && sampling.swizzle() != 0
            || sampling.relative.is_none() && self.samplers & (1 << si[0]) == 0
            || sampling.relative.is_none()
                && opcode != 108
                && (self.comparison_samplers & (1 << si[0]) != 0) != comparison
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let (base, texture) = self.resource_index(ri[0], texture)?;
        // A packed range element names its range's declared shape.
        let shape = self.resource_shape(ri[0], texture, extension)?;
        // Integer views take gathers alone, and no comparison or cube.
        if shape.returns != 0 && (!gather || comparison || matches!(shape.dimension, 6 | 10))
            || matches!(shape.dimension, 1 | 4 | 9)
            || matches!(opcode, 70 | 71) && texture.swizzle() != 0
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if matches!(shape.dimension, 6 | 10) && offset != [0; 3] {
            return Err(self.error(ErrorKind::Domain));
        }
        let component = sampling.swizzle() & 3;
        if gather
            && (!matches!(shape.dimension, 3 | 6 | 8 | 10)
                || sampling.swizzle() != component * 0x55
                || component != 0 && (self.bindings.model < 0x50 || comparison)
                || offset[2] != 0
                || matches!(shape.dimension, 6 | 10) && (offset != [0; 3] || programmable))
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let sampler_base = si[0] & 15;
        let physical = self.texture(base, sampler_base as u8, Some(shape))?;
        if sampling.relative.is_some() {
            self.bindings.resources[physical].samplers = u16::MAX;
            self.bindings.resources[physical].access |= RESOURCE_INDEXED_SAMPLER;
            if comparison {
                self.bindings.comparisons = u16::MAX;
            }
        }
        let mut a = vec![dest, coordinate, operand(10, physical, texture.swizzle())];
        if let Some(offset) = programmable_offset {
            a.push(offset);
        }
        // Implicit derivatives: a pixel's, or in compute a quad's of threads.
        // Mesa samples without them in other stages, as OpenGL takes the base
        // level there.
        let derivatives = matches!(self.stage, Stage::Fragment | Stage::Compute);
        if !derivatives && matches!(opcode, 74 | 108) {
            return Err(self.error(ErrorKind::Domain));
        }
        let op = match opcode {
            108 => Opcode::TexLod,
            109 => Opcode::Gather4,
            127 => Opcode::Gather4Offset,
            126 | 128 => {
                let token = *self
                    .words
                    .get(self.at)
                    .ok_or(self.error(ErrorKind::Framing))?;
                if token & 3 != 1 && !(token & 3 == 2 && (token >> 2) & 3 == 2) {
                    return Err(self.error(ErrorKind::Operands));
                }
                a.push(self.source()?);
                if opcode == 126 {
                    Opcode::Gather4Compare
                } else {
                    Opcode::Gather4OffsetCompare
                }
            }
            69 if derivatives => Opcode::TexLd,
            69 => {
                let zero = self.literal([0; 4])?;
                a.push(operand(IMMEDIATE, zero, 0));
                Opcode::TexLdl
            }
            // The reference takes operand 3; sample_c_lz samples level zero.
            70 | 71 => {
                let token = *self
                    .words
                    .get(self.at)
                    .ok_or(self.error(ErrorKind::Framing))?;
                if token & 3 != 1 && !(token & 3 == 2 && (token >> 2) & 3 == 2) {
                    return Err(self.error(ErrorKind::Operands));
                }
                a.push(self.source()?);
                if opcode == 70 && derivatives {
                    Opcode::TexLd
                } else {
                    Opcode::TexLdl
                }
            }
            72 | 74 => {
                let at = self.at;
                a.push(self.source()?);
                let token = self.words[at];
                if opcode == 74 && token & 15 != 10 && (token & 3 != 1 || (token >> 12) & 255 != 4)
                {
                    return Err(self.error(ErrorKind::Operands));
                }
                if opcode == 72 {
                    Opcode::TexLdl
                } else {
                    Opcode::TexLd
                }
            }
            73 => {
                a.push(self.source()?);
                a.push(self.source()?);
                Opcode::TexLdd
            }
            _ => return Err(self.error(ErrorKind::Opcode)),
        };
        let mut result = instruction(op, &a, self.at * 4);
        if gather || matches!(opcode, 69..=74) {
            let dimensions = if shape.one_dimensional() {
                1
            } else if shape.dimension == 5 {
                3
            } else {
                2
            };
            result.texel_offset = std::array::from_fn(|axis| {
                if axis < dimensions {
                    offset[axis] as i8
                } else {
                    0
                }
            });
        }
        result.resource_shape = Some(shape);
        result.operands[2].relative = texture.relative;
        result.token |= sampler_base << crate::bytecode::DX_SAMPLER_SHIFT;
        result.sampler_relative = sampling.relative.map(Operand::from);
        if gather {
            result.token |= component << crate::bytecode::GATHER_COMPONENT_SHIFT;
        }
        if opcode == 74 {
            result.token |= 2 << 16;
        }
        if matches!(opcode, 70 | 71) {
            result.token |= COMPARISON;
        }
        Ok(result)
    }
}
