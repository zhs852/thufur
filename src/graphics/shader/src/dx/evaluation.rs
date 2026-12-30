use super::*;

impl Bindings {
    pub(crate) fn evaluation_range(&self, source: Operand) -> std::ops::Range<u8> {
        let first = source.index() as u8;
        if source.relative.is_none() {
            return first..first + 1;
        }
        self.declared_input_range(first)
            .expect("a relative pixel input has a declared range")
    }

    pub(super) fn declared_input_range(&self, register: u8) -> Option<std::ops::Range<u8>> {
        self.input_ranges
            .iter()
            .find(|range| range.contains(&register))
            .cloned()
    }
}

impl Parser<'_> {
    pub(super) fn input_range(&mut self, token: u32) -> Result<(), Error> {
        let encoded = *self
            .words
            .get(self.at)
            .ok_or(self.error(ErrorKind::Framing))?;
        let RawOperand {
            kind,
            value,
            additional_relative,
            ..
        } = self.raw_operand()?;
        let count = self.read()?;
        let first = (value.index() % 32) as u8;
        let output = kind == 2;
        if !(kind == 1
            && matches!(
                self.stage,
                Stage::Vertex | Stage::Geometry | Stage::Fragment
            )
            || output && matches!(self.stage, Stage::Vertex | Stage::Geometry))
            || value.relative.is_some()
            || additional_relative.is_some()
            || token & 0x00fff800 != 0
            || encoded & 12 != 0
            || value.token & 0x0f000000 != 0
            || value.mask() == 0
            || count < 2
            || count > 32 - u32::from(first)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let ranges = if output {
            &mut self.bindings.output_ranges
        } else {
            &mut self.bindings.input_ranges
        };
        if ranges
            .iter()
            .any(|r| u32::from(r.start) < u32::from(first) + count && first < r.end)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        ranges.push(first..first + count as u8);
        Ok(())
    }

    pub(super) fn validate_evaluation(&self) -> Result<(), Error> {
        for range in &self.bindings.input_ranges {
            let mut interpolation = None;
            for register in range.clone() {
                let mut declared = false;
                for i in self.declarations.iter().filter(|i| {
                    i.op == Opcode::Dcl
                        && i.operands[1].kind() == 1
                        && i.operands[1].index() == usize::from(register)
                }) {
                    let mode = i.operands[1].token & 0x00f00000;
                    if i.operands[0].token & 0xffff != 5
                        || self.stage == Stage::Fragment
                            && interpolation.is_some_and(|old| old != mode)
                    {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    interpolation = Some(mode);
                    declared = true;
                }
                if !declared {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
        }
        for range in &self.bindings.output_ranges {
            for register in range.clone() {
                let mut declared = false;
                for i in self
                    .declarations
                    .iter()
                    .chain(self.bindings.geometry.outputs.iter().flatten())
                    .filter(|i| {
                        i.op == Opcode::Dcl
                            && i.operands[1].kind() == 6
                            && i.operands[1].index() == usize::from(register)
                    })
                {
                    if i.operands[0].token & 0xffff != 5 {
                        return Err(self.error(ErrorKind::Domain));
                    }
                    declared = true;
                }
                if !declared {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
        }
        for i in &self.code {
            if !matches!(
                i.op,
                Opcode::EvalCentroid | Opcode::EvalSampleIndex | Opcode::EvalSnapped
            ) {
                continue;
            }
            let source = i.operands[1];
            if source.kind() != 1 || source.token & 0x0f000000 != 0 {
                return Err(self.error(ErrorKind::Operands));
            }
            if self.declarations.iter().any(|d| {
                d.op == Opcode::Dcl
                    && d.operands[1].kind() == 1
                    && d.operands[1].index() == source.index()
                    && d.operands[0].token == 0
                    && d.operands[1].mask() & i.read_mask(1, &self.types()) != 0
            }) {
                return Err(self.error(ErrorKind::Domain));
            }
        }
        Ok(())
    }
}
