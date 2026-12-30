use crate::bytecode::{Instruction, Opcode, Operand};

mod loops;
pub(super) use loops::effects;

pub(super) fn opposite(bits: u8) -> u8 {
    ((bits & 0x55) << 1) | ((bits & 0xaa) >> 1)
}

pub(super) fn condition(operand: Operand) -> u8 {
    if operand.kind() == 19 {
        1 << (2 * (operand.swizzle() & 3) + u32::from((operand.token >> 24) & 15 == 13))
    } else {
        0
    }
}

pub(super) fn boolean(operand: Operand, values: &[Option<bool>; 16]) -> Option<bool> {
    if operand.kind() != 14 {
        return None;
    }
    values
        .get(operand.index())
        .copied()
        .flatten()
        .map(|value| value != ((operand.token >> 24) & 15 == 13))
}

const ADDRESS: usize = 32;
const DEPTH: usize = 33;
const OUTPUT: usize = 34;
const REGISTERS: usize = OUTPUT + 13;

#[derive(Clone, Copy)]
pub(super) struct Writes {
    pub defined: [u8; REGISTERS],
    guards: [[u8; 4]; REGISTERS],
    assumptions: u8,
}

impl Default for Writes {
    fn default() -> Self {
        let mut result = Self {
            defined: [0; REGISTERS],
            guards: [[0; 4]; REGISTERS],
            assumptions: 0,
        };
        // Native output registers start at zero. A copy of an undefined source
        // lane invalidates that lane for linkage even though it is not emitted.
        result.defined[OUTPUT..].fill(15);
        result
    }
}

impl Writes {
    pub fn assume(&mut self, condition: u8) {
        if condition == 0 {
            return;
        }
        self.assumptions |= condition;
        for (register, lanes) in self.guards.iter().enumerate() {
            for (lane, &guards) in lanes.iter().enumerate() {
                if guards & condition != 0 {
                    self.defined[register] |= 1 << lane;
                }
            }
        }
    }

    pub fn intersect(&mut self, other: &Self) {
        let assumptions = self.assumptions & other.assumptions;
        for register in 0..REGISTERS {
            let mut defined = 0;
            for lane in 0..4 {
                let left = if self.defined[register] & (1 << lane) != 0 {
                    255
                } else {
                    self.guards[register][lane] | opposite(self.assumptions)
                };
                let right = if other.defined[register] & (1 << lane) != 0 {
                    255
                } else {
                    other.guards[register][lane] | opposite(other.assumptions)
                };
                let guards = left & right;
                // The opposite branch cannot execute under this condition.
                // A complete pair, or a known true condition, proves a write.
                if guards & (guards >> 1) & 0x55 != 0 || guards & assumptions != 0 {
                    defined |= 1 << lane;
                }
                self.guards[register][lane] = guards;
            }
            self.defined[register] = defined;
        }
        self.assumptions = assumptions;
    }

    pub fn invalidate(&mut self, effects: &Effects) {
        self.assumptions &= !effects.predicates;
        for register in 0..REGISTERS {
            let clobbered = effects.temporaries.get(register).copied().unwrap_or(0);
            self.defined[register] &= !clobbered;
            for lane in 0..4 {
                if clobbered & (1 << lane) != 0 {
                    self.guards[register][lane] = 0;
                } else {
                    self.guards[register][lane] &= !effects.predicates;
                }
            }
        }
    }

    pub fn readable(&self, i: Instruction, index: usize, samplers: &[u8; 16]) -> bool {
        let register = i.operands[index].index();
        let required = i.read_mask(index, samplers);
        self.readable_mask(i, register, required, |lane| {
            // Each result lane consumes its sources under its own predicate.
            let mut component = i;
            component.operands[0].token = (i.operands[0].token & !0xf0000) | (1 << (16 + lane));
            if i.op == Opcode::TexKill {
                1 << lane
            } else {
                component.read_mask(index, samplers)
            }
        })
    }

    pub fn address_readable(&self, i: Instruction, relative: u32) -> bool {
        let required = 1 << ((relative >> 16) & 3);
        // The scalar address is needed by every active result lane, regardless
        // of the addressed value's swizzle or the address write's predicate.
        self.readable_mask(i, ADDRESS, required, |_| required)
    }

    pub fn depth_written(&self) -> bool {
        self.defined[DEPTH] & 1 != 0
    }

    pub fn invalidate_output(&mut self, i: Instruction) {
        let register = OUTPUT + i.operands[0].index();
        self.defined[register] &= !i.operands[0].mask();
        for lane in 0..4 {
            if i.operands[0].mask() & (1 << lane) != 0 {
                self.guards[register][lane] = 0;
            }
        }
    }

    pub fn output_masks(&self) -> [u8; 12] {
        self.defined[OUTPUT..OUTPUT + 12].try_into().unwrap()
    }

    fn readable_mask(
        &self,
        i: Instruction,
        register: usize,
        required: u8,
        lane_mask: impl Fn(usize) -> u8,
    ) -> bool {
        let defined = self.defined[register];
        if defined & required == required {
            return true;
        }
        let Some(predicate) = i.predicate else {
            return false;
        };
        let negate = u32::from((predicate.token >> 24) & 15 == 13);
        (0..4).all(|lane| {
            if i.predicate_mask() & (1 << lane) == 0 {
                return true;
            }
            let required = lane_mask(lane);
            let selector = (predicate.swizzle() >> (2 * lane)) & 3;
            let condition = 1 << (2 * selector + negate);
            (0..4).all(|source| {
                required & (1 << source) == 0
                    || defined & (1 << source) != 0
                    || self.guards[register][source] & condition != 0
            })
        })
    }

    pub fn record(&mut self, i: Instruction) {
        if let Some(effects) = Effects::instruction(i) {
            self.invalidate(&effects);
        }
        if !i.writes() {
            return;
        }
        let dest = i.operands[0];
        let register = if i.op == Opcode::MovA {
            ADDRESS
        } else if dest.kind() == 0 {
            dest.index()
        } else if dest.kind() == 9 {
            DEPTH
        } else if dest.kind() == 6 {
            OUTPUT + dest.index()
        } else {
            return;
        };
        let mask = if register == DEPTH { 1 } else { dest.mask() };
        let Some(predicate) = i.predicate else {
            self.defined[register] |= mask;
            return;
        };
        let negate = u32::from((predicate.token >> 24) & 15 == 13);
        for lane in 0..4 {
            if mask & (1 << lane) == 0 {
                continue;
            }
            let shift = 2 * ((predicate.swizzle() >> (2 * lane)) & 3);
            let guards = &mut self.guards[register][lane];
            *guards |= 1 << (shift + negate);
            if (*guards >> shift) & 3 == 3 || *guards & self.assumptions != 0 {
                self.defined[register] |= 1 << lane;
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Effects {
    predicates: u8,
    temporaries: [u8; 32],
}

impl Effects {
    fn instruction(i: Instruction) -> Option<Self> {
        let mut result = Self::default();
        match i.op {
            Opcode::SetP => {
                for lane in 0..4 {
                    if i.operands[0].mask() & (1 << lane) != 0 {
                        result.predicates |= 3 << (2 * lane);
                    }
                }
            }
            Opcode::Sgn if i.count == 4 => {
                for scratch in &i.operands[2..4] {
                    *result.temporaries.get_mut(scratch.index())? = 15;
                }
            }
            Opcode::SinCos if i.count == 4 => {
                *result.temporaries.get_mut(i.operands[0].index())? = !i.operands[0].mask() & 7;
            }
            _ => return None,
        }
        Some(result)
    }

    fn include(&mut self, other: &Self) {
        self.predicates |= other.predicates;
        for (mask, other) in self.temporaries.iter_mut().zip(other.temporaries) {
            *mask |= other;
        }
    }
}
