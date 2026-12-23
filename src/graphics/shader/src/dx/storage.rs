//! Raw and structured memory declarations and component-wise transfers.
use super::*;

#[derive(Clone, Copy, Default)]
pub(super) struct ResourceExtension {
    pub shape: Option<[u32; 2]>,
    pub returns: Option<u32>,
}

impl Parser<'_> {
    pub(super) fn extensions(
        &mut self,
        opcode: u32,
        token: u32,
    ) -> Result<([i32; 3], ResourceExtension), Error> {
        let mut next = token >> 31 != 0;
        let mut seen = 0u32;
        let mut offsets = [0; 3];
        let mut resource = ResourceExtension::default();
        while next {
            let token = self.read()?;
            let kind = token & 63;
            if !(1..=3).contains(&kind) || seen & (1 << kind) != 0 {
                return Err(self.error(ErrorKind::Operands));
            }
            seen |= 1 << kind;
            next = token >> 31 != 0;
            let value = token & 0x7fff_ffff;
            match kind {
                1 if matches!(opcode, 46 | 69..=74 | 109 | 126) && value & !0x001f_fe00 == 1 => {
                    offsets = std::array::from_fn(|i| ((value >> (9 + i * 4)) as i32) << 28 >> 28);
                }
                2 if matches!(opcode, 121 | 165 | 167) && value & 0x7f80_0000 == 0 => {
                    let dimension = (value >> 6) & 31;
                    let stride = (value >> 11) & 4095;
                    if (opcode != 121 && dimension != if opcode == 165 { 11 } else { 12 })
                        || opcode == 165 && stride != 0
                    {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    resource.shape = Some([dimension, stride]);
                }
                2 if matches!(opcode, 45 | 46 | 61 | 69..=74 | 108 | 109 | 126..=128 | 163 | 164)
                    && self.bindings.model == 0x50
                    && value & !0x7c0 == 2 =>
                {
                    resource.shape = Some([(value >> 6) & 31, 0]);
                }
                3 if matches!(opcode, 121 | 165 | 167) && value == (3 | (0x6666 << 6)) => {}
                3 if matches!(opcode, 45 | 46 | 61 | 69..=74 | 108 | 109 | 121 | 126..=128 | 163 | 164)
                    && self.bindings.model == 0x50
                    && (1..=5).any(|ty| value == (3 | (ty * 0x1111) << 6)) =>
                {
                    resource.returns = Some(value >> 6);
                }
                _ => return Err(self.error(ErrorKind::Operands)),
            }
        }
        Ok((offsets, resource))
    }

    pub(super) fn buffer_info(
        &mut self,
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
            kind, value: dest, ..
        } = self.raw_operand()?;
        if !matches!(kind, 0 | 2 | 3)
            || encoded & 15 != 2
            || dest.mask() == 0
            || dest.token & 0x0f00_0000 != 0
        {
            return Err(self.error(ErrorKind::Operands));
        }
        let RawOperand {
            kind,
            indices: index,
            value: mut resource,
            ..
        } = self.raw_operand()?;
        if !matches!(kind, 7 | 30) || resource.token & 0x0f00_0000 != 0 {
            return Err(self.error(ErrorKind::Operands));
        }
        let element = resource.relative.filter(|_| kind == 30);
        if resource.relative.is_some() && element.is_none() {
            if kind != 7
                || extension
                    .shape
                    .is_some_and(|[dimension, stride]| match dimension {
                        1 | 11 => stride != 0,
                        12 => stride == 0 || stride > 2048 || stride & 3 != 0,
                        _ => true,
                    })
            {
                return Err(self.error(ErrorKind::Operands));
            }
            let (base, selected) = self.resource_index(index[0], resource)?;
            resource = operand(STORAGE, base as usize, 0xe4);
            resource.relative = selected.relative;
            self.indexed_buffers = true;
            return self.emit(instruction(
                Opcode::BufferInfo,
                &[dest, resource],
                self.at * 4,
            ));
        }
        let key = index[0] + if kind == 30 { 128 } else { 0 };
        let declaration = self.bindings.buffers.get(&key);
        if element.is_some() && declaration.is_none() {
            return Err(self.error(ErrorKind::Domain));
        }
        let (dimension, stride, returns) = if let Some(buffer) = declaration {
            resource = operand(STORAGE, key as usize, 0xe4);
            resource.relative = element;
            (
                if buffer.typed.is_some() {
                    1
                } else if buffer.stride == 0 {
                    11
                } else {
                    12
                },
                buffer.stride,
                buffer.typed,
            )
        } else if kind == 7 && self.resources[index[0] as usize] & 15 == 6 {
            let physical = self.texture(index[0], u8::MAX, None)?;
            resource = operand(10, physical, 0xe4);
            let returns = match self.resources[index[0] as usize] >> 4 {
                1 => 4,
                2 => 3,
                _ => 5,
            };
            (1, 0, Some(returns))
        } else {
            return Err(self.error(ErrorKind::Domain));
        };
        if extension.shape.is_some_and(|e| e != [dimension, stride])
            || extension.returns.is_some_and(|value| {
                returns.is_none_or(|declared| {
                    let scalar = value & 15;
                    declared != scalar && !(declared == 5 && matches!(scalar, 1 | 2))
                })
            })
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if element.is_some() {
            self.bindings.buffers.get_mut(&key).unwrap().element = true;
        }
        self.emit(instruction(
            Opcode::BufferInfo,
            &[dest, resource],
            self.at * 4,
        ))
    }
    /// A source of one component, or one that selects one.
    pub(super) fn scalar_source(&mut self) -> Result<Operand, Error> {
        let token = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        if token & 3 != 1 && !(token & 3 == 2 && (token >> 2) & 3 == 2) {
            return Err(self.error(ErrorKind::Operands));
        }
        self.source()
    }
    pub(super) fn storage_declaration(&mut self, opcode: u32, token: u32) -> Result<(), Error> {
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind,
            indices: index,
            value: resource,
            ..
        } = self.raw_operand()?;
        let structured = matches!(opcode, 158 | 160 | 162);
        let shared = matches!(opcode, 159 | 160);
        let expected = if shared {
            31
        } else if opcode <= 158 {
            30
        } else {
            7
        };
        let flags = if expected == 30 && self.bindings.model == 0x50 {
            (1 << 16) | if structured { 1 << 23 } else { 0 }
        } else {
            0
        };
        if kind != expected
            || expected == 7 && !self.raw_buffers
            || expected == 30 && self.stage != Stage::Compute && self.bindings.model != 0x50
            || opcode == 159 && self.bindings.model != 0x50
            || encoded & 0xfff != 0
            || resource.token & 0x0f000000 != 0
            || resource.relative.is_some()
            || token & 0x00fff800 & !flags != 0
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let stride = if structured { self.read()? } else { 0 };
        if structured && (stride == 0 || stride > 2048 || stride & 3 != 0) {
            return Err(self.error(ErrorKind::Domain));
        }
        if shared {
            let count = self.read()?;
            let bytes = u64::from(count) * u64::from(if structured { stride } else { 1 });
            let used: u64 = self
                .bindings
                .compute
                .shared
                .values()
                .map(|s| u64::from(s.words) * 4)
                .sum();
            if bytes == 0
                || bytes & 3 != 0
                || bytes + used
                    > if self.bindings.model == 0x50 {
                        32768
                    } else {
                        16384
                    }
                || self.bindings.compute.shared.contains_key(&index[0])
            {
                return Err(self.error(ErrorKind::Budget));
            }
            self.bindings.compute.shared.insert(
                index[0],
                Shared {
                    stride,
                    words: (bytes / 4) as u32,
                },
            );
        } else {
            let key = index[0] + if expected == 30 { 128 } else { 0 };
            if self.bindings.buffers.contains_key(&key) || self.resources[key as usize] != 0 {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.buffers.insert(
                key,
                Buffer {
                    stride,
                    counter: if token & (1 << 23) != 0 {
                        Counter::Ordered
                    } else {
                        Counter::None
                    },
                    coherent: token & (1 << 16) != 0,
                    ..Buffer::default()
                },
            );
        }
        Ok(())
    }

    fn storage_operand(
        &mut self,
        structured: bool,
        write: bool,
        extension: ResourceExtension,
    ) -> Result<(Operand, Option<u32>), Error> {
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind,
            indices,
            value: mut resource,
            ..
        } = self.raw_operand()?;
        if resource.token & 0x0f000000 != 0
            || resource.relative.is_some() && kind == 31
            || !matches!(kind, 7 | 30 | 31)
            || encoded & 3 != 2
            || if write {
                encoded & 12 != 0 || kind == 7
            } else {
                !matches!((encoded >> 2) & 3, 1 | 2)
            }
        {
            return Err(self.error(ErrorKind::Operands));
        }
        if kind == 7 && resource.relative.is_some() {
            // Without the shape token, the range's declaration says it.
            let packed = indices[0] >> super::root::ELEMENT_BITS;
            let id = if packed == 0 { indices[0] } else { packed - 1 };
            let declared = self.bindings.buffers.get(&id).filter(|b| b.typed.is_none());
            let [_, stride] = extension
                .shape
                .or(declared.map(|b| [if b.stride == 0 { 11 } else { 12 }, b.stride]))
                .ok_or(self.error(ErrorKind::Domain))?;
            if structured && (stride == 0 || stride > 2048 || stride & 3 != 0) {
                return Err(self.error(ErrorKind::Domain));
            }
            let (base, selected) = self.resource_index(indices[0], resource)?;
            resource = operand(STORAGE, base as usize, resource.swizzle());
            resource.relative = selected.relative;
            self.indexed_buffers = true;
            return Ok((resource, Some(stride)));
        }
        if kind == 7 {
            resource = operand(STORAGE, resource.index(), resource.swizzle());
        }
        let stride = if resource.kind() == SHARED {
            self.bindings
                .compute
                .shared
                .get(&(resource.index() as u32))
                .map(|b| b.stride)
        } else {
            self.bindings
                .buffers
                .get(&(resource.index() as u32))
                .filter(|b| b.typed.is_none())
                .map(|b| b.stride)
        };
        if stride.is_none_or(|s| (s != 0) != structured) {
            return Err(self.error(ErrorKind::Domain));
        }
        if write && !matches!(resource.mask(), 1 | 3 | 7 | 15) {
            return Err(self.error(ErrorKind::Operands));
        }
        if resource.relative.is_some() {
            let buffer = self
                .bindings
                .buffers
                .get_mut(&(resource.index() as u32))
                .unwrap();
            buffer.element = true;
        }
        Ok((resource, (kind == 7).then_some(stride.unwrap())))
    }

    pub(super) fn storage_instruction(
        &mut self,
        opcode: u32,
        token: u32,
        extension: ResourceExtension,
    ) -> Result<(), Error> {
        if opcode == 190 {
            let flags = token & 0x7800;
            if token & 0x00fff800 & !0x7800 != 0
                || flags & 0x6000 == 0x6000
                || match self.stage {
                    Stage::Compute => flags & 0x7000 == 0,
                    _ => self.bindings.model != 0x50 || flags != 0x4000,
                }
            {
                return Err(self.error(ErrorKind::Domain));
            }
            let mut result = instruction(Opcode::Barrier, &[], self.at * 4);
            result.token |= token & 0x7800;
            return self.emit(result);
        }
        if token & 0x00fff800 != 0 {
            return Err(self.error(ErrorKind::Operands));
        }
        let structured = opcode >= 167;
        let store = opcode & 1 == 0;
        let mut operands = Vec::new();
        if store {
            operands.push(self.storage_operand(structured, true, extension)?.0);
        } else {
            let encoded = *self
                .words
                .get(self.at)
                .ok_or(self.error(ErrorKind::Framing))?;
            let RawOperand {
                kind, value: dest, ..
            } = self.raw_operand()?;
            if encoded & 15 != 2
                || !matches!(kind, 0 | 2 | 3)
                || dest.mask() == 0
                || dest.token & 0x0f000000 != 0
            {
                return Err(self.error(ErrorKind::Operands));
            }
            operands.push(dest);
        }
        operands.push(self.scalar_source()?);
        if structured {
            operands.push(self.scalar_source()?);
        }
        let (value, memory_stride) = if store {
            (self.source()?, None)
        } else {
            self.storage_operand(structured, false, extension)?
        };
        operands.push(value);
        if let Some([_, stride]) = extension.shape {
            let resource = operands[operands.len() - 1];
            let declared = if let Some(stride) = memory_stride {
                stride
            } else if resource.kind() == SHARED {
                self.bindings.compute.shared[&(resource.index() as u32)].stride
            } else {
                self.bindings.buffers[&(resource.index() as u32)].stride
            };
            if stride != declared {
                return Err(self.error(ErrorKind::Domain));
            }
        }
        let op = match (structured, store) {
            (false, false) => Opcode::RawLoad,
            (false, true) => Opcode::RawStore,
            (true, false) => Opcode::StructuredLoad,
            (true, true) => Opcode::StructuredStore,
        };
        let mut result = instruction(op, &operands, self.at * 4);
        result.memory_stride = memory_stride;
        self.emit(result)
    }
}
