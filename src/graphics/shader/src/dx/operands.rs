use super::*;

impl Parser<'_> {
    pub(super) fn raw_operand(&mut self) -> Result<RawOperand, Error> {
        let token = self.read()?;
        let mut modifier = 0;
        if token >> 31 != 0 {
            let ext = self.read()?;
            let precision = (ext >> 14) & 7;
            if ext & !0x1ffc1 != 0
                || ext & 63 != 1
                || !matches!(precision, 0..=2 | 4 | 5)
                || precision != 0 && !self.minimum_precision
            {
                return Err(self.error(ErrorKind::Operands));
            }
            // Minimum precision permits full 32-bit execution, like our untagged operands.
            modifier = match (ext >> 6) & 255 {
                0 => 0,
                1 => 1,
                2 => 11,
                3 => 12,
                _ => return Err(self.error(ErrorKind::Operands)),
            };
        }
        let kind = (token >> 12) & 255;
        let dimensions = (token >> 20) & 3;
        if dimensions > 2
            || token & 0x70000000 != 0
            || dimensions < 2 && token & 0x0e000000 != 0
            || dimensions == 0 && token & 0x01c00000 != 0
        {
            return Err(self.error(ErrorKind::Operands));
        }
        let mut index = [0; 2];
        let mut relative = None;
        let mut additional_relative = None;
        for (dimension, entry) in index.iter_mut().enumerate().take(dimensions as usize) {
            let representation = (token >> (22 + dimension * 3)) & 7;
            if representation == 0 {
                *entry = self.read()?;
            } else if (matches!(kind, 3 | 8) && dimension == 1
                || kind == 8 && dimension == 0 && self.bindings.model == 0x50
                || kind == 6 && dimension == 0 && self.bindings.model == 0x50
                || kind == 7 && dimension == 0 && self.bindings.model == 0x50
                || kind == 9 && dimension == 0
                || kind == 30
                    && dimension == 0
                    && self.bindings.model == 0x50
                    && self.bindings.root.is_some()
                || self.stage == Stage::Geometry && kind == 1 && dimension == 0
                || matches!(self.stage, Stage::Vertex | Stage::Fragment)
                    && kind == 1
                    && dimension == 0
                || self.stage == Stage::Geometry && kind == 1 && dimension == 1
                || matches!(self.stage, Stage::Hull | Stage::Domain)
                    && matches!(kind, 1 | 25 | 26)
                    && dimension == 1
                || matches!(self.stage, Stage::Vertex | Stage::Geometry)
                    && kind == 2
                    && dimension == 0
                || matches!(self.stage, Stage::Hull | Stage::Domain)
                    && matches!(kind, 1 | 2 | 25..=27)
                    && dimension == 0
                || matches!(kind, 19 | 29)
                    && self.bindings.model == 0x50
                    && dimension == usize::from(kind == 19))
                && matches!(representation, 2 | 3)
            {
                if representation == 3 {
                    *entry = self.read()?;
                }
                let encoded = *self
                    .words
                    .get(self.at)
                    .ok_or(self.error(ErrorKind::Framing))?;
                if !matches!((encoded >> 12) & 255, 0 | 3)
                    || (encoded >> 22) != 0
                    || !(encoded & 3 == 1 || encoded & 15 == 10)
                {
                    return Err(self.error(ErrorKind::Operands));
                }
                let address = self.raw_operand()?.value;
                let lanes = match address.kind() {
                    0 => 15,
                    INDEXABLE => {
                        self.arrays
                            .values()
                            .find(|a| (a.base..a.base + a.count).contains(&address.index()))
                            .unwrap()
                            .lanes
                    }
                    _ => 0,
                };
                if address.token & 0x0f000000 != 0 || address.read_mask(1) & !lanes != 0 {
                    return Err(self.error(ErrorKind::Operands));
                }
                if kind == 8 && dimension == 0
                    || self.stage == Stage::Geometry && kind == 1 && dimension == 1
                    || matches!(self.stage, Stage::Hull | Stage::Domain)
                        && matches!(kind, 1 | 25 | 26)
                        && dimension == 1
                {
                    additional_relative = Some(address.token);
                } else {
                    relative = Some(address.token);
                }
            } else {
                return Err(self.error(ErrorKind::Operands));
            }
        }
        let components = match token & 3 {
            0 => 0,
            1 => 0,
            2 => match (token >> 2) & 3 {
                0 => (token >> 4) & 15,
                1 => (token >> 4) & 255,
                2 => ((token >> 4) & 3) * 0x55,
                _ => return Err(self.error(ErrorKind::Operands)),
            },
            _ => return Err(self.error(ErrorKind::Operands)),
        };
        if matches!(self.stage, Stage::Hull | Stage::Domain)
            && let Some(value) = self.tessellation_operand(
                kind,
                dimensions,
                index,
                components,
                modifier,
                [relative, additional_relative],
            )?
        {
            return Ok(RawOperand {
                kind,
                indices: index,
                value,
                additional_relative,
            });
        }
        let logical = if kind == 4 {
            if dimensions != 0 || !matches!(token & 3, 1 | 2) {
                return Err(self.error(ErrorKind::Operands));
            }
            let first = self.read()?;
            let mut value = [first; 4];
            if token & 3 == 2 {
                for v in &mut value[1..] {
                    *v = self.read()?;
                }
            }
            let slot = self.literal(value)?;
            operand(IMMEDIATE, slot, if token & 3 == 1 { 0 } else { 0xe4 })
        } else {
            if dimensions == 0 && !matches!(kind, 11 | 12 | 14 | 15 | 22..=24 | 28 | 32..=39) {
                return Err(self.error(ErrorKind::Operands));
            }
            if self.stage == Stage::Geometry && kind == 1 {
                if dimensions != 2 {
                    return Err(self.error(ErrorKind::Operands));
                }
                let count = self.bindings.geometry.input_vertices();
                // Declarations carry the array extent; sources carry an index.
                // FXC may declare inputs before the primitive type.
                if relative.is_none() && index[0] > if count == 0 { 6 } else { count }
                    || index[1] >= if self.bindings.model >= 0x41 { 32 } else { 16 }
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                return Ok(RawOperand {
                    kind,
                    indices: index,
                    value: Operand {
                        index: None,
                        token: operand(
                            GEOMETRY_INPUT,
                            if relative.is_some() || additional_relative.is_some() {
                                index[1] as usize
                            } else {
                                (index[0] * 32 + index[1]) as usize
                            },
                            components,
                        )
                        .token
                            | modifier << 24,
                        relative,
                    },
                    additional_relative,
                });
            }
            let register = match kind {
                19 if self.bindings.model == 0x50
                    && dimensions == 2
                    && modifier == 0
                    && token & 0xfff == 0 =>
                {
                    let register = index[0]
                        .checked_add(index[1])
                        .ok_or(self.error(ErrorKind::Domain))?;
                    if register >= 253 {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    return Ok(RawOperand {
                        kind,
                        indices: index,
                        value: Operand {
                            index: None,
                            token: operand(INTERFACE_TABLE, register as usize, 0).token,
                            relative,
                        },
                        additional_relative,
                    });
                }
                29 if self.bindings.model == 0x50
                    && dimensions == 1
                    && index[0] < 253
                    && modifier == 0 =>
                {
                    THIS
                }
                32..=34 | 36 if self.stage == Stage::Compute && dimensions == 0 => {
                    let index = if kind == 36 { 3 } else { kind - 32 };
                    return Ok(RawOperand {
                        kind,
                        indices: [index, 0],
                        value: Operand {
                            index: None,
                            token: operand(COMPUTE_INPUT, index as usize, components).token
                                | modifier << 24,
                            relative,
                        },
                        additional_relative,
                    });
                }
                // An element of a D3D12 UAV range array that a register
                // selects: the rewriter packed its range and first element.
                30 if relative.is_some() && dimensions == 1 && modifier == 0 => {
                    let id = (index[0] >> root::ELEMENT_BITS).wrapping_sub(1);
                    let element = index[0] & ((1 << root::ELEMENT_BITS) - 1);
                    if id >= 64 {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    let mut value = operand(STORAGE, 128 + id as usize, components);
                    value.relative = relative;
                    if element != 0 {
                        let address = self.range_element(relative.unwrap(), element)?;
                        value.relative = Some(operand(0, address.index(), 0).token);
                    }
                    return Ok(RawOperand {
                        kind,
                        indices: [id, 0],
                        value,
                        additional_relative,
                    });
                }
                30 if index[0] < if self.bindings.model == 0x50 { 64 } else { 1 }
                    && dimensions == 1
                    && modifier == 0
                    && (self.stage == Stage::Compute || self.bindings.model == 0x50) =>
                {
                    return Ok(RawOperand {
                        kind,
                        indices: index,
                        value: operand(STORAGE, 128 + index[0] as usize, components),
                        additional_relative,
                    });
                }
                31 if index[0] < 8192 && dimensions == 1 && self.stage == Stage::Compute => SHARED,
                14 if dimensions == 0 && modifier == 0 && self.bindings.model >= 0x41 => RASTERIZER,
                0 if index[0] < self.temps.unwrap_or(0) && dimensions == 1 => 0,
                1 if index[0]
                    < if self.stage == Stage::Fragment || self.bindings.model >= 0x41 {
                        32
                    } else {
                        16
                    }
                    && dimensions == 1 =>
                {
                    1
                }
                2 if index[0]
                    < if self.stage == Stage::Geometry
                        || self.stage != Stage::Fragment && self.bindings.model >= 0x41
                    {
                        32
                    } else {
                        16
                    }
                    && dimensions == 1 =>
                {
                    if self.stage != Stage::Fragment {
                        6
                    } else if index[0] < 64 {
                        8
                    } else {
                        return Err(self.error(ErrorKind::Domain));
                    }
                }
                6 if (index[0] < 16
                    || relative.is_some()
                    || self.bindings.root.is_some() && index[0] >> root::ELEMENT_BITS != 0)
                    && dimensions == 1 =>
                {
                    10
                }
                3 if dimensions == 2 => {
                    let array = self
                        .arrays
                        .get(&index[0])
                        .ok_or(self.error(ErrorKind::Domain))?;
                    if index[1] as usize >= array.count {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    return Ok(RawOperand {
                        kind,
                        indices: index,
                        value: Operand {
                            index: None,
                            token: operand(INDEXABLE, array.base + index[1] as usize, components)
                                .token
                                | modifier << 24,
                            relative,
                        },
                        additional_relative,
                    });
                }
                7 if (index[0] < 128
                    || relative.is_some()
                    || self.bindings.root.is_some() && index[0] >> root::ELEMENT_BITS != 0)
                    && dimensions == 1 =>
                {
                    10
                }
                // D3D12 binds a constant buffer per range ID, D3D11 one of
                // 14 slots.
                8 if (index[0]
                    < if self.bindings.root.is_some() {
                        root::RANGE_IDS
                    } else {
                        14
                    }
                    || additional_relative.is_some())
                    && dimensions == 2 =>
                {
                    2
                }
                9 if dimensions == 1 && self.bindings.immediate_buffer.is_some() => {
                    IMMEDIATE_BUFFER
                }
                12 if self.stage == Stage::Fragment && dimensions == 0 && token & 0xfff == 1 => 9,
                38 | 39
                    if self.stage == Stage::Fragment
                        && self.bindings.model == 0x50
                        && dimensions == 0
                        && token & 0xfff == 1 =>
                {
                    9
                }
                35 if self.stage == Stage::Fragment
                    && self.bindings.model == 0x50
                    && dimensions == 0
                    && matches!(token & 0xfff, 1 | 6 | 10)
                    && modifier == 0 =>
                {
                    COVERAGE_INPUT
                }
                15 if self.stage == Stage::Fragment
                    && self.bindings.model >= 0x41
                    && dimensions == 0
                    && token & 0xfff <= 1 =>
                {
                    COVERAGE_OUTPUT
                }
                11 if matches!(self.stage, Stage::Geometry | Stage::Hull | Stage::Domain)
                    && dimensions == 0 =>
                {
                    PRIMITIVE_ID
                }
                37 if self.stage == Stage::Geometry
                    && self.bindings.model == 0x50
                    && dimensions == 0 =>
                {
                    PRIMITIVE_ID
                }
                _ => return Err(self.error(ErrorKind::Domain)),
            };
            operand(
                register,
                if kind == 37 {
                    1
                } else if kind == 9
                    || kind == 8 && additional_relative.is_some()
                    || kind == 7 && index[0] >= 128 && relative.is_some()
                {
                    0
                } else if kind == 6 && relative.is_some() {
                    (index[0] & 15) as usize
                } else {
                    index[0] as usize
                },
                if matches!(kind, 12 | 15 | 38 | 39) {
                    15
                } else if kind == 14 && token & 3 == 0 {
                    0xe4
                } else {
                    components
                },
            )
        };
        if kind == 0
            && self.stage == Stage::Hull
            && let Some(function) = self.bindings.tessellation.current_function
        {
            let needed = self
                .bindings
                .tessellation
                .functions
                .get_mut(&function)
                .unwrap();
            *needed = (*needed).max(index[0] + 1);
        }
        Ok(RawOperand {
            kind,
            indices: index,
            value: Operand {
                token: logical.token | modifier << 24,
                relative,
                ..logical
            },
            additional_relative,
        })
    }

    fn indexed_input(
        &mut self,
        kind: u32,
        index: [u32; 2],
        value: Operand,
        register: Option<u32>,
    ) -> Result<Operand, Error> {
        let (op, count) = match value.kind() {
            GEOMETRY_INPUT => (
                Opcode::GeometryInputLoad,
                self.bindings.geometry.input_vertices(),
            ),
            CONTROL_POINT_INPUT => (
                Opcode::ControlPointLoad,
                self.bindings.tessellation.input_points,
            ),
            CONTROL_POINT_OUTPUT => (
                Opcode::ControlPointLoad,
                self.bindings.tessellation.output_points,
            ),
            _ => return Err(self.error(ErrorKind::Domain)),
        };
        if value.relative.is_none() && index[0] >= count {
            return Err(self.error(ErrorKind::Domain));
        }
        if op == Opcode::ControlPointLoad {
            self.tessellation_source(operand(value.kind(), index[1] as usize, value.swizzle()))?;
        }
        let range = if register.is_none() {
            index[1] as u8..index[1] as u8 + 1
        } else {
            if op == Opcode::GeometryInputLoad {
                self.bindings.declared_input_range(index[1] as u8)
            } else {
                self.tessellation_index_range(kind, index[1])
            }
            .ok_or(self.error(ErrorKind::Domain))?
        };
        let scratch = self.scratch_register(15)?.index();
        let zero = self.literal([0; 4])?;
        let bases = self.literal([
            index[0],
            index[1],
            u32::from(range.start),
            u32::from(range.end),
        ])?;
        let address = |token: Option<u32>| token.map_or(operand(IMMEDIATE, zero, 0), Operand::from);
        let operands = [
            operand(0, scratch, 15),
            address(value.relative),
            address(register),
            operand(IMMEDIATE, bases, 0xe4),
            operand(value.kind(), 0, 0),
        ];
        self.emit(instruction(op, &operands[..op.operands()], self.at * 4))?;
        Ok(Operand {
            index: None,
            token: operand(0, scratch, value.swizzle()).token | (value.token & 0x0f000000),
            relative: None,
        })
    }

    pub(super) fn source(&mut self) -> Result<Operand, Error> {
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind,
            indices: index,
            value: mut a,
            additional_relative,
        } = self.raw_operand()?;
        if matches!(
            a.kind(),
            GEOMETRY_INPUT | CONTROL_POINT_INPUT | CONTROL_POINT_OUTPUT
        ) && (a.relative.is_some() || additional_relative.is_some())
        {
            return self.indexed_input(kind, index, a, additional_relative);
        }
        if a.kind() == PATCH_CONSTANT
            && a.relative.is_some()
            && self.tessellation_index_range(kind, index[0]).is_none()
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if kind == 1
            && matches!(self.stage, Stage::Vertex | Stage::Fragment)
            && a.relative.is_some()
            && self.bindings.declared_input_range(index[0] as u8).is_none()
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if !matches!(kind, 0 | 1 | 3 | 4 | 8 | 9 | 29)
            && !(kind == 11 && matches!(self.stage, Stage::Geometry | Stage::Hull | Stage::Domain))
            && !(kind == 37
                && self.stage == Stage::Geometry
                && self.bindings.geometry.instance_input)
            && !(matches!(kind, 22..=28) && matches!(self.stage, Stage::Hull | Stage::Domain))
            && !(matches!(kind, 32..=34 | 36) && self.stage == Stage::Compute)
            && !(kind == 35 && self.stage == Stage::Fragment && self.coverage_input)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if matches!(
            a.kind(),
            CONTROL_POINT_INPUT | CONTROL_POINT_OUTPUT | PATCH_CONSTANT | TESS_SYSTEM
        ) {
            self.tessellation_source(a)?;
        }
        if a.kind() == GEOMETRY_INPUT && index[0] >= self.bindings.geometry.input_vertices() {
            return Err(self.error(ErrorKind::Domain));
        }
        if kind == 11 && !self.primitive_id {
            return Err(self.error(ErrorKind::Domain));
        }
        if a.kind() == COMPUTE_INPUT && self.bindings.compute.inputs[index[0] as usize] == 0 {
            return Err(self.error(ErrorKind::Domain));
        }
        if kind != 4 && encoded & 3 == 2 && !matches!((encoded >> 2) & 3, 1 | 2) {
            return Err(self.error(ErrorKind::Operands));
        }
        if kind == 9 {
            return self.immediate_source(index[0], a);
        }
        if kind == 8 {
            if let Some(bank) = additional_relative {
                return self.indexed_constant(index, a, bank);
            }
            let extent = self.buffers[index[0] as usize].ok_or(self.error(ErrorKind::Domain))?;
            if extent != 0 && index[1] >= extent {
                return Err(self.error(ErrorKind::Domain));
            }
            if self.loaded_buffers & (1 << index[0]) != 0 {
                return self.buffer_constant(index, a);
            }
            let slot = if a.relative.is_some() {
                let Some(base) = self.buffer_bases[index[0] as usize] else {
                    // Mesa declares every buffer immediately indexed, also
                    // those it indexes dynamically: these become loads.
                    self.loaded_buffers |= 1 << index[0];
                    return self.buffer_constant(index, a);
                };
                base + index[1] as usize
            } else if let Some(&slot) = self.constants.get(&index) {
                slot
            } else {
                let slot = self.bindings.constants.len();
                if slot == 256 {
                    // Retain the compact bank for small access sets; further
                    // static reads use the same buffer loads as large dynamic ones.
                    return self.buffer_constant(index, a);
                }
                self.bindings.constants.push(Some(index));
                self.constants.insert(index, slot);
                slot
            };
            a = a.with_index(slot);
        }
        Ok(a)
    }

    /// Load a constant-buffer vector into a scratch temporary past the
    /// declared ones; out-of-range indices read zero.
    fn indexed_constant(
        &mut self,
        index: [u32; 2],
        value: Operand,
        bank: u32,
    ) -> Result<Operand, Error> {
        for slot in 0..14 {
            self.bindings
                .buffers
                .entry(CONSTANT_STORAGE_BASE + slot)
                .or_default();
        }
        let scratch = self.scratch_register(15)?.index();
        let zero = self.literal([0; 4])?;
        let bases = self.literal([index[0], index[1], 0, 0])?;
        self.emit(instruction(
            Opcode::ConstantLoadIndexed,
            &[
                operand(0, scratch, 15),
                Operand::from(bank),
                value
                    .relative
                    .map_or(operand(IMMEDIATE, zero, 0), Operand::from),
                operand(IMMEDIATE, bases, 0xe4),
            ],
            self.at * 4,
        ))?;
        Ok(Operand {
            index: None,
            token: operand(0, scratch, value.swizzle()).token | (value.token & 0x0f000000),
            relative: None,
        })
    }

    fn buffer_constant(&mut self, index: [u32; 2], a: Operand) -> Result<Operand, Error> {
        let scratch = self.scratch_register(15)?.index();
        let key = CONSTANT_STORAGE_BASE + index[0];
        self.bindings.buffers.entry(key).or_default();
        let zero = self.literal([0; 4])?;
        let offset = self.literal([index[1], 0, 0, 0])?;
        let coordinate = a
            .relative
            .map_or(operand(IMMEDIATE, zero, 0xe4), Operand::from);
        let load = instruction(
            Opcode::ConstantLoad,
            &[
                operand(0, scratch, 15),
                coordinate,
                operand(STORAGE, key as usize, 0xe4),
                operand(IMMEDIATE, offset, 0xe4),
            ],
            self.at * 4,
        );
        self.emit(load)?;
        Ok(Operand {
            index: None,
            token: operand(0, scratch, a.swizzle()).token | (a.token & 0x0f000000),
            relative: None,
        })
    }

    pub(super) fn label(&mut self) -> Result<Operand, Error> {
        let token = self.read()?;
        let kind = (token >> 12) & 255;
        if !matches!(kind, 10 | 17)
            || token != (0x00100000 | kind << 12)
            || kind == 17 && self.bindings.model != 0x50
        {
            return Err(self.error(ErrorKind::Operands));
        }
        let index = self.read()?;
        if kind == 17 && !self.labels.contains_key(&(kind, index)) {
            return Err(self.error(ErrorKind::Domain));
        }
        self.normalized_label(kind, index)
    }

    pub(super) fn destination(&mut self) -> Result<Operand, Error> {
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind, value: dest, ..
        } = self.raw_operand()?;
        if !matches!(kind, 0 | 2 | 3 | 12 | 15 | 38 | 39)
            || matches!(kind, 12 | 38 | 39) && kind != self.depth_output
            || kind == 15 && (!self.coverage_output || encoded & 0xfff != 1)
            || encoded & 12 != 0
            || dest.mask() == 0
            || dest.token & 0x0f000000 != 0
        {
            return Err(self.error(ErrorKind::Domain));
        }
        Ok(dest)
    }
}
