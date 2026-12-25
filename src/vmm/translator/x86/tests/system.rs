//! Long-mode execution under four-level paging with an IDT. The handlers
//! run in guest code so a fault's saved state and its retry are observable.
mod common;

use iced_x86::{BlockEncoderOptions, code_asm::*};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use thufur_translator::{Devices, EXIT_REQUESTED, MEMORY, Ram, Signals, Translator};
use thufur_x86::{
    Extended, HALT, INTR, PORTS, State, X86, apic,
    msr::{EFER, KERNEL_GS_BASE, LSTAR, SFMASK, STAR},
    segment::{CS, GS, SS, Segment},
    system::{CR0_NE, CR0_PG, CR0_WP, GENERAL_PROTECTION, PAGE_FAULT},
    x87::MATH_FAULT,
};

const CODE: u64 = 0x1000;
const HANDLER: u64 = 0x2000;
const KERNEL_DATA: u64 = 0x3000;
const TSS: u64 = 0x4000;
const GDT: u64 = 0x4800;
const IDT: u64 = 0x5000;
/// User pages: code, code both levels run, data and the stack.
const USER: u64 = 0x6000;
const SHARED: u64 = 0x7000;
const USER_DATA: u64 = 0x8000;
const USER_STACK: u64 = 0xa000;
const NO_EXECUTE: u64 = 0xb000;
/// SYSCALL's entry, on a supervisor page.
const ENTRY: u64 = HANDLER + 0x800;
const TABLES: u64 = 0x10000;
const PT: u64 = TABLES + 0x3000;
const STACK: u64 = 0x38000;
/// The page the code faults on, mapped to the first frame and then the
/// second.
const PAGE: u64 = 0x40000;
const FRAMES: [u64; 2] = [0x80000, 0x81000];
const TIMER: u8 = 0x20;

fn put(memory: &mut [u8], address: u64, value: u64) {
    memory[address as usize..][..8].copy_from_slice(&value.to_le_bytes());
}

fn get(memory: &[u8], address: u64) -> u64 {
    u64::from_le_bytes(memory[address as usize..][..8].try_into().unwrap())
}

/// Where the handler of each vector a test gives starts.
fn handler(index: usize) -> u64 {
    HANDLER + 0x100 * index as u64
}

/// RAM with `code` in place, the pages below [`PAGE`] identity-mapped for
/// the supervisor and `handlers` behind interrupt gates at their vectors,
/// each assembled at [`handler`] of its index.
fn ram(code: &[u8], handlers: &[(u64, &[u8])]) -> Ram {
    let mut ram = Ram::new(1 << 20).unwrap();
    let memory = ram.as_mut_slice();
    memory[CODE as usize..][..code.len()].copy_from_slice(code);
    for level in 0..3 {
        let table = TABLES + 0x1000 * level;
        put(memory, table, (table + 0x1000) | 7);
    }
    for page in 0..PAGE >> 12 {
        put(memory, PT + 8 * page, page << 12 | 3);
    }
    for (index, &descriptor) in DESCRIPTORS.iter().enumerate() {
        put(memory, GDT + 8 * index as u64, descriptor);
    }
    for (index, &(vector, code)) in handlers.iter().enumerate() {
        let at = handler(index);
        memory[at as usize..][..code.len()].copy_from_slice(code);
        let gate = (at & 0xffff) | 8 << 16 | 0x8e << 40 | (at >> 16 & 0xffff) << 48;
        put(memory, IDT + 16 * vector, gate);
    }
    ram
}

fn translator(frontend: X86) -> Translator<X86> {
    Translator::new(frontend, 1 << 20).unwrap()
}

/// A segment descriptor of `base` with access byte `access` and the flags
/// above the limit, which spans 4 GiB.
const fn descriptor(base: u64, access: u64, flags: u64) -> u64 {
    0xf_0000_0000_ffff | (base & 0xff_ffff) << 16 | access << 40 | flags << 52 | (base >> 24) << 56
}

/// The GDT: the kernel's code and data, the user's, user data based at
/// [`USER_DATA`] for FS, the user's data and code where SYSRETQ expects
/// them, and the user's 32-bit code at [`COMPATIBLE`].
const DESCRIPTORS: [u64; 9] = [
    0,
    descriptor(0, 0x9a, 0xa),
    descriptor(0, 0x92, 0xc),
    descriptor(0, 0xfa, 0xa),
    descriptor(0, 0xf2, 0xc),
    descriptor(USER_DATA, 0xf2, 0xc),
    descriptor(0, 0xf2, 0xc),
    descriptor(0, 0xfa, 0xa),
    descriptor(0, 0xfa, 0xc),
];
const COMPATIBLE: usize = 8;

/// Long mode with paging and the IDT, at CPL 0 on the stack.
fn boot(state: &mut thufur_x86::State) {
    (state.cr0, state.cr3) = (CR0_PG | CR0_WP | CR0_NE | 1, TABLES);
    (state.gdt_base, state.gdt_limit) = (GDT, 8 * DESCRIPTORS.len() as u64 - 1);
    (state.idt_base, state.idt_limit) = (IDT, 0xfff);
    state.segments[CS] = Segment::new(8, DESCRIPTORS[1]);
    state.segments[SS] = Segment::new(0x10, DESCRIPTORS[2]);
    (state.regs[4], state.rip) = (STACK, CODE);
}

fn faulting() -> Result<(Vec<u8>, Vec<u8>), IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let (mut below, mut done) = (a.create_label(), a.create_label());
    a.mov(rax, 5u64)?;
    a.mov(rbx, 7u64)?;
    a.mov(rdx, 0x1234u64)?;
    a.cmp(rax, rbx)?;
    a.mov(qword_ptr(PAGE), rdx)?;
    a.jb(below)?;
    a.mov(r8, 1u64)?;
    a.jmp(done)?;
    a.set_label(&mut below)?;
    a.mov(r8, 2u64)?;
    a.set_label(&mut done)?;
    a.mov(r10, qword_ptr(PAGE))?;
    a.mov(qword_ptr(PT + 8 * (PAGE >> 12)), (FRAMES[1] | 3) as i32)?;
    a.invlpg(ptr(PAGE))?;
    a.mov(r11, qword_ptr(PAGE))?;
    // A locked XADD faults with the DEC's flags stored before it, though the
    // CMP after it replaces them, and changes memory once.
    a.cmp(rbx, rax)?;
    a.mov(r15d, 1)?;
    a.dec(r15d)?;
    a.mov(ecx, 3)?;
    a.lock().xadd(qword_ptr(PAGE + 0x1000), rcx)?;
    a.cmp(rax, rbx)?;
    a.hlt()?;
    let code = a.assemble(CODE)?;

    let mut a = CodeAssembler::new(64)?;
    a.mov(r14, qword_ptr(rsp + 24))?;
    a.inc(r9)?;
    a.mov(r12, cr2)?;
    a.mov(r13, r12)?;
    a.shr(r13, 12)?;
    a.and(r13d, 0x1ff)?;
    a.mov(qword_ptr(r13 * 8 + PT as i32), (FRAMES[0] | 3) as i32)?;
    a.invlpg(ptr(r12))?;
    a.add(rsp, 8)?;
    a.iretq()?;
    Ok((code, a.assemble(HANDLER)?))
}

#[test]
fn page_fault_returns_to_its_instruction() {
    let (code, handler) = faulting().unwrap();
    let mut ram = ram(&code, &[(PAGE_FAULT, &handler)]);
    put(ram.as_mut_slice(), FRAMES[1], 0x5678);
    let (state, _, _) = common::run(&mut ram, X86::default(), 1 << 20, boot);

    assert_eq!(
        (state.regs[0], state.regs[3]),
        (5, 7),
        "registers before the fault"
    );
    assert_eq!(state.regs[8], 2, "the CMP's carry after IRETQ");
    assert_eq!(state.regs[9], 2, "two faults");
    assert_eq!(state.regs[10], 0x1234, "the store after the fault");
    assert_eq!(state.regs[11], 0x5678, "the remapped frame");
    assert_eq!(state.regs[14] & 0x8c1, 0x40, "the DEC's flags at the fault");
    assert_eq!(state.regs[1], 0x1234, "the locked XADD's old value");
    assert_eq!((state.cr2, state.regs[4]), (PAGE + 0x1000, STACK));
    assert_eq!(state.rip, CODE + code.len() as u64);
    let memory = ram.as_slice();
    assert_eq!(get(memory, FRAMES[0]), 0x1237);
    // Reads set the accessed bit, and the fault's pushes the stack's dirty
    // bit.
    let entry = |page: u64| get(memory, PT + 8 * (page >> 12));
    assert_eq!(entry(PAGE), FRAMES[1] | 0x23);
    assert_eq!(entry(CODE), CODE | 0x23);
    assert_eq!(entry(STACK - 8), (STACK - 0x1000) | 0x63);
}

/// Where the walker's end is flagged, and the other vCPU's code.
const WALKED: u64 = KERNEL_DATA;
const TOGGLER: u64 = CODE + 0x400;

#[test]
fn walks_never_mark_an_entry_another_vcpu_changed() {
    // One vCPU stores to PAGE afresh each round, so every store walks the
    // tables and marks the entry; a fault while it is unmapped retries. A
    // walk that marks with a plain store marks thousands of these rounds.
    let mut a = CodeAssembler::new(64).unwrap();
    let mut round = a.create_label();
    a.mov(ecx, 5_000).unwrap();
    a.set_label(&mut round).unwrap();
    a.invlpg(ptr(PAGE)).unwrap();
    a.mov(byte_ptr(PAGE), 1).unwrap();
    a.dec(ecx).unwrap();
    a.jnz(round).unwrap();
    a.mov(byte_ptr(WALKED), 1).unwrap();
    a.hlt().unwrap();
    let mut code = a.assemble(CODE).unwrap();
    // The other maps and unmaps the page with XCHG, as an OS trims a page,
    // and counts in R9 the times the unmapped entry it takes back is no
    // longer the zero it left: a walk set bits in it.
    let mut a = CodeAssembler::new(64).unwrap();
    let (mut toggle, mut clean) = (a.create_label(), a.create_label());
    a.xor(r9d, r9d).unwrap();
    a.set_label(&mut toggle).unwrap();
    a.mov(rax, FRAMES[0] | 3).unwrap();
    a.xchg(qword_ptr(PT + 8 * (PAGE >> 12)), rax).unwrap();
    a.test(rax, rax).unwrap();
    a.jz(clean).unwrap();
    a.inc(r9).unwrap();
    a.set_label(&mut clean).unwrap();
    a.xor(eax, eax).unwrap();
    a.xchg(qword_ptr(PT + 8 * (PAGE >> 12)), rax).unwrap();
    a.cmp(byte_ptr(WALKED), 0).unwrap();
    a.je(toggle).unwrap();
    a.hlt().unwrap();
    code.resize((TOGGLER - CODE) as usize, 0x90);
    code.extend(a.assemble(TOGGLER).unwrap());
    let mut a = CodeAssembler::new(64).unwrap();
    a.add(rsp, 8).unwrap();
    a.iretq().unwrap();
    let handler = a.assemble(handler(0)).unwrap();

    let mut ram = ram(&code, &[(PAGE_FAULT, &handler)]);
    let translator = translator(X86::default());
    // SAFETY: `ram` is declared first, so it outlives the translator.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    // Each vCPU lives on its own thread, as the VMM's do.
    let run = |rip: u64, stack: u64| {
        let mut vcpu = translator.vcpu();
        vcpu.state = thufur_x86::State::long();
        boot(&mut vcpu.state);
        (vcpu.state.rip, vcpu.state.regs[4]) = (rip, stack);
        assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
        vcpu.state.regs[9]
    };
    let marked = thread::scope(|scope| {
        let toggler = scope.spawn(|| run(TOGGLER, STACK - 0x1000));
        run(CODE, STACK);
        toggler.join().unwrap()
    });
    assert_eq!(marked, 0, "unmapped entries a walk marked");
}

/// Code that STI's shadow ends on a taken JNZ, and a handler that records
/// the address it returns to; with the JNZ's target.
fn interrupted() -> Result<(Vec<u8>, Vec<u8>, u64), IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let (mut over, mut spin) = (a.create_label(), a.create_label());
    a.hlt()?;
    a.mov(ebx, 2)?;
    a.test(ebx, ebx)?;
    a.sti()?;
    a.jnz(over)?;
    a.mov(r11d, 1)?;
    a.set_label(&mut over)?;
    a.hlt()?;
    a.set_label(&mut spin)?;
    a.cmp(r10, 3)?;
    a.jb(spin)?;
    a.hlt()?;
    let result = a.assemble_options(CODE, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS)?;
    let over = result.label_ip(&over)?;
    let code = result.inner.code_buffer;

    let mut a = CodeAssembler::new(64)?;
    a.mov(r8, qword_ptr(rsp))?;
    a.inc(r10)?;
    a.iretq()?;
    Ok((code, a.assemble(HANDLER)?, over))
}

/// An interrupt controller that queues timer interrupts on INTR.
struct Controller {
    queued: Mutex<u32>,
    signals: Arc<Signals>,
}

impl Controller {
    fn raise(&self) {
        let mut queued = self.queued.lock().unwrap();
        *queued += 1;
        self.signals.set(INTR, true);
    }

    fn acknowledge(&self) -> u8 {
        let mut queued = self.queued.lock().unwrap();
        *queued -= 1;
        if *queued == 0 {
            self.signals.set(INTR, false);
        }
        TIMER
    }
}

#[test]
fn interrupts_wait_for_if_and_the_sti_shadow() {
    let (code, handler, over) = interrupted().unwrap();
    let mut ram = ram(&code, &[(TIMER.into(), &handler)]);
    let mut translator = translator(X86::default());
    // SAFETY: `ram` is declared first, so it outlives the translator.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    let mut vcpu = translator.vcpu();
    vcpu.state = thufur_x86::State::long();
    boot(&mut vcpu.state);
    let controller = Arc::new(Controller {
        queued: Mutex::new(0),
        signals: vcpu.signals().clone(),
    });
    let acknowledged = controller.clone();
    translator.frontend.acknowledge = Some(Box::new(move || acknowledged.acknowledge()));

    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    controller.raise();
    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    let state = &vcpu.state;
    assert_eq!(state.regs[3], 2, "the instruction before STI");
    assert_eq!(
        (state.regs[8], state.regs[10], state.regs[11]),
        (over, 1, 0),
        "one interrupt after the shielded JNZ"
    );
    assert_eq!(state.regs[4], STACK);

    // Taken on waking, then from a chained loop on another thread's raise.
    controller.raise();
    let raiser = controller.clone();
    let thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        raiser.raise();
    });
    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    thread.join().unwrap();
    assert_eq!(vcpu.state.regs[10], 3);
    assert_eq!(vcpu.state.rip, CODE + code.len() as u64);

    vcpu.signals().stop();
    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), EXIT_REQUESTED);
    vcpu.signals().resume();
}

/// The kernel's code, which reads its data, runs the shared code and IRETQs
/// to the user's code; the user's, which reads both data pages and runs the
/// shared code; the shared code; and the page-fault handler, which makes the
/// kernel's data a user page, and the #GP handler.
fn privileged() -> Result<[Vec<u8>; 5], IcedError> {
    let mut a = CodeAssembler::new(64)?;
    a.mov(rax, qword_ptr(KERNEL_DATA))?;
    a.jmp(SHARED)?;
    let kernel = a.assemble(CODE)?;

    let mut a = CodeAssembler::new(64)?;
    a.mov(rbx, qword_ptr(USER_DATA))?;
    a.mov(rdx, qword_ptr(KERNEL_DATA))?;
    a.jmp(SHARED)?;
    let user = a.assemble(USER)?;

    let mut a = CodeAssembler::new(64)?;
    a.inc(r12)?;
    a.cli()?;
    a.hlt()?;
    a.iretq()?;
    let shared = a.assemble(SHARED)?;

    let mut a = CodeAssembler::new(64)?;
    a.mov(r13, qword_ptr(rsp))?;
    a.mov(r14, qword_ptr(rsp + 16))?;
    a.or(qword_ptr(PT + 8 * (KERNEL_DATA >> 12)), 4)?;
    a.invlpg(ptr(KERNEL_DATA))?;
    a.add(rsp, 8)?;
    a.iretq()?;
    let page_fault = a.assemble(handler(0))?;

    let mut a = CodeAssembler::new(64)?;
    a.mov(r15, qword_ptr(rsp))?;
    a.mov(rsi, qword_ptr(rsp + 8))?;
    a.mov(rdi, qword_ptr(rsp + 32))?;
    a.hlt()?;
    Ok([kernel, user, shared, page_fault, a.assemble(handler(1))?])
}

#[test]
fn user_mode_has_its_own_tlb_and_translations() {
    let [kernel, user, shared, page_fault, protection] = privileged().unwrap();
    let handlers = [
        (PAGE_FAULT, &page_fault[..]),
        (GENERAL_PROTECTION, &protection[..]),
    ];
    let mut ram = ram(&kernel, &handlers);
    let memory = ram.as_mut_slice();
    for (at, code) in [(USER, &user), (SHARED, &shared)] {
        memory[at as usize..][..code.len()].copy_from_slice(code);
    }
    for page in [USER, SHARED, USER_DATA, USER_STACK - 0x1000] {
        put(memory, PT + 8 * (page >> 12), page | 7);
    }
    put(memory, KERNEL_DATA, 0x1111);
    put(memory, USER_DATA, 0x2222);
    put(memory, TSS + 4, STACK);
    // The frame the shared code's IRETQ pops into CPL 3.
    let frame = STACK - 40;
    for (index, value) in [USER, 0x1b, 2, USER_STACK, 0x23].into_iter().enumerate() {
        put(memory, frame + 8 * index as u64, value);
    }
    let translator = translator(X86::default());
    // SAFETY: `ram` is declared first, so it outlives the translator.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    let mut vcpu = translator.vcpu();
    vcpu.state = thufur_x86::State::long();
    boot(&mut vcpu.state);
    (vcpu.state.regs[4], vcpu.state.tr.base) = (frame, TSS);

    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    assert_eq!((vcpu.state.regs[0], vcpu.state.regs[12]), (0x1111, 1));
    assert_eq!(translator.run(&mut vcpu, &mut ()).unwrap(), HALT);
    let state = &vcpu.state;
    assert_eq!(
        (state.regs[3], state.regs[2]),
        (0x2222, 0x1111),
        "user reads after the fault"
    );
    assert_eq!(
        (state.regs[13], state.regs[14]),
        (5, 0x1b),
        "a present-page user read's fault from CPL 3"
    );
    assert_eq!(state.regs[12], 2, "the shared INC at CPL 3");
    assert_eq!(
        (state.regs[15], state.regs[6], state.regs[7]),
        (0, SHARED + 3, USER_STACK),
        "#GP(0) at CLI with the user's stack"
    );
    let selectors = (state.segments[CS].selector, state.segments[SS].selector);
    assert_eq!((selectors, state.regs[4]), ((8, 0), STACK - 48));
}

#[test]
fn iretq_into_compatibility_mode_writes_esp_whole() {
    let mut a = CodeAssembler::new(64).unwrap();
    a.iretq().unwrap();
    let kernel = a.assemble(CODE).unwrap();
    let mut a = CodeAssembler::new(32).unwrap();
    a.hlt().unwrap();
    let user = a.assemble(USER).unwrap();
    let mut a = CodeAssembler::new(64).unwrap();
    a.mov(rdi, qword_ptr(rsp + 32)).unwrap();
    a.hlt().unwrap();
    let protection = a.assemble(handler(0)).unwrap();

    let mut ram = ram(&kernel, &[(GENERAL_PROTECTION, &protection[..])]);
    let memory = ram.as_mut_slice();
    memory[USER as usize..][..user.len()].copy_from_slice(&user);
    for page in [USER, USER_STACK - 0x1000] {
        put(memory, PT + 8 * (page >> 12), page | 7);
    }
    put(memory, TSS + 4, STACK);
    // The kernel's stack also lies 512 GiB up, so its RSP has upper bits.
    put(memory, TABLES + 8, (TABLES + 0x1000) | 3);
    let frame = STACK - 40;
    let user_cs = (8 * COMPATIBLE as u64) | 3;
    for (index, value) in [USER, user_cs, 2, USER_STACK, 0x23].into_iter().enumerate() {
        put(memory, frame + 8 * index as u64, value);
    }
    let (state, _, _) = common::run(&mut ram, X86::default(), 1 << 20, |state| {
        boot(state);
        (state.regs[4], state.tr.base) = ((1 << 39) + frame, TSS);
    });
    assert_eq!(state.regs[7], USER_STACK, "the RSP #GP pushes from CPL 3");
}

/// The kernel's code, which sets EFER, STAR, LSTAR, SFMASK and the kernel's
/// GS base and enters the user's with SYSRETQ; the user's, which calls a
/// function, makes a system call with CF set, pushes and pops, POPFQs and
/// jumps to a no-execute page; the function, which returns its return
/// address through a frame; SYSCALL's entry; the page-fault handler; and
/// the addresses after the CALL and the SYSCALL.
fn calls() -> Result<([Vec<u8>; 5], [u64; 2]), IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let msrs = [
        (STAR, 0x0028_0008 << 32),
        (LSTAR, ENTRY),
        (SFMASK, 0x201),
        (KERNEL_GS_BASE, KERNEL_DATA),
    ];
    a.mov(ecx, EFER as u32)?;
    a.rdmsr()?;
    a.or(eax, 0x801)?;
    a.wrmsr()?;
    for (msr, value) in msrs {
        a.mov(ecx, msr as u32)?;
        a.mov(eax, value as u32)?;
        a.mov(edx, (value >> 32) as u32)?;
        a.wrmsr()?;
    }
    a.mov(ecx, USER as u32)?;
    a.mov(r11d, 0x202)?;
    a.sysretq()?;
    let kernel = a.assemble(CODE)?;

    let mut a = CodeAssembler::new(64)?;
    let (mut called, mut returned) = (a.create_label(), a.create_label());
    a.mov(rsp, USER_STACK)?;
    a.call(SHARED)?;
    a.set_label(&mut called)?;
    a.mov(r8, rax)?;
    a.mov(eax, 1)?;
    a.cmp(eax, 2)?;
    a.syscall()?;
    a.set_label(&mut returned)?;
    a.mov(r9, rax)?;
    a.push(0x1234)?;
    a.pop(r10)?;
    a.push(0x3003)?;
    a.popfq()?;
    a.pushfq()?;
    a.pop(r12)?;
    a.jmp(NO_EXECUTE)?;
    let result = a.assemble_options(USER, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS)?;
    let after = [result.label_ip(&called)?, result.label_ip(&returned)?];
    let user = result.inner.code_buffer;

    let mut a = CodeAssembler::new(64)?;
    a.push(rbp)?;
    a.mov(rbp, rsp)?;
    a.mov(rax, qword_ptr(rbp + 8))?;
    a.leave()?;
    a.ret()?;
    let function = a.assemble(SHARED)?;

    let mut a = CodeAssembler::new(64)?;
    a.swapgs()?;
    a.mov(qword_ptr(0).gs(), rsp)?;
    a.mov(rsp, qword_ptr(8).gs())?;
    a.mov(r13, rcx)?;
    a.mov(r14, r11)?;
    a.pushfq()?;
    a.pop(r15)?;
    a.mov(eax, 0x99)?;
    a.mov(rsp, qword_ptr(0).gs())?;
    a.swapgs()?;
    a.sysretq()?;
    let entry = a.assemble(ENTRY)?;

    let mut a = CodeAssembler::new(64)?;
    a.mov(rdi, qword_ptr(rsp))?;
    a.mov(rsi, cr2)?;
    a.hlt()?;
    Ok((
        [kernel, user, function, entry, a.assemble(handler(0))?],
        after,
    ))
}

#[test]
fn system_calls_reach_their_entry_and_return() {
    let ([kernel, user, function, entry, page_fault], [called, returned]) = calls().unwrap();
    let mut ram = ram(&kernel, &[(PAGE_FAULT, &page_fault[..])]);
    let memory = ram.as_mut_slice();
    for (at, code) in [(USER, &user), (SHARED, &function), (ENTRY, &entry)] {
        memory[at as usize..][..code.len()].copy_from_slice(code);
    }
    for page in [USER, SHARED, USER_STACK - 0x1000] {
        put(memory, PT + 8 * (page >> 12), page | 7);
    }
    put(
        memory,
        PT + 8 * (NO_EXECUTE >> 12),
        NO_EXECUTE | 7 | 1 << 63,
    );
    put(memory, KERNEL_DATA + 8, STACK);
    put(memory, TSS + 4, STACK);
    let (state, _, _) = common::run(&mut ram, X86::default(), 1 << 20, |state| {
        boot(state);
        state.tr.base = TSS;
    });
    assert_eq!(
        (state.regs[8], state.regs[5]),
        (called, 0),
        "the function's return address, and RBP after LEAVE"
    );
    assert_eq!(
        (state.regs[13], state.regs[14] & 0x201),
        (returned, 0x201),
        "RCX and R11 at the entry"
    );
    assert_eq!(state.regs[15] & 0x201, 0, "SFMASK's flags at the entry");
    assert_eq!(
        get(ram.as_slice(), KERNEL_DATA),
        USER_STACK,
        "the saved RSP"
    );
    assert_eq!(
        (state.regs[9], state.regs[10]),
        (0x99, 0x1234),
        "the system call's result, and a pushed immediate"
    );
    assert_eq!(state.regs[12] & 0x3201, 0x201, "POPFQ at CPL 3");
    assert_eq!(
        (state.regs[7], state.regs[6]),
        (0x15, NO_EXECUTE),
        "a user fetch's fault on a no-execute page"
    );
    let bases = (state.segments[GS].base, state.kernel_gs_base);
    assert_eq!(bases, (0, KERNEL_DATA), "GS swapped back");
}

/// Code that unmasks division by zero, divides one by zero and waits,
/// storing the stack after, and a #MF handler that counts and clears it.
fn math() -> Result<(Vec<u8>, Vec<u8>), IcedError> {
    let mut a = CodeAssembler::new(64)?;
    a.fninit()?;
    a.mov(word_ptr(KERNEL_DATA), 0x37b)?;
    a.fldcw(word_ptr(KERNEL_DATA))?;
    a.fld1()?;
    a.fldz()?;
    a.fdivp(st1, st0)?;
    a.wait()?;
    a.fistp(qword_ptr(KERNEL_DATA + 8))?;
    a.fistp(qword_ptr(KERNEL_DATA + 16))?;
    a.hlt()?;
    let code = a.assemble(CODE)?;

    let mut a = CodeAssembler::new(64)?;
    a.inc(r8)?;
    a.fnclex()?;
    a.iretq()?;
    Ok((code, a.assemble(handler(0))?))
}

#[test]
fn unmasked_x87_exceptions_wait_for_the_next_instruction() {
    let (code, handler) = math().unwrap();
    let mut ram = ram(&code, &[(MATH_FAULT, &handler[..])]);
    let (state, _, _) = common::run(&mut ram, X86::default(), 1 << 20, boot);
    assert_eq!(state.regs[8], 1, "one #MF");
    let memory = ram.as_slice();
    assert_eq!(
        (get(memory, KERNEL_DATA + 8), get(memory, KERNEL_DATA + 16)),
        (0, 1),
        "the division kept both operands"
    );
}

const INVALID_OPCODE: u64 = 6;
const NOT_AVAILABLE: u64 = 7;
const CR0_TS: u64 = 1 << 3;
const CR4_SSE: u64 = 1 << 9;
const CR4_OSXSAVE: u64 = 1 << 18;
/// Where XSAVE stores, aligned as it asks.
const AREA: u64 = USER_DATA;

/// The vector `code` raises with the vector state `setup` leaves, if any,
/// and the vCPU and RAM after it.
fn raised(
    setup: impl FnOnce(&mut State),
    code: impl FnOnce(&mut CodeAssembler) -> Result<(), IcedError>,
) -> (Option<u64>, State, Ram) {
    let mut a = CodeAssembler::new(64).unwrap();
    code(&mut a).unwrap();
    a.hlt().unwrap();
    let code = a.assemble(CODE).unwrap();
    let handlers = [
        INVALID_OPCODE,
        NOT_AVAILABLE,
        GENERAL_PROTECTION,
        PAGE_FAULT,
    ]
    .map(|vector| {
        let mut a = CodeAssembler::new(64).unwrap();
        a.mov(r15, vector).unwrap();
        a.hlt().unwrap();
        (vector, a.assemble(HANDLER).unwrap())
    });
    let handlers = handlers
        .each_ref()
        .map(|(vector, code)| (*vector, &code[..]));
    let mut ram = ram(&code, &handlers);
    let (state, _, _) = common::run(&mut ram, X86::default(), 1 << 20, |state| {
        boot(state);
        state.cr4 |= CR4_SSE | CR4_OSXSAVE;
        state.extended.xcr0 = 7;
        setup(state);
    });
    let vector = (state.regs[15] != 0).then_some(state.regs[15]);
    (vector, state, ram)
}

#[test]
fn vector_state_follows_its_controls() {
    type Code = fn(&mut CodeAssembler) -> Result<(), IcedError>;
    type Setup = fn(&mut State);
    let on: Setup = |_| {};
    let no_osxsave: Setup = |state| state.cr4 &= !CR4_OSXSAVE;
    let no_avx: Setup = |state| state.extended.xcr0 = 3;
    let switched: Setup = |state| state.cr0 |= CR0_TS;
    let released: Setup = |state| state.extended = Extended::released();
    let add: Code = |a| a.vaddps(ymm1, ymm2, ymm3);
    let and: Code = |a| a.andn(eax, ecx, edx);
    let cipher: Code = |a| a.aesenc(xmm1, xmm2);
    let get: Code = |a| {
        a.xor(ecx, ecx)?;
        a.xgetbv()
    };
    let save: Code = |a| a.xsave(ptr(AREA));
    let (ud, nm, gp) = (
        Some(INVALID_OPCODE),
        Some(NOT_AVAILABLE),
        Some(GENERAL_PROTECTION),
    );
    let cases: [(&str, Setup, Code, Option<u64>); 25] = [
        ("AVX", on, add, None),
        ("AVX without CR4.OSXSAVE", no_osxsave, add, ud),
        ("AVX without XCR0's bit", no_avx, add, ud),
        ("AVX with CR0.TS", switched, add, nm),
        ("AVX on a released machine", released, add, ud),
        ("BMI1 without CR4.OSXSAVE", no_osxsave, and, None),
        ("BMI1 with CR0.TS", switched, and, None),
        ("BMI1 on a released machine", released, and, ud),
        ("AES-NI without CR4.OSXSAVE", no_osxsave, cipher, None),
        ("AES-NI with CR0.TS", switched, cipher, nm),
        ("AES-NI on a released machine", released, cipher, ud),
        (
            "MOVBE on a released machine",
            released,
            |a| a.movbe(eax, ptr(AREA)),
            ud,
        ),
        ("XGETBV", on, get, None),
        ("XGETBV without CR4.OSXSAVE", no_osxsave, get, ud),
        ("XGETBV on a released machine", released, get, ud),
        ("XSAVE with CR0.TS", switched, save, nm),
        ("XSAVE without CR4.OSXSAVE", no_osxsave, save, ud),
        (
            "XSAVE off its alignment",
            on,
            |a| a.xsave(ptr(AREA + 32)),
            gp,
        ),
        (
            "XSETBV of AVX alone",
            on,
            |a| {
                a.xor(ecx, ecx)?;
                a.xor(edx, edx)?;
                a.mov(eax, 5)?;
                a.xsetbv()
            },
            gp,
        ),
        (
            "XSETBV of another register",
            on,
            |a| {
                a.mov(ecx, 1)?;
                a.xor(edx, edx)?;
                a.mov(eax, 7)?;
                a.xsetbv()
            },
            gp,
        ),
        (
            "VMOVDQA off its alignment",
            on,
            |a| a.vmovdqa(ymm1, ymmword_ptr(AREA + 16)),
            gp,
        ),
        (
            "VPADDD off any alignment",
            on,
            |a| a.vpaddd(ymm1, ymm2, ymmword_ptr(AREA + 1)),
            None,
        ),
        (
            "a gather with one register twice",
            on,
            |a| a.vpgatherdd_3(ymm1, dword_ptr(rax + ymm2), ymm1),
            ud,
        ),
        // VPERMQ with VEX.W clear, and VADDPS behind an operand-size prefix.
        (
            "a reserved VEX.W",
            on,
            |a| a.db(&[0xc4, 0xe3, 0x7d, 0x00, 0xc1, 0]),
            ud,
        ),
        (
            "a prefix before VEX",
            on,
            |a| a.db(&[0x66, 0xc5, 0xec, 0x58, 0xcb]),
            ud,
        ),
    ];
    for (what, setup, code, vector) in cases {
        assert_eq!(raised(setup, code).0, vector, "{what}");
    }
    let (_, state, _) = raised(released, |a| {
        a.mov(ecx, 0x10)?;
        a.lzcnt(eax, ecx)
    });
    assert_eq!(state.regs[0], 4, "LZCNT as the BSR a released machine has");
}

#[test]
fn xsave_keeps_and_xrstor_initializes_the_upper_halves() {
    let (vector, state, ram) = raised(
        |_| {},
        |a| {
            a.vpcmpeqd(ymm1, ymm1, ymm1)?;
            a.vpcmpeqd(ymm9, ymm9, ymm9)?;
            a.mov(eax, -1)?;
            a.mov(edx, -1)?;
            a.xsave64(ptr(AREA))?;
            a.vzeroall()?;
            a.xrstor64(ptr(AREA))?;
            a.vextracti128(xmm2, ymm9, 1)?;
            a.vmovq(r8, xmm2)?;
            // Without the upper halves' bit in the header.
            a.mov(rbx, qword_ptr(AREA + 512))?;
            a.mov(qword_ptr(AREA + 512), 3)?;
            a.xrstor64(ptr(AREA))
        },
    );
    assert_eq!(vector, None);
    assert_eq!(state.regs[3], 7, "the components in use");
    assert_eq!(state.regs[8], u64::MAX, "a restored upper half");
    assert_eq!(state.fpu.xmm[1].0, [u64::MAX; 2]);
    assert_eq!(state.extended.upper[1].0, [0; 2], "an initialized one");
    let stored = [16, 24].map(|at| get(ram.as_slice(), AREA + 576 + at));
    assert_eq!(stored, [u64::MAX; 2], "YMM1's half in the area");
}

#[test]
fn masked_elements_fault_alone() {
    /// The last 16 bytes before the page nothing maps.
    const LAST: u64 = PAGE - 16;
    let masked = |mask: [u64; 2], store: bool| {
        raised(
            |state| {
                state.fpu.xmm[1].0 = [u64::MAX; 2];
                state.fpu.xmm[2].0 = [1 << 63 | 1 << 31, 1 << 63 | 1 << 31];
                state.extended.upper[2].0 = mask;
            },
            |a| {
                a.mov(dword_ptr(LAST + 4), 0x55)?;
                if store {
                    a.vpmaskmovd(ymmword_ptr(LAST), ymm2, ymm1)
                } else {
                    a.vpmaskmovd(ymm1, ymm2, ymmword_ptr(LAST))
                }
            },
        )
    };
    let (vector, state, _) = masked([0; 2], false);
    assert_eq!((vector, state.fpu.xmm[1].0), (None, [0x55 << 32, 0]));
    let (vector, state, _) = masked([1 << 63, 0], false);
    assert_eq!((vector, state.cr2), (Some(PAGE_FAULT), PAGE + 4));
    assert_eq!(state.fpu.xmm[1].0, [u64::MAX; 2], "a load that faulted");
    let (vector, _, ram) = masked([0; 2], true);
    assert_eq!((vector, get(ram.as_slice(), LAST)), (None, u64::MAX));
    let (vector, state, ram) = masked([0, 1 << 31], true);
    assert_eq!((vector, state.cr2), (Some(PAGE_FAULT), PAGE + 8));
    assert_eq!(
        get(ram.as_slice(), LAST),
        0x55 << 32,
        "a store that faulted"
    );

    // A gather keeps the elements before the one that faults.
    let (vector, state, _) = raised(
        |state| {
            state.fpu.xmm[2].0 = [1 << 32, 4 | 2 << 32];
            state.fpu.xmm[3].0 = [u64::MAX; 2];
        },
        |a| {
            a.mov(dword_ptr(LAST + 4), 0x55)?;
            a.mov(eax, LAST as u32)?;
            a.vpgatherdd_3(xmm1, dword_ptr(rax + xmm2 * 4), xmm3)
        },
    );
    assert_eq!((vector, state.cr2), (Some(PAGE_FAULT), PAGE));
    assert_eq!(state.fpu.xmm[1].0[0], 0x55 << 32);
    assert_eq!(state.fpu.xmm[3].0, [0, u64::MAX], "the mask that is left");
}

/// Where the test moves the APIC to, beyond RAM, and a device after it.
const APIC: u64 = 0x10_0000;
const DEVICE: u64 = APIC + 0x1000;
const IPI: u64 = 0x31;
const COUNTDOWN: u64 = 0x32;

/// Devices that record every access and answer reads with a pattern.
#[derive(Default)]
struct Recorder {
    accesses: Vec<(u32, u64, Vec<u8>)>,
}

impl Devices for Recorder {
    fn read(&mut self, space: u32, address: u64, data: &mut [u8]) {
        let pattern = match space {
            PORTS => [0x5a; 8],
            _ => 0x1122_3344_5566_7788u64.to_le_bytes(),
        };
        data.copy_from_slice(&pattern[..data.len()]);
        self.accesses.push((space, address, Vec::new()));
    }

    fn write(&mut self, space: u32, address: u64, data: &[u8]) {
        self.accesses.push((space, address, data.to_vec()));
    }
}

/// Code that moves the APIC, reaches the device and ports, sends itself an
/// IPI that CR8 holds until it drops, then counts the timer down and
/// waits; and the IPI's and the timer's handlers.
fn local() -> Result<[Vec<u8>; 3], IcedError> {
    let mut a = CodeAssembler::new(64)?;
    a.mov(ecx, 0x1b)?;
    a.mov(eax, (APIC | 0x900) as u32)?;
    a.xor(edx, edx)?;
    a.wrmsr()?;
    a.sti()?;
    a.mov(r8, qword_ptr(DEVICE + 8))?;
    a.mov(dword_ptr(DEVICE + 0x10), 0xabcd)?;
    a.cmpxchg16b(xmmword_ptr(DEVICE + 0x20))?;
    a.mov(rax, 0xffff_ffff_ffff_ff00u64)?;
    a.in_(al, 0x60)?;
    a.mov(r9, rax)?;
    a.mov(dx, 0x3f8)?;
    a.out(dx, eax)?;
    a.mov(rsi, KERNEL_DATA)?;
    a.mov(ecx, 3)?;
    a.mov(dx, 0x80)?;
    a.rep().outsb()?;
    a.mov(rdi, KERNEL_DATA + 8)?;
    a.mov(ecx, 2)?;
    a.mov(dx, 0x60)?;
    a.rep().insw()?;
    a.mov(dword_ptr(APIC + 0xf0), 0x1ff)?;
    a.mov(eax, 3)?;
    a.mov(cr8, rax)?;
    a.mov(dword_ptr(APIC + 0x300), (0x4_0000 | IPI) as i32)?;
    // A deliverable request would leave at the next block.
    let mut held = a.create_label();
    a.jmp(held)?;
    a.set_label(&mut held)?;
    a.mov(r12d, dword_ptr(APIC + 0x210))?;
    a.xor(eax, eax)?;
    a.mov(cr8, rax)?;
    a.mov(r13, r10)?;
    a.mov(dword_ptr(APIC + 0x320), COUNTDOWN as i32)?;
    a.mov(dword_ptr(APIC + 0x3e0), 0xb)?;
    a.mov(dword_ptr(APIC + 0x380), 24_000)?;
    a.hlt()?;
    a.mov(r15d, dword_ptr(APIC + 0x390))?;
    a.hlt()?;
    let code = a.assemble(CODE)?;

    let mut a = CodeAssembler::new(64)?;
    a.inc(r10)?;
    a.mov(r14d, dword_ptr(APIC + 0xa0))?;
    a.mov(dword_ptr(APIC + 0xb0), 0)?;
    a.iretq()?;
    let ipi = a.assemble(handler(0))?;

    let mut a = CodeAssembler::new(64)?;
    a.inc(r11)?;
    a.mov(dword_ptr(APIC + 0xb0), 0)?;
    a.iretq()?;
    Ok([code, ipi, a.assemble(handler(1))?])
}

#[test]
fn devices_and_the_local_apic() {
    let [code, ipi, countdown] = local().unwrap();
    let mut ram = ram(&code, &[(IPI, &ipi), (COUNTDOWN, &countdown)]);
    let memory = ram.as_mut_slice();
    put(memory, KERNEL_DATA, 0x03_0201);
    for page in [APIC, DEVICE] {
        put(memory, PT + 8 * (page >> 12), page | 3);
    }
    let translator = translator(X86 {
        cpus: vec![apic::Inbox::default()],
        ..X86::default()
    });
    // SAFETY: `ram` is declared first, so it outlives the translator.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    let mut vcpu = translator.vcpu();
    vcpu.state = thufur_x86::State::long();
    boot(&mut vcpu.state);
    let signals = Arc::clone(vcpu.signals());
    translator.frontend.attach(&mut vcpu.state, 0, &signals);
    let mut devices = Recorder::default();
    assert_eq!(translator.run(&mut vcpu, &mut devices).unwrap(), HALT);
    let state = &vcpu.state;
    assert_eq!(state.regs[8], 0x1122_3344_5566_7788, "the device's read");
    assert_eq!(state.regs[9], 0xffff_ffff_ffff_ff5a, "IN AL keeps the rest");
    assert_eq!(state.regs[12], 1 << (IPI - 32), "the IPI held below CR8");
    assert_eq!(
        (state.regs[13], state.regs[10], state.regs[14]),
        (1, 1, IPI & 0xf0),
        "the IPI as soon as CR8 drops, in service"
    );
    let ports = |address, data: &[u8]| (PORTS, address, data.to_vec());
    let read = |space, address| (space, address, Vec::new());
    assert_eq!(
        devices.accesses,
        [
            read(MEMORY, DEVICE + 8),
            (MEMORY, DEVICE + 0x10, vec![0xcd, 0xab, 0, 0]),
            read(MEMORY, DEVICE + 0x20),
            read(MEMORY, DEVICE + 0x28),
            read(PORTS, 0x60),
            ports(0x3f8, &state.regs[9].to_le_bytes()[..4]),
            ports(0x80, &[1]),
            ports(0x80, &[2]),
            ports(0x80, &[3]),
            read(PORTS, 0x60),
            read(PORTS, 0x60),
        ],
        "whole accesses in order, none to the APIC"
    );

    // The timer's alarm wakes the halted vCPU.
    let waited = Instant::now();
    while vcpu.signals().pending() & apic::TIMER == 0 {
        assert!(waited.elapsed() < Duration::from_secs(5), "no alarm");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(translator.run(&mut vcpu, &mut devices).unwrap(), HALT);
    assert_eq!(vcpu.state.regs[11], 1, "one timer interrupt");
    assert_eq!(vcpu.state.regs[15], 0, "the one-shot count ran out");
    assert_eq!(get(ram.as_slice(), KERNEL_DATA + 8), 0x5a5a_5a5a);

    let state = &mut vcpu.state;
    state.cr0 |= 1 << 30;
    (state.star, state.lstar, state.kernel_gs_base) = (1, 2, 3);
    (state.msrs.pat, state.msrs.mtrr_default) = (6, 0xc06);
    (state.fpu.mxcsr, state.fpu.xmm[15].0) = (0x9fc0, [4, 5]);
    let kept = |state: &State| {
        let msrs = (state.star, state.lstar, state.kernel_gs_base, state.msrs);
        format!("{:?}", (msrs, state.fpu, state.apic.base))
    };
    let before = kept(state);
    let init = apic::Message {
        destination: 0,
        logical: false,
        mode: apic::INIT,
        vector: 0,
        level: false,
    };
    apic::deliver(&translator.frontend.cpus, init);
    assert_eq!(translator.run(&mut vcpu, &mut devices).unwrap(), HALT);
    let state = &vcpu.state;
    assert_eq!((state.efer, state.cr0), (0, 1 << 30 | 1 << 4));
    assert_eq!(kept(state), before, "what INIT leaves");
}

/// Read-only memory beyond the device, which a write to it unmaps, as a
/// flash bank leaving read-array mode does.
const ROM: u64 = DEVICE + 0x1000;

struct Flash<'a> {
    translator: &'a Translator<X86>,
}

impl Devices for Flash<'_> {
    fn read(&mut self, _: u32, _: u64, data: &mut [u8]) {
        data.fill(0xee);
    }

    fn write(&mut self, _: u32, address: u64, _: &[u8]) {
        self.translator.unmap(address & !0xfff).unwrap();
    }
}

#[test]
fn a_write_that_unmaps_memory_sends_the_next_load_to_the_device() {
    let mut a = CodeAssembler::new(64).unwrap();
    a.mov(r8, qword_ptr(ROM)).unwrap();
    a.mov(byte_ptr(ROM), 0x50).unwrap();
    a.mov(r9, qword_ptr(ROM)).unwrap();
    a.hlt().unwrap();
    let code = a.assemble(CODE).unwrap();
    let mut ram = ram(&code, &[]);
    put(ram.as_mut_slice(), PT + 8 * (ROM >> 12), ROM | 3);
    let mut rom = Ram::new(0x1000).unwrap();
    rom.as_mut_slice().fill(0x11);
    let translator = translator(X86::default());
    let host = rom.as_mut_slice().as_mut_ptr();
    // SAFETY: Both backings outlive the translator and each ROM range fits a page.
    unsafe {
        translator.map_ram(&mut ram).unwrap();
        assert!(translator.map(ROM, host, 0, false).is_err());
        assert!(
            translator
                .map(u64::MAX - 0xfff, host, 0x1000, false)
                .is_err()
        );
        translator.map(ROM, host, 0x1000, false).unwrap();
        assert!(translator.map(ROM, host, 0x1000, false).is_err());
    }
    let mut vcpu = translator.vcpu();
    vcpu.state = thufur_x86::State::long();
    boot(&mut vcpu.state);
    let mut devices = Flash {
        translator: &translator,
    };
    assert_eq!(translator.run(&mut vcpu, &mut devices).unwrap(), HALT);
    assert_eq!(
        (vcpu.state.regs[8], vcpu.state.regs[9]),
        (0x1111_1111_1111_1111, 0xeeee_eeee_eeee_eeee),
        "memory, then the device in the same block"
    );
}

/// 64-bit code sets R8 to R15 and enters compatibility mode, whose loop
/// keeps many values at once in a chain of blocks with slow paths, a
/// helper and exits to the dispatcher; back in 64-bit mode R8 to R15 are
/// what they were and the loop's stores are its reference's.
#[test]
fn compatibility_mode_keeps_r8_to_r15() {
    const DATA: u64 = USER_STACK - 0x100;
    const OUT: u64 = USER_STACK - 0x200;
    let mut a = CodeAssembler::new(64).unwrap();
    let high = [r8, r9, r10, r11, r12, r13, r14, r15];
    for (index, &register) in high.iter().enumerate() {
        a.mov(register, 0x0101_0101_0101_0101u64 * (index as u64 + 1))
            .unwrap();
    }
    a.iretq().unwrap();
    let kernel = a.assemble(CODE).unwrap();
    let mut a = CodeAssembler::new(32).unwrap();
    let mut top = a.create_label();
    a.mov(ecx, 16).unwrap();
    a.xor(ebx, ebx).unwrap();
    a.xor(edx, edx).unwrap();
    a.mov(ebp, 0x1234_5678).unwrap();
    a.set_label(&mut top).unwrap();
    // Through SS: compatibility mode left DS null.
    a.mov(eax, dword_ptr(esp + ecx * 4 - 0x104)).unwrap();
    a.imul_3(eax, eax, 0x9e37).unwrap();
    a.add(ebx, eax).unwrap();
    a.adc(edx, 0).unwrap();
    a.shld(ebp, eax, 5).unwrap();
    a.bswap(eax).unwrap();
    a.xor(ebp, eax).unwrap();
    a.mov(dword_ptr(esp + ecx * 4 - 0x204), ebp).unwrap();
    a.push(ecx).unwrap();
    a.push(ebx).unwrap();
    a.push(edx).unwrap();
    a.mov(ebx, ebp).unwrap();
    a.mov(ecx, eax).unwrap();
    a.cmpxchg8b(qword_ptr(esp - 0x300)).unwrap();
    a.pop(edx).unwrap();
    a.pop(ebx).unwrap();
    a.pop(ecx).unwrap();
    // Narrow views of values while many are live.
    a.mov(eax, ebp).unwrap();
    a.add(al, bl).unwrap();
    a.rol(ax, 3).unwrap();
    a.xor(ah, dl).unwrap();
    a.mov(word_ptr(esp + ecx * 2 - 0x2c4), ax).unwrap();
    a.dec(ecx).unwrap();
    a.jnz(top).unwrap();
    a.fild(dword_ptr(esp - 0x200)).unwrap();
    a.fistp(dword_ptr(esp - 0x208)).unwrap();
    a.cpuid().unwrap();
    // CPL 3's HLT raises #GP, whose handler halts in 64-bit mode.
    a.hlt().unwrap();
    let user = a.assemble(USER).unwrap();
    let mut a = CodeAssembler::new(64).unwrap();
    a.hlt().unwrap();
    let protection = a.assemble(handler(0)).unwrap();

    let mut ram = ram(&kernel, &[(GENERAL_PROTECTION, &protection[..])]);
    let memory = ram.as_mut_slice();
    memory[USER as usize..][..user.len()].copy_from_slice(&user);
    for page in [USER, USER_STACK - 0x1000] {
        put(memory, PT + 8 * (page >> 12), page | 7);
    }
    let data: Vec<u32> = (0..16u32)
        .map(|n| n.wrapping_mul(0x9e37_79b9) ^ 0x5a5a)
        .collect();
    for (index, &value) in data.iter().enumerate() {
        put(memory, DATA + 4 * index as u64, u64::from(value));
    }
    put(memory, TSS + 4, STACK);
    let frame = STACK - 40;
    let user_cs = (8 * COMPATIBLE as u64) | 3;
    for (index, value) in [USER, user_cs, 2, USER_STACK, 0x23].into_iter().enumerate() {
        put(memory, frame + 8 * index as u64, value);
    }
    let (state, _, _) = common::run(&mut ram, X86::default(), 1 << 20, |state| {
        boot(state);
        (state.regs[4], state.tr.base) = (frame, TSS);
    });

    for index in 0..8 {
        assert_eq!(
            state.regs[8 + index],
            0x0101_0101_0101_0101 * (index as u64 + 1),
            "R{}",
            8 + index
        );
    }
    let (mut sum, mut carry, mut mixed) = (0u32, 0u32, 0x1234_5678u32);
    let (mut out, mut narrow) = ([0u32; 16], [0u16; 16]);
    for count in (1..=16).rev() {
        let value = data[count - 1].wrapping_mul(0x9e37);
        let (added, overflow) = sum.overflowing_add(value);
        (sum, carry) = (added, carry + u32::from(overflow));
        mixed = (mixed << 5 | value >> 27) ^ value.swap_bytes();
        out[count - 1] = mixed;
        let low = (mixed as u16 & 0xff00) | u16::from((mixed as u8).wrapping_add(sum as u8));
        narrow[count - 1] = low.rotate_left(3) ^ (u16::from(carry as u8) << 8);
    }
    let memory = ram.as_slice();
    let word = |at: u64| u32::from_le_bytes(memory[at as usize..][..4].try_into().unwrap());
    for (index, &value) in out.iter().enumerate() {
        assert_eq!(word(OUT + 4 * index as u64), value, "store {index}");
    }
    assert_eq!(word(OUT - 8), out[0], "through the x87");
    for (index, &value) in narrow.iter().enumerate() {
        let at = (OUT - 0xc2 + 2 * index as u64) as usize;
        let stored = u16::from_le_bytes(memory[at..at + 2].try_into().unwrap());
        assert_eq!(stored, value, "narrow store {index}");
    }
}
