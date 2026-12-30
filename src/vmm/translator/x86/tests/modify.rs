mod common;

use iced_x86::code_asm::*;
use thufur_translator::{Ram, Translator};
use thufur_x86::{HALT, X86};

const CODE: u64 = 0x1000;

fn run(code: &[u8]) -> (thufur_x86::State, thufur_translator::Stats) {
    let mut ram = Ram::new(1 << 20).unwrap();
    ram.as_mut_slice()[CODE as usize..][..code.len()].copy_from_slice(code);
    let (state, stats, _) =
        common::run(&mut ram, X86::default(), 1 << 20, |state| state.rip = CODE);
    (state, stats)
}

fn store_ahead(target: u64) -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    a.xor(ebx, ebx)?;
    a.mov(dword_ptr(target + 1), 5)?;
    a.assemble(CODE)
}

#[test]
fn store_ahead_in_its_block_takes_effect() {
    let len = store_ahead(0x1000_0000).unwrap().len() as u64;
    let mut code = store_ahead(CODE + len).unwrap();
    let mut a = CodeAssembler::new(64).unwrap();
    a.mov(eax, 1).unwrap();
    a.add(rbx, rax).unwrap();
    a.hlt().unwrap();
    code.extend(a.assemble(CODE + len).unwrap());
    let (state, _) = run(&code);
    assert_eq!((state.regs[0], state.regs[3]), (5, 5));
}

#[test]
fn data_beside_code_keeps_its_translations() {
    let data = CODE + 0x800;
    let mut a = CodeAssembler::new(64).unwrap();
    let mut top = a.create_label();
    a.mov(ecx, 1000).unwrap();
    a.set_label(&mut top).unwrap();
    a.add(dword_ptr(data), 3).unwrap();
    a.dec(ecx).unwrap();
    a.jnz(top).unwrap();
    a.mov(ebx, dword_ptr(data)).unwrap();
    a.hlt().unwrap();
    let (state, stats) = run(&a.assemble(CODE).unwrap());
    assert_eq!(state.regs[3], 3000);
    assert_eq!(stats.invalidations, 0);
}

#[test]
fn split_locks_from_two_vcpus_stay_atomic() {
    const COUNT: u64 = 20_000;
    // A doubleword across a 16-byte boundary, which each vCPU adds to alone.
    let counter = 0x2_000e;
    let mut a = CodeAssembler::new(64).unwrap();
    let mut top = a.create_label();
    a.mov(rcx, COUNT).unwrap();
    a.set_label(&mut top).unwrap();
    a.mov(eax, 1).unwrap();
    a.lock().xadd(dword_ptr(counter), eax).unwrap();
    a.dec(rcx).unwrap();
    a.jnz(top).unwrap();
    a.hlt().unwrap();
    let code = a.assemble(CODE).unwrap();
    let mut ram = Ram::new(1 << 20).unwrap();
    ram.as_mut_slice()[CODE as usize..][..code.len()].copy_from_slice(&code);
    let translator = Translator::new(X86::default(), 1 << 20).unwrap();
    // SAFETY: `ram` is declared first, so it outlives the translator.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    let run = || {
        let mut vcpu = translator.vcpu();
        vcpu.state = thufur_x86::State::long();
        vcpu.state.rip = CODE;
        assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    };
    std::thread::scope(|scope| {
        scope.spawn(run);
        run();
    });
    let memory = ram.as_slice();
    let sum = u32::from_le_bytes(memory[counter as usize..][..4].try_into().unwrap());
    assert_eq!(u64::from(sum), 2 * COUNT);
}
