use super::storage::ResourceExtension;
use super::*;

pub(super) struct Image {
    pub dimension: u32,
    pub returns: u32,
    pub coherent: bool,
}

impl Parser<'_> {
    pub(super) fn typed_declaration(&mut self, token: u32) -> Result<(), Error> {
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind,
            value: resource,
            ..
        } = self.raw_operand()?;
        let returns = self.read()?;
        let dimension = (token >> 11) & 31;
        if self.bindings.model != 0x50
            || kind != 30
            || encoded & 0xfff != 0
            || resource.token & 0x0f00_0000 != 0
            || token & 0x00ff_f800 & !(31 << 11 | 1 << 16) != 0
            || !matches!(dimension, 1 | 2 | 3 | 5 | 7 | 8)
            || !(3..=5).any(|ty| returns == ty * 0x1111)
            || self
                .bindings
                .buffers
                .contains_key(&(resource.index() as u32))
            || self.resources[resource.index()] != 0
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if dimension != 1 {
            let class = match returns & 15 {
                3 => 2,
                4 => 1,
                _ => 0,
            };
            self.resources[resource.index()] = match dimension {
                5 => 4,
                7 | 8 => 5,
                _ => 2,
            } | class << 4;
            self.one_dimensional[resource.index()] = matches!(dimension, 2 | 7);
            self.uav_images.insert(
                resource.index() as u32,
                Image {
                    dimension,
                    returns: returns & 15,
                    coherent: token & (1 << 16) != 0,
                },
            );
            return Ok(());
        }
        self.bindings.buffers.insert(
            resource.index() as u32,
            Buffer {
                typed: Some(returns & 15),
                coherent: token & (1 << 16) != 0,
                ..Buffer::default()
            },
        );
        Ok(())
    }

    pub(super) fn typed_instruction(
        &mut self,
        opcode: u32,
        token: u32,
        extension: ResourceExtension,
    ) -> Result<(), Error> {
        if self.bindings.model != 0x50 || token & 0x00ff_f800 != 0 {
            return Err(self.error(ErrorKind::Domain));
        }
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind, value: first, ..
        } = self.raw_operand()?;
        let store = opcode == 164;
        if first.token & 0x0f00_0000 != 0
            || if store {
                kind != 30 || encoded & 0xfff != 0xf2
            } else {
                !matches!(kind, 0 | 2 | 3) || encoded & 15 != 2 || first.mask() == 0
            }
        {
            return Err(self.error(ErrorKind::Operands));
        }
        let address = self.source()?;
        let last = if store {
            self.source()?
        } else {
            let encoded = *self
                .words
                .get(self.at)
                .ok_or(self.error(ErrorKind::Framing))?;
            let RawOperand {
                kind,
                value: resource,
                ..
            } = self.raw_operand()?;
            if kind != 30
                || encoded & 15 != 6 && encoded & 15 != 10
                || resource.token & 0x0f00_0000 != 0
            {
                return Err(self.error(ErrorKind::Operands));
            }
            resource
        };
        let resource = if store { first } else { last };
        if let Some(image) = self.uav_images.get(&(resource.index() as u32)) {
            let dimension = image.dimension;
            if extension.shape.is_some_and(|shape| shape != [dimension, 0])
                || extension
                    .returns
                    .is_some_and(|value| value != image.returns * 0x1111)
            {
                return Err(self.error(ErrorKind::Domain));
            }
            let physical = self.texture(resource.index() as u32, u8::MAX, None)?;
            if !store {
                self.bindings.resources[physical].access |= RESOURCE_READ;
            }
            if resource.relative.is_some() {
                self.bindings.resources[physical].access |= RESOURCE_INDEXED;
            }
            let mut texture = operand(10, physical, if store { 15 } else { resource.swizzle() });
            texture.relative = resource.relative;
            let args = if store {
                [texture, address, last]
            } else {
                [first, address, texture]
            };
            let mut i = instruction(
                if store {
                    Opcode::ImageStore
                } else {
                    Opcode::ImageLoad
                },
                &args,
                self.at * 4,
            );
            i.token |= match dimension {
                2 => 1,
                3 | 7 => 3,
                _ => 7,
            } << 16;
            return self.emit(i);
        }
        let buffer = self
            .bindings
            .buffers
            .get(&(resource.index() as u32))
            .ok_or(self.error(ErrorKind::Domain))?;
        let returns = buffer.typed.ok_or(self.error(ErrorKind::Domain))?;
        if extension.shape.is_some_and(|shape| shape != [1, 0])
            || extension
                .returns
                .is_some_and(|value| value != returns * 0x1111)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let buffer = self
            .bindings
            .buffers
            .get_mut(&(resource.index() as u32))
            .unwrap();
        buffer.typed_read |= !store;
        buffer.element |= resource.relative.is_some();
        self.emit(instruction(
            if store {
                Opcode::TypedStore
            } else {
                Opcode::TypedLoad
            },
            &[first, address, last],
            self.at * 4,
        ))
    }
}
