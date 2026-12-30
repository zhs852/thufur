use crate::{
    bytecode::{Opcode, Stage},
    program::Program,
};

#[repr(C)]
pub struct Interface {
    pub major: u32,
    pub lanes: [u32; 128],
}

impl Interface {
    pub(crate) fn new(p: &Program) -> Self {
        Self::declarations(p, p.stage == Stage::Fragment, &p.outputs)
    }

    pub(crate) fn inputs(p: &Program) -> Self {
        Self::declarations(p, true, &p.outputs)
    }

    pub(crate) fn outputs(
        p: &Program,
        outputs: &std::collections::BTreeMap<u8, Vec<crate::program::Declaration>>,
    ) -> Self {
        Self::declarations(p, false, outputs)
    }

    fn declarations(
        p: &Program,
        inputs: bool,
        outputs: &std::collections::BTreeMap<u8, Vec<crate::program::Declaration>>,
    ) -> Self {
        let mut result = Self {
            major: u32::from(p.major),
            lanes: [0; 128],
        };
        let mut reads = [0; 16];
        let mut references = [[0u32; 4]; 16];
        if inputs && p.major < 4 && p.stage == Stage::Fragment {
            for i in &p.code {
                for (at, a) in i.operands[..i.count].iter().enumerate() {
                    if !i.is_source(at) || a.kind() != 1 {
                        continue;
                    }
                    let comparison = at == 1
                        && matches!(i.op, Opcode::TexLd | Opcode::TexLdl | Opcode::TexLdd)
                        && p.sampler_types[i.operands[2].index()] == 2
                        && p.raw_samplers & (1 << i.operands[2].index()) == 0;
                    let mask = i.read_mask(at, &p.sampler_types);
                    let reference = if comparison { a.read_mask(4) } else { 0 };
                    let registers = if a.relative.is_some() {
                        0..16
                    } else {
                        a.index()..a.index() + 1
                    };
                    for register in registers {
                        reads[register] |= mask;
                        for (lane, samplers) in references[register].iter_mut().enumerate() {
                            if reference & (1 << lane) != 0 {
                                *samplers |= 1 << i.operands[2].index();
                            }
                        }
                    }
                }
            }
        }
        let declarations = if !inputs { outputs } else { &p.inputs };
        for d in declarations.values().flatten().filter(|d| {
            !d.semantic.system()
                || d.semantic.distance()
                || d.semantic == crate::program::Semantic::Usage(14, 9)
                || !inputs && d.semantic == crate::program::Semantic::Usage(14, 10)
        }) {
            let mask = if p.major == 3 && !inputs {
                d.mask & p.varying_defined[usize::from(d.register)]
            } else if inputs && p.major < 4 && p.stage == Stage::Fragment {
                reads[usize::from(d.register)] & d.mask
            } else {
                d.mask
            };
            let references = if inputs && p.major < 4 && p.stage == Stage::Fragment {
                references[usize::from(d.register)]
            } else {
                [0; 4]
            };
            for (lane, comparison) in references.into_iter().enumerate() {
                if mask & (1 << lane) != 0 || comparison != 0 && d.mask & (1 << lane) != 0 {
                    result.lanes[usize::from(d.register) * 4 + lane] =
                        (d.semantic.slot().unwrap_or(176) + 1)
                            | if mask & (1 << lane) == 0 {
                                comparison << 16
                            } else {
                                0
                            };
                }
            }
        }
        result
    }

    pub fn links_control_points(&self, input: &Self) -> bool {
        // HS/DS control-point declarations carry register lanes without the
        // producer's system-value decoration (including SV_Position).
        self.major >= 4
            && input.major >= 4
            && self
                .lanes
                .iter()
                .zip(input.lanes)
                .all(|(&output, input)| input == 0 || output != 0)
    }

    pub fn links(&self, pixel: &Self, comparisons: u32) -> bool {
        if self.major >= 4 || pixel.major >= 4 {
            // A layer or viewport index feeds whatever the next stage
            // declares in its register, as Mesa's geometry shader reads the
            // ones it passes on.
            const INDICES: [u32; 2] = [224 + 9 + 1, 224 + 10 + 1];
            return self.major >= 4
                && pixel.major >= 4
                && self
                    .lanes
                    .iter()
                    .zip(pixel.lanes)
                    .all(|(&v, p)| p == 0 || p == 1 || v == p || INDICES.contains(&v));
        }
        if self.major != 3 {
            return true;
        }
        let mut vertex_registers = [usize::MAX; 32];
        let mut pixel_registers = [usize::MAX; 32];
        for (index, &value) in pixel.lanes.iter().enumerate() {
            let semantic = value & 0xffff;
            if semantic == 0 || value >> 16 != 0 && value >> 16 & comparisons == 0 {
                continue;
            }
            let lane = index % 4;
            let Some(vertex) = self
                .lanes
                .iter()
                .enumerate()
                .find(|(i, value)| i % 4 == lane && **value == semantic)
                .map(|(i, _)| i / 4)
            else {
                return false;
            };
            let input = index / 4;
            if vertex_registers[vertex] != usize::MAX && vertex_registers[vertex] != input
                || pixel_registers[input] != usize::MAX && pixel_registers[input] != vertex
            {
                return false;
            }
            vertex_registers[vertex] = input;
            pixel_registers[input] = vertex;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::Interface;

    #[test]
    fn layer_and_viewport_indices_feed_a_plain_input() {
        let with = |lane: u32| {
            let mut lanes = [0; 128];
            lanes[4] = lane;
            Interface { major: 5, lanes }
        };
        let texcoord = with(80 + 1 + 1);
        assert!(with(224 + 9 + 1).links(&texcoord, 0));
        assert!(with(224 + 10 + 1).links(&texcoord, 0));
        assert!(!with(80 + 2 + 1).links(&texcoord, 0));
        assert!(!with(0).links(&texcoord, 0));
    }
}
