use super::*;

impl Parser<'_> {
    pub(super) fn declaration(&mut self, opcode: u32, token: u32) -> Result<(), Error> {
        if self.code.len() != self.phase_start {
            return Err(self.error(ErrorKind::Domain));
        }
        if opcode == 206 {
            let instances = self.read()?;
            if self.stage != Stage::Geometry
                || self.bindings.model != 0x50
                || token != 0x020000ce
                || !(1..=32).contains(&instances)
                || self.bindings.geometry.instances.is_some()
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.geometry.instances = Some(instances);
            return Ok(());
        }
        if (147..=154).contains(&opcode) {
            return self.tessellation_declaration(opcode, token);
        }
        if opcode == 156 {
            return self.typed_declaration(token);
        }
        if opcode == 91 {
            if matches!(self.stage, Stage::Hull | Stage::Domain) {
                return self.tessellation_range(token);
            }
            return self.input_range(token);
        }
        if matches!(opcode, 144..=146) {
            return self.linkage_declaration(opcode, token);
        }
        if (157..=162).contains(&opcode) {
            return self.storage_declaration(opcode, token);
        }
        if opcode == 143 {
            return self.geometry_stream(token);
        }
        if opcode == 155 {
            let group = [self.read()?, self.read()?, self.read()?];
            let limit = if self.bindings.model == 0x50 {
                1024
            } else {
                768
            };
            if self.stage != Stage::Compute
                || self.bindings.compute.group.is_some()
                || token & 0x00fff800 != 0
                || group.contains(&0)
                || group[0] > limit
                || group[1] > limit
                || group[2] > if self.bindings.model == 0x50 { 64 } else { 1 }
                || u64::from(group[0]) * u64::from(group[1]) * u64::from(group[2])
                    > u64::from(limit)
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.compute.group = Some(group);
            return Ok(());
        }
        if matches!(opcode, 92..=94) {
            return self.geometry_declaration(opcode, token);
        }
        if opcode == 105 {
            let id = self.read()?;
            let count = self.read()? as usize;
            let lanes = self.read()?;
            let base = self
                .declarations
                .iter()
                .filter(|i| i.op == Opcode::Dcl && i.operands[1].kind() == INDEXABLE)
                .map(|i| i.operands[1].index() + i.operands[0].token as usize)
                .max()
                .unwrap_or(0);
            if self.arrays.contains_key(&id)
                || count == 0
                || !(1..=4).contains(&lanes)
                || count + self.temporary_count() > TEMP_REGISTERS
                || base + count > 8192
            {
                return Err(self.error(ErrorKind::Budget));
            }
            self.arrays.insert(
                id,
                Array {
                    base,
                    lanes: (1 << lanes) - 1,
                    count,
                },
            );
            self.declarations.push(instruction(
                Opcode::Dcl,
                &[
                    Operand::from(count as u32),
                    operand(INDEXABLE, base, (1 << lanes) - 1),
                ],
                self.at * 4,
            ));
            return Ok(());
        }
        if opcode == 104 {
            let count = self.read()?;
            if self.stage == Stage::Hull
                && let Some(phase) = self.bindings.tessellation.phases.last_mut()
            {
                phase.temporaries = count;
            }
            if self.temps.is_some() || count as usize + self.temporary_count() > TEMP_REGISTERS {
                return Err(self.error(ErrorKind::Budget));
            }
            self.temps = Some(count);
            return Ok(());
        }
        if opcode == 106 {
            // SM4 pixel shaders opt in to the same raw/structured SRV loads.
            let raw = self.raw_buffers || self.stage == Stage::Fragment;
            let early = self.bindings.model == 0x50 && self.stage == Stage::Fragment;
            return if token
                & 0x00fff800
                & !((1 << 11)
                    | (u32::from(early) << 13)
                    | (u32::from(raw) << 14)
                    | (1 << 15)
                    | (1 << 16))
                == 0
            {
                self.minimum_precision |= token & (1 << 16) != 0;
                self.refactoring_allowed |= token & (1 << 11) != 0;
                self.raw_buffers |= token & (1 << 14) != 0;
                self.bindings.early_depth_stencil |= token & (1 << 13) != 0;
                Ok(())
            } else {
                Err(self.error(ErrorKind::Domain))
            };
        }
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind,
            indices: mut index,
            value: mut a,
            additional_relative,
        } = self.raw_operand()?;
        if additional_relative.is_some() || matches!(kind, 6 | 7) && a.relative.is_some() {
            return Err(self.error(ErrorKind::Operands));
        }
        if self.tessellation_io(opcode, kind, index, a)? {
            return Ok(());
        }
        if kind == 35 {
            if opcode != 95
                || encoded & 0xfff != 1
                || self.coverage_input
                || token & 0x00fff800 != 0
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.coverage_input = true;
            return Ok(());
        }
        if a.kind() == COMPUTE_INPUT {
            let mask = if kind == 36 && a.mask() == 0 {
                1
            } else {
                a.mask()
            };
            if opcode != 95
                || mask == 0
                || a.token & 0x0f00_0000 != 0
                || mask & if kind == 36 { !1 } else { !7 } != 0
                || self.bindings.compute.inputs[index[0] as usize] & mask != 0
                || token & 0x00fff800 != 0
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.compute.inputs[index[0] as usize] |= mask;
            return Ok(());
        }
        if self.stage == Stage::Compute && matches!(kind, 1 | 2) {
            return Err(self.error(ErrorKind::Domain));
        }
        if a.kind() == GEOMETRY_INPUT {
            if index[0] == 0
                || self.geometry_extent.is_some_and(|count| count != index[0])
                || a.relative.is_some()
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.geometry_extent = Some(index[0]);
            index[0] = index[1];
            a = operand(1, index[0] as usize, a.mask() as u32);
        }
        if kind == 11 && self.stage == Stage::Geometry && matches!(opcode, 95 | 96) {
            if opcode == 96 && self.read()? != 7
                || a.token & 0x0f000000 != 0
                || a.mask() > 1
                || self.primitive_id
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.primitive_id = true;
            return Ok(());
        }
        if kind == 37 {
            if opcode != 95
                || a.token & 0x0f000000 != 0
                || a.mask() > 1
                || self.bindings.geometry.instance_input
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.geometry.instance_input = true;
            return Ok(());
        }
        match opcode {
            88 if kind == 7 => {
                let dimension = (token >> 11) & 31;
                // 1D resources use 2D images of height one.
                let ty = match dimension {
                    1 => 6,
                    2 | 3 => 2,
                    4 => TEXTURE_2D_MS,
                    7 => 5,
                    5 => 4,
                    6 => 3,
                    8 => 5,
                    9 => TEXTURE_2D_MS_ARRAY,
                    10 if self.bindings.model >= 0x41 => TEXTURE_CUBE_ARRAY,
                    _ => return Err(self.error(ErrorKind::Domain)),
                };
                let returns = self.read()?;
                let samples = (token >> 16) & 127;
                if !(1..=5).contains(&(returns & 15))
                    || returns != (returns & 15) * 0x1111
                    || self.resources[index[0] as usize] != 0
                    || self.bindings.buffers.contains_key(&index[0])
                    // A declaration's sample count does not require that the
                    // device can create an image with that count.
                    || !matches!(dimension, 4 | 9) && samples != 0
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                let class = match returns & 15 {
                    3 => 2,
                    4 => 1,
                    _ => 0,
                };
                self.resources[index[0] as usize] = ty | (class << 4);
                if matches!(dimension, 2 | 7) {
                    self.one_dimensional[index[0] as usize] = true;
                }
            }
            89 if kind == 8 => {
                if index[1] > 4096
                    || self
                        .buffers
                        .get(index[0] as usize)
                        .is_none_or(|b| b.is_some())
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                self.buffers[index[0] as usize] = Some(index[1]);
                // Dynamically indexed buffers beyond the constant bank become
                // direct GPU buffer loads.
                if index[1] == 0
                    || self.bindings.root.is_some()
                    || token & (1 << 11) != 0
                        && self.bindings.constants.len() + index[1] as usize > 256
                {
                    self.loaded_buffers |= 1 << index[0];
                } else if token & (1 << 11) != 0 {
                    let base = self.bindings.constants.len();
                    self.buffer_bases[index[0] as usize] = Some(base);
                    for vector in 0..index[1] {
                        let key = [index[0], vector];
                        self.constants.insert(key, self.bindings.constants.len());
                        self.bindings.constants.push(Some(key));
                    }
                }
            }
            90 if kind == 6 && (token >> 11) & 15 <= 1 => {
                self.samplers |= 1 << index[0];
                if (token >> 11) & 15 == 1 {
                    self.comparison_samplers |= 1 << index[0];
                }
            }
            101 if kind == 15 => {
                if self.coverage_output || token & 0x00fff800 != 0 || a.token & 0x0f000000 != 0 {
                    return Err(self.error(ErrorKind::Domain));
                }
                self.coverage_output = true;
            }
            101 if matches!(kind, 12 | 38 | 39) => {
                if self.depth_output != 0 || token & 0x00fff800 != 0 || a.token & 0x0f000000 != 0 {
                    return Err(self.error(ErrorKind::Domain));
                }
                self.depth_output = kind;
            }
            95..=103 if kind == if opcode <= 100 { 1 } else { 2 } => {
                let input = opcode <= 100;
                if self.stage != Stage::Fragment && matches!(opcode, 98..=100)
                    || self.stage == Stage::Fragment && matches!(opcode, 95..=97)
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                let semantic = if matches!(opcode, 96 | 97 | 99 | 100 | 102 | 103) {
                    self.read()?
                } else {
                    0
                };
                // Usage 14 carries system values: 0 vertex ID, 1 instance ID,
                // 2 front face, 3 primitive ID, 4..7 distances, 8 sample ID
                // 9 render-target array index and 10 viewport array index.
                let system = match (semantic, input, self.stage) {
                    (6, true, Stage::Vertex) => Some(0),
                    (8, true, Stage::Vertex) => Some(1),
                    (9, true, Stage::Fragment) => Some(2),
                    (10, true, Stage::Fragment) if self.bindings.model >= 0x41 => Some(8),
                    (7, true, Stage::Fragment) | (7, false, Stage::Geometry) => Some(3),
                    // A vertex or domain shader declares them too, for a
                    // geometry shader to pass on, as Mesa's OpenGL does.
                    (4, true, Stage::Fragment)
                    | (4, false, Stage::Vertex | Stage::Domain | Stage::Geometry) => Some(9),
                    (5, true, Stage::Fragment)
                    | (5, false, Stage::Vertex | Stage::Domain | Stage::Geometry) => Some(10),
                    (
                        2 | 3,
                        false,
                        Stage::Vertex | Stage::Geometry | Stage::Hull | Stage::Domain,
                    )
                    | (2 | 3, true, Stage::Fragment | Stage::Hull | Stage::Domain) => {
                        Some(self.clip_semantic(semantic, a.index(), a.kind())?)
                    }
                    _ => None,
                };
                if semantic > 1 && system.is_none()
                    || semantic == 1 && self.stage != Stage::Fragment && (!input && a.mask() != 15 || input && self.stage == Stage::Vertex)
                    || matches!(system, Some(0 | 1)) && a.mask() != 1
                    // fxc packs pixel system values into any free lane.
                    || matches!(system, Some(2 | 3 | 8 | 9 | 10)) && a.mask().count_ones() != 1
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                if matches!(system, Some(9 | 10)) {
                    let declarations = if self.stage == Stage::Geometry {
                        &self.bindings.geometry.outputs
                            [self.bindings.geometry.current_stream as usize]
                    } else {
                        &self.declarations
                    };
                    if declarations.iter().any(|i| {
                        i.op == Opcode::Dcl && i.operands[0].token == 14 | (system.unwrap() << 16)
                    }) {
                        return Err(self.error(ErrorKind::Domain));
                    }
                }
                if self.stage == Stage::Fragment && input {
                    let interpolation = match ((token >> 11) & 15, semantic) {
                        // The pixel position is not interpolated: Mesa
                        // declares it with perspective, fxc without.
                        (2, 1) => 4,
                        (3, 1) => 5,
                        (6, 1) => 7,
                        (interpolation, _) => interpolation,
                    };
                    let last = if self.bindings.model >= 0x41 { 7 } else { 5 };
                    if semantic == 1 && interpolation != 4
                        || semantic == 0 && !(1..=last).contains(&interpolation)
                        || matches!(system, Some(0..=3 | 8 | 9 | 10))
                            && !matches!(interpolation, 0 | 1)
                        || matches!(system, Some(4..=7)) && !(1..=last).contains(&interpolation)
                    {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    if matches!(interpolation, 3 | 5) {
                        a.token |= 0x00400000;
                    }
                    if matches!(interpolation, 6 | 7) {
                        a.token |= 0x00100000;
                    }
                    if matches!(interpolation, 4 | 5 | 7) {
                        a.token |= 0x00800000;
                    }
                    if interpolation == 1 {
                        a.token |= 0x00200000;
                    }
                }
                let usage = if let Some(index) = system {
                    14 | index << 16
                } else if semantic == 1 {
                    0
                } else {
                    5 | index[0] << 16
                };
                a.token &= !0x0f000000;
                if self.stage == Stage::Fragment && !input {
                    return Ok(());
                }
                if self.stage == Stage::Geometry && !input {
                    return self.geometry_output(usage, a);
                }
                if let Some(previous) = self.declarations.iter_mut().find(|i| {
                    i.op == Opcode::Dcl
                        && i.operands[0].token == usage
                        && i.operands[1].kind() == a.kind()
                        && i.operands[1].index() == a.index()
                }) {
                    let old = &mut previous.operands[1];
                    if old.mask() & a.mask() != 0 || (old.token ^ a.token) & 0x00f00000 != 0 {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    old.token |= a.token & 0x000f0000;
                    return Ok(());
                }
                self.declarations.push(instruction(
                    Opcode::Dcl,
                    &[Operand::from(usage), a],
                    self.at * 4,
                ));
            }
            _ => return Err(self.error(ErrorKind::Domain)),
        }
        Ok(())
    }

    pub(super) fn clip_semantic(
        &self,
        semantic: u32,
        register: usize,
        kind: u32,
    ) -> Result<u32, Error> {
        let declarations = if self.stage == Stage::Geometry && kind == 6 {
            &self.bindings.geometry.outputs[self.bindings.geometry.current_stream as usize]
        } else {
            &self.declarations
        };
        let distances: Vec<_> = declarations
            .iter()
            .filter(|i| {
                i.op == Opcode::Dcl
                    && i.operands[1].kind() == kind
                    && i.operands[0].token & 0xffff == 14
                    && matches!(i.operands[0].token >> 16, 4..=7)
            })
            .collect();
        let registers: std::collections::BTreeSet<_> =
            distances.iter().map(|i| i.operands[1].index()).collect();
        if registers.len() == 2 && !registers.contains(&register) {
            return Err(self.error(ErrorKind::Domain));
        }
        let base = if semantic == 2 { 4 } else { 6 };
        let clips: Vec<_> = distances
            .into_iter()
            .filter(|i| i.operands[0].token >> 17 == base >> 1)
            .collect();
        if let Some(previous) = clips.iter().find(|i| i.operands[1].index() == register) {
            Ok(previous.operands[0].token >> 16)
        } else if clips.len() < 2 {
            Ok(base + clips.len() as u32)
        } else {
            Err(self.error(ErrorKind::Domain))
        }
    }

    /// Physical unit kinds for operand lanes; 7 and 8 are 1D and 1D arrays.
    pub(super) fn types(&self) -> [u8; RESOURCE_BINDINGS] {
        std::array::from_fn(|n| {
            self.bindings.resources.get(n).map_or(2, |resource| {
                let kind = self.resources[usize::from(resource.index)] & 15;
                match (kind, resource.one_dimensional) {
                    (2, true) => 7,
                    (5, true) => 8,
                    _ => kind,
                }
            })
        })
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_vertex_shader_writes_the_render_target_array_index() {
        let words = [
            0x00010050, 23, 0x0300005f, 0x001010f2, 0, 0x04000067, 0x001020f2, 0, 1, 0x04000067,
            0x00102012, 1, 4, 0x05000036, 0x001020f2, 0, 0x00101e46, 0, 0x05000036, 0x00102012, 1,
            0x00004001, 1, 0x0100003e,
        ];
        let mut words = words.to_vec();
        words[1] = words.len() as u32;
        let bytes: Vec<_> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        let (msl, info) = crate::metal::translate(&bytes, 0).unwrap();
        assert_eq!(info.layer_output, 1);
        assert!(msl.contains("[[render_target_array_index]]"), "{msl}");
    }
}
