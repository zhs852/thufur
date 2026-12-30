use thufur_translator::{Ram, Stats, Translator};
use thufur_x86::{HALT, State, X86};

#[track_caller]
pub fn run(
    ram: &mut Ram,
    frontend: X86,
    cache: usize,
    setup: impl FnOnce(&mut State),
) -> (State, Stats, u64) {
    let translator = Translator::new(frontend, cache).unwrap();
    // SAFETY: Both the vCPU and translator are dropped before the RAM borrow ends.
    unsafe { translator.map_ram(ram) }.unwrap();
    let mut vcpu = translator.vcpu();
    vcpu.state = State::long();
    setup(&mut vcpu.state);
    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    let lookups = vcpu.lookups();
    (vcpu.state, translator.stats(), lookups)
}
