//! The x86 side of the translator's [`Frontend`]: the mode key, page walks,
//! exception and interrupt delivery, the dispatcher's system operations and
//! the translation of a block.
use crate::{
    AVX, BASE_SHIFT, CHANGE_MXCSR, CHANGE_TRAP, CODE32, CPUID, CR0_EM, CR0_MP, CR0_TS, CR4_OSFXSR,
    CR4_PCE, CR4_TSD, DECIMAL, ELEMENTS, EMULATION, ENTER, EXCHANGE16, EXTENDED_CONTROL, FAR,
    FETCH, FLAT, FXRSTOR, FXSAVE, FXSR, HALT, INSPECT, INT, INTO, IRET, LIMIT, LMSW, LOAD_GDT,
    LOAD_IDT, LOAD_POINTER, LOAD_SEGMENT, LONG_MODE, Lower, MONITOR, OF, PAGE, POP_SEGMENT, POPF,
    PORT, PROTECTED, RDPMC, READ_MSR, REPEAT, RETF, RETRY, SEGMENT_TABLE, SHADOW, SHUTDOWN,
    SHUTDOWN_STOP, SIMD_TRAPS, SINGLE_STEP, STACK32, STORE_GDT, STORE_IDT, SUPERVISOR_TLB, SYSCALL,
    SYSENTER, SYSEXIT, SYSRET, State, TASK_SWITCHED, TIME_STAMP_DISABLE, TRAP, USER_TLB, V3,
    VERIFY, VIRTUAL, WAITING, WRITE_CONTROL, WRITE_MSR, X86, X87_ENVIRONMENT, XRSTOR, XSAVE, apic,
    arithmetic, avx, control, cpuid, far, fpu, interrupt, legacy, msr, ports, reg_offset,
    segment::{self, CS, DS, ES, LONG, SS, cpl},
    string,
    system::{self, IF, Raised, VM},
    task, x87,
};
use iced_x86::{Decoder, DecoderError, DecoderOptions, Instruction, InstructionInfoFactory};
use std::mem::offset_of;
use thufur_translator::{
    Access, Environment, Error, Frontend, Mapping, Memory,
    ir::{Block, Exit, Type},
};

impl X86 {
    /// Runs system `operation`, which leaves RIP at the instruction's
    /// boundary where it faults; returns whether address translation
    /// changed.
    fn operate(&self, state: &mut State, memory: &Memory, operation: u64) -> Result<bool, Raised> {
        let offset = segment::offset_of(state, state.rip);
        let wrapped = (offset + (operation >> 8 & 0xff)) & self::code_mask(state);
        let next = match segment::long(state) {
            true => wrapped,
            false => state.segments[CS].base.wrapping_add(wrapped) & 0xffff_ffff,
        };
        let operand = state.operand;
        let detail = operation >> 16;
        let mut changed = false;
        match operation & 0xff {
            LOAD_SEGMENT => {
                let register = detail as usize;
                segment::load(state, memory, register, operand & 0xffff)?;
                if register == SS {
                    (state.shadow, state.trap) = (1, 0);
                }
            }
            POP_SEGMENT => {
                let (register, size) = ((detail & 0xff) as usize, detail >> 8 & 0xff);
                let mut stack = segment::Stack::current(state);
                let selector = stack.pop(state, memory, size)?;
                segment::load(state, memory, register, selector & 0xffff)?;
                stack.commit(state);
                if register == SS {
                    (state.shadow, state.trap) = (1, 0);
                }
            }
            LOAD_POINTER => {
                let (register, index) = ((detail & 0xf) as usize, (detail >> 4 & 0xf) as usize);
                let selector = state.operand2 & 0xffff;
                segment::load(state, memory, register, selector)?;
                legacy::set_register(state, index, operand, detail >> 8 & 0xff);
            }
            LOAD_GDT | LOAD_IDT => {
                let interrupts = operation & 0xff == LOAD_IDT;
                control::load_table(state, memory, operand, detail, interrupts)?;
            }
            STORE_GDT | STORE_IDT => {
                let interrupts = operation & 0xff == STORE_IDT;
                control::store_table(state, memory, operand, detail, interrupts)?;
            }
            WRITE_CONTROL if detail == 3 => {
                state.cr3 = operand;
                memory.switch();
            }
            WRITE_CONTROL => changed = control::write_control(state, detail, operand)?,
            LMSW => changed = control::load_status(state, operand)?,
            SEGMENT_TABLE => match detail {
                0 => task::load_ldt(state, memory, operand)?,
                _ => task::load_task(state, memory, operand)?,
            },
            INSPECT => {
                let limit = detail >> 8 & 1 != 0;
                if let Some(value) = control::inspect(state, memory, operand, limit)? {
                    let size = detail >> 4 & 0xf;
                    legacy::set_register(state, (detail & 0xf) as usize, value, size);
                }
            }
            VERIFY => control::verify(state, memory, operand, detail != 0)?,
            FAR => {
                let target = (state.operand2 & 0xffff, operand);
                let (size, call) = (detail & 0xff, detail >> 8 & 1 != 0);
                return far::transfer(state, memory, target, size, next, call);
            }
            RETF => {
                far::far_return(state, memory, detail & 0xff, detail >> 8)?;
                return Ok(false);
            }
            INT => {
                let (vector, trapped) = (detail & 0xff, detail >> 8 & 1 != 0);
                interrupt::software(state, memory, vector, next, trapped)?;
                return Ok(false);
            }
            INTO => {
                if arithmetic(state) & OF != 0 {
                    interrupt::software(state, memory, system::OVERFLOW, next, false)?;
                    return Ok(false);
                }
            }
            POPF => system::popf(state, memory, detail)?,
            ENTER => {
                let (size, bytes, level) = (detail & 0xff, detail >> 8 & 0xffff, detail >> 24);
                legacy::enter(state, memory, size, bytes, level)?;
            }
            DECIMAL => legacy::decimal(state, detail & 0xff, detail >> 8)?,
            READ_MSR => msr::read(state)?,
            WRITE_MSR => changed = msr::write(state, memory.signals())?,
            RDPMC => {
                if state.cr4 & CR4_PCE == 0 && cpl(state) != 0 {
                    return Err(system::general(0));
                }
                (state.regs[0], state.regs[2]) = (0, 0);
            }
            IRET => return interrupt::iret(state, memory, detail, next),
            SYSCALL => return msr::syscall(state, next).map(|()| false),
            SYSRET => return msr::sysret(state, detail != 0).map(|()| false),
            SYSENTER => return msr::sysenter(state).map(|()| false),
            SYSEXIT => return msr::sysexit(state, detail != 0).map(|()| false),
            REPEAT => return string::repeat(state, memory, detail, next).map(|()| false),
            FETCH => {
                let at = system::walk(state, memory, operand, Access::Execute)
                    .map_err(|fault| Raised::Fault(fault, operand))?;
                if !memory.holds(at, 1, false) {
                    let fault = system::exception(system::INVALID_OPCODE);
                    return Err(Raised::Fault(fault, state.rip));
                }
            }
            FXSAVE => fpu::fxsave(state, memory, operand, detail & 1 != 0)?,
            FXRSTOR => fpu::fxrstor(state, memory, operand, detail & 1 != 0)?,
            XSAVE => fpu::xsave(state, memory, operand, detail & 1 != 0)?,
            XRSTOR => fpu::xrstor(state, memory, operand, detail & 1 != 0)?,
            EXTENDED_CONTROL => fpu::extended_control(state, detail & 1 != 0)?,
            ELEMENTS => avx::elements(state, memory, detail)?,
            CPUID => {
                let cpus = self.cpus.len().max(1) as u32;
                cpuid::cpuid(state, self.brand.as_bytes(), self.model, cpus);
            }
            X87_ENVIRONMENT => x87::environment(state, memory, detail & 7, operand)?,
            PORT => {
                if let Some(backdoor) = &self.backdoor
                    && ports::backdoor(state, detail, backdoor)
                {
                    state.rip = next;
                    return Ok(false);
                }
                return ports::port(state, memory, detail, next).map(|()| false);
            }
            EXCHANGE16 => system::exchange16(state, memory, operand)?,
            operation => return Err(Error(format!("system operation {operation}")).into()),
        }
        state.rip = next;
        Ok(changed)
    }
}

/// The bits of the instruction pointer in the state's code segment.
fn code_mask(state: &State) -> u64 {
    if segment::long(state) {
        u64::MAX
    } else if state.segments[CS].big() {
        0xffff_ffff
    } else {
        0xffff
    }
}

impl Frontend for X86 {
    type State = State;
    const PC: u32 = offset_of!(State, rip) as u32;
    const PINNED: &'static [u32] = &[
        reg_offset(0),
        // The deferred fields of a fault must fit even a small pinned set.
        offset_of!(State, flags.kind) as u32,
        offset_of!(State, flags.a) as u32,
        offset_of!(State, flags.b) as u32,
        offset_of!(State, flags.result) as u32,
        reg_offset(1),
        reg_offset(2),
        reg_offset(3),
        reg_offset(4),
        reg_offset(5),
        reg_offset(6),
        reg_offset(7),
        reg_offset(8),
        reg_offset(9),
        reg_offset(10),
        reg_offset(11),
        reg_offset(12),
        reg_offset(13),
        reg_offset(14),
        reg_offset(15),
    ];

    fn walk(state: &State, memory: &Memory, address: u64, access: Access) -> Result<Mapping, u64> {
        system::translate(state, memory, address, access)
    }

    fn mode(state: &State) -> u64 {
        let (cs, ss) = (&state.segments[CS], &state.segments[SS]);
        let long = state.efer & msr::EFER_LMA != 0 && cs.attributes & LONG != 0;
        let flat = state.segments[ES].flat() && state.segments[DS].flat() && ss.flat();
        // Without branches: the dispatcher asks at every return.
        let bit = |set: bool, bit: u64| u64::from(set) * bit;
        let flags = bit(long, LONG_MODE)
            | bit(state.cr0 & CR0_EM != 0, EMULATION)
            | bit(state.cr0 & CR0_TS != 0, TASK_SWITCHED)
            | bit(state.cr0 & CR0_MP != 0, MONITOR)
            | bit(state.cr4 & CR4_OSFXSR != 0, FXSR)
            | bit(state.cr4 & CR4_TSD != 0, TIME_STAMP_DISABLE)
            | bit(cs.big(), CODE32)
            | bit(ss.big(), STACK32)
            | bit(state.cr0 & system::CR0_PE != 0, PROTECTED)
            | bit(state.rflags & VM != 0, VIRTUAL)
            | bit(flat, FLAT)
            | bit(state.rflags & system::TF != 0, TRAP)
            | bit(state.shadow != 0, SHADOW)
            | bit(fpu::traps(state), SIMD_TRAPS)
            | bit(state.extended.v3, V3)
            | bit(fpu::avx(state), AVX);
        let base = if long { 0 } else { cs.base };
        cpl(state) | (state.rflags >> 12 & 3) << 2 | flags | base << BASE_SHIFT
    }

    /// R8 to R15, which only 64-bit code reaches.
    fn unused(mode: u64) -> u64 {
        if mode & LONG_MODE == 0 { 0xff000 } else { 0 }
    }

    fn environment(state: &State) -> Environment {
        fpu::environment(state)
    }

    fn raised(state: &mut State, exceptions: u32) {
        fpu::raised(state, exceptions);
    }

    fn tlb(state: &State) -> usize {
        match cpl(state) {
            3 => USER_TLB,
            _ => SUPERVISOR_TLB,
        }
    }

    fn deliver(
        &self,
        state: &mut State,
        memory: &Memory,
        fault: u64,
        address: u64,
    ) -> Result<(), Error> {
        let vector = fault >> 32;
        if vector == RETRY {
            return Ok(());
        }
        if vector == CHANGE_MXCSR {
            return match fpu::load_mxcsr(state, state.operand) {
                Ok(()) => Ok(()),
                Err(Raised::Fault(fault, address)) => self.deliver(state, memory, fault, address),
                Err(Raised::Error(error)) => Err(error),
            };
        }
        if vector == CHANGE_TRAP {
            // POPF changes nothing that the dispatcher must flush for.
            return self.system(state, memory, fault & 0xffff_ffff).map(drop);
        }
        if vector == system::PAGE_FAULT {
            state.cr2 = address;
        }
        if vector == x87::MATH_FAULT && state.cr0 & system::CR0_NE == 0 {
            // FERR# goes to the machine, and the instruction runs on.
            state.fpu.ferr = 1;
            if let Some(ferr) = &self.ferr {
                ferr();
            }
            return Ok(());
        }
        let code = fault & 0xffff_ffff;
        interrupt::enter(
            state,
            memory,
            vector,
            (code != system::NO_CODE).then_some(code),
        )
    }

    fn system(&self, state: &mut State, memory: &Memory, operation: u64) -> Result<bool, Error> {
        let result = match self.operate(state, memory, operation) {
            Ok(changed) => Ok(changed),
            Err(Raised::Fault(fault, address)) => {
                self.deliver(state, memory, fault, address).map(|()| false)
            }
            Err(Raised::Error(error)) => Err(error),
        };
        for (address, data) in memory.deferred() {
            self.write_apic(state, memory.signals(), address, &data);
        }
        result
    }

    fn attends(state: &State) -> bool {
        state.simd_undo != 0 || state.trap != 0 || state.apic.nmi
    }

    fn boundary(&self, state: &mut State, memory: &Memory) -> Result<bool, Error> {
        if state.simd_undo != 0
            && let Some(vector) = fpu::check_simd(state)
        {
            interrupt::enter(state, memory, vector, None)?;
            return Ok(true);
        }
        if state.trap != 0 {
            state.dr[6] |= SINGLE_STEP;
            interrupt::enter(state, memory, system::DEBUG, None)?;
            return Ok(true);
        }
        if state.apic.nmi && state.nmi_blocked == 0 && state.shadow == 0 {
            state.apic.nmi = false;
            interrupt::nmi(state, memory)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn interrupt(&self, state: &mut State, memory: &Memory, pending: u64) -> Result<bool, Error> {
        let signals = memory.signals();
        self.receive(state, signals, pending);
        if state.rflags & IF == 0 || state.activity == WAITING || state.shadow != 0 {
            return Ok(false);
        }
        let vector = match apic::accept(state, signals, pending) {
            Some(apic::Interrupt::Local(vector)) => vector,
            Some(apic::Interrupt::External) => {
                let acknowledge = self
                    .acknowledge
                    .as_ref()
                    .ok_or_else(|| Error("INTR without an interrupt controller".into()))?;
                acknowledge()
            }
            None => return Ok(false),
        };
        interrupt::raise(
            state,
            memory,
            vector.into(),
            None,
            interrupt::Event::External,
        )?;
        Ok(true)
    }

    fn stopped(state: &State) -> Option<u64> {
        match state.activity {
            WAITING => Some(HALT),
            SHUTDOWN => Some(SHUTDOWN_STOP),
            _ => None,
        }
    }

    fn claims(state: &State, address: u64) -> bool {
        apic::claims(state, address)
    }

    fn read(&self, state: &mut State, memory: &Memory, address: u64, data: &mut [u8]) {
        if apic::claims(state, address) {
            apic::read(state, address, data);
        } else {
            memory.load(address, data);
        }
    }

    fn write(&self, state: &mut State, memory: &Memory, address: u64, data: &[u8]) {
        if apic::claims(state, address) {
            self.write_apic(state, memory.signals(), address, data);
        } else {
            memory.store(address, data);
        }
    }

    fn translate(
        &self,
        pc: u64,
        mode: u64,
        code: &[u8],
        limit: u32,
        block: &mut Block,
    ) -> Result<(), Error> {
        let (bits, wrap) = if mode & LONG_MODE != 0 {
            (64, u64::MAX)
        } else if mode & CODE32 != 0 {
            (32, 0xffff_ffff)
        } else {
            (16, 0xffff)
        };
        let base = mode >> BASE_SHIFT;
        let offset = if bits == 64 {
            pc
        } else {
            pc.wrapping_sub(base) & wrap
        };
        let limit = limit.min(LIMIT);
        let end = (pc | (PAGE - 1)) + 1;
        let mut decoder = Decoder::with_ip(bits, code, offset, DecoderOptions::NONE);
        let once = mode & (TRAP | SHADOW) != 0;
        let mut lower = Lower {
            block,
            code,
            start: offset,
            flags: None,
            flags_dirty: false,
            flags_kept: false,
            shadow: once,
            shielded: false,
            atomic: false,
            loaded: None,
            mode,
            cpl: (mode & 3) as u32,
            iopl: (mode >> 2 & 3) as u32,
            base,
            wrap,
            moved_stack: None,
            info: InstructionInfoFactory::new(),
            ends: false,
            exact_x87: self.exact_x87,
            cleared: 0,
        };
        let mut instruction = Instruction::default();
        loop {
            let at = decoder.ip();
            let linear = lower.pc(at);
            (lower.shielded, lower.shadow) = (lower.shadow, false);
            if !decoder.can_decode() {
                lower.fetch_beyond(linear, end);
                return Ok(());
            }
            decoder.decode_out(&mut instruction);
            if decoder.last_error() == DecoderError::NoMoreBytes {
                lower.fetch_beyond(linear, end);
                return Ok(());
            }
            lower.block.begin(linear);
            if once && lower.block.guest_instructions == 0 {
                let zero = lower.block.constant(Type::I64, 0);
                lower.block.set(offset_of!(State, shadow) as u32, zero);
                if mode & TRAP != 0 {
                    let one = lower.block.constant(Type::I64, 1);
                    lower.block.set(offset_of!(State, trap) as u32, one);
                }
            }
            let mark = (
                lower.block.len(),
                lower.flags,
                lower.flags_dirty,
                lower.flags_kept,
            );
            if instruction.is_invalid() || lower.instruction(&instruction).is_none() {
                // What the frontend lacks raises #UD, as on a CPU without it.
                let (len, flags, flags_dirty, flags_kept) = mark;
                lower.block.truncate(len);
                (lower.flags, lower.flags_dirty, lower.flags_kept) =
                    (flags, flags_dirty, flags_kept);
                lower.finish(Exit::Raise(
                    system::exception(system::INVALID_OPCODE),
                    linear,
                ));
                lower.block.guest_instructions += 1;
                // The decoder read up to an instruction's longest.
                lower
                    .block
                    .covers((linear + 15).min(pc + code.len() as u64));
                return Ok(());
            }
            lower.block.guest_instructions += 1;
            let next = lower.next(&instruction);
            lower.block.covers(linear + instruction.len() as u64);
            if lower.block.exited() {
                return Ok(());
            }
            if std::mem::take(&mut lower.ends) {
                let next = lower.block.constant(Type::I64, next);
                lower.finish(Exit::Dispatch(next));
                return Ok(());
            }
            // The instruction STI shields joins its block, even across the
            // page.
            let full =
                lower.block.guest_instructions >= limit || linear + instruction.len() as u64 >= end;
            if lower.shielded || (full && !lower.shadow) {
                lower.finish(Exit::Jump(next));
                return Ok(());
            }
        }
    }
}
