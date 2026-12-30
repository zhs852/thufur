use crate::{
    Lower, PORT, State,
    segment::{ES, cpl, linear},
    string::set_index,
    system::{DF, Raise, Raised, general, read, walk, write},
    task,
};
use iced_x86::{Instruction, Mnemonic, OpKind};
use thufur_translator::{Access, Memory};

pub const PORTS: u32 = 1;

const IN: u64 = 0;
const OUT: u64 = 1;
const INS: u64 = 2;
const OUTS: u64 = 3;
const DX: u64 = 1 << 4;
const REP: u64 = 1 << 5;

const BACKDOOR_PORT: u64 = 0x5658;
const BACKDOOR_MAGIC: u32 = 0x564d_5868;
pub const BACKDOOR_CAPABILITIES: u64 = 75;
const BACKDOOR_MARKER: u64 = 0x0e;

/// Max elements per system operation before yielding to the dispatcher for interrupts.
const BUDGET: u64 = 1 << 12;

impl Lower<'_> {
    pub(crate) fn port(&mut self, instruction: &Instruction) -> Option<()> {
        let kind = match instruction.mnemonic() {
            Mnemonic::In => IN,
            Mnemonic::Out => OUT,
            Mnemonic::Insb | Mnemonic::Insw | Mnemonic::Insd => INS,
            _ => OUTS,
        };
        let size = match kind {
            IN => instruction.op0_register().size(),
            OUT => instruction.op1_register().size(),
            _ => instruction.memory_size().size(),
        };
        let port = (0..instruction.op_count())
            .find(|&operand| instruction.op_kind(operand) == OpKind::Immediate8)
            .map(|operand| instruction.immediate(operand));
        let segment = self.segment_of(instruction);
        let address = Self::string_address(instruction).bytes().trailing_zeros();
        let detail = kind
            | u64::from(size.trailing_zeros()) << 2
            | if port.is_some() { 0 } else { DX }
            | if instruction.has_rep_prefix() && kind >= INS {
                REP
            } else {
                0
            }
            | (segment as u64) << 6
            | u64::from(address) << 9
            | port.unwrap_or(0) << 16;
        self.system(instruction, PORT | detail << 16, None);
        Some(())
    }
}

pub type Backdoor = Box<dyn Fn(&mut [u64; 8], u64) -> bool + Send + Sync>;

pub(crate) fn backdoor(state: &mut State, detail: u64, backdoor: &Backdoor) -> bool {
    let call = detail & 3 == IN
        && detail >> 2 & 3 == 2
        && detail & DX != 0
        && state.regs[2] & 0xffff == BACKDOOR_PORT
        && state.regs[0] as u32 == BACKDOOR_MAGIC;
    if !call {
        return false;
    }
    let command = state.regs[1] & 0xff;
    if command == BACKDOOR_CAPABILITIES && cpl(state) != 0 {
        state.regs[0] = u32::MAX.into();
        return true;
    }
    // RAX, RBX, RCX, RDX, RSI, RDI and RBP in the backdoor's order.
    const ORDER: [usize; 7] = [0, 3, 1, 2, 6, 7, 5];
    let mut registers = [0; 8];
    for (register, index) in registers.iter_mut().zip(ORDER) {
        *register = state.regs[index] & 0xffff_ffff;
    }
    registers[7] = BACKDOOR_MARKER;
    // A restored guest keeps its TSC rate even when the host's CPU changes.
    let counter = thufur_translator::codegen::counter_frequency();
    let hz = (u128::from(state.tsc_scale) * u128::from(counter) + (1 << 31)) >> 32;
    if !backdoor(&mut registers, hz as u64) {
        state.regs[0] = u32::MAX.into();
        return true;
    }
    // A register the call left alone keeps its upper half.
    for (register, index) in registers.iter().zip(ORDER) {
        if *register != state.regs[index] & 0xffff_ffff {
            state.regs[index] = register & 0xffff_ffff;
        }
    }
    true
}

pub(crate) fn port(state: &mut State, memory: &Memory, detail: u64, next: u64) -> Raise<()> {
    let kind = detail & 3;
    let size = 1usize << (detail >> 2 & 3);
    let port = match detail & DX {
        0 => detail >> 16 & 0xff,
        _ => state.regs[2] & 0xffff,
    };
    if task::port_guarded(state) && !task::port_allowed(state, memory, port, size as u64)? {
        return Err(general(0));
    }
    let mut bytes = [0; 8];
    match kind {
        IN => {
            memory.input(PORTS, port, &mut bytes[..size]);
            let value = u64::from_le_bytes(bytes);
            let kept = match size {
                4 => 0,
                _ => state.regs[0] & !(u64::MAX >> (64 - 8 * size)),
            };
            state.regs[0] = kept | value;
        }
        OUT => memory.output(PORTS, port, &state.regs[0].to_le_bytes()[..size]),
        _ => return string(state, memory, detail, port, next),
    }
    state.rip = next;
    Ok(())
}

fn string(state: &mut State, memory: &Memory, detail: u64, port: u64, next: u64) -> Raise<()> {
    let size = 1usize << (detail >> 2 & 3);
    let rep = detail & REP != 0;
    let segment = (detail >> 6 & 7) as usize;
    let wide = u64::MAX >> (64 - (8 << (detail >> 9 & 3)));
    let step = if state.rflags & DF != 0 {
        (size as u64).wrapping_neg()
    } else {
        size as u64
    };
    let mut budget = BUDGET;
    loop {
        let count = state.regs[1] & wide;
        if rep && count == 0 {
            state.rip = next;
            return Ok(());
        }
        if budget == 0 {
            return Ok(());
        }
        let mut bytes = [0; 8];
        if detail & 3 == INS {
            let di = state.regs[7] & wide;
            let to = linear(state, ES, di, size as u64, true)?;
            for at in [to, to.wrapping_add(size as u64 - 1)] {
                walk(state, memory, at, Access::Write).map_err(|fault| Raised::Fault(fault, at))?;
            }
            memory.input(PORTS, port, &mut bytes[..size]);
            write(state, memory, to, u64::from_le_bytes(bytes), size)?;
            set_index(state, 7, di.wrapping_add(step), wide);
        } else {
            let si = state.regs[6] & wide;
            let from = linear(state, segment, si, size as u64, false)?;
            let value = read(state, memory, from, size)?;
            memory.output(PORTS, port, &value.to_le_bytes()[..size]);
            set_index(state, 6, si.wrapping_add(step), wide);
        }
        if !rep {
            state.rip = next;
            return Ok(());
        }
        set_index(state, 1, count - 1, wide);
        budget -= 1;
    }
}
