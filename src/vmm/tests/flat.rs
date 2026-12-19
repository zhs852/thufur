//! Flat images exercise the translator through the machine runtime.
//! The second vCPU starts by INIT and startup IPI, so the guest controls
//! when the two processors begin sharing memory.
#[path = "common/gdb.rs"]
mod gdb;
#[path = "common/log.rs"]
mod log;
#[path = "../../../tests/paths.rs"]
pub mod paths;
use gdb::Client;
use iced_x86::{BlockEncoderOptions, code_asm::*};
use log::Log;
use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use thufur_vmm::{
    control::Board,
    exec::Stop,
    machine::flat::{CONSOLE, Config, DOORBELL, LOAD, Machine, POWER},
    memory::{Bytes, GuestAddress},
};

/// The second vCPU's code, whose page a startup IPI names, and what both
/// share.
const SECOND: u64 = 0x1f000;
const IDT: u64 = 0x11000;
const HANDLER: u64 = 0x12000;
/// A function the first vCPU rewrites, in a page of its own.
const FUNCTION: u64 = 0x13000;
const DATA: u64 = 0x20000;
const STACK: u64 = 0x30000;
const COUNTED: u64 = DATA;
const ADDED: u64 = DATA + 0x8;
const SWAPPED: u64 = DATA + 0x10;
const LOCKED: u64 = DATA + 0x18;
const BITS: u64 = DATA + 0x20;
/// Crosses a 16-byte boundary.
const SPLIT: u64 = DATA + 0x2e;
/// Misaligned within 16 bytes, beside the split lock's last bytes.
const UNALIGNED: u64 = DATA + 0x36;
const SEEN: u64 = DATA + 0x50;
const RUNS: u64 = DATA + 0x58;
const RANG: u64 = DATA + 0x60;
const SECOND_ID: u64 = DATA + 0x68;
const SECOND_CORES: u64 = DATA + 0x100;
const APIC: u64 = 0xfee0_0000;
/// Identity page tables of 1 GiB pages, and the GDT.
const TABLES: u64 = 0x14000;
const GDT: u64 = 0x16000;
const DESCRIPTORS: [u64; 3] = [0, 0x00af_9a00_0000_ffff, 0x00cf_9200_0000_ffff];
/// LGDT's operand, and how far 64-bit code starts past its real-mode entry.
const GDTR: u64 = 0xf000;
const ENTRY: u64 = 0x100;
const EFER: u32 = 0xc000_0080;
const VECTOR: u32 = 0x40;
const ROUNDS: u32 = 20_000;
const SPLITS: u32 = 500;
/// The word two vCPUs write and read through the TLB's slow path, what the
/// reader saw in parts, and the end of the writing.
const WORD: u64 = DATA + 0x100;
const TORN: u64 = DATA + 0x108;
const WRITTEN: u64 = DATA + 0x110;
const STORES: u32 = 200_000;

/// Real-mode code at `at` that enters 64-bit code `ENTRY` bytes past it,
/// under the identity tables and the GDT.
fn entry(at: u64) -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(16)?;
    a.xor(ax, ax)?;
    a.mov(ds, ax)?;
    a.lgdt(word_ptr(GDTR as u32))?;
    a.mov(eax, 1 << 5)?;
    a.mov(cr4, eax)?;
    a.mov(eax, TABLES as u32)?;
    a.mov(cr3, eax)?;
    a.mov(ecx, EFER)?;
    a.rdmsr()?;
    a.or(eax, 1 << 8)?;
    a.wrmsr()?;
    a.mov(eax, cr0)?;
    a.or(eax, 0x8000_0001u32 as i32)?;
    a.mov(cr0, eax)?;
    // JMP FAR 8:target with a 32-bit offset.
    let target = (at + ENTRY) as u32;
    a.db(&[0x66, 0xea])?;
    a.db(&target.to_le_bytes())?;
    a.db(&[8, 0])?;
    let mut code = a.assemble(at)?;
    code.resize(ENTRY as usize, 0x90);
    Ok(code)
}

/// The tables and the GDT `entry` needs, in `image`.
fn long_mode(image: &mut Vec<u8>) {
    let next = TABLES + 0x1000;
    write(image, TABLES, &(next | 3).to_le_bytes());
    for gib in 0..4 {
        let entry = (gib << 30) | 0x83_u64;
        write(image, next + 8 * gib, &entry.to_le_bytes());
    }
    for (index, descriptor) in DESCRIPTORS.iter().enumerate() {
        write(image, GDT + 8 * index as u64, &descriptor.to_le_bytes());
    }
    let mut gdtr = (8 * DESCRIPTORS.len() as u16 - 1).to_le_bytes().to_vec();
    gdtr.extend_from_slice(&GDT.to_le_bytes());
    write(image, GDTR, &gdtr);
}

fn power_off(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(dx, POWER as u32)?;
    a.out(dx, al)?;
    let mut spin = a.create_label();
    a.set_label(&mut spin)?;
    a.jmp(spin)
}

/// Counts in every atomic way `ROUNDS` times, then sets a bit of `BITS`.
fn count(a: &mut CodeAssembler, bit: u32) -> Result<(), IcedError> {
    let (mut rounds, mut spin, mut splits, mut retry) = (
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
    );
    a.mov(ecx, ROUNDS)?;
    a.set_label(&mut rounds)?;
    a.mov(rbx, COUNTED)?;
    a.lock().inc(qword_ptr(rbx))?;
    a.mov(eax, 1)?;
    a.lock().xadd(qword_ptr(rbx + 8), rax)?;
    // A CMPXCHG loop.
    a.mov(rax, qword_ptr(rbx + 16))?;
    a.set_label(&mut retry)?;
    a.lea(rdx, qword_ptr(rax + 1))?;
    a.lock().cmpxchg(qword_ptr(rbx + 16), rdx)?;
    a.jne(retry)?;
    a.lock().add(dword_ptr(rbx + 0x36), 1)?;
    // An ordinary increment under a spin lock.
    a.set_label(&mut spin)?;
    a.mov(eax, 1)?;
    a.xchg(qword_ptr(rbx + 0x48), rax)?;
    a.test(rax, rax)?;
    a.jne(spin)?;
    a.inc(qword_ptr(rbx + 0x18))?;
    a.mov(qword_ptr(rbx + 0x48), 0)?;
    a.dec(ecx)?;
    a.jne(rounds)?;
    a.mov(ecx, SPLITS)?;
    a.set_label(&mut splits)?;
    a.lock().add(dword_ptr(rbx + 0x2e), 1)?;
    a.dec(ecx)?;
    a.jne(splits)?;
    a.lock().bts(qword_ptr(rbx + 0x20), bit)?;
    Ok(())
}

/// Loads the stack segment an interrupt returns to, and the IDT.
fn load_idt(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(rbx, DATA + 0x70)?;
    a.mov(eax, 0x10)?;
    a.mov(ss, ax)?;
    a.mov(word_ptr(rbx), 0x0fff)?;
    a.mov(rax, IDT)?;
    a.mov(qword_ptr(rbx + 2), rax)?;
    a.lidt(qword_ptr(rbx))
}

fn first() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let (mut wait, mut seen, mut rang) = (a.create_label(), a.create_label(), a.create_label());
    a.mov(rsp, STACK)?;
    a.mov(rbx, APIC)?;
    a.mov(dword_ptr(rbx + 0xf0), 0x1ff)?;
    a.mov(dword_ptr(rbx + 0x310), 1 << 24)?;
    a.mov(dword_ptr(rbx + 0x300), 0x4500)?;
    a.mov(dword_ptr(rbx + 0x300), 0x4600 | (SECOND >> 12) as u32)?;
    count(&mut a, 0)?;
    a.set_label(&mut wait)?;
    a.pause()?;
    a.mov(rax, qword_ptr(BITS))?;
    a.cmp(rax, 3)?;
    a.jne(wait)?;
    // Rewrite the second vCPU's function, which returns 1 until now.
    a.mov(rbx, FUNCTION + 1)?;
    a.mov(dword_ptr(rbx), 2)?;
    a.set_label(&mut seen)?;
    a.pause()?;
    a.mov(rax, qword_ptr(SEEN))?;
    a.cmp(rax, 2)?;
    a.jne(seen)?;
    // A doorbell's interrupt through the IDT.
    load_idt(&mut a)?;
    a.mov(dx, DOORBELL as u32)?;
    a.mov(al, VECTOR)?;
    a.out(dx, al)?;
    // It waits for STI, whose shadow lets HLT in first, and wakes the vCPU.
    a.set_label(&mut rang)?;
    a.sti()?;
    a.hlt()?;
    a.mov(rax, qword_ptr(RANG))?;
    a.test(rax, rax)?;
    a.je(rang)?;
    a.mov(dx, CONSOLE as u32)?;
    a.mov(al, b'k' as u32)?;
    a.out(dx, al)?;
    power_off(&mut a)?;
    a.assemble(LOAD + ENTRY)
}

fn second() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let mut calling = a.create_label();
    a.mov(rsp, STACK - 0x1000)?;
    a.mov(eax, 1)?;
    a.cpuid()?;
    a.shr(ebx, 16)?;
    a.mov(qword_ptr(SECOND_ID), rbx)?;
    a.mov(eax, 4)?;
    a.xor(ecx, ecx)?;
    a.cpuid()?;
    a.shr(eax, 26)?;
    a.mov(qword_ptr(SECOND_CORES), rax)?;
    count(&mut a, 1)?;
    a.set_label(&mut calling)?;
    a.mov(rax, FUNCTION)?;
    a.call(rax)?;
    a.mov(qword_ptr(SEEN), rax)?;
    a.inc(qword_ptr(RUNS))?;
    a.cmp(rax, 2)?;
    a.jne(calling)?;
    let mut idle = a.create_label();
    a.set_label(&mut idle)?;
    a.hlt()?;
    a.jmp(idle)?;
    a.assemble(SECOND + ENTRY)
}

fn handler() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    a.mov(qword_ptr(RANG), 1)?;
    a.mov(rax, APIC)?;
    a.mov(dword_ptr(rax + 0xb0), 0)?;
    a.iretq()?;
    a.assemble(HANDLER)
}

fn function() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    a.mov(eax, 1)?;
    a.ret()?;
    a.assemble(FUNCTION)
}

/// A 64-bit interrupt gate into `handler` in the flat code segment.
fn gate(handler: u64) -> [u8; 16] {
    let low = (handler & 0xffff) | 8 << 16 | 0x8e00 << 32 | (handler >> 16 & 0xffff) << 48;
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&low.to_le_bytes());
    bytes
}

fn write(image: &mut Vec<u8>, at: u64, bytes: &[u8]) {
    let at = (at - LOAD) as usize;
    if image.len() < at + bytes.len() {
        image.resize(at + bytes.len(), 0);
    }
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// A scratch file for this test.
fn scratch(name: &str, bytes: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("thufur-flat-{}-{name}", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    path
}

fn machine(image: &Path, cpus: u32, log: &Log, gdb: Option<String>) -> Machine {
    Machine::new(Config {
        cpus,
        memory: 16 << 20,
        image: image.to_owned(),
        log: Box::new(log.clone()),
        gdb,
    })
    .unwrap()
}

fn get<T: thufur_vmm::memory::ByteValued>(machine: &Machine, address: u64) -> T {
    machine.ram().read_obj(GuestAddress(address)).unwrap()
}

/// A slow host takes long to translate the guest's first instructions.
fn wait_for_count(machine: &Machine, from: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while get::<u64>(machine, COUNTED) <= from && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn two_vcpus_share_memory_and_code() {
    let mut image = entry(LOAD).unwrap();
    image.extend(first().unwrap());
    long_mode(&mut image);
    write(&mut image, SECOND, &entry(SECOND).unwrap());
    write(&mut image, SECOND + ENTRY, &second().unwrap());
    write(&mut image, HANDLER, &handler().unwrap());
    write(&mut image, FUNCTION, &function().unwrap());
    write(&mut image, IDT + 16 * u64::from(VECTOR), &gate(HANDLER));
    let image = scratch("smp", &image);
    let log = Log::default();
    let machine = machine(&image, 2, &log, None);
    assert_eq!(machine.run().unwrap(), Stop::PowerOff);
    std::fs::remove_file(image).unwrap();

    let total = 2 * u64::from(ROUNDS);
    assert_eq!(get::<u64>(&machine, COUNTED), total, "LOCK INC");
    assert_eq!(get::<u64>(&machine, ADDED), total, "LOCK XADD");
    assert_eq!(get::<u64>(&machine, SWAPPED), total, "LOCK CMPXCHG");
    assert_eq!(get::<u64>(&machine, LOCKED), total, "XCHG's spin lock");
    assert_eq!(get::<u32>(&machine, SPLIT), 2 * SPLITS, "a split lock");
    assert_eq!(
        get::<u32>(&machine, UNALIGNED),
        2 * ROUNDS,
        "a misaligned LOCK ADD"
    );
    assert_eq!(get::<u64>(&machine, SEEN), 2, "the rewritten function");
    assert_eq!(get::<u64>(&machine, RANG), 1, "the doorbell");
    assert_eq!(
        get::<u64>(&machine, SECOND_ID),
        0x102,
        "APIC ID and package"
    );
    assert_eq!(get::<u64>(&machine, SECOND_CORES), 1, "a second core");
    assert_eq!(*log.bytes(), b"k");
}

/// Starts the second vCPU, then flips `WORD` between all zeros and all ones,
/// missing the TLB each time.
fn writer() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let (mut rounds, mut read) = (a.create_label(), a.create_label());
    a.mov(rbx, APIC)?;
    a.mov(dword_ptr(rbx + 0xf0), 0x1ff)?;
    a.mov(dword_ptr(rbx + 0x310), 1 << 24)?;
    a.mov(dword_ptr(rbx + 0x300), 0x4500)?;
    a.mov(dword_ptr(rbx + 0x300), 0x4600 | (SECOND >> 12) as u32)?;
    a.mov(rbx, WORD)?;
    a.mov(ecx, STORES)?;
    a.set_label(&mut rounds)?;
    a.invlpg(byte_ptr(rbx))?;
    a.mov(dword_ptr(rbx), -1)?;
    a.invlpg(byte_ptr(rbx))?;
    a.mov(dword_ptr(rbx), 0)?;
    a.dec(ecx)?;
    a.jne(rounds)?;
    a.mov(qword_ptr(WRITTEN), 1)?;
    a.set_label(&mut read)?;
    a.pause()?;
    a.mov(rax, qword_ptr(WRITTEN))?;
    a.cmp(rax, 2)?;
    a.jne(read)?;
    power_off(&mut a)?;
    a.assemble(LOAD + ENTRY)
}

/// Counts in `TORN` each value of `WORD` that is neither of the writer's,
/// missing the TLB each time.
fn reader() -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let (mut rounds, mut whole, mut idle) = (a.create_label(), a.create_label(), a.create_label());
    a.mov(rbx, WORD)?;
    a.set_label(&mut rounds)?;
    a.invlpg(byte_ptr(rbx))?;
    a.mov(eax, dword_ptr(rbx))?;
    a.lea(edx, dword_ptr(rax + 1))?;
    a.cmp(edx, 1)?;
    a.jbe(whole)?;
    a.inc(qword_ptr(TORN))?;
    a.set_label(&mut whole)?;
    a.mov(rax, qword_ptr(WRITTEN))?;
    a.test(rax, rax)?;
    a.je(rounds)?;
    a.mov(qword_ptr(WRITTEN), 2)?;
    a.set_label(&mut idle)?;
    a.hlt()?;
    a.jmp(idle)?;
    a.assemble(SECOND + ENTRY)
}

#[test]
fn a_tlb_miss_keeps_an_access_whole() {
    let mut image = entry(LOAD).unwrap();
    image.extend(writer().unwrap());
    long_mode(&mut image);
    write(&mut image, SECOND, &entry(SECOND).unwrap());
    write(&mut image, SECOND + ENTRY, &reader().unwrap());
    let image = scratch("whole", &image);
    let machine = machine(&image, 2, &Log::default(), None);
    assert_eq!(machine.run().unwrap(), Stop::PowerOff);
    std::fs::remove_file(image).unwrap();
    assert_eq!(get::<u64>(&machine, TORN), 0);
}

/// Counts to `limit` at `COUNTED` with interrupts on, then powers off.
fn counting(limit: u32) -> Result<Vec<u8>, IcedError> {
    let mut a = CodeAssembler::new(64)?;
    let mut rounds = a.create_label();
    a.mov(rsp, STACK)?;
    a.mov(rbx, APIC)?;
    a.mov(dword_ptr(rbx + 0xf0), 0x1ff)?;
    load_idt(&mut a)?;
    a.sti()?;
    a.mov(ecx, limit)?;
    a.mov(rbx, COUNTED)?;
    a.set_label(&mut rounds)?;
    a.inc(qword_ptr(rbx))?;
    a.dec(ecx)?;
    a.jne(rounds)?;
    power_off(&mut a)?;
    a.assemble(LOAD + ENTRY)
}

#[test]
fn a_saved_machine_continues_in_a_new_one() {
    // Several times what a vCPU counts before the save.
    const LIMIT: u32 = 500_000_000;
    let mut image = entry(LOAD).unwrap();
    image.extend(counting(LIMIT).unwrap());
    write(&mut image, IDT + 16 * u64::from(VECTOR), &gate(HANDLER));
    write(&mut image, HANDLER, &handler().unwrap());
    long_mode(&mut image);
    let image = scratch("save", &image);
    let state = scratch("state", &[]);
    let log = Log::default();
    let saved = machine(&image, 1, &log, None);
    let control = saved.control();
    thread::scope(|scope| {
        let running = scope.spawn(|| saved.run().unwrap());
        wait_for_count(&saved, 0);
        control.pause().unwrap();
        // Devices go on working while the vCPUs are stopped.
        saved.interrupt(VECTOR as u8);
        control.save(state.clone()).unwrap();
        control.quit().unwrap();
        assert_eq!(running.join().unwrap(), Stop::Requested);
    });
    let at = get::<u64>(&saved, COUNTED);
    assert!(0 < at && at < u64::from(LIMIT), "saved in mid-run: {at}");
    assert_eq!(get::<u64>(&saved, RANG), 0);

    let restored = machine(&image, 1, &log, None);
    restored.restore(&state).unwrap();
    assert_eq!(get::<u64>(&restored, COUNTED), at);
    assert_eq!(restored.run().unwrap(), Stop::PowerOff);
    assert_eq!(get::<u64>(&restored, COUNTED), u64::from(LIMIT));
    assert_eq!(get::<u64>(&restored, RANG), 1);
    std::fs::remove_file(image).unwrap();
    std::fs::remove_file(state).unwrap();
}

/// The format 1 state of [`a_saved_machine_continues_in_a_new_one`], saved
/// in mid-count from the image beside it, which every later build restores
/// and goes on counting; that test runs its own count to the end.
#[test]
fn a_format_1_machine_continues() {
    const SAVED: u64 = 45_282_686;
    let fixture = paths::root().join("tests/formats/1/flat");
    let restored = machine(&fixture.join("counting.img"), 1, &Log::default(), None);
    restored.restore(&fixture.join("run.vmstate")).unwrap();
    assert_eq!(get::<u64>(&restored, COUNTED), SAVED);
    let control = restored.control();
    thread::scope(|scope| {
        let running = scope.spawn(|| restored.run().unwrap());
        wait_for_count(&restored, SAVED);
        control.quit().unwrap();
        assert_eq!(running.join().unwrap(), Stop::Requested);
    });
    let at = get::<u64>(&restored, COUNTED);
    assert!(SAVED < at && at < 2_000_000_000, "counted on to {at}");
}

#[test]
fn a_debugger_stops_steps_and_lets_the_guest_finish() {
    let mut a = CodeAssembler::new(16).unwrap();
    let mut target = a.create_label();
    a.mov(ax, (COUNTED >> 4) as u32).unwrap();
    a.fninit().unwrap();
    a.fld1().unwrap();
    a.set_label(&mut target).unwrap();
    a.mov(ds, ax).unwrap();
    a.nop().unwrap();
    a.mov(word_ptr(0), 0x5678).unwrap();
    power_off(&mut a).unwrap();
    let result = a
        .assemble_options(LOAD, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS)
        .unwrap();
    let breakpoint = result.label_ip(&target).unwrap();
    let image = scratch("gdb", &result.inner.code_buffer);

    let port = 40000 + (std::process::id() % 20000) as u16;
    let log = Log::default();
    let machine = machine(&image, 1, &log, Some(format!("tcp:127.0.0.1:{port}")));
    thread::scope(|scope| {
        let running = scope.spawn(|| machine.run().unwrap());
        let mut client = Client::connect(port);
        assert_eq!(client.ask("?"), "T05thread:1;");
        assert_eq!(client.rip(), LOAD, "stopped before the first instruction");
        assert_eq!(client.ask(&format!("Z0,{breakpoint:x},1")), "OK");
        assert_eq!(client.ask("c"), "T05thread:1;");
        assert_eq!(client.rip(), breakpoint);
        client.check_registers();
        assert_eq!(client.ask(&format!("z0,{breakpoint:x},1")), "OK");
        assert_eq!(client.ask("s"), "T05thread:1;");
        assert_ne!(client.rip(), breakpoint);
        let code = client.ask(&format!("m{:x},2", LOAD));
        assert_eq!(code, "b800", "the first instruction's bytes");
        assert_eq!(client.ask(&format!("M{COUNTED:x},1:7f")), "OK");
        assert_eq!(client.ask(&format!("m{COUNTED:x},1")), "7f");
        assert_eq!(client.ask("c"), "W00");
        assert_eq!(running.join().unwrap(), Stop::PowerOff);
    });
    assert_eq!(get::<u64>(&machine, COUNTED), 0x5678);
    std::fs::remove_file(image).unwrap();
}
