use crate::bytecode::Instruction;
use std::collections::BTreeMap;

pub(crate) struct Varyings {
    copies: BTreeMap<usize, u8>,
    pub defined: [u8; 12],
}

impl Default for Varyings {
    fn default() -> Self {
        Self {
            copies: BTreeMap::new(),
            defined: [15; 12],
        }
    }
}

impl Varyings {
    pub fn copy(&mut self, i: Instruction, mask: u8) -> u8 {
        let offset = i.offset;
        if mask == i.operands[0].mask() {
            return self.copies.get(&offset).copied().unwrap_or(mask);
        }
        *self
            .copies
            .entry(offset)
            .and_modify(|m| *m &= mask)
            .or_insert(mask)
    }

    pub fn apply(&self, code: &mut Vec<Instruction>) -> bool {
        if self.copies.is_empty() {
            return false;
        }
        code.retain_mut(|i| {
            let Some(&mask) = self.copies.get(&i.offset) else {
                return true;
            };
            i.operands[0].token = (i.operands[0].token & !0xf0000) | (u32::from(mask) << 16);
            mask != 0
        });
        true
    }
}
