//! Expected results and defined flags come from the instruction manuals.
//! The guest records them in flat 64-bit mode so partial writes remain visible.
mod common;

use iced_x86::code_asm::*;
use thufur_translator::Ram;
use thufur_x86::X86;

const CODE: u64 = 0x2000;
const OUT: u64 = 0x2_0000;
const DATA: u64 = 0x3_0000;
/// A copy's source and destination, which cross a page.
const SOURCE: u64 = 0x4_0f00;
const DESTINATION: u64 = 0x6_0e00;
const COPIED: u64 = 5000;
/// The whole 64-bit address space remains at the start of this fill.
const FILLED: u64 = 0;
const TEXT: u64 = 0x9_0000;
const STACK: u64 = 0xf_0000;

const CF: u64 = 1;
const ZF: u64 = 1 << 6;
const SF: u64 = 1 << 7;
const OF: u64 = 1 << 11;

/// Each checked value and what it is.
type Expected = Vec<(u64, &'static str)>;

/// Code that stores checked values in order at [`OUT`], with what each
/// should be.
struct Checks {
    a: CodeAssembler,
    expected: Expected,
}

impl Checks {
    fn check(&mut self, register: AsmRegister64, value: u64, what: &'static str) {
        let at = OUT + 8 * self.expected.len() as u64;
        self.a.mov(qword_ptr(at), register).unwrap();
        self.expected.push((value, what));
    }

    /// The arithmetic flags in `mask`, through PUSHFQ.
    fn flags(&mut self, mask: u64, value: u64, what: &'static str) {
        self.a.pushfq().unwrap();
        self.a.pop(r15).unwrap();
        self.a.and(r15, mask as i32).unwrap();
        self.check(r15, value, what);
    }
}

fn program() -> Result<(Vec<u8>, Expected), IcedError> {
    let mut c = Checks {
        a: CodeAssembler::new(64)?,
        expected: Vec::new(),
    };

    // Narrow writes.
    c.a.mov(rax, 0x1122_3344_5566_7788u64)?;
    c.a.mov(al, 0x99)?;
    c.a.mov(ah, 0xaa)?;
    c.a.add(ax, 0x0101)?;
    c.check(rax, 0x1122_3344_5566_ab9a, "AL, AH and AX writes");
    c.a.mov(eax, 0xffff_ffffu32)?;
    c.a.inc(ax)?;
    c.check(rax, 0xffff_0000, "a 16-bit INC");
    c.flags(ZF | OF, ZF, "its flags");

    // Extensions.
    c.a.mov(ecx, 0x8000_0080u32)?;
    c.a.movsx(edx, cl)?;
    c.check(rdx, 0xffff_ff80, "MOVSX to 32 bits");
    c.a.movsxd(rdi, ecx)?;
    c.check(rdi, 0xffff_ffff_8000_0080, "MOVSXD");
    c.a.movzx(esi, cx)?;
    c.check(rsi, 0x80, "MOVZX");

    // Carry chains.
    c.a.mov(rax, -1i64)?;
    c.a.mov(edx, 1)?;
    c.a.add(rax, 1)?;
    c.a.adc(rdx, 0)?;
    c.check(rdx, 2, "ADC");
    c.a.xor(ebx, ebx)?;
    c.a.mov(ecx, 5)?;
    c.a.sub(rbx, 1)?;
    c.a.sbb(rcx, 2)?;
    c.check(rcx, 2, "SBB");
    c.flags(CF | ZF, 0, "SBB's flags");

    // NEG and NOT.
    c.a.mov(eax, 5)?;
    c.a.neg(eax)?;
    c.check(rax, 0xffff_fffb, "NEG");
    c.flags(CF | SF, CF | SF, "NEG's flags");
    c.a.not(al)?;
    c.check(rax, 0xffff_ff04, "an 8-bit NOT");

    // Shifts.
    c.a.mov(eax, 0x1234)?;
    c.a.xor(ecx, ecx)?;
    c.a.stc()?;
    c.a.shl(eax, cl)?;
    c.flags(CF, CF, "a zero CL count keeps CF");
    c.a.mov(cl, 33)?;
    c.a.shl(eax, cl)?;
    c.check(rax, 0x2468, "a CL count masked to 1");
    c.a.mov(eax, 0x81)?;
    c.a.shl(al, 1)?;
    c.check(rax, 0x02, "SHL of AL by 1");
    c.flags(CF | OF, CF | OF, "its CF and OF");
    c.a.mov(eax, -8i32)?;
    c.a.mov(cl, 2)?;
    c.a.sar(eax, cl)?;
    c.check(rax, 0xffff_fffe, "SAR by CL");
    c.a.mov(dx, 0x1234)?;
    c.a.mov(word_ptr(DATA + 24), dx)?;
    c.a.shl(word_ptr(DATA + 24), 4)?;
    c.a.movzx(edx, word_ptr(DATA + 24))?;
    c.check(rdx, 0x2340, "a 16-bit SHL in memory");
    c.a.mov(rax, 1u64 << 63)?;
    c.a.shld(rax, rdx, 1)?;
    c.check(rax, 0, "a 64-bit SHLD");
    c.flags(CF | OF | ZF, CF | OF | ZF, "SHLD shifts bit 63 into CF");

    // Rotates.
    c.a.xor(ebx, ebx)?;
    c.a.mov(eax, 0x8000_0001u32)?;
    c.a.rol(eax, 1)?;
    c.check(rax, 3, "ROL");
    c.flags(
        CF | OF | ZF,
        CF | OF | ZF,
        "ROL's CF and OF, and the ZF it keeps",
    );
    c.a.ror(eax, 1)?;
    c.check(rax, 0x8000_0001, "ROR");
    c.flags(CF | OF, CF | OF, "ROR's CF and OF");
    c.a.mov(eax, 0x81)?;
    c.a.rol(al, 4)?;
    c.check(rax, 0x18, "an 8-bit ROL");
    c.a.mov(eax, 1)?;
    c.a.mov(cl, 63)?;
    c.a.ror(rax, cl)?;
    c.check(rax, 2, "ROR by CL");

    // Multiplication.
    c.a.mov(rax, -1i64)?;
    c.a.mov(ecx, 2)?;
    c.a.mul(rcx)?;
    c.check(rax, 0xffff_ffff_ffff_fffe, "MUL's low half");
    c.check(rdx, 1, "MUL's high half");
    c.flags(CF | OF, CF | OF, "MUL's flags");
    c.a.mov(rax, -1i64)?;
    c.a.imul(rcx)?;
    c.check(rdx, u64::MAX, "IMUL's high half");
    c.flags(CF | OF, 0, "IMUL's flags");
    c.a.mov(eax, 200)?;
    c.a.mov(cl, 3)?;
    c.a.mul(cl)?;
    c.check(rax, 0x258, "an 8-bit MUL");
    c.a.mov(eax, 0x8000_0000u32)?;
    c.a.mov(ecx, 4)?;
    c.a.mul(ecx)?;
    c.check(rdx, 2, "a 32-bit MUL's high half");
    c.check(rax, 0, "and its low half");

    // Division.
    c.a.mov(edx, 1)?;
    c.a.xor(eax, eax)?;
    c.a.mov(ecx, 3)?;
    c.a.div(rcx)?;
    c.check(rax, 0x5555_5555_5555_5555, "a 128-bit DIV's quotient");
    c.check(rdx, 1, "and remainder");
    c.a.mov(rdx, -1i64)?;
    c.a.mov(rax, -7i64)?;
    c.a.mov(ecx, 2)?;
    c.a.idiv(rcx)?;
    c.check(rax, -3i64 as u64, "a 128-bit IDIV's quotient");
    c.check(rdx, u64::MAX, "and remainder");
    c.a.xor(edx, edx)?;
    c.a.mov(eax, 100)?;
    c.a.mov(ecx, 7)?;
    c.a.div(ecx)?;
    c.check(rax, 14, "a 32-bit DIV");
    c.check(rdx, 2, "and its remainder");
    c.a.mov(eax, 0xff9c)?;
    c.a.mov(cl, 7)?;
    c.a.idiv(cl)?;
    c.check(rax, 0xfef2, "an 8-bit IDIV into AL and AH");
    c.a.mov(edx, 1)?;
    c.a.xor(eax, eax)?;
    c.a.mov(ecx, 3)?;
    c.a.div(cx)?;
    c.check(rax, 0x5555, "a 16-bit DIV");

    // Bits.
    c.a.mov(eax, 0x10)?;
    c.a.bt(eax, 4)?;
    c.flags(CF, CF, "BT");
    c.a.bts(eax, 0)?;
    c.flags(CF, 0, "BTS's old bit");
    c.a.btr(eax, 4)?;
    c.a.btc(eax, 1)?;
    c.check(rax, 3, "BTS, BTR and BTC");
    c.a.mov(ecx, 70)?;
    c.a.bts(qword_ptr(DATA), rcx)?;
    c.a.mov(rdx, qword_ptr(DATA + 8))?;
    c.check(rdx, 0x40, "BTS beyond a memory operand");
    c.a.mov(ecx, 0xf0)?;
    c.a.bsf(eax, ecx)?;
    c.a.bsr(edx, ecx)?;
    c.check(rax, 4, "BSF");
    c.check(rdx, 7, "BSR");
    c.a.mov(eax, 0x1234)?;
    c.a.xor(ecx, ecx)?;
    c.a.bsf(eax, ecx)?;
    c.check(rax, 0x1234, "BSF of zero");
    c.flags(ZF, ZF, "and its ZF");

    // Exchanges.
    c.a.mov(eax, 1)?;
    c.a.mov(ecx, 2)?;
    c.a.xadd(eax, ecx)?;
    c.check(rax, 3, "XADD's sum");
    c.check(rcx, 1, "and the old value");
    c.a.mov(dword_ptr(DATA + 16), 5)?;
    c.a.mov(rax, 0x1_0000_0005u64)?;
    c.a.mov(ecx, 9)?;
    c.a.cmpxchg(dword_ptr(DATA + 16), ecx)?;
    c.check(rax, 0x1_0000_0005, "a matching 32-bit CMPXCHG leaves RAX");
    c.flags(ZF, ZF, "and sets ZF");
    c.a.cmpxchg(dword_ptr(DATA + 16), ecx)?;
    c.check(rax, 9, "a failing one loads EAX");
    c.a.mov(ebx, 7)?;
    c.a.xchg(ebx, ecx)?;
    c.check(rbx, 9, "XCHG");
    // Locked accesses misaligned within 16 bytes keep the bytes around.
    c.a.mov(qword_ptr(DATA + 0x20), -1)?;
    c.a.mov(qword_ptr(DATA + 0x28), -1)?;
    c.a.mov(dword_ptr(DATA + 0x26), 5)?;
    c.a.mov(eax, 5)?;
    c.a.mov(ecx, 0x1234_5678)?;
    c.a.lock().cmpxchg(dword_ptr(DATA + 0x26), ecx)?;
    c.flags(ZF, ZF, "a misaligned locked CMPXCHG's match");
    c.a.mov(ebx, 2)?;
    c.a.lock().xadd(dword_ptr(DATA + 0x22), ebx)?;
    c.check(rbx, 0xffff_ffff, "a misaligned locked XADD's old value");
    c.a.mov(rdx, qword_ptr(DATA + 0x20))?;
    c.check(
        rdx,
        0x5678_0000_0001_ffff,
        "the bytes the locked accesses wrote",
    );
    c.a.mov(rdx, qword_ptr(DATA + 0x28))?;
    c.check(rdx, 0xffff_ffff_ffff_1234, "and those after them");
    // Locked arithmetic, logic and bit changes are one atomic access each,
    // whose flags come from the old value.
    c.a.mov(dword_ptr(DATA + 0x40), 0x7fff_fff0)?;
    c.a.mov(eax, 0x10)?;
    c.a.lock().add(dword_ptr(DATA + 0x40), eax)?;
    c.flags(CF | ZF | SF | OF, SF | OF, "a locked ADD's overflow");
    c.a.lock().sub(dword_ptr(DATA + 0x40), 1)?;
    c.flags(CF | ZF | SF | OF, OF, "a locked SUB's");
    c.a.mov(word_ptr(DATA + 0x48), 0)?;
    c.a.stc()?;
    c.a.lock().dec(word_ptr(DATA + 0x48))?;
    c.flags(CF | ZF | SF, CF | SF, "a locked 16-bit DEC's, keeping CF");
    c.a.mov(qword_ptr(DATA + 0x50), -1)?;
    c.a.clc()?;
    c.a.lock().inc(qword_ptr(DATA + 0x50))?;
    c.flags(CF | ZF | SF, ZF, "a locked 64-bit INC's");
    c.a.lock().and(byte_ptr(DATA + 0x40), 0x0f)?;
    c.a.lock().and(byte_ptr(DATA + 0x40), 0x30)?;
    c.flags(CF | ZF | SF | OF, ZF, "a locked 8-bit AND's");
    c.a.mov(ecx, 0x8000_0000u32)?;
    c.a.lock().or(dword_ptr(DATA + 0x40), ecx)?;
    c.flags(ZF | SF, SF, "a locked OR's");
    c.a.lock().xor(dword_ptr(DATA + 0x40), -1)?;
    c.a.cmp(eax, eax)?;
    c.a.lock().not(word_ptr(DATA + 0x40))?;
    c.flags(ZF, ZF, "a locked NOT keeps the flags");
    c.a.lock().bts(dword_ptr(DATA + 0x40), 3)?;
    c.flags(CF, 0, "a locked BTS's old bit");
    c.a.lock().btr(dword_ptr(DATA + 0x40), 8)?;
    c.flags(CF, CF, "a locked BTR's");
    c.a.mov(ecx, 33)?;
    c.a.lock().btc(dword_ptr(DATA + 0x40), ecx)?;
    c.a.mov(rdx, qword_ptr(DATA + 0x40))?;
    c.check(rdx, 0x2_0000_fe08, "the locked changes");
    c.a.mov(rbx, 0x1122_3344_5566_7788u64)?;
    c.a.xchg(qword_ptr(DATA + 0x50), rbx)?;
    c.check(rbx, 0, "XCHG with memory's old value");
    c.a.mov(ebx, 5)?;
    c.a.xchg(dword_ptr(DATA + 0x50), ebx)?;
    c.check(
        rbx,
        0x5566_7788,
        "a 32-bit one, which clears the upper half",
    );
    c.a.mov(cl, 0xff)?;
    c.a.lock().xadd(byte_ptr(DATA + 0x50), cl)?;
    c.flags(CF | ZF, CF, "a locked 8-bit XADD's carry");
    c.a.mov(rdx, qword_ptr(DATA + 0x50))?;
    c.check(rdx, 0x1122_3344_0000_0004, "and its sum");
    // LEA and addresses wrap at their sizes, scaled indexes too.
    c.a.mov(rcx, 0xffff_ffff_ffff_fff0u64)?;
    c.a.mov(rdx, 0x4000_0000_0000_0001u64)?;
    c.a.lea(eax, ptr(rcx + rdx * 4 + 8))?;
    c.check(rax, 0xffff_fffc, "a 32-bit LEA of 64-bit registers");
    c.a.lea(rax, ptr(rcx + rdx * 4 + 8))?;
    c.check(rax, 0xffff_ffff_ffff_fffc, "a 64-bit one");
    c.a.mov(edx, 0x10)?;
    c.a.lea(eax, ptr(ecx + edx * 2 - 4))?;
    c.check(rax, 0xc, "a 32-bit LEA of a 32-bit address");
    c.a.mov(ecx, -1i32)?;
    c.a.lea(rax, ptr(ecx + 1))?;
    c.check(rax, 0, "a 64-bit LEA of a 32-bit address");
    c.a.mov(rcx, 0x1_ffff_8000u64)?;
    c.a.lea(ax, ptr(rcx + rdx * 8 - 1))?;
    c.check(rax, 0x807f, "a 16-bit LEA");
    c.a.mov(qword_ptr(DATA + 0x60), 0x5a5a)?;
    c.a.mov(ecx, 0xffff_ff00u32)?;
    c.a.mov(edx, (DATA + 0x160) as u32)?;
    c.a.mov(rax, qword_ptr(ecx + edx))?;
    c.check(rax, 0x5a5a, "a load at a 32-bit address that wraps");

    // Conditions.
    c.a.mov(eax, 1)?;
    c.a.mov(ecx, 2)?;
    c.a.cmp(eax, ecx)?;
    c.a.cmovl(eax, ecx)?;
    c.check(rax, 2, "a taken CMOVL");
    c.a.mov(rdx, 0xffff_ffff_0000_0003u64)?;
    c.a.cmp(eax, ecx)?;
    c.a.cmovg(edx, ecx)?;
    c.check(rdx, 3, "an untaken 32-bit CMOVG clears the upper half");
    c.a.mov(ebx, 0x100)?;
    c.a.cmp(eax, ecx)?;
    c.a.sete(bl)?;
    c.check(rbx, 0x101, "SETE");

    // Sign extensions and BSWAP.
    c.a.mov(eax, 0x80)?;
    c.a.cbw()?;
    c.check(rax, 0xff80, "CBW");
    c.a.cwde()?;
    c.a.cdqe()?;
    c.check(rax, -128i64 as u64, "CWDE and CDQE");
    c.a.cqo()?;
    c.check(rdx, u64::MAX, "CQO");
    c.a.mov(eax, 0x1122_3344)?;
    c.a.bswap(eax)?;
    c.check(rax, 0x4433_2211, "BSWAP");

    // Single flags.
    c.a.stc()?;
    c.a.lahf()?;
    c.a.movzx(eax, ah)?;
    c.a.and(eax, 3)?;
    c.check(rax, 3, "LAHF");
    c.a.mov(ah, 0x40)?;
    c.a.sahf()?;
    c.flags(ZF | CF, ZF, "SAHF");
    c.a.cmc()?;
    c.flags(CF, CF, "CMC");
    c.a.clc()?;
    c.flags(CF, 0, "CLC");

    // An indirect jump.
    let mut target = c.a.create_label();
    c.a.lea(rax, ptr(target))?;
    c.a.mov(ebx, 1)?;
    c.a.jmp(rax)?;
    c.a.mov(ebx, 2)?;
    c.a.set_label(&mut target)?;
    c.check(rbx, 1, "an indirect JMP");

    // Counter tests on the whole of ECX and RCX. The assembler leaves out
    // JECXZ in 64-bit code, so it is spelled out, past the 3-byte OR after it.
    let jecxz = [0x67, 0xe3, 3];
    let mut wide = c.a.create_label();
    c.a.xor(eax, eax)?;
    c.a.mov(ecx, 0x1_0000)?;
    c.a.db(&jecxz)?;
    c.a.or(eax, 1)?;
    c.a.mov(rcx, 0x1_0000_0000u64)?;
    c.a.jrcxz(wide)?;
    c.a.or(eax, 2)?;
    c.a.set_label(&mut wide)?;
    c.a.db(&jecxz)?;
    c.a.or(eax, 4)?;
    c.check(rax, 3, "JECXZ and JRCXZ above CX");

    // Strings.
    c.a.mov(esi, SOURCE as u32)?;
    c.a.mov(edi, DESTINATION as u32)?;
    c.a.mov(ecx, COPIED as u32)?;
    c.a.rep().movsb()?;
    c.check(rcx, 0, "REP MOVSB's count");
    c.check(rdi, DESTINATION + COPIED, "and destination");
    c.a.mov(esi, DATA as u32 + 0x100)?;
    c.a.mov(edi, DATA as u32 + 0x101)?;
    c.a.mov(byte_ptr(DATA + 0x100), 0x5a)?;
    c.a.mov(ecx, 16)?;
    c.a.rep().movsb()?;
    c.a.mov(rdx, qword_ptr(DATA + 0x109))?;
    c.check(
        rdx,
        0x5a5a_5a5a_5a5a_5a5a,
        "an overlapping copy repeats its byte",
    );
    c.a.mov(edi, FILLED as u32)?;
    c.a.mov(rax, 0x0102_0304_0506_0708u64)?;
    c.a.mov(ecx, 600)?;
    c.a.rep().stosq()?;
    c.a.mov(rdx, qword_ptr(FILLED + 8 * 599))?;
    c.check(rdx, 0x0102_0304_0506_0708, "REP STOSQ");
    c.a.std()?;
    c.a.mov(esi, TEXT as u32 + 2)?;
    c.a.lodsb()?;
    c.a.cld()?;
    c.a.movzx(eax, al)?;
    c.check(rax, u64::from(b'l'), "a backward LODSB");
    c.check(rsi, TEXT + 1, "and its step");
    c.a.mov(edi, TEXT as u32)?;
    c.a.xor(eax, eax)?;
    c.a.mov(rcx, -1i64)?;
    c.a.repne().scasb()?;
    c.a.not(rcx)?;
    c.a.dec(rcx)?;
    c.check(rcx, 5, "REPNE SCASB's length");
    c.a.mov(esi, TEXT as u32 + 0x10)?;
    c.a.mov(edi, TEXT as u32 + 0x20)?;
    c.a.mov(ecx, 6)?;
    c.a.repe().cmpsb()?;
    c.check(rcx, 2, "REPE CMPSB stops after a mismatch");
    c.flags(ZF | CF, CF, "with the mismatch's flags");
    c.check(rsi, TEXT + 0x14, "and its step");

    // POPCNT, CRC32, the double compare-exchanges and CPUID.
    c.a.mov(rax, 0xf0f0_0000_0000_0001u64)?;
    c.a.popcnt(rdx, rax)?;
    c.check(rdx, 9, "POPCNT");
    c.a.xor(eax, eax)?;
    c.a.popcnt(dx, ax)?;
    c.flags(ZF | CF, ZF, "POPCNT of zero sets only ZF");
    c.a.mov(rax, u64::from_le_bytes(*b"12345678"))?;
    c.a.mov(qword_ptr(DATA + 0x200), rax)?;
    c.a.mov(byte_ptr(DATA + 0x208), i32::from(b'9'))?;
    c.a.mov(ecx, -1i32)?;
    c.a.crc32(rcx, qword_ptr(DATA + 0x200))?;
    c.a.crc32(ecx, byte_ptr(DATA + 0x208))?;
    c.a.not(ecx)?;
    c.check(rcx, 0xe306_9283, "CRC32's CRC-32C");
    c.a.mov(rax, qword_ptr(DATA + 0x200))?;
    c.a.mov(qword_ptr(DATA + 0x210), rax)?;
    c.a.mov(qword_ptr(DATA + 0x218), 5)?;
    c.a.mov(edx, 5)?;
    c.a.mov(ebx, 0x11)?;
    c.a.mov(ecx, 0x22)?;
    c.a.cmpxchg16b(xmmword_ptr(DATA + 0x210))?;
    c.flags(ZF, ZF, "CMPXCHG16B's match");
    c.a.mov(rdx, qword_ptr(DATA + 0x218))?;
    c.check(rdx, 0x22, "stores RCX:RBX");
    c.a.xor(eax, eax)?;
    c.a.cmpxchg8b(qword_ptr(DATA + 0x210))?;
    c.flags(ZF, 0, "CMPXCHG8B's mismatch");
    c.check(rax, 0x11, "loads EDX:EAX");
    c.a.xor(eax, eax)?;
    c.a.cpuid()?;
    c.check(
        rbx,
        u64::from(u32::from_le_bytes(*b"Genu")),
        "CPUID's vendor",
    );
    c.a.mov(eax, 1)?;
    c.a.cpuid()?;
    c.check(
        rcx,
        0x37d8_3203,
        "CPUID's SSE3 to SSE4.2, AVX, FMA, F16C, MOVBE, XSAVE and AES",
    );
    c.check(
        rdx,
        0x078b_fbfd,
        "CPUID's x87, TSC, APIC and the rest of leaf 1",
    );
    c.a.mov(eax, 7)?;
    c.a.xor(ecx, ecx)?;
    c.a.cpuid()?;
    c.check(rdx, 1 << 29, "CPUID's IA32_ARCH_CAPABILITIES");
    c.check(rbx, 0x128, "CPUID's BMI1, AVX2 and BMI2");
    c.a.mov(eax, 0xd)?;
    c.a.xor(ecx, ecx)?;
    c.a.cpuid()?;
    c.check(rax, 7, "CPUID's XCR0 bits");
    c.check(rbx, 576, "CPUID's XSAVE area with the x87 alone enabled");
    c.check(rcx, 832, "CPUID's largest XSAVE area");
    c.a.mov(eax, 0xd)?;
    c.a.mov(ecx, 2)?;
    c.a.cpuid()?;
    c.check(rax, 256, "CPUID's size of the upper halves");
    c.check(rbx, 576, "CPUID's offset of them");
    c.a.mov(eax, 0x8000_0001u32)?;
    c.a.cpuid()?;
    c.check(rcx, 0x121, "CPUID's LZCNT");
    c.a.mov(ecx, 0x10a)?;
    c.a.rdmsr()?;
    c.check(rax, 0x0c10_e171, "no speculative-execution flaws");
    c.a.mov(ecx, 0x3a)?;
    c.a.rdmsr()?;
    c.check(rax, 1, "IA32_FEATURE_CONTROL locked with VMX disabled");
    c.a.mov(eax, 0x8000_0002u32)?;
    c.a.cpuid()?;
    c.check(
        rax,
        u64::from(u32::from_le_bytes(*b"Test")),
        "CPUID's brand",
    );
    c.a.mov(rbx, DATA + 0x100)?;
    c.a.mov(byte_ptr(rbx + 0x34), 0x5a)?;
    c.a.mov(rax, 0x1111_1111_1111_1134u64)?;
    c.a.xlatb()?;
    c.a.prefetchw(byte_ptr(rbx))?;
    c.check(rax, 0x1111_1111_1111_115a, "XLAT, indexed by AL alone");
    // BMI1, BMI2, LZCNT and MOVBE on what the corpus seldom reaches.
    c.a.mov(rax, 0xffff_ffff_ffff_0000u64)?;
    c.a.tzcnt(cx, ax)?;
    c.a.movzx(ecx, cx)?;
    c.check(rcx, 16, "a 16-bit TZCNT of zero");
    c.a.tzcnt(cx, ax)?;
    c.flags(CF | ZF, CF, "its flags");
    c.a.tzcnt(rcx, rax)?;
    c.check(rcx, 16, "a 64-bit TZCNT");
    c.a.lzcnt(rcx, rax)?;
    c.flags(CF | ZF, ZF, "a 64-bit LZCNT's flags");
    c.a.mov(eax, 0x10)?;
    c.a.lzcnt(cx, ax)?;
    c.a.movzx(ecx, cx)?;
    c.check(rcx, 11, "a 16-bit LZCNT");
    c.a.lzcnt(rcx, rax)?;
    c.check(rcx, 59, "a 64-bit LZCNT");
    c.a.mov(rax, 0x0123_4567_89ab_cdefu64)?;
    c.a.mov(rbx, DATA + 0x200)?;
    c.a.movbe(qword_ptr(rbx), rax)?;
    c.a.mov(rcx, qword_ptr(rbx))?;
    c.check(rcx, 0xefcd_ab89_6745_2301, "MOVBE to memory");
    c.a.movbe(ecx, dword_ptr(rbx))?;
    c.check(rcx, 0x0123_4567, "a 32-bit MOVBE from memory");
    c.a.movbe(cx, word_ptr(rbx + 6))?;
    c.check(rcx, 0x0123_cdef, "a 16-bit MOVBE, which keeps the rest");
    c.a.mov(rcx, 0xf0_0000_0000u64)?;
    c.a.blsr(rdx, rcx)?;
    c.check(rdx, 0xe0_0000_0000, "a 64-bit BLSR");
    c.a.blsi(rdx, rcx)?;
    c.check(rdx, 0x10_0000_0000, "a 64-bit BLSI");
    c.a.blsmsk(rdx, rcx)?;
    c.check(rdx, 0x1f_ffff_ffff, "a 64-bit BLSMSK");
    c.a.mov(edx, 0x2818)?;
    c.a.bextr(rdx, rax, rdx)?;
    c.check(rdx, 0x01_2345_6789, "a 64-bit BEXTR");
    c.a.mov(edx, 0xff40)?;
    c.a.bextr(rdx, rax, rdx)?;
    c.flags(CF | ZF | OF, ZF, "BEXTR beyond the operand");
    c.a.mov(edx, 64)?;
    c.a.bzhi(rcx, rax, rdx)?;
    c.flags(CF | ZF | SF | OF, CF, "BZHI beyond the operand");
    c.check(rcx, 0x0123_4567_89ab_cdef, "which it keeps");
    // A rotate's flags are merged only where something reads them: here a
    // load that may fault comes first, and then PUSHFQ.
    c.a.mov(rax, 0x8000_0000_0000_0001u64)?;
    c.a.xor(ecx, ecx)?;
    c.a.rol(rax, 1)?;
    c.a.mov(rdx, qword_ptr(DATA))?;
    c.flags(
        CF | ZF | OF,
        CF | ZF | OF,
        "ROL's CF and OF beside the ZF before it, across a load",
    );
    c.check(rax, 3, "ROL by one");
    // Without a shadow stack RDSSP is a no-operation.
    c.a.mov(rax, 0x1234u64)?;
    c.a.rdsspq(rax)?;
    c.check(rax, 0x1234, "RDSSPQ, which leaves its register");
    c.a.hlt()?;
    let expected = c.expected;
    Ok((c.a.assemble(CODE)?, expected))
}

#[test]
fn integer_instructions_match_the_manuals() {
    let (code, expected) = program().unwrap();
    let mut ram = Ram::new(1 << 20).unwrap();
    let memory = ram.as_mut_slice();
    memory[CODE as usize..][..code.len()].copy_from_slice(&code);
    for index in 0..COPIED {
        memory[(SOURCE + index) as usize] = (index * 7 % 251) as u8;
    }
    memory[TEXT as usize..][..6].copy_from_slice(b"hello\0");
    memory[TEXT as usize + 0x10..][..6].copy_from_slice(b"abcdef");
    memory[TEXT as usize + 0x20..][..6].copy_from_slice(b"abcxef");
    let frontend = X86 {
        brand: "Test CPU".into(),
        ..X86::default()
    };
    common::run(&mut ram, frontend, 1 << 20, |state| {
        (state.rip, state.regs[4]) = (CODE, STACK)
    });

    let memory = ram.as_slice();
    for (index, &(value, what)) in expected.iter().enumerate() {
        let at = OUT as usize + 8 * index;
        let stored = u64::from_le_bytes(memory[at..at + 8].try_into().unwrap());
        assert_eq!(stored, value, "{what}: {stored:#x}, not {value:#x}");
    }
    let (source, destination) = (SOURCE as usize, DESTINATION as usize);
    assert_eq!(
        memory[source..][..COPIED as usize],
        memory[destination..][..COPIED as usize],
        "the copy"
    );
}
