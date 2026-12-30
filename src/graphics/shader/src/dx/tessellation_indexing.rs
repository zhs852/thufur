use super::tessellation::{PhaseKind, Tessellation};
use super::*;

pub(crate) struct IndexRange {
    pub scope: usize,
    pub bank: u32,
    pub registers: std::ops::Range<u8>,
}

impl Tessellation {
    pub fn range(&self, scope: Option<usize>, bank: u32, base: u32) -> Option<std::ops::Range<u8>> {
        self.ranges
            .iter()
            .filter(|r| {
                r.bank == bank
                    && scope.is_none_or(|scope| r.scope == scope)
                    && u32::from(r.registers.start) <= base
                    && base < u32::from(r.registers.end)
            })
            .map(|r| r.registers.clone())
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
    }
}

impl Parser<'_> {
    pub(super) fn tessellation_index_range(
        &self,
        kind: u32,
        base: u32,
    ) -> Option<std::ops::Range<u8>> {
        let t = &self.bindings.tessellation;
        t.range(
            t.current_function.is_none().then_some(t.phases.len()),
            if kind == 1 { 25 } else { kind },
            base,
        )
    }

    pub(super) fn validate_tessellation_ranges(&self) -> Result<(), Error> {
        let t = &self.bindings.tessellation;
        for range in &t.ranges {
            for register in range.registers.clone() {
                let ordinary = |kind| {
                    let mut found = false;
                    for i in self.declarations.iter().filter(|i| {
                        i.op == Opcode::Dcl
                            && i.operands[1].kind() == kind
                            && i.operands[1].index() == usize::from(register)
                    }) {
                        if i.operands[0].token & 0xffff != 5 {
                            return false;
                        }
                        found = true;
                    }
                    found
                };
                let declared = match range.bank {
                    25 => ordinary(1),
                    26 => t.output_reads.iter().any(|&(r, _)| r == register) && ordinary(6),
                    27 => t.patch_inputs.iter().any(|d| d.register == register),
                    2 if self.stage == Stage::Hull
                        && range
                            .scope
                            .checked_sub(1)
                            .and_then(|scope| t.phases.get(scope))
                            .is_some_and(|phase| phase.kind != PhaseKind::ControlPoint) =>
                    {
                        t.patch_outputs.iter().any(|d| d.register == register)
                    }
                    2 => true, // Ordinary CP/DS output ranges use the shared validator.
                    _ => false,
                };
                if !declared {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
        }
        Ok(())
    }
}

impl Parser<'_> {
    pub(super) fn tessellation_range(&mut self, token: u32) -> Result<(), Error> {
        let RawOperand {
            kind,
            value,
            additional_relative,
            ..
        } = self.raw_operand()?;
        let count = self.read()?;
        let register = value.index() % 32;
        if token & 0x00fff800 != 0
            || !matches!(kind, 1 | 2 | 25..=27)
            || value.relative.is_some()
            || additional_relative.is_some()
            || value.mask() == 0
            || count == 0
            || count > 32 - register as u32
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let bank = if kind == 1 { 25 } else { kind };
        let scope = self.bindings.tessellation.phases.len();
        let registers = register as u8..register as u8 + count as u8;
        if self.bindings.tessellation.ranges.iter().any(|r| {
            r.scope == scope
                && r.bank == bank
                && r.registers.start < registers.end
                && registers.start < r.registers.end
        }) {
            return Err(self.error(ErrorKind::Domain));
        }
        if value.kind() == 6 {
            self.bindings.output_ranges.push(registers.clone());
        }
        self.bindings.tessellation.ranges.push(IndexRange {
            scope,
            bank,
            registers,
        });
        Ok(())
    }
}
