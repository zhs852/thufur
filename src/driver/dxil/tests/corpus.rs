use std::{collections::BTreeSet, ops::Range};
use thufur_dxil::{
    container,
    module::{BasicBlock, Module},
    structure::{Statement, structure},
};

#[path = "corpus/shaders.rs"]
mod shaders;

#[derive(Default)]
struct Placement {
    blocks: Vec<u32>,
    loops: Vec<(u32, Range<usize>)>,
}

impl Placement {
    fn collect(&mut self, statements: &[Statement]) {
        for statement in statements {
            match statement {
                Statement::Code(block) => self.blocks.push(*block),
                Statement::If {
                    then, otherwise, ..
                } => {
                    self.collect(then);
                    self.collect(otherwise);
                }
                Statement::Switch { cases, default, .. } => {
                    for (_, arm) in cases {
                        self.collect(arm);
                    }
                    self.collect(default);
                }
                Statement::Loop { label, body, .. } => {
                    let start = self.blocks.len();
                    self.collect(body);
                    self.loops.push((*label, start..self.blocks.len()));
                }
                Statement::Region { body, .. } => self.collect(body),
                _ => {}
            }
        }
    }
}

fn each_body(check: impl Fn(&str, &[BasicBlock], Placement)) {
    for (name, bytes) in shaders::CORPUS {
        let program = container::program_of(bytes).unwrap();
        let module = Module::parse(program.bitcode).unwrap();
        let mut bodies = module.functions.iter().filter(|f| !f.prototype).peekable();
        assert!(bodies.peek().is_some(), "{name}");
        for function in bodies {
            let mut placement = Placement::default();
            placement.collect(&structure(&function.blocks).unwrap());
            check(name, &function.blocks, placement);
        }
    }
}

fn reachable(blocks: &[BasicBlock], from: u32) -> BTreeSet<u32> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![from];
    while let Some(block) = pending.pop() {
        if seen.insert(block) {
            let last = blocks[block as usize].instructions.last().unwrap();
            pending.extend(last.instruction.successors());
        }
    }
    seen
}

#[test]
fn every_reachable_block_is_placed_once() {
    each_body(|name, blocks, mut placed| {
        placed.blocks.sort_unstable();
        let expected: Vec<_> = reachable(blocks, 0).into_iter().collect();
        assert_eq!(placed.blocks, expected, "{name}");
    });
}

/// A barrier after a loop must run once every thread has left the loop.
#[test]
fn code_after_a_loop_follows_it() {
    each_body(|name, blocks, placed| {
        for (label, body) in placed.loops {
            for &block in &placed.blocks[body] {
                assert!(
                    reachable(blocks, block).contains(&label),
                    "{name}: block {block} in loop {label}"
                );
            }
        }
    });
}
