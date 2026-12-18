//! The minimal board starts each image in real mode. Guest code sets up
//! the mode under test and records the results in memory.
#[path = "common/log.rs"]
mod log;
use iced_x86::code_asm::*;
use log::Log;
use std::path::PathBuf;
use thufur_vmm::{
    control::Board,
    exec::Stop,
    machine::flat::{CONSOLE, Config, LOAD, Machine, POWER},
    memory::{Bytes, GuestAddress},
};

const GDT: u64 = 0x9000;
const IDT: u64 = 0xa000;
const TSS: u64 = 0x1a000;
const OTHER_TSS: u64 = 0xc000;
const LDT: u64 = 0xd000;
const GDTR: u64 = 0xe000;
const IDTR: u64 = 0xe010;
const CODE: u64 = 0x10000;
const HANDLERS: u64 = 0x12000;
const USER: u64 = 0x14000;
const THIRD: u64 = 0x16000;
const STACK: u64 = 0x20000;
const USER_STACK: u64 = 0x21000;
const OTHER_STACK: u64 = 0x22000;
const TABLES: u64 = 0x24000;
const LOG: u64 = 0x30000;
const DATA: u64 = 0x38000;

const CODE32: u16 = 0x08;
const DATA32: u16 = 0x10;
const USER_CODE: u16 = 0x18 | 3;
const USER_DATA: u16 = 0x20 | 3;
const TASK: u16 = 0x28;
const CODE16: u16 = 0x30;
const OTHER_TASK: u16 = 0x38;
const LDT_SELECTOR: u16 = 0x40;
const CALL_GATE: u16 = 0x48 | 3;
const CONFORMING: u16 = 0x50;
const SMALL: u16 = 0x58;
const READ_ONLY: u16 = 0x60;
const ABSENT: u16 = 0x68;
const EXPAND_DOWN: u16 = 0x70;
const CODE64: u16 = 0x78;
const DATA64: u16 = 0x80;
const USER_COMPAT: u16 = 0x88 | 3;
const USER_DATA64: u16 = 0x90 | 3;
const BASED: u16 = 0x98;
/// The first LDT descriptor, at DPL 3.
const LDT_DATA: u16 = 0x0c | 3;

/// A segment descriptor.
const fn descriptor(base: u64, limit: u64, access: u64, flags: u64) -> u64 {
    (limit & 0xffff)
        | (base & 0xff_ffff) << 16
        | access << 40
        | (limit >> 16 & 0xf) << 48
        | flags << 52
        | (base >> 24 & 0xff) << 56
}

/// An interrupt, trap, task or call gate.
const fn gate(selector: u16, offset: u64, access: u64, count: u64) -> u64 {
    (offset & 0xffff)
        | (selector as u64) << 16
        | count << 32
        | access << 40
        | (offset >> 16 & 0xffff) << 48
}

const INTERRUPT_GATE: u64 = 0x8e;
const TRAP_GATE: u64 = 0x8f;
const USER_TRAP_GATE: u64 = 0xef;

type Asm = CodeAssembler;
type Done = Result<(), IcedError>;

/// JMP FAR or, where `call`, CALL FAR with a 32-bit offset, in 32-bit code.
fn far(a: &mut Asm, call: bool, selector: u16, offset: u64) -> Done {
    a.db(&[if call { 0x9a } else { 0xea }])?;
    a.db(&(offset as u32).to_le_bytes())?;
    a.db(&selector.to_le_bytes())
}

fn power_off(a: &mut Asm) -> Done {
    a.mov(dx, POWER as u32)?;
    a.out(dx, al)
}

/// Appends the vector, error code and saved EIP to the log, and returns
/// past `skip` bytes of the instruction; the frame holds a code if `code`.
fn logging_handler(vector: u32, code: bool, skip: i32) -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(32)?;
    let frame = if code { 12 } else { 8 };
    a.push(eax)?;
    a.push(ebx)?;
    a.mov(ebx, dword_ptr(LOG as u32))?;
    a.add(dword_ptr(LOG as u32), 16)?;
    a.mov(dword_ptr(ebx + LOG as u32 + 16), vector)?;
    if code {
        a.mov(eax, dword_ptr(esp + 8))?;
        a.mov(dword_ptr(ebx + LOG as u32 + 20), eax)?;
    }
    a.mov(eax, dword_ptr(esp + frame))?;
    a.mov(dword_ptr(ebx + LOG as u32 + 24), eax)?;
    if skip != 0 {
        a.add(dword_ptr(esp + frame), skip)?;
    }
    a.pop(ebx)?;
    a.pop(eax)?;
    if code {
        a.add(esp, 4)?;
    }
    a.iretd()?;
    a.assemble(0)
}

/// An image under construction.
struct Guest {
    image: Vec<u8>,
    next_handler: u64,
}

impl Guest {
    fn place(&mut self, at: u64, bytes: &[u8]) {
        let at = (at - LOAD) as usize;
        if self.image.len() < at + bytes.len() {
            self.image.resize(at + bytes.len(), 0);
        }
        self.image[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn quad(&mut self, at: u64, value: u64) {
        self.place(at, &value.to_le_bytes());
    }

    fn word(&mut self, at: u64, value: u32) {
        self.place(at, &value.to_le_bytes());
    }

    /// An image with `entry`, real-mode code at `LOAD`.
    fn real(entry: &[u8]) -> Self {
        let mut guest = Self {
            image: Vec::new(),
            next_handler: HANDLERS,
        };
        guest.place(LOAD, entry);
        guest
    }

    /// An image that enters 32-bit protected mode at `CODE` with the GDT,
    /// an IDT and a TSS, flat segments and the ring 0 stack.
    fn protected(code: &[u8]) -> Self {
        let mut a = CodeAssembler::new(16).unwrap();
        a.cli().unwrap();
        a.xor(ax, ax).unwrap();
        a.mov(ds, ax).unwrap();
        a.lgdt(word_ptr(GDTR as u32)).unwrap();
        a.lidt(word_ptr(IDTR as u32)).unwrap();
        a.mov(eax, cr0).unwrap();
        a.or(eax, 1).unwrap();
        a.mov(cr0, eax).unwrap();
        a.db(&[0x66, 0xea]).unwrap();
        a.db(&(CODE as u32 - 0x40).to_le_bytes()).unwrap();
        a.db(&CODE32.to_le_bytes()).unwrap();
        let mut guest = Self::real(&a.assemble(LOAD).unwrap());
        let mut a = CodeAssembler::new(32).unwrap();
        a.mov(ax, DATA32 as u32).unwrap();
        for register in [ds, es, ss, fs, gs] {
            a.mov(register, ax).unwrap();
        }
        a.mov(esp, STACK as u32).unwrap();
        a.mov(dword_ptr(LOG as u32), 0).unwrap();
        a.mov(ax, TASK as u32).unwrap();
        a.ltr(ax).unwrap();
        let mut start = a.assemble(CODE - 0x40).unwrap();
        assert!(start.len() <= 0x40);
        start.resize(0x40, 0x90);
        guest.place(CODE - 0x40, &start);
        guest.place(CODE, code);
        let table = [
            (0, 0),
            (CODE32, descriptor(0, 0xfffff, 0x9b, 0xc)),
            (DATA32, descriptor(0, 0xfffff, 0x93, 0xc)),
            (USER_CODE, descriptor(0, 0xfffff, 0xfb, 0xc)),
            (USER_DATA, descriptor(0, 0xfffff, 0xf3, 0xc)),
            (TASK, descriptor(TSS, 0x2100, 0x89, 0)),
            (CODE16, descriptor(0, 0xffff, 0x9b, 0)),
            (OTHER_TASK, descriptor(OTHER_TSS, 0x67, 0x89, 0)),
            (LDT_SELECTOR, descriptor(LDT, 0x1f, 0x82, 0)),
            (CONFORMING, descriptor(0, 0xfffff, 0x9f, 0xc)),
            (SMALL, descriptor(DATA, 0xff, 0x93, 0)),
            (READ_ONLY, descriptor(DATA, 0xfff, 0x91, 0)),
            (ABSENT, descriptor(DATA, 0xfff, 0x13, 0)),
            (EXPAND_DOWN, descriptor(DATA, 0xfff, 0x97, 0)),
            (CODE64, descriptor(0, 0xfffff, 0x9b, 0xa)),
            (DATA64, descriptor(0, 0xfffff, 0x93, 0xc)),
            (USER_COMPAT, descriptor(0, 0xfffff, 0xfb, 0xc)),
            (USER_DATA64, descriptor(0, 0xfffff, 0xf3, 0xc)),
            (BASED, descriptor(0x1000, 0xfffff, 0x9b, 0xc)),
        ];
        for (selector, value) in table {
            guest.quad(GDT + u64::from(selector & !7), value);
        }
        guest.quad(LDT + 8, descriptor(DATA, 0xfff, 0xf3, 0));
        guest.word(GDTR, 0x3ff);
        guest.place(GDTR + 2, &(GDT as u32).to_le_bytes());
        guest.word(IDTR, 0x7ff);
        guest.place(IDTR + 2, &(IDT as u32).to_le_bytes());
        guest.word(TSS + 4, STACK as u32);
        guest.word(TSS + 8, DATA32.into());
        guest.place(TSS + 0x66, &0x68u16.to_le_bytes());
        // Every port denied but the board's.
        guest.place(TSS + 0x68, &[0xff; 0x2000]);
        guest.place(TSS + 0x68 + 0x1d, &[0xfd, 0xff]);
        guest.place(TSS + 0x68 + 0x2000, &[0xff]);
        guest
    }

    /// Enters vector `vector` through a gate of `access` to code of its own.
    fn handler(&mut self, vector: u64, access: u64, code: &[u8]) {
        let at = self.next_handler;
        self.next_handler += code.len().next_multiple_of(16) as u64;
        self.place(at, code);
        self.quad(IDT + 8 * vector, gate(CODE32, at, access, 0));
    }

    /// Logs vector `vector` and goes on `skip` bytes past the instruction.
    fn log(&mut self, vector: u32, code: bool, skip: i32) {
        let handler = logging_handler(vector, code, skip).unwrap();
        self.handler(vector.into(), INTERRUPT_GATE, &handler);
    }

    fn run(self) -> (Machine, Vec<u8>, Stop) {
        let path = scratch(&self.image);
        let log = Log::default();
        let machine = Machine::new(Config {
            cpus: 1,
            memory: 16 << 20,
            image: path.clone(),
            log: Box::new(log.clone()),
            gdb: None,
        })
        .unwrap();
        let stop = machine.run().unwrap();
        std::fs::remove_file(path).unwrap();
        let output = log.bytes().clone();
        (machine, output, stop)
    }
}

fn scratch(bytes: &[u8]) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "thufur-modes-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, SeqCst)
    );
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn get(machine: &Machine, address: u64) -> u32 {
    machine.ram().read_obj(GuestAddress(address)).unwrap()
}

/// The logged (vector, error code, EIP) entries.
fn entries(machine: &Machine) -> Vec<(u32, u32, u32)> {
    let end = u64::from(get(machine, LOG));
    (0..end)
        .step_by(16)
        .map(|at| {
            let entry = LOG + 16 + at;
            (
                get(machine, entry),
                get(machine, entry + 4),
                get(machine, entry + 8),
            )
        })
        .collect()
}

#[test]
fn real_mode_has_its_vector_table_and_limits() {
    let mut a = CodeAssembler::new(16).unwrap();
    let (mut after, mut handler, mut bad, mut near, mut far_entry) = (
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
    );
    a.jmp(after).unwrap();
    // INT 0x21: BX counts, and FLAGS comes back with IRET.
    a.set_label(&mut handler).unwrap();
    a.inc(bx).unwrap();
    a.iret().unwrap();
    // #GP, #UD and #DE skip their instruction, and count.
    a.set_label(&mut bad).unwrap();
    a.inc(si).unwrap();
    a.mov(bp, sp).unwrap();
    a.add(word_ptr(bp), 3).unwrap();
    a.iret().unwrap();
    // A near subroutine with a frame, and a far one.
    a.set_label(&mut near).unwrap();
    a.enter(4u32, 0u32).unwrap();
    a.mov(word_ptr(bp - 2), 0x1234).unwrap();
    a.mov(ax, word_ptr(bp - 2)).unwrap();
    a.leave().unwrap();
    a.ret().unwrap();
    a.set_label(&mut far_entry).unwrap();
    a.mov(di, 0x77).unwrap();
    a.retf().unwrap();
    a.set_label(&mut after).unwrap();
    a.xor(ax, ax).unwrap();
    a.mov(ds, ax).unwrap();
    a.mov(ss, ax).unwrap();
    a.mov(sp, 0x7000).unwrap();
    a.xor(bx, bx).unwrap();
    a.xor(si, si).unwrap();
    let assembled = a
        .assemble_options(
            LOAD,
            iced_x86::BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
        )
        .unwrap();
    let ip = |label: &CodeLabel| assembled.label_ip(label).unwrap();
    let (handler, bad, near, far_entry) = (ip(&handler), ip(&bad), ip(&near), ip(&far_entry));
    let mut code = assembled.inner.code_buffer;

    let mut a = CodeAssembler::new(16).unwrap();
    for (vector, target) in [(0x21u32, handler), (13, bad), (6, bad), (0, bad)] {
        a.mov(word_ptr(4 * vector), target as u32).unwrap();
        a.mov(word_ptr(4 * vector + 2), 0).unwrap();
    }
    a.int(0x21).unwrap();
    a.int(0x21).unwrap();
    // A word at the end of the segment raises #GP, and UD2 #UD.
    a.mov(ax, word_ptr(0xffff)).unwrap();
    a.ud2().unwrap();
    a.nop().unwrap();
    // MIN / -1 must fault in the guest before the host divides.
    a.mov(edx, 0x8000_0000u32).unwrap();
    a.xor(eax, eax).unwrap();
    a.mov(ecx, -1).unwrap();
    a.idiv(ecx).unwrap();
    a.call(near).unwrap();
    a.mov(word_ptr(0xf000), ax).unwrap();
    // CALL FAR 0:far_entry.
    a.db(&[0x9a]).unwrap();
    a.db(&(far_entry as u16).to_le_bytes()).unwrap();
    a.db(&[0, 0]).unwrap();
    // PUSHA and POPA keep the registers.
    a.mov(cx, 0x4242).unwrap();
    a.pusha().unwrap();
    a.xor(cx, cx).unwrap();
    a.popa().unwrap();
    a.mov(ax, 0x3000).unwrap();
    a.mov(ds, ax).unwrap();
    for (offset, register) in [(0, bx), (2, si), (4, di), (6, cx)] {
        a.mov(word_ptr(offset), register).unwrap();
    }
    power_off(&mut a).unwrap();
    let at = LOAD + code.len() as u64;
    code.extend(a.assemble(at).unwrap());
    let (machine, _, stop) = Guest::real(&code).run();
    assert_eq!(stop, Stop::PowerOff);
    let words = get(&machine, LOG);
    assert_eq!(words & 0xffff, 2, "two INT 0x21");
    assert_eq!(words >> 16, 3, "#GP, #UD and #DE");
    let more = get(&machine, LOG + 4);
    assert_eq!(more & 0xffff, 0x77, "the far call");
    assert_eq!(more >> 16, 0x4242, "POPA");
    assert_eq!(get(&machine, 0xf000) & 0xffff, 0x1234);
}

/// Enters ring 3 at `USER` with `flags`.
fn enter_user(a: &mut Asm, flags: u32) -> Done {
    a.mov(ax, USER_DATA as u32)?;
    a.mov(ds, ax)?;
    a.mov(es, ax)?;
    a.push(u32::from(USER_DATA) as i32)?;
    a.push(USER_STACK as i32)?;
    a.push(flags as i32)?;
    a.push(u32::from(USER_CODE) as i32)?;
    a.push(USER as i32)?;
    a.iretd()
}

#[test]
fn real_mode_writes_through_cs_and_loads_24_bit_table_bases() {
    const TABLE: u64 = 0xe100;
    let mut a = CodeAssembler::new(16).unwrap();
    a.xor(ax, ax).unwrap();
    a.mov(ds, ax).unwrap();
    a.lgdt(word_ptr(TABLE as u32)).unwrap();
    // SGDT's 32-bit form stores the whole base LGDT kept, and MOV stores
    // through CS.
    a.db(&[0x66, 0x0f, 0x01, 0x06, 0x10, 0xe1]).unwrap();
    a.db(&[0x2e, 0xc7, 0x06, 0x20, 0xe1, 0xef, 0xbe]).unwrap();
    power_off(&mut a).unwrap();
    let mut guest = Guest::real(&a.assemble(LOAD).unwrap());
    guest.place(TABLE, &[0x34, 0x12, 0x78, 0x56, 0x34, 0x9a]);
    guest.place(TABLE + 0x20, &[0; 4]);
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    assert_eq!(get(&machine, TABLE + 0x12), 0x0034_5678, "a 24-bit base");
    assert_eq!(get(&machine, TABLE + 0x20), 0xbeef, "a store through CS");
}

#[test]
fn an_instruction_across_a_missing_page_runs_once_it_is_mapped() {
    const MAPPED: u32 = 0x4000_0000;
    let pt = TABLES + 0x1000;
    let mut a = CodeAssembler::new(32).unwrap();
    a.mov(eax, 1 << 4).unwrap();
    a.mov(cr4, eax).unwrap();
    a.mov(eax, TABLES as u32).unwrap();
    a.mov(cr3, eax).unwrap();
    a.mov(eax, cr0).unwrap();
    a.or(eax, 0x8001_0000u32 as i32).unwrap();
    a.mov(cr0, eax).unwrap();
    a.mov(eax, MAPPED + 0xffc).unwrap();
    a.call(eax).unwrap();
    a.mov(dword_ptr(LOG + 0x800), eax).unwrap();
    power_off(&mut a).unwrap();
    let mut guest = Guest::protected(&a.assemble(CODE).unwrap());
    guest.word(TABLES, 0x83);
    guest.word(TABLES + 4 * u64::from(MAPPED >> 22), pt as u32 | 3);
    guest.word(pt, DATA as u32 | 3);
    guest.word(pt + 4, (DATA as u32 + 0x1000) | 2);
    // MOV EAX, imm32 from one page into the next, then RET.
    guest.place(DATA + 0xffc, &[0xb8, 0x44, 0x33, 0x22]);
    guest.place(DATA + 0x1000, &[0x11, 0xc3]);
    let mut h = CodeAssembler::new(32).unwrap();
    h.or(dword_ptr(pt as u32 + 4), 1).unwrap();
    h.inc(dword_ptr(LOG as u32 + 0x804)).unwrap();
    h.add(esp, 4).unwrap();
    h.iretd().unwrap();
    let handler = h.assemble(HANDLERS).unwrap();
    guest.handler(14, INTERRUPT_GATE, &handler);
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    assert_eq!(get(&machine, LOG + 0x800), 0x1122_3344);
    assert_eq!(get(&machine, LOG + 0x804), 1, "one page fault");
}

#[test]
fn protected_mode_checks_gates_levels_and_segments() {
    let mut a = CodeAssembler::new(32).unwrap();
    // A word that fits, then one past the limit; a store to read-only data.
    a.mov(ax, SMALL as u32).unwrap();
    a.mov(es, ax).unwrap();
    a.mov(eax, dword_ptr(0xfcu32).es()).unwrap();
    a.mov(eax, dword_ptr(0xfdu32).es()).unwrap();
    a.mov(ax, READ_ONLY as u32).unwrap();
    a.mov(es, ax).unwrap();
    a.mov(dword_ptr(0u32).es(), 1).unwrap();
    // An expand-down segment allows what lies above its limit.
    a.mov(ax, EXPAND_DOWN as u32).unwrap();
    a.mov(es, ax).unwrap();
    a.mov(eax, dword_ptr(0x800u32).es()).unwrap();
    a.mov(ebx, 0x7777).unwrap();
    a.mov(dword_ptr(0x2000u32).es(), ebx).unwrap();
    // A descriptor not present.
    a.mov(ax, ABSENT as u32).unwrap();
    a.mov(es, ax).unwrap();
    a.mov(ax, LDT_SELECTOR as u32).unwrap();
    a.lldt(ax).unwrap();
    enter_user(&mut a, 2).unwrap();
    let code = a.assemble(CODE).unwrap();

    let mut u = CodeAssembler::new(32).unwrap();
    // PUSH writes the stack, not the code it reads.
    u.push(dword_ptr(0u32).cs()).unwrap();
    u.pop(eax).unwrap();
    // The LDT's data, then a soft interrupt through a gate it may reach.
    u.mov(ax, LDT_DATA as u32).unwrap();
    u.mov(es, ax).unwrap();
    u.mov(dword_ptr(0u32).es(), 0x5a5a).unwrap();
    u.int(0x80).unwrap();
    // One it may not, then instructions above its level.
    u.int(0x81).unwrap();
    u.cli().unwrap();
    u.hlt().unwrap();
    // The I/O bitmap: the console is open, the next port closed.
    u.mov(dx, CONSOLE as u32).unwrap();
    u.mov(al, b'u' as u32).unwrap();
    u.out(dx, al).unwrap();
    u.inc(dx).unwrap();
    u.out(dx, al).unwrap();
    // A call gate with two parameters returns over them.
    u.push(0x11).unwrap();
    u.push(0x22).unwrap();
    far(&mut u, true, CALL_GATE, 0).unwrap();
    u.mov(dword_ptr(DATA as u32 + 0x18), esp).unwrap();
    // A conforming segment runs at the caller's level.
    far(&mut u, true, CONFORMING, THIRD).unwrap();
    // The inspections.
    u.mov(ax, USER_CODE as u32).unwrap();
    u.lar(ecx, eax).unwrap();
    u.mov(dword_ptr(DATA as u32 + 0x20), ecx).unwrap();
    u.mov(ax, SMALL as u32).unwrap();
    u.lsl(ecx, eax).unwrap();
    u.mov(dword_ptr(DATA as u32 + 0x24), ecx).unwrap();
    u.mov(ax, USER_DATA as u32).unwrap();
    u.lsl(ecx, eax).unwrap();
    u.mov(dword_ptr(DATA as u32 + 0x28), ecx).unwrap();
    u.mov(ax, READ_ONLY as u32 | 3).unwrap();
    u.verw(ax).unwrap();
    u.setne(byte_ptr(DATA as u32 + 0x2c)).unwrap();
    u.mov(ax, USER_DATA as u32).unwrap();
    u.verw(ax).unwrap();
    u.sete(byte_ptr(DATA as u32 + 0x2d)).unwrap();
    // A stack past its limit: #SS through the ring 0 stack.
    u.mov(ax, LDT_DATA as u32).unwrap();
    u.mov(ss, ax).unwrap();
    u.mov(esp, 0x2000).unwrap();
    u.push(eax).unwrap();
    u.int(0x82).unwrap();
    let user = u.assemble(USER).unwrap();

    let mut third = CodeAssembler::new(32).unwrap();
    third.mov(ax, cs).unwrap();
    third.mov(dword_ptr(DATA as u32 + 0x1c), eax).unwrap();
    third.retf().unwrap();
    let conforming = third.assemble(THIRD).unwrap();

    let mut guest = Guest::protected(&code);
    guest.place(USER, &user);
    guest.place(THIRD, &conforming);
    guest.log(11, true, 3);
    guest.log(12, true, 1);
    // #GP's handler skips by the instruction it finds.
    let mut h = CodeAssembler::new(32).unwrap();
    h.push(eax).unwrap();
    h.push(ebx).unwrap();
    h.mov(ebx, dword_ptr(LOG as u32)).unwrap();
    h.add(dword_ptr(LOG as u32), 16).unwrap();
    h.mov(dword_ptr(ebx + LOG as u32 + 16), 13).unwrap();
    h.mov(eax, dword_ptr(esp + 8)).unwrap();
    h.mov(dword_ptr(ebx + LOG as u32 + 20), eax).unwrap();
    h.mov(eax, dword_ptr(esp + 12)).unwrap();
    h.mov(dword_ptr(ebx + LOG as u32 + 24), eax).unwrap();
    let (mut one, mut two, mut seven, mut go) = (
        h.create_label(),
        h.create_label(),
        h.create_label(),
        h.create_label(),
    );
    h.mov(al, byte_ptr(eax)).unwrap();
    h.cmp(al, 0xfa).unwrap();
    h.je(one).unwrap();
    h.cmp(al, 0xf4).unwrap();
    h.je(one).unwrap();
    h.cmp(al, 0xee).unwrap();
    h.je(one).unwrap();
    h.cmp(al, 0xcd).unwrap();
    h.je(two).unwrap();
    h.cmp(al, 0x26).unwrap();
    h.je(seven).unwrap();
    // ES: MOV EAX, [disp32] is six bytes; its prefix takes the other path.
    h.set_label(&mut seven).unwrap();
    h.mov(eax, dword_ptr(esp + 12)).unwrap();
    h.cmp(byte_ptr(eax + 1), 0xc7).unwrap();
    h.mov(eax, 6).unwrap();
    h.jne(go).unwrap();
    h.mov(eax, 11).unwrap();
    h.jmp(go).unwrap();
    h.set_label(&mut one).unwrap();
    h.mov(eax, 1).unwrap();
    h.jmp(go).unwrap();
    h.set_label(&mut two).unwrap();
    h.mov(eax, 2).unwrap();
    h.set_label(&mut go).unwrap();
    h.add(dword_ptr(esp + 12), eax).unwrap();
    h.pop(ebx).unwrap();
    h.pop(eax).unwrap();
    h.add(esp, 4).unwrap();
    h.iretd().unwrap();
    let gp = h.assemble(HANDLERS + 0x400).unwrap();
    guest.place(HANDLERS + 0x400, &gp);
    guest.quad(
        IDT + 8 * 13,
        gate(CODE32, HANDLERS + 0x400, INTERRUPT_GATE, 0),
    );
    let int = logging_handler(0x80, false, 0).unwrap();
    guest.handler(0x80, USER_TRAP_GATE, &int);
    let inner = logging_handler(0x81, false, 0).unwrap();
    guest.handler(0x81, TRAP_GATE, &inner);
    let mut stop = CodeAssembler::new(32).unwrap();
    power_off(&mut stop).unwrap();
    let stop = stop.assemble(0).unwrap();
    guest.handler(0x82, USER_TRAP_GATE, &stop);
    let mut c = CodeAssembler::new(32).unwrap();
    // The parameters on the ring 0 stack, the frame's CS and SS above them.
    c.mov(eax, dword_ptr(esp + 8)).unwrap();
    c.mov(dword_ptr(DATA as u32 + 0x10), eax).unwrap();
    c.mov(eax, dword_ptr(esp + 12)).unwrap();
    c.mov(dword_ptr(DATA as u32 + 0x14), eax).unwrap();
    c.db(&[0xca, 8, 0]).unwrap();
    let gate_code = c.assemble(HANDLERS + 0x800).unwrap();
    guest.place(HANDLERS + 0x800, &gate_code);
    guest.quad(
        GDT + u64::from(CALL_GATE & !7),
        gate(CODE32, HANDLERS + 0x800, 0xec, 2),
    );
    let (machine, output, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff, "{:x?}", entries(&machine));
    assert_eq!(output, b"u");
    let log: Vec<(u32, u32)> = entries(&machine)
        .into_iter()
        .map(|(vector, code, _)| (vector, code))
        .collect();
    assert_eq!(
        log,
        [
            (13, 0),
            (13, 0),
            (13, 0),
            (11, u32::from(ABSENT)),
            (0x80, 0),
            (13, 0x81 * 8 + 2),
            (13, 0),
            (13, 0),
            (13, 0),
            (12, 0),
        ]
    );
    assert_eq!(get(&machine, DATA), 0x5a5a, "the LDT's data");
    assert_eq!(get(&machine, DATA + 0x2000), 0x7777, "above the limit");
    assert_eq!(
        (get(&machine, DATA + 0x10), get(&machine, DATA + 0x14)),
        (0x22, 0x11),
        "the parameters"
    );
    assert_eq!(get(&machine, DATA + 0x18), USER_STACK as u32, "RETF's skip");
    assert_eq!(get(&machine, DATA + 0x1c) & 3, 3, "conforming");
    assert_eq!(get(&machine, DATA + 0x20) & 0x00f0_ff00, 0x00c0_fb00, "LAR");
    assert_eq!(
        get(&machine, DATA + 0x24),
        get(&machine, DATA + 0x20),
        "LSL of a DPL 0 segment leaves ECX"
    );
    assert_eq!(get(&machine, DATA + 0x28), 0xffff_ffff, "LSL");
    assert_eq!(get(&machine, DATA + 0x2c) & 0xffff, 0x0101, "VERW");
}

#[test]
fn each_page_walk_sets_its_bits_and_faults() {
    const MAPPED: u32 = 0x4000_0000;
    let pt = TABLES + 0x1000;
    let mut a = CodeAssembler::new(32).unwrap();
    // 32-bit tables with a 4-MiB page.
    a.mov(eax, 1 << 4).unwrap();
    a.mov(cr4, eax).unwrap();
    a.mov(eax, TABLES as u32).unwrap();
    a.mov(cr3, eax).unwrap();
    a.mov(eax, cr0).unwrap();
    a.or(eax, 0x8001_0000u32 as i32).unwrap();
    a.mov(cr0, eax).unwrap();
    a.mov(dword_ptr(MAPPED), 0xabcd).unwrap();
    a.mov(eax, dword_ptr(MAPPED + 0x1000)).unwrap();
    a.mov(dword_ptr(MAPPED + 0x2000), 1).unwrap();
    a.mov(eax, cr2).unwrap();
    a.mov(dword_ptr(LOG + 0x800), eax).unwrap();
    // PAE with a 2-MiB page and no-execute pages.
    a.mov(eax, cr0).unwrap();
    a.and(eax, 0x7fff_ffff).unwrap();
    a.mov(cr0, eax).unwrap();
    a.mov(eax, (1 << 5) as u32).unwrap();
    a.mov(cr4, eax).unwrap();
    a.mov(eax, (TABLES + 0x2000) as u32).unwrap();
    a.mov(cr3, eax).unwrap();
    a.mov(ecx, 0xc000_0080u32).unwrap();
    a.rdmsr().unwrap();
    a.or(eax, 1 << 11).unwrap();
    a.wrmsr().unwrap();
    a.mov(eax, cr0).unwrap();
    a.or(eax, 0x8000_0000u32 as i32).unwrap();
    a.mov(cr0, eax).unwrap();
    a.mov(eax, dword_ptr(MAPPED)).unwrap();
    a.mov(dword_ptr(LOG + 0x804), eax).unwrap();
    a.mov(eax, MAPPED + 0x1000).unwrap();
    a.call(eax).unwrap();
    a.mov(eax, dword_ptr(MAPPED + 0x2000)).unwrap();
    power_off(&mut a).unwrap();
    let code = a.assemble(CODE).unwrap();
    let mut guest = Guest::protected(&code);
    // Directory: a 4-MiB identity page, and a table for MAPPED.
    guest.word(TABLES, 0x83);
    guest.word(TABLES + 4 * u64::from(MAPPED >> 22), pt as u32 | 3);
    guest.word(pt, DATA as u32 | 3);
    guest.word(pt + 8, DATA as u32 | 1);
    // PAE's directory pointers, directory and table.
    let (pdpt, low, high, table) = (
        TABLES + 0x2000,
        TABLES + 0x3000,
        TABLES + 0x4000,
        TABLES + 0x5000,
    );
    guest.quad(pdpt, low | 1);
    guest.quad(pdpt + 8, high | 1);
    guest.quad(low, 0x83);
    guest.quad(high, table | 3);
    guest.quad(table, DATA | 3);
    guest.quad(table + 8, DATA | 3 | 1 << 63);
    guest.quad(table + 16, DATA | 3 | 1 << 40);
    let mut h = CodeAssembler::new(32).unwrap();
    // Logs the fault, then returns past the instruction or the call.
    let (mut fetch, mut done) = (h.create_label(), h.create_label());
    h.push(eax).unwrap();
    h.push(ebx).unwrap();
    h.mov(ebx, dword_ptr(LOG as u32)).unwrap();
    h.add(dword_ptr(LOG as u32), 16).unwrap();
    h.mov(dword_ptr(ebx + LOG as u32 + 16), 14).unwrap();
    h.mov(eax, dword_ptr(esp + 8)).unwrap();
    h.mov(dword_ptr(ebx + LOG as u32 + 20), eax).unwrap();
    h.mov(eax, cr2).unwrap();
    h.mov(dword_ptr(ebx + LOG as u32 + 24), eax).unwrap();
    h.cmp(dword_ptr(esp + 8), 0x11).unwrap();
    h.je(fetch).unwrap();
    // MOV EAX, [disp32] is five bytes, MOV [disp32], imm32 is ten.
    h.mov(eax, dword_ptr(esp + 12)).unwrap();
    h.cmp(byte_ptr(eax), 0xc7).unwrap();
    h.mov(eax, 5).unwrap();
    h.jne(done).unwrap();
    h.mov(eax, 10).unwrap();
    h.set_label(&mut done).unwrap();
    h.add(dword_ptr(esp + 12), eax).unwrap();
    h.pop(ebx).unwrap();
    h.pop(eax).unwrap();
    h.add(esp, 4).unwrap();
    h.iretd().unwrap();
    // A fetch returns to the caller.
    h.set_label(&mut fetch).unwrap();
    h.mov(eax, dword_ptr(esp + 24)).unwrap();
    h.mov(dword_ptr(esp + 12), eax).unwrap();
    h.pop(ebx).unwrap();
    h.pop(eax).unwrap();
    h.add(esp, 4).unwrap();
    h.iretd().unwrap();
    let handler = h.assemble(HANDLERS + 0x400).unwrap();
    guest.place(HANDLERS + 0x400, &handler);
    guest.quad(
        IDT + 8 * 14,
        gate(CODE32, HANDLERS + 0x400, INTERRUPT_GATE, 0),
    );
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    assert_eq!(get(&machine, DATA), 0xabcd);
    let pte = get(&machine, pt);
    assert_eq!(pte & 0x60, 0x60, "accessed and dirty");
    assert_eq!(get(&machine, pt + 8) & 0x40, 0, "not dirty");
    assert_eq!(get(&machine, LOG + 0x800), MAPPED + 0x2000, "CR2");
    assert_eq!(get(&machine, LOG + 0x804), 0xabcd, "the PAE page");
    let faults: Vec<(u32, u32)> = entries(&machine)
        .into_iter()
        .map(|(_, code, at)| (code, at))
        .collect();
    assert_eq!(
        faults,
        [
            (0, MAPPED + 0x1000),
            (3, MAPPED + 0x2000),
            (0x11, MAPPED + 0x1000),
            (0x9, MAPPED + 0x2000),
        ]
    );
}

/// Writes a 32-bit TSS for code at `eip` on `stack`, flat at ring 0.
fn task(guest: &mut Guest, at: u64, eip: u64, stack: u64) {
    guest.word(at + 0x20, eip as u32);
    guest.word(at + 0x24, 2);
    guest.word(at + 0x38, stack as u32);
    for (field, selector) in [
        (0x48, DATA32),
        (0x4c, CODE32),
        (0x50, DATA32),
        (0x54, DATA32),
        (0x58, DATA32),
        (0x5c, DATA32),
    ] {
        guest.word(at + field, selector.into());
    }
}

#[test]
fn tasks_switch_with_their_links_and_busy_bits() {
    const SEEN: u32 = LOG as u32 + 0x200;
    let busy = |selector: u16| GDT + u64::from(selector) + 5;
    let mut a = CodeAssembler::new(32).unwrap();
    // CALL to the TSS, which IRET returns from.
    a.mov(ebx, 0x1111).unwrap();
    far(&mut a, true, OTHER_TASK, 0).unwrap();
    a.mov(dword_ptr(SEEN), ebx).unwrap();
    a.mov(al, byte_ptr(busy(OTHER_TASK) as u32)).unwrap();
    a.mov(byte_ptr(SEEN + 4), al).unwrap();
    a.mov(eax, cr0).unwrap();
    a.mov(dword_ptr(SEEN + 8), eax).unwrap();
    a.clts().unwrap();
    // An interrupt through a task gate.
    a.int(0x40).unwrap();
    a.clts().unwrap();
    // JMP to the task, which jumps back.
    far(&mut a, false, OTHER_TASK, 0).unwrap();
    a.clts().unwrap();
    a.str(ax).unwrap();
    a.mov(word_ptr(SEEN + 0xc), ax).unwrap();
    // A fault while entering a fault: #NP at a gate not present, whose own
    // gate is missing, reaches #DF through its task gate.
    a.int(0x41).unwrap();
    power_off(&mut a).unwrap();
    let code = a.assemble(CODE).unwrap();

    let mut t = CodeAssembler::new(32).unwrap();
    // The first run: NT is set, and the back link names the caller.
    t.pushfd().unwrap();
    t.pop(eax).unwrap();
    t.mov(dword_ptr(SEEN + 0x10), eax).unwrap();
    t.mov(ax, word_ptr(OTHER_TSS as u32)).unwrap();
    t.mov(word_ptr(SEEN + 0x14), ax).unwrap();
    t.iretd().unwrap();
    // The interrupt, then the jump.
    t.inc(dword_ptr(SEEN + 0x18)).unwrap();
    t.iretd().unwrap();
    t.inc(dword_ptr(SEEN + 0x18)).unwrap();
    far(&mut t, false, TASK, 0).unwrap();
    // The double fault's error code on the task's stack.
    t.pop(eax).unwrap();
    t.mov(dword_ptr(SEEN + 0x1c), eax).unwrap();
    t.mov(eax, dword_ptr(OTHER_TSS as u32)).unwrap();
    t.mov(dword_ptr(SEEN + 0x20), eax).unwrap();
    power_off(&mut t).unwrap();
    let other = t.assemble(THIRD).unwrap();

    let mut guest = Guest::protected(&code);
    guest.place(THIRD, &other);
    task(&mut guest, OTHER_TSS, THIRD, OTHER_STACK);
    guest.quad(IDT + 8 * 0x40, gate(OTHER_TASK, 0, 0x85, 0));
    guest.quad(IDT + 8 * 8, gate(OTHER_TASK, 0, 0x85, 0));
    guest.quad(IDT + 8 * 0x41, gate(CODE32, 0, 0x0e, 0));
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    let word = |offset| get(&machine, u64::from(SEEN) + offset);
    assert_eq!(word(0), 0x1111, "the caller's registers");
    assert_eq!(word(4) & 0xff, 0x89, "the return clears the busy bit");
    assert_ne!(word(8) & 8, 0, "CR0.TS");
    assert_eq!(word(0xc) & 0xffff, u32::from(TASK), "the jump back");
    assert_ne!(word(0x10) & 1 << 14, 0, "NT");
    assert_eq!(word(0x14) & 0xffff, u32::from(TASK), "the back link");
    assert_eq!(word(0x18), 2, "the task ran on");
    assert_eq!(word(0x1c), 0, "#DF's error code");
    assert_eq!(word(0x20) & 0xffff, u32::from(TASK), "#DF's back link");
}

#[test]
fn traps_shadows_and_nmi_wait_their_turn() {
    let apic = 0xfee0_0000u32;
    let mut a = CodeAssembler::new(32).unwrap();
    let (mut second, mut third, mut after_shadow) =
        (a.create_label(), a.create_label(), a.create_label());
    // Three single steps, the last after POPF clears TF.
    a.pushfd().unwrap();
    a.or(dword_ptr(esp), 1 << 8).unwrap();
    a.popfd().unwrap();
    a.nop().unwrap();
    a.set_label(&mut second).unwrap();
    a.nop().unwrap();
    a.set_label(&mut third).unwrap();
    // MOV SS shields the instruction after it from the trap.
    a.mov(ax, ss).unwrap();
    a.mov(ss, ax).unwrap();
    a.nop().unwrap();
    a.set_label(&mut after_shadow).unwrap();
    a.pushfd().unwrap();
    a.and(dword_ptr(esp), !(1i32 << 8)).unwrap();
    a.popfd().unwrap();
    a.nop().unwrap();
    // INT3 and INTO report the next instruction, INTO only with OF set.
    a.int3().unwrap();
    a.db(&[0xce]).unwrap();
    a.mov(al, 0x7f).unwrap();
    a.add(al, 1).unwrap();
    a.db(&[0xce]).unwrap();
    // An NMI to itself, and another that waits for its IRET.
    a.mov(ebx, apic).unwrap();
    a.mov(dword_ptr(ebx + 0xf0), 0x1ff).unwrap();
    a.mov(dword_ptr(ebx + 0x300), 0x4_4400).unwrap();
    let mut wait = a.create_label();
    a.set_label(&mut wait).unwrap();
    a.cmp(dword_ptr(LOG as u32 + 0x300), 2).unwrap();
    a.jne(wait).unwrap();
    power_off(&mut a).unwrap();
    let assembled = a
        .assemble_options(
            CODE,
            iced_x86::BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
        )
        .unwrap();
    let ip = |label: &CodeLabel| assembled.label_ip(label).unwrap() as u32;
    let expected_steps = [ip(&second), ip(&third), ip(&third) + 3];
    let shadow = ip(&after_shadow);
    let mut guest = Guest::protected(&assembled.inner.code_buffer);
    guest.log(1, false, 0);
    guest.log(3, false, 0);
    guest.log(4, false, 0);
    let mut h = CodeAssembler::new(32).unwrap();
    // The handler sends the second NMI on its first run.
    let mut logged = h.create_label();
    h.inc(dword_ptr(LOG as u32 + 0x300)).unwrap();
    h.cmp(dword_ptr(LOG as u32 + 0x300), 1).unwrap();
    h.jne(logged).unwrap();
    h.mov(dword_ptr(apic + 0x300), 0x4_4400).unwrap();
    h.nop().unwrap();
    h.nop().unwrap();
    // Nesting would leave the count at 2 here.
    h.push(eax).unwrap();
    h.mov(eax, dword_ptr(LOG as u32 + 0x300)).unwrap();
    h.mov(dword_ptr(LOG as u32 + 0x304), eax).unwrap();
    h.pop(eax).unwrap();
    h.set_label(&mut logged).unwrap();
    h.iretd().unwrap();
    let nmi = h.assemble(0).unwrap();
    guest.handler(2, INTERRUPT_GATE, &nmi);
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    let log = entries(&machine);
    let steps: Vec<u32> = log
        .iter()
        .filter(|entry| entry.0 == 1)
        .map(|entry| entry.2)
        .collect();
    assert_eq!(steps[..3], expected_steps, "single steps");
    assert!(steps.contains(&shadow), "after the shadow");
    assert!(!steps.contains(&(shadow - 1)), "MOV SS shields the NOP");
    let vectors: Vec<u32> = log
        .iter()
        .map(|entry| entry.0)
        .filter(|&vector| vector != 1)
        .collect();
    assert_eq!(vectors, [3, 4], "INT3, then one INTO");
    assert_eq!(get(&machine, LOG + 0x300), 2, "both NMIs");
    assert_eq!(get(&machine, LOG + 0x304), 1, "the second waits for IRET");
}

#[test]
fn compatibility_mode_reaches_64_bit_code() {
    const STAR: u32 = 0xc000_0081;
    const CSTAR: u32 = 0xc000_0083;
    const EFER: u32 = 0xc000_0080;
    let pml4 = TABLES;
    let pdpt = TABLES + 0x1000;
    // In the second GiB, which a page fault maps over the first.
    const MISSING: u64 = (1 << 30) + DATA;
    let mut a = CodeAssembler::new(32).unwrap();
    // Long mode with 1-GiB identity pages, entered from protected mode.
    a.mov(eax, 1 << 5).unwrap();
    a.mov(cr4, eax).unwrap();
    a.mov(eax, pml4 as u32).unwrap();
    a.mov(cr3, eax).unwrap();
    a.mov(ecx, EFER).unwrap();
    a.rdmsr().unwrap();
    a.or(eax, 1 << 8 | 1).unwrap();
    a.wrmsr().unwrap();
    a.mov(eax, cr0).unwrap();
    a.or(eax, 0x8000_0000u32 as i32).unwrap();
    a.mov(cr0, eax).unwrap();
    // Paging is on, and this is compatibility mode.
    a.mov(ecx, EFER).unwrap();
    a.rdmsr().unwrap();
    a.mov(dword_ptr(LOG as u32), eax).unwrap();
    far(&mut a, false, CODE64, THIRD).unwrap();
    let code = a.assemble(CODE).unwrap();

    let mut l = CodeAssembler::new(64).unwrap();
    l.mov(rax, 0x1_0000_0000u64).unwrap();
    l.mov(qword_ptr(LOG + 8), rax).unwrap();
    // SYSCALL's and SYSRET's selectors and the compatibility entry.
    l.mov(ecx, STAR).unwrap();
    l.xor(eax, eax).unwrap();
    l.mov(edx, u32::from(USER_COMPAT & !3) << 16 | u32::from(CODE64))
        .unwrap();
    l.wrmsr().unwrap();
    l.mov(ecx, CSTAR).unwrap();
    l.mov(eax, HANDLERS as u32).unwrap();
    l.xor(edx, edx).unwrap();
    l.wrmsr().unwrap();
    // IRETQ into 32-bit code at CPL 3.
    l.mov(ax, USER_DATA64 as u32).unwrap();
    l.mov(ds, ax).unwrap();
    l.mov(rsp, STACK).unwrap();
    // A non-canonical address is a #GP, not a page fault.
    l.mov(rax, 0x8000_0000_0000_0000u64).unwrap();
    l.mov(rbx, qword_ptr(rax)).unwrap();
    // A load that faults runs again from the base register it replaces.
    l.mov(ecx, MISSING as u32).unwrap();
    l.mov(eax, 1).unwrap();
    l.mov(rcx, qword_ptr(rcx + rax * 8)).unwrap();
    l.mov(qword_ptr(LOG + 0x28), rcx).unwrap();
    l.push(i32::from(USER_DATA64)).unwrap();
    l.push(USER_STACK as i32).unwrap();
    l.push(2).unwrap();
    l.push(i32::from(USER_COMPAT)).unwrap();
    l.push(USER as i32).unwrap();
    l.iretq().unwrap();
    let long = l.assemble(THIRD).unwrap();

    let mut u = CodeAssembler::new(32).unwrap();
    u.mov(ax, cs).unwrap();
    u.mov(dword_ptr(LOG as u32 + 0x10), eax).unwrap();
    u.mov(ecx, 0).unwrap();
    u.syscall().unwrap();
    u.mov(dword_ptr(LOG as u32 + 0x18), eax).unwrap();
    u.mov(dx, POWER as u32).unwrap();
    u.db(&[0xcc]).unwrap();
    let user = u.assemble(USER).unwrap();

    let mut k = CodeAssembler::new(64).unwrap();
    k.mov(ax, cs).unwrap();
    k.mov(dword_ptr(LOG + 0x14), eax).unwrap();
    k.mov(eax, 0x77).unwrap();
    // RCX holds where the call returns, and R11 its flags.
    k.db(&[0x0f, 0x07]).unwrap();
    let entry = k.assemble(HANDLERS).unwrap();

    let mut guest = Guest::protected(&code);
    guest.place(THIRD, &long);
    guest.place(USER, &user);
    guest.place(HANDLERS, &entry);
    guest.quad(pml4, pdpt | 7);
    guest.quad(pdpt, 0x87);
    guest.quad(pdpt + 8, 0x86);
    guest.quad(DATA + 8, 0x1122_3344_5566_7788);
    let mut stop = CodeAssembler::new(64).unwrap();
    power_off(&mut stop).unwrap();
    let stop = stop.assemble(HANDLERS + 0x100).unwrap();
    guest.place(HANDLERS + 0x100, &stop);
    let gate_low = gate(CODE64, HANDLERS + 0x100, 0xee, 0);
    guest.quad(IDT + 16 * 3, gate_low);
    guest.quad(IDT + 16 * 3 + 8, 0);
    let mut g = CodeAssembler::new(64).unwrap();
    g.mov(dword_ptr(LOG + 0x20), 13).unwrap();
    g.add(qword_ptr(rsp + 8), 3).unwrap();
    g.add(rsp, 8).unwrap();
    g.iretq().unwrap();
    let general = g.assemble(HANDLERS + 0x200).unwrap();
    guest.place(HANDLERS + 0x200, &general);
    guest.quad(IDT + 16 * 13, gate(CODE64, HANDLERS + 0x200, 0x8e, 0));
    guest.quad(IDT + 16 * 13 + 8, 0);
    let mut p = CodeAssembler::new(64).unwrap();
    p.or(qword_ptr(pdpt + 8), 1).unwrap();
    p.add(rsp, 8).unwrap();
    p.iretq().unwrap();
    let missing = p.assemble(HANDLERS + 0x300).unwrap();
    guest.place(HANDLERS + 0x300, &missing);
    guest.quad(IDT + 16 * 14, gate(CODE64, HANDLERS + 0x300, 0x8e, 0));
    guest.quad(IDT + 16 * 14 + 8, 0);
    guest.word(TSS + 4, STACK as u32);
    guest.place(TSS + 8, &[0; 4]);
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    assert_ne!(get(&machine, LOG) & 1 << 10, 0, "EFER.LMA");
    assert_eq!(get(&machine, LOG + 12), 1, "the 64-bit store");
    assert_eq!(get(&machine, LOG + 0x10) & 0xffff, u32::from(USER_COMPAT));
    assert_eq!(get(&machine, LOG + 0x14) & 0xffff, u32::from(CODE64));
    assert_eq!(get(&machine, LOG + 0x18), 0x77, "the return from SYSCALL");
    assert_eq!(get(&machine, LOG + 0x20), 13, "a non-canonical address");
    assert_eq!(get(&machine, LOG + 0x28), 0x5566_7788, "a load run again");
}

#[test]
fn the_x87_and_simd_units_report_in_every_format() {
    let mut a = CodeAssembler::new(32).unwrap();
    let scratch = DATA as u32;
    // CR0.NE set, MP set, EM clear; OSFXSR and OSXMMEXCPT.
    a.mov(eax, cr0).unwrap();
    a.and(eax, !4).unwrap();
    a.or(eax, 0x22).unwrap();
    a.mov(cr0, eax).unwrap();
    a.mov(eax, 0x600).unwrap();
    a.mov(cr4, eax).unwrap();
    a.fninit().unwrap();
    // FBLD and FBSTP round trip a packed decimal.
    a.fbld(tbyte_ptr(scratch)).unwrap();
    a.fbstp(tbyte_ptr(scratch + 0x10)).unwrap();
    // A 16-bit FNSTENV: CW, SW, TW, IP, CS, DP and DS in words.
    a.db(&[0x66, 0xd9, 0x35]).unwrap();
    a.db(&(scratch + 0x20).to_le_bytes()).unwrap();
    // MMX: PADDB on the x87's registers, whose exponent it sets, then EMMS.
    a.movq(mm0, qword_ptr(scratch + 0x40)).unwrap();
    a.paddb(mm0, qword_ptr(scratch + 0x48)).unwrap();
    a.packuswb(mm0, mm0).unwrap();
    a.movq(qword_ptr(scratch + 0x50), mm0).unwrap();
    a.fnstenv(ptr(scratch + 0x60)).unwrap();
    a.emms().unwrap();
    a.fnstenv(ptr(scratch + 0x80)).unwrap();
    // SSE division by zero with the exception unmasked: #XM leaves XMM0.
    a.movss(xmm0, dword_ptr(scratch + 0xa0)).unwrap();
    a.movss(xmm1, dword_ptr(scratch + 0xa4)).unwrap();
    a.ldmxcsr(dword_ptr(scratch + 0xa8)).unwrap();
    a.divss(xmm0, xmm1).unwrap();
    a.movss(dword_ptr(scratch + 0xac), xmm0).unwrap();
    // x87 division by zero, unmasked: with CR0.NE #MF at the next FWAIT.
    a.fninit().unwrap();
    a.fldcw(word_ptr(scratch + 0xb0)).unwrap();
    a.fld1().unwrap();
    a.fldz().unwrap();
    a.fdivp(st1, st0).unwrap();
    a.wait().unwrap();
    // With it clear, FERR# goes out and the instruction runs on.
    a.mov(eax, cr0).unwrap();
    a.and(eax, !0x20).unwrap();
    a.mov(cr0, eax).unwrap();
    a.fld1().unwrap();
    a.fldz().unwrap();
    a.fdivp(st1, st0).unwrap();
    a.wait().unwrap();
    a.fnclex().unwrap();
    power_off(&mut a).unwrap();
    let code = a.assemble(CODE).unwrap();
    let mut guest = Guest::protected(&code);
    guest.place(DATA, &[0x45, 0x23, 0x01, 0, 0, 0, 0, 0, 0, 0x80]);
    guest.place(DATA + 0x40, &[1, 2, 3, 4, 5, 6, 7, 8]);
    guest.place(DATA + 0x48, &[0x10; 8]);
    guest.place(DATA + 0xa0, &1.0f32.to_le_bytes());
    guest.place(DATA + 0xa4, &0.0f32.to_le_bytes());
    // MXCSR with ZE unmasked; the x87 control word likewise.
    guest.word(DATA + 0xa8, 0x1f80 & !(1 << 9));
    guest.place(DATA + 0xb0, &0x37bu16.to_le_bytes());
    let mut xm = CodeAssembler::new(32).unwrap();
    xm.inc(dword_ptr(LOG as u32)).unwrap();
    xm.add(dword_ptr(esp), 4).unwrap();
    xm.iretd().unwrap();
    let xm = xm.assemble(0).unwrap();
    guest.handler(19, INTERRUPT_GATE, &xm);
    let mut mf = CodeAssembler::new(32).unwrap();
    mf.inc(dword_ptr(LOG as u32 + 4)).unwrap();
    mf.fnclex().unwrap();
    mf.iretd().unwrap();
    let mf = mf.assemble(0).unwrap();
    guest.handler(16, INTERRUPT_GATE, &mf);
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    let bytes = |at: u64, len: usize| -> Vec<u8> {
        let mut data = vec![0; len];
        machine
            .ram()
            .read_slice(&mut data, GuestAddress(at))
            .unwrap();
        data
    };
    assert_eq!(bytes(DATA + 0x10, 10), bytes(DATA, 10), "FBLD and FBSTP");
    assert_eq!(bytes(DATA + 0x20, 2), [0x7f, 0x03], "the control word");
    assert_eq!(
        u16::from_le_bytes(bytes(DATA + 0x28, 2).try_into().unwrap()),
        CODE32,
        "16-bit FCS"
    );
    assert_eq!(
        bytes(DATA + 0x50, 8),
        [0xff; 8],
        "PACKUSWB of words that saturate"
    );
    // FNSTENV's 32-bit tag word: not empty after MMX, empty after EMMS.
    assert_ne!(bytes(DATA + 0x68, 2), [0xff, 0xff], "valid tags");
    assert_eq!(bytes(DATA + 0x88, 2), [0xff, 0xff], "empty tags");
    assert_eq!(get(&machine, LOG), 1, "one #XM");
    assert_eq!(
        f32::from_le_bytes(bytes(DATA + 0xac, 4).try_into().unwrap()),
        1.0,
        "the register #XM kept"
    );
    assert_eq!(get(&machine, LOG + 4), 1, "#MF only with CR0.NE");
}

#[test]
fn the_apic_keeps_its_deadline_and_its_page() {
    const APIC: u32 = 0xfee0_0000;
    const MOVED: u32 = 0x20_0000;
    const VECTOR: u32 = 0x50;
    let mut a = CodeAssembler::new(32).unwrap();
    // A string copy of the version, and a string store of the task priority.
    a.mov(esi, APIC + 0x30).unwrap();
    a.mov(edi, LOG as u32).unwrap();
    a.mov(ecx, 1).unwrap();
    a.rep().movsd().unwrap();
    a.mov(eax, 0x20).unwrap();
    a.mov(edi, APIC + 0x80).unwrap();
    a.mov(ecx, 1).unwrap();
    a.rep().stosd().unwrap();
    a.mov(eax, dword_ptr(APIC + 0x80)).unwrap();
    a.mov(dword_ptr(LOG as u32 + 4), eax).unwrap();
    a.mov(dword_ptr(APIC + 0x80), 0).unwrap();
    // The page moves over RAM, which its registers cover.
    a.mov(dword_ptr(MOVED + 0x30), 0x1234).unwrap();
    a.mov(ecx, 0x1b).unwrap();
    a.rdmsr().unwrap();
    a.and(eax, 0xfff).unwrap();
    a.or(eax, MOVED as i32).unwrap();
    a.wrmsr().unwrap();
    a.mov(eax, dword_ptr(MOVED + 0x30)).unwrap();
    a.mov(dword_ptr(LOG as u32 + 8), eax).unwrap();
    // The deadline timer: a TSC value, then the interrupt.
    a.mov(dword_ptr(MOVED + 0xf0), 0x1ff).unwrap();
    a.mov(dword_ptr(MOVED + 0x320), 1 << 18 | VECTOR).unwrap();
    a.rdtsc().unwrap();
    a.add(eax, 100_000).unwrap();
    a.adc(edx, 0).unwrap();
    a.mov(ecx, 0x6e0).unwrap();
    a.wrmsr().unwrap();
    a.sti().unwrap();
    let mut wait = a.create_label();
    a.set_label(&mut wait).unwrap();
    a.hlt().unwrap();
    a.cmp(dword_ptr(LOG as u32 + 12), 0).unwrap();
    a.je(wait).unwrap();
    a.mov(ecx, 0x6e0).unwrap();
    a.rdmsr().unwrap();
    a.mov(dword_ptr(LOG as u32 + 16), eax).unwrap();
    power_off(&mut a).unwrap();
    let mut guest = Guest::protected(&a.assemble(CODE).unwrap());
    let mut h = CodeAssembler::new(32).unwrap();
    h.inc(dword_ptr(LOG as u32 + 12)).unwrap();
    h.mov(dword_ptr(MOVED + 0xb0), 0).unwrap();
    h.iretd().unwrap();
    let handler = h.assemble(0).unwrap();
    guest.handler(VECTOR.into(), INTERRUPT_GATE, &handler);
    let (machine, _, stop) = guest.run();
    assert_eq!(stop, Stop::PowerOff);
    assert_eq!(
        get(&machine, LOG),
        0x0005_0014,
        "the version through REP MOVS"
    );
    assert_eq!(
        get(&machine, LOG + 4),
        0x20,
        "the priority through REP STOS"
    );
    assert_eq!(get(&machine, LOG + 8), 0x0005_0014, "the version over RAM");
    assert_eq!(get(&machine, LOG + 12), 1, "the deadline's interrupt");
    assert_eq!(get(&machine, LOG + 16), 0, "the deadline clears");
}
