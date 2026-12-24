//! Little-endian AArch64 at EL0 and EL1. The active stack pointer follows
//! PSTATE.SP. Synchronous exceptions and interrupts use the EL1 vectors;
//! firmware calls and waits leave the dispatcher for the board.
mod branch;
pub mod debug;
mod exclusive;
mod integer;
mod memory;
mod paging;
pub mod pmu;
mod simd;
mod system;
mod timer;

use serde::{Deserialize, Serialize};
use std::{mem::offset_of, sync::Arc};
use system::Registers;
pub use system::{FIQ, IRQ, Interrupts, PENDING};
use thufur_translator::{
    Access, Environment, Error, Frontend, Mapping, Memory, Rounding,
    codegen::{NATIVE_FPCR, PAGE_BITS, STOPS},
    ir::{Binary, Block, Exit, Type, Value},
};
use timer::Timer;

pub const HVC: u64 = STOPS;
pub const SMC: u64 = STOPS + 1;
pub const HLT: u64 = STOPS + 2;
pub const WFI: u64 = STOPS + 3;
/// A read of MDCCSR_EL0 into XZR that the board may intercept.
pub const MDCCSR: u64 = STOPS + 4;

#[repr(C)]
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    pub x: [u64; 31],
    pub sp: u64,
    pub v: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    #[serde(skip)]
    zero: u128,
    #[serde(skip)]
    scratch: [u128; 4],
    pub pc: u64,
    pub tpidr_el0: u64,
    /// The immediate of the last firmware call or halt.
    pub immediate: u16,
    // N, Z, C and N xor V. A signed comparison yields the last
    // predicate directly, leaving overflow to the few instructions that ask.
    flags: [u8; 4],
    #[serde(skip)]
    exclusive_bytes: u64,
    #[serde(skip)]
    exclusive_address: u64,
    #[serde(skip)]
    exclusive_value: u128,
    regs: Registers,
    timers: [Timer; 2],
    cpu: u32,
    #[serde(skip)]
    offset: u64,
}

impl State {
    fn base(&self, register: u32) -> u64 {
        self.x.get(register as usize).copied().unwrap_or(self.sp)
    }

    pub fn cpu(&self) -> u32 {
        self.cpu
    }

    pub fn nzcv(&self) -> u32 {
        let [n, z, c, lt] = self.flags.map(u32::from);
        n << 31 | z << 30 | c << 29 | (n ^ lt) << 28
    }
}

#[derive(Default)]
pub struct Arm64 {
    controller: Option<Arc<dyn Interrupts>>,
    cycle_mhz: u32,
}

impl Arm64 {
    pub fn new(controller: Arc<dyn Interrupts>, cycle_mhz: u32) -> Self {
        Self {
            controller: Some(controller),
            cycle_mhz,
        }
    }
}

const fn reg(index: u32) -> u32 {
    if index == 31 {
        offset_of!(State, sp) as u32
    } else {
        offset_of!(State, x) as u32 + 8 * index
    }
}

#[derive(Clone, Copy)]
struct Insn(u32);

impl Insn {
    fn bit(self, bit: u32) -> bool {
        self.0 & (1 << bit) != 0
    }

    fn field(self, low: u32, bits: u32) -> u32 {
        (self.0 >> low) & ((1 << bits) - 1)
    }

    fn signed(self, low: u32, bits: u32) -> u64 {
        (((self.0 << (32 - low - bits)) as i32) >> (32 - bits)) as u64
    }

    fn ty(self) -> Type {
        if self.bit(31) { Type::I64 } else { Type::I32 }
    }

    fn rd(self) -> u32 {
        self.field(0, 5)
    }
    fn rn(self) -> u32 {
        self.field(5, 5)
    }
    fn rm(self) -> u32 {
        self.field(16, 5)
    }
}

struct Lower<'a> {
    block: &'a mut Block,
    flags: Option<[Value; 4]>,
    checked_sp: bool,
    mode: u64,
}

impl Lower<'_> {
    fn user(&self) -> bool {
        self.mode & system::USER != 0
    }

    fn read(&mut self, ty: Type, index: u32) -> Value {
        if index == 31 {
            self.block.constant(ty, 0)
        } else {
            self.block.get(ty, reg(index))
        }
    }

    fn write(&mut self, index: u32, value: Value) {
        if index != 31 {
            self.write_sp(index, value);
        }
    }

    fn write_sp(&mut self, index: u32, value: Value) {
        if index == 31 {
            self.checked_sp = false;
        }
        let value = self.block.zext(Type::I64, value);
        self.block.set(reg(index), value);
    }

    fn imm(&mut self, op: Binary, a: Value, b: u64) -> Value {
        let b = self.block.constant(self.block.ty(a), b);
        self.block.binary(op, a, b)
    }

    fn shift(&mut self, op: Binary, value: Value, amount: u32) -> Value {
        if amount == 0 {
            value
        } else {
            self.imm(op, value, u64::from(amount))
        }
    }

    fn instruction(&mut self, insn: Insn, pc: u64) -> Option<()> {
        if self.mode & system::FP == 0 && matches!(insn.field(25, 4), 6 | 7 | 14 | 15) {
            return None;
        }
        match insn.field(25, 4) {
            8 | 9 => self.immediate(insn, pc),
            5 | 13 => self.register(insn),
            10 | 11 => self.branch(insn, pc),
            4 | 6 | 12 | 14 => self.memory(insn, pc),
            7 | 15 => self.simd(insn),
            _ => None,
        }
    }
}

const BLOCK: u32 = 64;

impl Frontend for Arm64 {
    type State = State;
    const PC: u32 = offset_of!(State, pc) as u32;
    const PINNED: &'static [u32] = &[
        reg(0),
        reg(1),
        reg(2),
        reg(3),
        reg(31),
        reg(4),
        reg(5),
        reg(6),
        reg(7),
        reg(8),
        reg(9),
        reg(10),
        reg(11),
        reg(12),
        reg(13),
        reg(14),
        reg(15),
        reg(19),
        reg(29),
        reg(30),
    ];

    fn environment(state: &State) -> Environment {
        let flush = state.fpcr & (1 << 24) != 0;
        Environment {
            rounding: [
                Rounding::Nearest,
                Rounding::Up,
                Rounding::Down,
                Rounding::Zero,
            ][(state.fpcr >> 22 & 3) as usize],
            flush_inputs: flush,
            flush_results: flush,
            default_nan: state.fpcr & (1 << 25) != 0,
            alternate: false,
        }
    }

    fn raised(state: &mut State, exceptions: u32) {
        let ignore = if state.fpcr & (1 << 24) == 0 {
            thufur_translator::DENORMAL
        } else {
            0
        };
        state.fpsr |= exceptions & !ignore;
    }

    fn mode(state: &State) -> u64 {
        let mut mode = state.regs.mode();
        if !NATIVE_FPCR && state.fpcr & (1 << 25) != 0 {
            mode |= system::DEFAULT_NAN;
        }
        if !NATIVE_FPCR && state.fpcr & (1 << 24) != 0 {
            mode |= system::FLUSH;
            if state.fpsr & thufur_translator::DENORMAL == 0 {
                mode |= system::TRACK_FLUSH;
            }
            if state.fpsr & thufur_translator::INEXACT == 0 {
                mode |= system::TRACK_INEXACT;
            }
        }
        mode
    }

    fn tlb(state: &State) -> usize {
        usize::from(state.regs.user())
    }

    fn attends(state: &State) -> bool {
        state.pc & 3 != 0
    }

    fn boundary(&self, state: &mut State, _: &Memory) -> Result<bool, Error> {
        // PC alignment takes precedence over the instruction fetch.
        state.fault(0x22 << 26 | system::IL, state.pc);
        Ok(true)
    }

    fn fetch_bytes(remaining: usize, limit: u32) -> usize {
        remaining.min(limit.min(BLOCK) as usize * 4)
    }

    fn translate(
        &self,
        mut pc: u64,
        mode: u64,
        code: &[u8],
        limit: u32,
        block: &mut Block,
    ) -> Result<(), Error> {
        let mut lower = Lower {
            block,
            flags: None,
            checked_sp: false,
            mode,
        };
        let remaining = (1 << PAGE_BITS) - (pc & ((1 << PAGE_BITS) - 1));
        let count = limit.min(BLOCK).min((remaining / 4) as u32);
        for bytes in code.as_chunks::<4>().0.iter().take(count as usize) {
            let word = u32::from_le_bytes(*bytes);
            lower.block.begin(pc);
            if mode & debug::INSTRUCTION != 0 {
                let address = lower.block.constant(Type::I64, pc);
                lower.debug_check(address, 0);
            }
            let start = lower.block.len();
            if lower.instruction(Insn(word), pc).is_none() {
                // Only earlier instructions retire before a trap or system operation.
                lower.block.truncate(start);
                lower.block.exit(Exit::System(u64::from(word), pc));
            }
            pc = pc.wrapping_add(4);
            lower.block.covers(pc);
            lower.block.guest_instructions += 1;
            if lower.block.exited() {
                return Ok(());
            }
        }
        if lower.block.guest_instructions == 0 {
            return Err(Error(format!("missing A64 instruction at {pc:#x}")));
        }
        lower.block.exit(Exit::Jump(pc));
        Ok(())
    }

    fn walk(state: &State, memory: &Memory, address: u64, access: Access) -> Result<Mapping, u64> {
        paging::walk(&state.regs, memory, address, access)
    }

    fn deliver(
        &self,
        state: &mut State,
        _: &Memory,
        fault: u64,
        address: u64,
    ) -> Result<(), Error> {
        // NaN exits carry the original FP instruction so the slow
        // path can select the guest's NaN payload before writing the result.
        if matches!(
            fault >> 24,
            0x0e | 0x0f
                | 0x1e
                | 0x1f
                | 0x2e
                | 0x2f
                | 0x4e
                | 0x4f
                | 0x5e
                | 0x5f
                | 0x6e
                | 0x6f
                | 0x7e
                | 0x7f
        ) {
            state.nan(Insn(fault as u32));
            state.pc = state.pc.wrapping_add(4);
        } else if fault == debug::HIT {
            state.enter(0, state.pc);
        } else if fault & exclusive::MISSED != 0 {
            state.missed(Insn(fault as u32));
        } else {
            state.fault(fault, address);
        }
        Ok(())
    }

    fn system(&self, state: &mut State, memory: &Memory, word: u64) -> Result<bool, Error> {
        self.execute(state, memory, Insn(word as u32))
    }

    fn interrupt(&self, state: &mut State, memory: &Memory, pending: u64) -> Result<bool, Error> {
        Ok(self.take_interrupt(state, memory.signals(), pending))
    }
}
