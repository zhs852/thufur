mod common;

use iced_x86::code_asm::*;
use thufur_translator::Ram;
use thufur_x86::X86;

const CODE: u64 = 0x1000;
const DATA: u64 = 0x2_0000;
const OUT: u64 = 0x3_0000;
const COUNT: u64 = 1000;

fn program() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let (mut top, mut next, mut below, mut done) = (
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
    );
    a.mov(rax, 0x12345u64)?;
    a.mov(rcx, COUNT)?;
    a.mov(esi, DATA as u32)?;
    a.lea(rdi, ptr(rsi + (OUT - DATA) as i32))?;
    a.set_label(&mut top)?;
    a.mov(rdx, qword_ptr(rsi + rcx * 8 - 8))?;
    a.add(rax, rdx)?;
    a.imul_3(rax, rax, 0x9e37)?;
    a.xor(rax, rcx)?;
    a.mov(rbx, rax)?;
    a.shr(rbx, 7)?;
    a.and(ebx, 0xff)?;
    a.mov(qword_ptr(rdi + rbx * 8), rax)?;
    a.dec(rcx)?;
    a.jnz(top)?;
    a.cmp(rax, 5)?;
    a.jmp(next)?;
    a.set_label(&mut next)?;
    a.jb(below)?;
    a.mov(r8, 1u64)?;
    a.jmp(done)?;
    a.set_label(&mut below)?;
    a.mov(r8, 2u64)?;
    a.set_label(&mut done)?;
    a.hlt()?;
    a.assemble(CODE)
}

#[test]
fn compute_loop_matches_its_reference() {
    let code = program().unwrap();
    let data: Vec<u64> = (0..COUNT)
        .map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa5a5)
        .collect();
    let (mut sum, mut out) = (0x12345u64, [0u64; 256]);
    for count in (1..=COUNT).rev() {
        sum = sum
            .wrapping_add(data[count as usize - 1])
            .wrapping_mul(0x9e37)
            ^ count;
        out[((sum >> 7) & 0xff) as usize] = sum;
    }
    let mut ram = Ram::new(1 << 20).unwrap();
    let memory = ram.as_mut_slice();
    memory[CODE as usize..][..code.len()].copy_from_slice(&code);
    for (index, value) in data.iter().enumerate() {
        memory[DATA as usize + 8 * index..][..8].copy_from_slice(&value.to_le_bytes());
    }
    let (state, _, lookups) =
        common::run(&mut ram, X86::default(), 1 << 20, |state| state.rip = CODE);
    assert_eq!(state.regs[0], sum);
    assert_eq!(state.regs[1], 0);
    assert_eq!(state.regs[8], if sum < 5 { 2 } else { 1 });
    assert_eq!(state.rip, CODE + code.len() as u64);
    let memory = ram.as_slice();
    for (index, value) in out.iter().enumerate() {
        let at = OUT as usize + 8 * index;
        let stored = u64::from_le_bytes(memory[at..at + 8].try_into().unwrap());
        assert_eq!(stored, *value, "slot {index}");
    }
    assert!(lookups < 10, "{}", lookups);
}

#[test]
fn cross_page_loop_hits_the_jump_cache() {
    const FAR: u64 = 0x2000;
    let mut a = CodeAssembler::new(64).unwrap();
    a.mov(rcx, COUNT).unwrap();
    let mut near = a.assemble(CODE).unwrap();
    let top = CODE + near.len() as u64;
    let mut a = CodeAssembler::new(64).unwrap();
    a.jmp(FAR).unwrap();
    near.extend(a.assemble(top).unwrap());
    let mut a = CodeAssembler::new(64).unwrap();
    a.dec(rcx).unwrap();
    a.jnz(top).unwrap();
    a.hlt().unwrap();
    let far = a.assemble(FAR).unwrap();

    let mut ram = Ram::new(1 << 20).unwrap();
    let memory = ram.as_mut_slice();
    memory[CODE as usize..][..near.len()].copy_from_slice(&near);
    memory[FAR as usize..][..far.len()].copy_from_slice(&far);
    let (state, _, lookups) =
        common::run(&mut ram, X86::default(), 1 << 20, |state| state.rip = CODE);
    assert_eq!(state.regs[1], 0);
    assert!(lookups < 10, "{}", lookups);
}

#[test]
fn code_beyond_the_cache_takes_its_oldest_regions_back() {
    const BLOCKS: u64 = 4000;
    // Each lap outruns the cache, so three take back more than its 16 regions.
    const LAPS: u64 = 3;
    let mut a = CodeAssembler::new(64).unwrap();
    let mut labels: Vec<CodeLabel> = (0..=BLOCKS).map(|_| a.create_label()).collect();
    let mut hub = a.create_label();
    a.mov(rcx, LAPS).unwrap();
    a.jmp(labels[0]).unwrap();
    a.set_label(&mut hub).unwrap();
    a.inc(rsi).unwrap();
    a.jmp(rdx).unwrap();
    for index in 0..BLOCKS as usize {
        a.set_label(&mut labels[index]).unwrap();
        a.inc(rax).unwrap();
        a.add(rbx, rax).unwrap();
        a.lea(rdx, ptr(labels[index + 1])).unwrap();
        a.jmp(hub).unwrap();
    }
    a.set_label(&mut labels[BLOCKS as usize]).unwrap();
    a.dec(rcx).unwrap();
    a.jnz(labels[0]).unwrap();
    a.hlt().unwrap();
    let code = a.assemble(CODE).unwrap();

    let mut ram = Ram::new(1 << 20).unwrap();
    ram.as_mut_slice()[CODE as usize..][..code.len()].copy_from_slice(&code);
    let (state, stats, _) =
        common::run(&mut ram, X86::default(), 1 << 18, |state| state.rip = CODE);
    let runs = BLOCKS * LAPS;
    assert_eq!(state.regs[0], runs);
    assert_eq!(state.regs[3], runs * (runs + 1) / 2);
    assert_eq!(state.regs[6], runs, "the hub's runs");
    assert!(stats.evictions > 16, "{:?}", stats);
}
