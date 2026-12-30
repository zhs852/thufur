use std::mem::offset_of;
use thufur_translator::{
    Access, Error, Frontend, Mapping, Memory, Ram, Translator,
    codegen::STOPS,
    ir::{Array, Block, Exit, Type},
};

#[derive(Default)]
#[repr(C)]
struct State {
    pc: u64,
    index: u64,
    cells: [u64; 4],
    out: u64,
}

const CELLS: Array = Array::new(offset_of!(State, cells) as u32, 8, 4);
const CODE: u64 = 0x1000;

struct Cells(Array);

impl Frontend for Cells {
    type State = State;
    const PC: u32 = offset_of!(State, pc) as u32;
    const PINNED: &'static [u32] = &[];

    fn mode(_: &State) -> u64 {
        0
    }

    fn tlb(_: &State) -> usize {
        0
    }

    fn translate(&self, pc: u64, _: u64, _: &[u8], _: u32, block: &mut Block) -> Result<(), Error> {
        let field = |offset: usize| offset as u32;
        block.begin(pc);
        let set = block.constant(Type::I64, 1);
        block.set(field(offset_of!(State, cells)), set);
        let index = block.get(Type::I64, field(offset_of!(State, index)));
        let set_at = block.constant(Type::I64, 2);
        block.set_at(self.0, index, set_at);
        let read = block.get(Type::I64, field(offset_of!(State, cells)));
        block.set(field(offset_of!(State, out)), read);
        block.covers(pc + 1);
        block.exit(Exit::Stop(STOPS, pc + 1));
        Ok(())
    }

    fn walk(_: &State, _: &Memory, address: u64, _: Access) -> Result<Mapping, u64> {
        Ok(Mapping {
            physical: address,
            global: false,
            size: 12,
        })
    }

    fn deliver(&self, _: &mut State, _: &Memory, _: u64, _: u64) -> Result<(), Error> {
        Err(Error("no faults".into()))
    }

    fn system(&self, _: &mut State, _: &Memory, _: u64) -> Result<bool, Error> {
        Err(Error("no system operations".into()))
    }

    fn interrupt(&self, _: &mut State, _: &Memory, _: u64) -> Result<bool, Error> {
        Ok(false)
    }
}

#[test]
fn set_at_between_a_set_and_a_get_is_not_forwarded() {
    for (index, read) in [(0, 2), (4, 2), (1, 1)] {
        let mut ram = Ram::new(1 << 16).unwrap();
        let translator = Translator::new(Cells(CELLS), 1 << 20).unwrap();
        // SAFETY: `ram` is declared first, so it outlives the translator.
        unsafe { translator.map_ram(&mut ram) }.unwrap();
        let mut vcpu = translator.vcpu();
        (vcpu.state.pc, vcpu.state.index) = (CODE, index);
        assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), STOPS);
        assert_eq!(vcpu.state.out, read, "index {index}");
    }
}
