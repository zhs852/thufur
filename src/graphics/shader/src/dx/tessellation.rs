use super::tessellation_indexing::IndexRange;
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PhaseKind {
    ControlPoint,
    Fork,
    Join,
}

pub(crate) struct Phase {
    pub kind: PhaseKind,
    pub label: usize,
    pub instances: u32,
    pub instance_declared: bool,
    pub temporaries: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct PatchDeclaration {
    pub register: u8,
    pub mask: u8,
    pub semantic: u8,
}

#[derive(Default)]
pub(crate) struct Tessellation {
    pub input_points: u32,
    pub output_points: u32,
    pub domain: u32,
    pub partitioning: u32,
    pub output: u32,
    pub maximum: Option<f32>,
    pub phases: Vec<Phase>,
    pub patch_inputs: Vec<PatchDeclaration>,
    pub output_reads: Vec<(u8, u8)>,
    pub patch_outputs: Vec<PatchDeclaration>,
    pub systems: u32,
    pub declarations: bool,
    pub functions: BTreeMap<usize, u32>,
    pub current_function: Option<usize>,
    pub ranges: Vec<IndexRange>,
}

impl Parser<'_> {
    pub(super) fn hull_phase(&mut self, opcode: u32, token: u32) -> Result<(), Error> {
        if self.stage != Stage::Hull || self.bindings.model != 0x50 || token != 1 << 24 | opcode {
            return Err(self.error(ErrorKind::Domain));
        }
        if opcode == 113 {
            if self.bindings.tessellation.declarations || !self.code.is_empty() {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.tessellation.declarations = true;
            return Ok(());
        }
        if !self.branches.is_empty()
            || self.routines
            || !self.bindings.tessellation.declarations
            || !self.code.is_empty() && self.code.last().is_none_or(|i| i.op != Opcode::Ret)
        {
            return Err(self.error(ErrorKind::Flow));
        }
        let kind = match opcode {
            114 => PhaseKind::ControlPoint,
            115 => PhaseKind::Fork,
            116 => PhaseKind::Join,
            _ => unreachable!(),
        };
        let phases = &self.bindings.tessellation.phases;
        if kind == PhaseKind::ControlPoint && !phases.is_empty()
            || kind == PhaseKind::Fork && phases.iter().any(|p| p.kind == PhaseKind::Join)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let id = phases.len() as u32;
        let label = self.normalized_label(113, id)?;
        if self.code.is_empty() {
            self.code.push(instruction(Opcode::Ret, &[], self.at * 4));
        }
        let mut boundary = instruction(Opcode::Label, &[label], self.at * 4);
        boundary.token = 0x0100001e;
        self.code.push(boundary);
        self.phase_start = self.code.len();
        self.temps = None;
        self.arrays.clear();
        self.primitive_id = false;
        self.bindings.tessellation.systems = 0;
        self.bindings.tessellation.phases.push(Phase {
            kind,
            label: label.index(),
            instances: 1,
            instance_declared: false,
            temporaries: 0,
        });
        Ok(())
    }

    pub(super) fn tessellation_declaration(
        &mut self,
        opcode: u32,
        token: u32,
    ) -> Result<(), Error> {
        if !matches!(self.stage, Stage::Hull | Stage::Domain) || self.bindings.model != 0x50 {
            return Err(self.error(ErrorKind::Domain));
        }
        if matches!(opcode, 153 | 154) {
            let count = self.read()?;
            let phase = self.bindings.tessellation.phases.last_mut();
            let expected = if opcode == 153 {
                PhaseKind::Fork
            } else {
                PhaseKind::Join
            };
            let Some(phase) = phase else {
                return Err(self.error(ErrorKind::Domain));
            };
            if token & 0x00fff800 != 0
                || count == 0
                || phase.kind != expected
                || phase.instance_declared
            {
                return Err(self.error(ErrorKind::Domain));
            }
            phase.instances = count;
            phase.instance_declared = true;
            return Ok(());
        }
        if self.stage == Stage::Hull && !self.bindings.tessellation.phases.is_empty() {
            return Err(self.error(ErrorKind::Domain));
        }
        if opcode == 152 {
            let maximum = f32::from_bits(self.read()?);
            if self.stage != Stage::Hull
                || token & 0x00fff800 != 0
                || self.bindings.tessellation.maximum.is_some()
                || !(1.0..=64.0).contains(&maximum)
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.tessellation.maximum = Some(maximum);
            return Ok(());
        }
        let value = (token >> 11) & 63;
        let valid = match opcode {
            147 => (1..=32).contains(&value),
            148 => self.stage == Stage::Hull && (1..=32).contains(&value),
            149 => (1..=3).contains(&value),
            150 | 151 => self.stage == Stage::Hull && (1..=4).contains(&value),
            _ => false,
        };
        let field = match opcode {
            147 => &mut self.bindings.tessellation.input_points,
            148 => &mut self.bindings.tessellation.output_points,
            149 => &mut self.bindings.tessellation.domain,
            150 => &mut self.bindings.tessellation.partitioning,
            151 => &mut self.bindings.tessellation.output,
            _ => return Err(self.error(ErrorKind::Domain)),
        };
        if !valid || *field != 0 || token & 0x00fff800 & !0x1f800 != 0 {
            return Err(self.error(ErrorKind::Domain));
        }
        *field = value;
        Ok(())
    }
}

impl Tessellation {
    pub(super) fn validate_calls(&self, p: &Program) -> Result<(), Error> {
        fn required(
            p: &Program,
            range: std::ops::Range<usize>,
            functions: &BTreeMap<usize, u32>,
            cache: &mut BTreeMap<usize, u32>,
        ) -> u32 {
            p.code[range]
                .iter()
                .filter(|i| i.op == Opcode::Call)
                .map(|i| {
                    let label = i.operands[0].index();
                    if let Some(&count) = cache.get(&label) {
                        return count;
                    }
                    let count = functions.get(&label).copied().unwrap_or(0).max(required(
                        p,
                        p.routines.labels[&label].clone(),
                        functions,
                        cache,
                    ));
                    cache.insert(label, count);
                    count
                })
                .max()
                .unwrap_or(0)
        }
        let mut cache = BTreeMap::new();
        for phase in &self.phases {
            let range = p.routines.labels[&phase.label].clone();
            if required(p, range.clone(), &self.functions, &mut cache) > phase.temporaries {
                return Err(Error {
                    offset: p.code[range.start].offset,
                    kind: ErrorKind::Domain,
                });
            }
        }
        Ok(())
    }
}

impl Parser<'_> {
    pub(super) fn tessellation_operand(
        &self,
        kind: u32,
        dimensions: u32,
        index: [u32; 2],
        components: u32,
        modifier: u32,
        relative: [Option<u32>; 2],
    ) -> Result<Option<Operand>, Error> {
        let [relative, additional_relative] = relative;
        let t = &self.bindings.tessellation;
        let phase = t.phases.last().map(|p| p.kind);
        let (logical, register) = match kind {
            1 | 25 | 26 => {
                let output = kind == 26;
                let count = if output {
                    t.output_points
                } else {
                    t.input_points
                };
                if dimensions != 2
                    || relative.is_none() && index[0] > count
                    || index[1] >= 32
                    || kind == 1
                        && (self.stage != Stage::Hull || phase != Some(PhaseKind::ControlPoint))
                    || output
                        && (self.stage != Stage::Hull
                            || !matches!(phase, Some(PhaseKind::Fork | PhaseKind::Join)))
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                (
                    if output {
                        CONTROL_POINT_OUTPUT
                    } else {
                        CONTROL_POINT_INPUT
                    },
                    if relative.is_some() || additional_relative.is_some() {
                        index[1]
                    } else {
                        index[0] * 32 + index[1]
                    },
                )
            }
            2 if self.stage == Stage::Hull && phase != Some(PhaseKind::ControlPoint) => {
                if dimensions != 1 || index[0] >= 32 {
                    return Err(self.error(ErrorKind::Domain));
                }
                (PATCH_CONSTANT, index[0])
            }
            27 => {
                if dimensions != 1
                    || index[0] >= 32
                    || self.stage == Stage::Hull && phase != Some(PhaseKind::Join)
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                (PATCH_CONSTANT, index[0])
            }
            22..=24 | 28 => {
                let system = match kind {
                    22 if phase == Some(PhaseKind::ControlPoint) => 0,
                    23 if phase == Some(PhaseKind::Fork) => 1,
                    24 if phase == Some(PhaseKind::Join) => 2,
                    28 if self.stage == Stage::Domain => 3,
                    _ => return Err(self.error(ErrorKind::Domain)),
                };
                if dimensions != 0 || relative.is_some() {
                    return Err(self.error(ErrorKind::Operands));
                }
                (TESS_SYSTEM, system)
            }
            _ => return Ok(None),
        };
        Ok(Some(Operand {
            index: None,
            token: operand(logical, register as usize, components).token | modifier << 24,
            relative,
        }))
    }

    pub(super) fn tessellation_source(&self, a: Operand) -> Result<(), Error> {
        let t = &self.bindings.tessellation;
        let valid = match a.kind() {
            CONTROL_POINT_INPUT => {
                a.index() / 32 < t.input_points as usize
                    && self.declarations.iter().any(|i| {
                        i.op == Opcode::Dcl
                            && i.operands[1].kind() == 1
                            && i.operands[1].index() == a.index() % 32
                    })
            }
            CONTROL_POINT_OUTPUT => a.index() / 32 < t.output_points as usize,
            PATCH_CONSTANT => {
                a.relative.is_some()
                    || t.patch_inputs
                        .iter()
                        .any(|d| usize::from(d.register) == a.index())
            }
            TESS_SYSTEM => t.systems & (1 << a.index()) != 0,
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(self.error(ErrorKind::Domain))
        }
    }

    pub(super) fn tessellation_io(
        &mut self,
        opcode: u32,
        kind: u32,
        index: [u32; 2],
        mut a: Operand,
    ) -> Result<bool, Error> {
        if !matches!(self.stage, Stage::Hull | Stage::Domain) {
            return Ok(false);
        }
        if a.kind() == TESS_SYSTEM {
            let mask = if a.mask() == 0 { 1 } else { a.mask() };
            let expected = if a.index() == 3 {
                if self.bindings.tessellation.domain == 2 {
                    7
                } else {
                    3
                }
            } else {
                1
            };
            if opcode != 95
                || mask == 0
                || mask & !expected != 0
                || self.bindings.tessellation.systems & (1 << a.index()) != 0
            {
                return Err(self.error(ErrorKind::Domain));
            }
            self.bindings.tessellation.systems |= 1 << a.index();
            return Ok(true);
        }
        if kind == 11 && matches!(opcode, 95 | 96) {
            if opcode == 96 && self.read()? != 7 || self.primitive_id {
                return Err(self.error(ErrorKind::Domain));
            }
            self.primitive_id = true;
            return Ok(true);
        }
        if a.kind() == PATCH_CONSTANT {
            let input = kind == 27;
            if !matches!(opcode, 95..=97) && input
                || !matches!(opcode, 101..=103) && !input
                || a.relative.is_some()
                || a.mask() == 0
            {
                return Err(self.error(ErrorKind::Domain));
            }
            let semantic = if matches!(opcode, 96 | 97 | 102 | 103) {
                self.read()?
            } else {
                0
            };
            if semantic != 0 && !(11..=22).contains(&semantic)
                || semantic != 0 && a.mask().count_ones() != 1
            {
                return Err(self.error(ErrorKind::Domain));
            }
            let declarations = if input {
                &mut self.bindings.tessellation.patch_inputs
            } else {
                &mut self.bindings.tessellation.patch_outputs
            };
            let declaration = PatchDeclaration {
                register: a.index() as u8,
                mask: a.mask(),
                semantic: semantic as u8,
            };
            if declarations.iter().any(|d| {
                d.register == declaration.register
                    && d.mask & declaration.mask != 0
                    && (d.mask != declaration.mask || d.semantic != declaration.semantic)
            }) {
                return Err(self.error(ErrorKind::Domain));
            }
            if !declarations.iter().any(|d| {
                d.register == declaration.register
                    && d.mask == declaration.mask
                    && d.semantic == declaration.semantic
            }) {
                declarations.push(declaration);
            }
            return Ok(true);
        }
        if matches!(a.kind(), CONTROL_POINT_INPUT | CONTROL_POINT_OUTPUT) {
            if !matches!(opcode, 95..=97) || index[0] == 0 || a.relative.is_some() {
                return Err(self.error(ErrorKind::Domain));
            }
            let semantic = if opcode == 95 { 0 } else { self.read()? };
            if semantic > 3 {
                return Err(self.error(ErrorKind::Domain));
            }
            // Control-point inputs share the ordinary 32-register stage interface.
            a = operand(1, index[1] as usize, u32::from(a.mask()));
            let usage = if semantic == 1 { 0 } else { 5 | index[1] << 16 };
            if kind != 26
                && self.declarations.iter().any(|i| {
                    i.op == Opcode::Dcl && i.operands[0].token == usage && i.operands[1] == a
                })
            {
                return Ok(true);
            }
            // Output-control-point reads are validated against HS outputs,
            // rather than incorrectly adding them to the VS/HS input interface.
            if kind == 26 {
                self.bindings
                    .tessellation
                    .output_reads
                    .push((index[1] as u8, a.mask()));
            } else {
                self.declarations.push(instruction(
                    Opcode::Dcl,
                    &[Operand::from(usage), a],
                    self.at * 4,
                ));
            }
            return Ok(true);
        }
        Ok(false)
    }
}

impl Parser<'_> {
    pub(super) fn validate_tessellation(&self) -> Result<(), Error> {
        if !matches!(self.stage, Stage::Hull | Stage::Domain) {
            return Ok(());
        }
        let t = &self.bindings.tessellation;
        if t.input_points == 0
            || t.domain == 0
            || self.stage == Stage::Hull
                && (t.output_points == 0
                    || t.partitioning == 0
                    || t.output == 0
                    || t.phases.is_empty())
            || self.stage == Stage::Hull
                && (t.domain == 1 && !matches!(t.output, 1 | 2) || t.domain != 1 && t.output == 2)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        if self.stage == Stage::Hull {
            if t.phases.iter().all(|p| p.kind != PhaseKind::ControlPoint)
                && t.input_points != t.output_points
            {
                return Err(self.error(ErrorKind::Domain));
            }
            for &(register, mask) in &t.output_reads {
                if !self.declarations.iter().any(|i| {
                    i.op == Opcode::Dcl
                        && i.operands[1].kind() == 6
                        && i.operands[1].index() == usize::from(register)
                        && mask & !i.operands[1].mask() == 0
                }) {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
            let expected = match t.domain {
                1 => 21..=22,
                2 => 17..=20,
                _ => 11..=16,
            };
            for semantic in expected {
                if t.patch_outputs
                    .iter()
                    .filter(|d| u32::from(d.semantic) == semantic)
                    .count()
                    != 1
                {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
        }
        self.validate_tessellation_ranges()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    fn instruction(words: &mut Vec<u32>, opcode: u32, args: &[u32]) {
        words.push(((args.len() as u32 + 1) << 24) | opcode);
        words.extend_from_slice(args);
    }
    fn bytes(mut words: Vec<u32>) -> Vec<u8> {
        words[1] = words.len() as u32;
        words.into_iter().flat_map(u32::to_le_bytes).collect()
    }
    fn hull() -> Vec<u32> {
        let mut words = vec![0x00030050, 0];
        instruction(&mut words, 113, &[]);
        for (opcode, value) in [(147, 3), (148, 3), (149, 2), (150, 1), (151, 3)] {
            instruction(&mut words, opcode | value << 11, &[]);
        }
        instruction(&mut words, 152, &[64f32.to_bits()]);
        instruction(&mut words, 114, &[]);
        instruction(&mut words, 95, &[0x002010f2, 3, 0]);
        instruction(&mut words, 95, &[0x00016001]);
        instruction(&mut words, 103, &[0x001020f2, 0, 1]);
        instruction(&mut words, 104, &[1]);
        instruction(&mut words, 54, &[0x00100012, 0, 0x00016001]);
        instruction(
            &mut words,
            54,
            &[0x001020f2, 0, 0x00a01e46, 0x0010000a, 0, 0],
        );
        instruction(&mut words, 62, &[]);
        instruction(&mut words, 115, &[]);
        instruction(&mut words, 153, &[1]);
        for lane in 0..4 {
            instruction(
                &mut words,
                103,
                &[0x00102002 | (1 << lane) << 4, 0, 17 + lane],
            );
        }
        instruction(&mut words, 54, &[0x001020f2, 0, 0x00004001, 3f32.to_bits()]);
        instruction(&mut words, 62, &[]);
        instruction(&mut words, 116, &[]);
        instruction(&mut words, 95, &[0x0011b0f2, 0]);
        instruction(&mut words, 101, &[0x00102012, 1]);
        instruction(&mut words, 54, &[0x00102012, 1, 0x0011b01a, 0]);
        instruction(&mut words, 62, &[]);
        words
    }
    #[test]
    fn hull_phases_preserve_patch_and_control_point_spaces() {
        let code = bytes(hull());
        let p = crate::dx::parse(&code, 3).unwrap();
        let t = &p.dx.as_ref().unwrap().tessellation;
        assert_eq!(t.phases.len(), 3);
        assert_eq!(t.patch_outputs.len(), 5);
        assert_eq!(t.patch_inputs.len(), 1);
        assert_eq!(p.outputs.len(), 1);
        let (msl, _) = crate::metal::translate(&code, 3).unwrap();
        assert!(msl.contains("kernel void thufur_hull_2"));
        assert!(msl.contains("patch_values[0u].xyzw"));
        assert!(msl.contains("input_points["));
        assert!(msl.contains("control_points[phase_instance * 32u + 0u]"));
        let mut broken = hull();
        let at = broken.iter().position(|word| *word == 0x02000099).unwrap();
        broken[at + 1] = 0;
        assert!(crate::dx::parse(&bytes(broken), 3).is_err());
    }
}
