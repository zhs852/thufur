//! Compiles a block's IR in one pass through the host backend. A value gets
//! a register when it is defined and gives it up after its last use,
//! spilling the value used furthest ahead when none is free; constants stay
//! immediates until a pattern needs them in a register. The CPU-state fields
//! a frontend names stay in the backend's pinned registers while generated
//! code runs, so reading one costs nothing and writing one is a move: a
//! value read from a field moves to a register of its own only if it is
//! still needed when the field changes, and a value only stored to a field
//! is defined in its register. A block first leaves if the vCPU's signals
//! ask it to, reaches guest memory through the TLB inline and through a
//! slow path out of line on a miss, and ends with exits that return to the
//! dispatcher until it patches them into direct branches. Vector
//! operations work on their state fields in the backend's own registers,
//! which hold nothing between them.
#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "x86_64")]
mod x86_64;

use crate::{
    Entry, Error, Head,
    ir::{self, Array, Atomic, Binary, Exit, Inst, Type, Value},
};
#[cfg(target_arch = "aarch64")]
use aarch64 as host;
use host::{Asm, Label, Routines, TEMPS};
pub(crate) use host::{Enter, Link, exchange16, native_aes, native_polynomial, set_fpcr};
pub use host::{
    NATIVE_FPCR, control, counter, counter_frequency, exceptions, fpcr, native_crypto, probe,
};
use std::mem::offset_of;
#[cfg(target_arch = "x86_64")]
use x86_64 as host;

type Reg = u8;

#[derive(Clone, Copy)]
enum Operand {
    Reg(Reg),
    Imm(u64),
}

/// A helper's argument: a register, a constant or a context slot.
#[derive(Clone, Copy)]
enum Arg {
    Reg(Reg),
    Imm(u64),
    Slot(u32),
}

/// Registers with the context slots that hold them across a slow path.
type Slots<'a> = &'a [(Reg, u32)];

/// Where a fault's path finds a value it puts in a pinned register.
type Fix = Arg;

/// A guest access that missed the TLB: a load into a register from an
/// address, or a store to an address.
#[derive(Clone, Copy)]
enum Access {
    Load(Type, Reg, Reg),
    Store(Type, Reg, Operand),
    /// A compare-and-swap into a register: address, expected and new value.
    Exchange(Type, Reg, Reg, Reg, Reg),
    /// A read-modify-write into a register: address and operand.
    Atomic(Atomic, Type, Reg, Reg, Reg),
}

/// What a block returns to the dispatcher: look the next block up, or
/// return for the vCPU's signals; a stop exit returns its reason instead.
pub const LOOKUP: u64 = 0;
pub const REQUESTED: u64 = 1;
/// A slow path raised a fault, which the context holds, at the guest
/// instruction whose address the state holds; or a block left for the
/// frontend's system operation there. A frontend's own stop reasons start
/// at [`STOPS`].
pub const FAULT: u64 = 2;
pub const SYSTEM: u64 = 3;
pub const BREAK: u64 = 4;
pub const STOPS: u64 = 5;

/// A vCPU's TLBs, one per access mode a frontend names, and the entries of
/// each.
pub const TLBS: usize = 2;
pub const TLB_ENTRIES: usize = 4096;
// Generated code finds a row by shifting the page's index.
const _: () = assert!(size_of::<[Entry; TLBS]>().is_power_of_two());
pub const PAGE_BITS: u32 = 12;
/// Spill slots in the context; the first ones keep the temporaries across
/// a slow path.
pub const SPILLS: usize = 64;
/// The jump cache's sets, by the low bits of a guest address's page above
/// the folded low bits of the address, so a page's sets are one range; each
/// has two ways.
pub const JUMP_PAGE_BITS: u32 = 7;
pub const JUMP_ADDRESS_BITS: u32 = 6;
pub const JUMP_SETS: usize = 1 << (JUMP_PAGE_BITS + JUMP_ADDRESS_BITS);

pub fn jump_set(pc: u64) -> usize {
    let low = (pc ^ (pc >> JUMP_ADDRESS_BITS)) & ((1 << JUMP_ADDRESS_BITS) - 1);
    let page = (pc >> PAGE_BITS) & ((1 << JUMP_PAGE_BITS) - 1);
    (page << JUMP_ADDRESS_BITS | low) as usize
}

/// The jump-cache sets that may hold addresses in `page`.
pub fn jump_page(page: u64) -> std::ops::Range<usize> {
    let start = ((page & ((1 << JUMP_PAGE_BITS) - 1)) << JUMP_ADDRESS_BITS) as usize;
    start..start + (1 << JUMP_ADDRESS_BITS)
}

/// Where the frontend's state and the translator's tables are in a vCPU's
/// context.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub state: usize,
    /// The state's size, which no array of its fields passes.
    pub state_len: usize,
    pub tlb: usize,
    pub jumps: usize,
}

/// The translator's helpers: the slow path's load of `size` bytes returning
/// them, store of `size` bytes, compare-and-swap and atomic
/// read-modify-write (address, operand, size and [`ir::Atomic`]'s
/// discriminant), which raise faults in the context, [`ir::Inst::Flush`],
/// and a jump-cache miss's search.
pub struct Helpers {
    pub load: extern "C" fn(*mut Head, u64, u64) -> u64,
    pub store: extern "C" fn(*mut Head, u64, u64, u64),
    pub exchange: extern "C" fn(*mut Head, u64, u64, u64, u64) -> u64,
    pub atomic: extern "C" fn(*mut Head, u64, u64, u64, u64) -> u64,
    pub flush: extern "C" fn(*mut Head, u64) -> u64,
    /// The translation of a guest address in a mode key, or 0 if the
    /// dispatcher must see to it.
    pub find: extern "C" fn(*mut Head, u64, u64) -> u64,
}

pub struct Codegen {
    /// Where the frontend's state and its guest address are in the context.
    state: u32,
    state_len: u32,
    pc: u32,
    tlb: u32,
    jumps: u32,
    /// Each pinned field's context offset and register.
    pinned: Vec<(u32, Reg)>,
    /// The pinned fields in registers calls clobber.
    clobbered: Vec<(u32, Reg)>,
    routines: Routines,
    scratch: Scratch,
}

#[derive(Default)]
struct Scratch {
    last: Vec<u32>,
    used: Vec<bool>,
    counts: Vec<u32>,
    shadowed: Vec<(u32, u32)>,
    scaled: Vec<u8>,
    target: Vec<Option<usize>>,
    pcs: Vec<u64>,
    loc: Vec<Loc>,
    aliases: Vec<Vec<u32>>,
    free: Vec<u32>,
    spilled: Vec<u32>,
    slow: Vec<Slow>,
    raises: Vec<Raise>,
}

impl Codegen {
    /// A code generator for a context laid out as `layout`, with the state's
    /// guest address and pinned fields at offsets in it. Guest loads acquire
    /// and stores release, keeping the x86 memory model.
    pub fn new(layout: Layout, pc: u32, pinned: &[u32]) -> Result<Self, Error> {
        host::probe().map_err(Error)?;
        // The TLBs interleave, a page's entries side by side, and an entry's
        // address starts from its index, so only the first row of entries
        // must lie within an offset's reach.
        if layout.tlb + TLBS * size_of::<Entry>() > host::OFFSETS {
            return Err(Error("the vCPU's TLBs are beyond an offset's reach".into()));
        }
        let state = layout.state as u32;
        let pinned: Vec<(u32, Reg)> = pinned
            .iter()
            .zip(host::PINNED)
            .map(|(&field, reg)| (state + field, reg))
            .collect();
        let clobbered = pinned
            .iter()
            .copied()
            .filter(|&(_, reg)| !host::callee_saved(reg))
            .collect();
        Ok(Self {
            state,
            state_len: layout.state_len as u32,
            pc: state + pc,
            tlb: layout.tlb as u32,
            jumps: layout.jumps as u32,
            pinned,
            clobbered,
            routines: Routines::default(),
            scratch: Scratch::default(),
        })
    }

    /// A generator of the same code for another thread.
    pub fn fork(&self) -> Self {
        Self {
            pinned: self.pinned.clone(),
            clobbered: self.clobbered.clone(),
            scratch: Scratch::default(),
            ..*self
        }
    }

    /// Starts a span at `base`, returning the code of its routines, which
    /// the blocks compiled from now on use.
    pub fn routines(&mut self, base: u64, helpers: &Helpers) -> Vec<u8> {
        let mut asm = Asm::new(base, self.tlb, self.jumps, 0, Routines::default());
        let last = offset_of!(Head, last) as u32;
        self.routines = asm.routines(
            &self.pinned,
            &self.clobbered,
            (self.pc, last),
            [
                helpers.load as usize as u64,
                helpers.store as usize as u64,
                helpers.exchange as usize as u64,
                helpers.atomic as usize as u64,
                helpers.find as usize as u64,
            ],
        );
        asm.finish()
    }

    /// The routine the dispatcher calls in the host's convention with the
    /// context and a block, returning what the chain of blocks returns.
    pub fn enter(&self) -> Vec<u8> {
        let mut asm = Asm::new(0, self.tlb, self.jumps, 0, Routines::default());
        asm.enter(&self.pinned);
        asm.finish()
    }

    fn field(&self, offset: u32) -> Option<usize> {
        let at = self.state + offset;
        self.pinned.iter().position(|&(field, _)| field == at)
    }

    pub fn link(site: u64, target: u64) -> Option<Link> {
        host::jump(site, target)
    }

    pub fn unlinked(site: u64) -> Link {
        host::unlinked(site)
    }

    /// Compiles `block`, which starts at guest address `pc` in mode key
    /// `mode` and reaches memory through TLB `tlb`, into code that will run
    /// at `base`; the pinned fields in `unused`, by index, are the mode's
    /// [`unused`](crate::Frontend::unused) ones, whose registers hold its
    /// values.
    pub fn translate(
        &mut self,
        block: &ir::Block,
        pc: u64,
        (mode, tlb): (u64, usize),
        unused: u64,
        helpers: &Helpers,
        base: u64,
    ) -> Result<Vec<u8>, Error> {
        let exit = block
            .exit
            .ok_or_else(|| Error("a block without an exit".into()))?;
        let len = block.insts.len();
        let Scratch {
            mut last,
            mut used,
            mut counts,
            mut shadowed,
            mut scaled,
            mut target,
            mut pcs,
            mut loc,
            mut aliases,
            mut free,
            mut spilled,
            mut slow,
            mut raises,
        } = std::mem::take(&mut self.scratch);
        // Backward: each value's last use, and which values nothing needs. A
        // set of a state field is not needed where a later one replaces it
        // before anything can see the field: no read of it, helper, access
        // that may fault, or check between them.
        last.clear();
        last.extend(0..len as u32);
        used.clear();
        used.resize(len, false);
        if let Exit::Branch(value, ..) | Exit::Computed(value) | Exit::Dispatch(value) = exit {
            last[value.0 as usize] = len as u32;
            used[value.0 as usize] = true;
        }
        shadowed.clear();
        for (index, &(ty, inst)) in block.insts.iter().enumerate().rev() {
            if pure(inst) && !used[index] {
                continue;
            }
            match inst {
                Inst::Set(offset, _) => {
                    let end = offset + u32::from(ty.bytes());
                    if shadowed
                        .iter()
                        .any(|&(start, stop)| start <= offset && end <= stop)
                    {
                        continue;
                    }
                    shadowed.push((offset, end));
                }
                Inst::Get(offset) => {
                    let end = offset + u32::from(ty.bytes());
                    shadowed.retain(|&(start, stop)| stop <= offset || end <= start);
                }
                Inst::Const(_)
                | Inst::Binary(..)
                | Inst::Unary(..)
                | Inst::Compare(..)
                | Inst::Select(..)
                | Inst::Zext(_)
                | Inst::Sext(_)
                | Inst::Trunc(_)
                | Inst::Widen(_)
                | Inst::Insert(..)
                | Inst::Counter
                | Inst::Crc32c(..)
                | Inst::Fence => {}
                _ => shadowed.clear(),
            }
            used[index] = true;
            for value in uses(inst).into_iter().flatten() {
                let value = value.0 as usize;
                if !used[value] {
                    used[value] = true;
                    if !matches!(inst, Inst::Keep(..)) {
                        last[value] = index as u32;
                    }
                } else if last[value] == value as u32 && !matches!(inst, Inst::Keep(..)) {
                    last[value] = index as u32;
                }
            }
        }
        // A value a fault may need lives up to the last access that may
        // raise one.
        let mut kept: [Option<(u32, Value)>; KEPT] = [None; KEPT];
        for (index, &(_, inst)) in block.insts.iter().enumerate() {
            match inst {
                Inst::Keep(offset, value) => {
                    let at = kept.iter().position(|keep| match keep {
                        Some((field, _)) => *field == offset,
                        None => true,
                    });
                    kept[at.expect("no more fields kept than the frontend has")] =
                        Some((offset, value));
                }
                Inst::Set(offset, _) => {
                    if let Some(at) = kept
                        .iter()
                        .position(|keep| keep.is_some_and(|(field, _)| field == offset))
                    {
                        kept[at..].rotate_left(1);
                        kept[KEPT - 1] = None;
                    }
                }
                Inst::Load(_)
                | Inst::Store(..)
                | Inst::Exchange(..)
                | Inst::Atomic(..)
                | Inst::Check(..)
                | Inst::Aligned(..)
                | Inst::Arithmetic(..) => {
                    for (_, value) in kept.iter().flatten() {
                        let value = value.0 as usize;
                        last[value] = last[value].max(index as u32);
                    }
                }
                _ => {}
            }
        }
        // A left shift by a constant whose one use is an addition's operand
        // becomes the addition's shifted register, which keeps the shifted
        // value alive until then.
        counts.clear();
        counts.resize(len, 0);
        for (index, &(_, inst)) in block.insts.iter().enumerate() {
            if used[index] {
                for value in uses(inst).into_iter().flatten() {
                    counts[value.0 as usize] += 1;
                }
            }
        }
        if let Exit::Branch(value, ..) | Exit::Computed(value) | Exit::Dispatch(value) = exit {
            counts[value.0 as usize] += 1;
        }
        scaled.clear();
        scaled.resize(len, 0);
        for (index, &(ty, inst)) in block.insts.iter().enumerate() {
            let Inst::Binary(Binary::Add, a, b) = inst else {
                continue;
            };
            if !used[index] || !matches!(ty, Type::I32 | Type::I64) {
                continue;
            }
            let shift = |value: Value| match block.insts[value.0 as usize].1 {
                Inst::Binary(Binary::Shl, inner, amount)
                    if counts[value.0 as usize] == 1 && block.insts[value.0 as usize].0 == ty =>
                {
                    match block.insts[amount.0 as usize].1 {
                        Inst::Const(amount) if amount > 0 && amount < 8 * u64::from(ty.bytes()) => {
                            Some((inner, amount as u8))
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            let constant = |value: Value| matches!(block.insts[value.0 as usize].1, Inst::Const(_));
            let fold = match (shift(b), shift(a)) {
                (Some(found), _) if !constant(a) => Some((b, found)),
                (_, Some(found)) if !constant(b) => Some((a, found)),
                _ => None,
            };
            if let Some((shifted, (inner, amount))) = fold {
                used[shifted.0 as usize] = false;
                scaled[shifted.0 as usize] = amount;
                let inner = inner.0 as usize;
                last[inner] = last[inner].max(index as u32);
            }
        }
        target.clear();
        target.resize(len, None);
        for (index, &(ty, inst)) in block.insts.iter().enumerate() {
            if let Inst::Set(offset, value) = inst
                && used[index]
                && ty == Type::I64
                && let Some(field) = self.field(offset)
            {
                // Through a view of no code, what defines the value may
                // define it in the field's register, where it lives on.
                let defined = match block.insts[value.0 as usize].1 {
                    Inst::Widen(inner) if last[value.0 as usize] == index as u32 => inner.0,
                    _ => value.0,
                } as usize;
                let between = block.insts[defined + 1..index].iter().all(|&(_, inst)| {
                    matches!(inst, Inst::Const(_))
                        || matches!(inst, Inst::Widen(inner) if inner.0 as usize == defined)
                });
                if between && defines(block.insts[defined].1) {
                    target[defined] = Some(field);
                }
            }
        }
        // A branch on a comparison used only there takes the comparison's
        // condition flags if nothing after it sets them.
        let fused = match exit {
            Exit::Branch(condition, ..) => {
                let index = condition.0 as usize;
                let compare = matches!(block.insts[index].1, Inst::Compare(..));
                let unset = block.insts[index + 1..].iter().all(|&(_, inst)| {
                    matches!(
                        inst,
                        Inst::Const(_)
                            | Inst::Get(_)
                            | Inst::Set(..)
                            | Inst::Keep(..)
                            | Inst::Zext(_)
                            | Inst::Sext(_)
                            | Inst::Trunc(_)
                            | Inst::Widen(_)
                    ) || (host::ARITHMETIC_PRESERVES_FLAGS
                        && matches!(inst, Inst::Insert(..) | Inst::Binary(..) | Inst::Unary(..)))
                });
                (compare && unset && counts[index] == 1 && last[index] == len as u32)
                    .then_some(index)
            }
            _ => None,
        };
        pcs.clear();
        pcs.resize(len, pc);
        for (mark, &(start, address)) in block.marks.iter().enumerate() {
            let end = block
                .marks
                .get(mark + 1)
                .map_or(len, |&(end, _)| end as usize);
            pcs[start as usize..end].fill(address);
        }
        // The temporaries, then the unused pinned registers, whose fields the
        // routines that store the pinned registers must find reloaded.
        let mut regs = [0; MAX_TEMPS];
        regs[..TEMPS.len()].copy_from_slice(&TEMPS);
        let mut count = TEMPS.len();
        let mut fields = Vec::new();
        for (field, &(offset, reg)) in self.pinned.iter().enumerate() {
            if unused & 1 << field == 0 {
                continue;
            }
            if offset % 8 != 0 || offset / 8 >= 4096 {
                return Err(Error("an unused pinned field beyond a load's reach".into()));
            }
            regs[count] = reg;
            count += 1;
            fields.push((offset, reg));
        }
        let mut lower = Lower {
            codegen: self,
            regs,
            count,
            unused,
            block,
            helpers,
            pc,
            pcs,
            asm: Asm::new(
                base,
                self.tlb + (tlb * size_of::<Entry>()) as u32,
                self.jumps,
                mode,
                self.routines,
            ),
            loc: {
                loc.clear();
                loc.resize(len, Loc::None);
                loc
            },
            last,
            used,
            scaled,
            target,
            fused,
            flags: None,
            kept: [None; KEPT],
            temps: [None; MAX_TEMPS],
            aliases: {
                aliases.resize(self.pinned.len(), Vec::new());
                aliases.iter_mut().for_each(Vec::clear);
                aliases
            },
            free: {
                free.clear();
                free.extend((count as u32..SPILLS as u32).rev());
                free
            },
            spilled: {
                spilled.clear();
                spilled
            },
            slow: {
                slow.clear();
                slow
            },
            raises: {
                raises.clear();
                raises
            },
            now: 0,
        };
        lower.asm.take_unused(&fields);
        let request = lower.asm.check_exit();
        for (index, &(ty, inst)) in block.insts.iter().enumerate() {
            if lower.used[index] {
                lower.now = index as u32;
                lower.inst(index, ty, inst)?;
                lower.release();
            }
        }
        lower.now = len as u32;
        lower.exit(exit)?;
        let Lower {
            mut asm,
            regs,
            last,
            used,
            scaled,
            target,
            pcs,
            loc,
            aliases,
            free,
            spilled,
            slow,
            raises,
            ..
        } = lower;
        asm.bind(request);
        asm.request(pc);
        for slow in &slow {
            let saved = |mask: u32| -> Vec<(Reg, u32)> {
                (0..MAX_TEMPS)
                    .filter(|&i| mask & 1 << i != 0)
                    .map(|i| (regs[i], slot(i as u32)))
                    .collect()
            };
            asm.slow_path(
                slow.labels,
                slow.access,
                (&saved(slow.saves | slow.held), &saved(slow.saves)),
                slow.pc,
                slow.fixes(),
            );
        }
        for raise in &raises {
            asm.bind(raise.label);
            asm.store_context(
                Type::I64,
                raise.address,
                offset_of!(Head, fault_address) as u32,
            );
            asm.fix(raise.fixes());
            asm.raise(raise.fault, raise.pc);
        }
        self.scratch = Scratch {
            last,
            used,
            counts,
            shadowed,
            scaled,
            target,
            pcs,
            loc,
            aliases,
            free,
            spilled,
            slow,
            raises,
        };
        Ok(asm.finish())
    }
}

/// Whether nothing but its value comes of the instruction.
fn pure(inst: Inst) -> bool {
    matches!(
        inst,
        Inst::Const(_)
            | Inst::Get(_)
            | Inst::Binary(..)
            | Inst::Unary(_, _)
            | Inst::Compare(..)
            | Inst::Select(..)
            | Inst::Zext(_)
            | Inst::Sext(_)
            | Inst::Trunc(_)
            | Inst::Widen(_)
            | Inst::Insert(..)
            | Inst::Counter
            | Inst::Read(..)
            | Inst::GetAt(..)
    )
}

/// Whether the instruction's pattern writes its value to a register it is
/// given.
fn defines(inst: Inst) -> bool {
    matches!(
        inst,
        Inst::Binary(..)
            | Inst::Unary(..)
            | Inst::Compare(..)
            | Inst::Select(..)
            | Inst::Zext(_)
            | Inst::Sext(_)
            | Inst::Insert(..)
            | Inst::Load(_)
    )
}

fn uses(inst: Inst) -> [Option<Value>; 3] {
    match inst {
        Inst::Const(_)
        | Inst::Get(_)
        | Inst::Fence
        | Inst::Counter
        | Inst::Raised
        | Inst::Vector(..)
        | Inst::Table(..)
        | Inst::Clear(..)
        | Inst::Arithmetic(..)
        | Inst::FloatToInt(..)
        | Inst::FloatCompare(..) => [None; 3],
        Inst::Set(_, v)
        | Inst::Keep(_, v)
        | Inst::Widen(v)
        | Inst::IntToFloat(_, _, v)
        | Inst::Unary(_, v)
        | Inst::Check(v, _)
        | Inst::Aligned(v, ..)
        | Inst::Load(v)
        | Inst::Zext(v)
        | Inst::Sext(v)
        | Inst::Trunc(v)
        | Inst::Flush(v)
        | Inst::GetAt(_, v) => [Some(v), None, None],
        Inst::Store(a, b)
        | Inst::Insert(a, b, _)
        | Inst::Binary(_, a, b)
        | Inst::Compare(_, a, b)
        | Inst::Atomic(_, a, b)
        | Inst::Call(_, a, b)
        | Inst::Read(_, a, b)
        | Inst::Crc32c(a, b)
        | Inst::SetAt(_, a, b) => [Some(a), Some(b), None],
        Inst::Select(c, a, b) | Inst::Exchange(c, a, b) | Inst::CallIf(c, _, a, b) => {
            [Some(c), Some(a), Some(b)]
        }
    }
}

fn mask(ty: Type) -> u64 {
    u64::MAX >> (64 - 8 * u32::from(ty.bytes()))
}

/// The registers `operands` hold, for a choice of register to avoid; a
/// constant gives `Reg::MAX`, which names none, so nothing is allocated.
fn registers<const N: usize>(operands: &[Operand; N]) -> [Reg; N] {
    operands.map(|operand| match operand {
        Operand::Reg(reg) => reg,
        Operand::Imm(_) => Reg::MAX,
    })
}

#[derive(Clone, Copy)]
enum Loc {
    None,
    Const(u64),
    Reg(Reg),
    Spill(u32),
}

/// The most pinned fields [`Inst::Keep`] names at once.
const KEPT: usize = 4;

/// What a fault's path puts in the pinned registers kept for it.
type Fixes = ([(Reg, Fix); KEPT], usize);

/// A check's raise of a fault at a guest instruction, out of line.
struct Raise {
    label: Label,
    fault: u64,
    pc: u64,
    address: Operand,
    fixes: Fixes,
}

impl Raise {
    fn fixes(&self) -> &[(Reg, Fix)] {
        &self.fixes.0[..self.fixes.1]
    }
}

struct Slow {
    labels: (Label, Label),
    access: Access,
    /// The temporaries it keeps, by index, and those only a fault reads.
    saves: u32,
    held: u32,
    /// The guest instruction a fault reports.
    pc: u64,
    fixes: Fixes,
}

impl Slow {
    fn fixes(&self) -> &[(Reg, Fix)] {
        &self.fixes.0[..self.fixes.1]
    }
}

/// What a temporary holding a constant for one instruction holds.
const SCRATCH: u32 = u32::MAX;

struct Lower<'a> {
    codegen: &'a Codegen,
    /// The registers values take: the temporaries, then those of the
    /// pinned fields the mode leaves unused, which are set in `unused`.
    regs: [Reg; MAX_TEMPS],
    count: usize,
    unused: u64,
    block: &'a ir::Block,
    helpers: &'a Helpers,
    /// The block's guest address, and each instruction's.
    pc: u64,
    pcs: Vec<u64>,
    asm: Asm,
    loc: Vec<Loc>,
    /// Each value's last use, by instruction; the exit's index for the
    /// branch condition.
    last: Vec<u32>,
    /// The instructions that need code.
    used: Vec<bool>,
    /// The amount of each left shift an addition takes as its shifted
    /// register, which needs no code of its own.
    scaled: Vec<u8>,
    /// The pinned field each value is defined in, where a set of it comes
    /// straight after.
    target: Vec<Option<usize>>,
    /// The comparison the exit branches on with its flags, and its
    /// condition once compared.
    fused: Option<usize>,
    flags: Option<ir::Condition>,
    /// The values a fault finds in pinned fields, by field.
    kept: [Option<(usize, u32)>; KEPT],
    /// The value each register in `regs` holds.
    temps: [Option<u32>; MAX_TEMPS],
    /// The values read from each pinned field since it last changed, which
    /// are in its register while they live.
    aliases: Vec<Vec<u32>>,
    /// Free spill slots, and the values in the others.
    free: Vec<u32>,
    spilled: Vec<u32>,
    slow: Vec<Slow>,
    raises: Vec<Raise>,
    now: u32,
}

fn slot(slot: u32) -> u32 {
    (offset_of!(Head, spill) + 8 * slot as usize) as u32
}

/// The most registers values take: the temporaries and every pinned one.
const MAX_TEMPS: usize = TEMPS.len() + host::PINNED.len();

fn undefined() -> Error {
    Error("a value used before its definition".into())
}

impl Lower<'_> {
    fn regs(&self) -> &[Reg] {
        &self.regs[..self.count]
    }

    fn temp(&self, reg: Reg) -> usize {
        self.regs()
            .iter()
            .position(|&temp| temp == reg)
            .expect("a temporary")
    }

    fn live(&self, value: u32) -> bool {
        value != SCRATCH && self.last[value as usize] > self.now
    }

    /// The pinned field a state access of `ty` at `offset` is, if any; a
    /// pinned field is reached only from its start.
    fn pinned(&self, offset: u32, ty: Type) -> Result<Option<usize>, Error> {
        let at = self.codegen.state + offset;
        for (field, &(start, _)) in self.codegen.pinned.iter().enumerate() {
            if at == start && self.unused & 1 << field != 0 {
                return Err(Error("a pinned field its mode leaves unused".into()));
            }
            if at == start {
                return Ok(Some(field));
            }
            if at < start + 8 && start < at + u32::from(ty.bytes()) {
                return Err(Error("a pinned field reached in part".into()));
            }
        }
        Ok(None)
    }

    /// Checks that `array`'s accesses of `ty` stay within the state, clear of
    /// every pinned field, and within the stride.
    fn array(&self, array: Array, ty: Type) -> Result<(), Error> {
        let start = self.codegen.state + array.offset;
        let end = start + array.extent(ty);
        let pinned = self.codegen.pinned.iter();
        if u32::from(ty.bytes()) > 1 << array.stride_shift()
            || array.offset + array.extent(ty) > self.codegen.state_len
            || pinned
                .clone()
                .any(|&(field, _)| field < end && start < field + 8)
        {
            return Err(Error(format!(
                "an array of state fields out of bounds: {array:?}"
            )));
        }
        Ok(())
    }

    /// The pinned field `reg` holds, unless the mode leaves it unused and
    /// the register holds values.
    fn pinned_reg(&self, reg: Reg) -> Option<usize> {
        self.codegen
            .pinned
            .iter()
            .position(|&(_, pinned)| pinned == reg)
            .filter(|&field| self.unused & 1 << field == 0)
    }

    fn spill(&mut self, value: u32, reg: Reg) -> Result<(), Error> {
        let at = self
            .free
            .pop()
            .ok_or_else(|| Error("a block needs more spill slots than the context has".into()))?;
        self.asm
            .store_context(Type::I64, Operand::Reg(reg), slot(at));
        self.loc[value as usize] = Loc::Spill(at);
        self.spilled.push(value);
        Ok(())
    }

    /// A free temporary outside `locked`, spilling the value used furthest
    /// ahead if none is.
    fn take(&mut self, locked: &[Reg]) -> Result<Reg, Error> {
        let regs = self.regs;
        let open = |index: usize| !locked.contains(&regs[index]);
        if let Some(index) = (0..self.count).find(|&i| self.temps[i].is_none() && open(i)) {
            return Ok(regs[index]);
        }
        let victim = (0..self.count)
            .filter(|&i| open(i) && self.temps[i] != Some(SCRATCH))
            .max_by_key(|&i| self.temps[i].map(|value| self.last[value as usize]))
            .ok_or_else(|| Error("no temporary to spill".into()))?;
        let value = self.temps[victim].take().unwrap();
        self.spill(value, regs[victim])?;
        Ok(regs[victim])
    }

    /// `value` in a register outside `locked`'s, unless it is in one.
    fn reg(&mut self, value: Value, locked: &[Reg]) -> Result<Reg, Error> {
        let index = value.0 as usize;
        Ok(match self.loc[index] {
            Loc::Reg(reg) => reg,
            Loc::Spill(at) => {
                let reg = self.take(locked)?;
                self.asm.load_context(Type::I64, reg, slot(at));
                self.free.push(at);
                self.spilled.retain(|&spilled| spilled != value.0);
                self.loc[index] = Loc::Reg(reg);
                self.temps[self.temp(reg)] = Some(value.0);
                reg
            }
            Loc::Const(constant) => {
                let reg = self.take(locked)?;
                self.asm.mov_imm(reg, constant);
                self.temps[self.temp(reg)] = Some(SCRATCH);
                reg
            }
            Loc::None => return Err(undefined()),
        })
    }

    fn operand(&mut self, value: Value, locked: &[Reg]) -> Result<Operand, Error> {
        match self.loc[value.0 as usize] {
            Loc::Const(constant) => Ok(Operand::Imm(constant)),
            _ => Ok(Operand::Reg(self.reg(value, locked)?)),
        }
    }

    /// A register for the value instruction `index` defines, outside its
    /// operands'; operands used for the last time give theirs up first.
    fn define<const N: usize>(
        &mut self,
        index: usize,
        operands: &[Operand; N],
    ) -> Result<Reg, Error> {
        self.release();
        if let Some(field) = self.target[index] {
            // The operands have given up their registers, but still hold them.
            self.evict(field, &registers(operands))?;
            let reg = self.codegen.pinned[field].1;
            self.loc[index] = Loc::Reg(reg);
            self.aliases[field].push(index as u32);
            return Ok(reg);
        }
        let reg = self.take(&registers(operands))?;
        self.temps[self.temp(reg)] = Some(index as u32);
        self.loc[index] = Loc::Reg(reg);
        Ok(reg)
    }

    /// Frees what the values dead after this instruction hold.
    fn release(&mut self) {
        for index in 0..self.count {
            if self.temps[index].is_some_and(|value| !self.live(value)) {
                self.temps[index] = None;
            }
        }
        let mut index = 0;
        while index < self.spilled.len() {
            let value = self.spilled[index];
            if self.live(value) {
                index += 1;
                continue;
            }
            if let Loc::Spill(at) = self.loc[value as usize] {
                self.free.push(at);
            }
            self.spilled.swap_remove(index);
        }
    }

    /// Moves the values still needed out of pinned field `field`'s register
    /// before it changes, into registers outside `locked`.
    fn evict(&mut self, field: usize, locked: &[Reg]) -> Result<(), Error> {
        let pinned = self.codegen.pinned[field].1;
        for index in 0..self.aliases[field].len() {
            let value = self.aliases[field][index];
            if self.live(value) {
                let reg = self.take(locked)?;
                self.asm.mov(reg, pinned);
                self.temps[self.temp(reg)] = Some(value);
                self.loc[value as usize] = Loc::Reg(reg);
            }
        }
        self.aliases[field].clear();
        Ok(())
    }

    fn inst(&mut self, index: usize, ty: Type, inst: Inst) -> Result<(), Error> {
        let state = self.codegen.state;
        match inst {
            Inst::Const(constant) => self.loc[index] = Loc::Const(constant & mask(ty)),
            Inst::Get(offset) => match self.pinned(offset, ty)? {
                Some(field) => {
                    self.loc[index] = Loc::Reg(self.codegen.pinned[field].1);
                    self.aliases[field].push(index as u32);
                }
                None => {
                    let rd = self.define(index, &[])?;
                    self.asm.load_context(ty, rd, state + offset);
                }
            },
            Inst::Set(offset, value) => match self.pinned(offset, ty)? {
                Some(_) if ty != Type::I64 => {
                    return Err(Error("a pinned field written in part".into()));
                }
                Some(field) => {
                    self.kept_set(field);
                    let held = match self.loc[value.0 as usize] {
                        Loc::Reg(reg) => Some(reg),
                        _ => None,
                    };
                    let pinned = self.codegen.pinned[field].1;
                    // Defined there, with only its views in the register.
                    if held == Some(pinned) && self.defined_in(field, value.0) {
                        return Ok(());
                    }
                    self.evict(field, held.as_slice())?;
                    match self.loc[value.0 as usize] {
                        Loc::Const(constant) => self.asm.mov_imm(pinned, constant),
                        Loc::Reg(reg) => self.asm.mov(pinned, reg),
                        Loc::Spill(at) => self.asm.load_context(Type::I64, pinned, slot(at)),
                        Loc::None => return Err(undefined()),
                    }
                }
                None => {
                    let value = self.operand(value, &[])?;
                    self.asm.store_context(ty, value, state + offset);
                }
            },
            Inst::Load(address) => {
                let address = self.reg(address, &[])?;
                let rd = self.define(index, &[Operand::Reg(address)])?;
                self.access(index, Some(rd), |asm| {
                    let labels = asm.guest_load(ty, rd, address);
                    (labels, Access::Load(ty, rd, address))
                })?;
            }
            Inst::Store(address, value) => {
                let address = self.reg(address, &[])?;
                let value = self.operand(value, &[address])?;
                self.access(index, None, |asm| {
                    let labels = asm.guest_store(ty, address, value);
                    (labels, Access::Store(ty, address, value))
                })?;
            }
            Inst::Exchange(address, expected, new) => {
                let address = self.reg(address, &[])?;
                let expected = self.reg(expected, &[address])?;
                let new = self.reg(new, &[address, expected])?;
                let rd = self.define(index, &[address, expected, new].map(Operand::Reg))?;
                self.access(index, Some(rd), |asm| {
                    let labels = asm.guest_exchange(ty, rd, address, expected, new);
                    (labels, Access::Exchange(ty, rd, address, expected, new))
                })?;
            }
            Inst::Atomic(op, address, operand) => {
                let address = self.reg(address, &[])?;
                let operand = self.reg(operand, &[address])?;
                let rd = self.define(index, &[address, operand].map(Operand::Reg))?;
                self.access(index, Some(rd), |asm| {
                    let labels = asm.guest_atomic(op, ty, rd, address, operand);
                    (labels, Access::Atomic(op, ty, rd, address, operand))
                })?;
            }
            Inst::Binary(Binary::Add, a, b)
                if self.scaled[a.0 as usize] != 0 || self.scaled[b.0 as usize] != 0 =>
            {
                let (other, shifted) = match self.scaled[b.0 as usize] {
                    0 => (b, a),
                    _ => (a, b),
                };
                let amount = self.scaled[shifted.0 as usize];
                let Inst::Binary(Binary::Shl, inner, _) = self.block.insts[shifted.0 as usize].1
                else {
                    return Err(undefined());
                };
                let other = self.reg(other, &[])?;
                let inner = self.reg(inner, &[other])?;
                let rd = self.define(index, &[Operand::Reg(other), Operand::Reg(inner)])?;
                self.asm.add_shifted(ty, rd, other, inner, amount);
            }
            Inst::Binary(op, a, b) => {
                let commutes = matches!(
                    op,
                    Binary::Add | Binary::And | Binary::Or | Binary::Xor | Binary::Mul
                );
                let constant = |value: Value| matches!(self.loc[value.0 as usize], Loc::Const(_));
                let (a, b) = match commutes && constant(a) && !constant(b) {
                    true => (b, a),
                    false => (a, b),
                };
                let a = self.reg(a, &[])?;
                let b = self.operand(b, &[a])?;
                let rd = self.define(index, &[Operand::Reg(a), b])?;
                self.asm.binary(op, ty, rd, a, b);
            }
            Inst::Unary(op, value) => {
                let rn = self.reg(value, &[])?;
                let rd = self.define(index, &[Operand::Reg(rn)])?;
                self.asm.unary(op, ty, rd, rn);
            }
            Inst::Check(value, fault) | Inst::Aligned(value, _, fault) => {
                let pc = self.pcs[index];
                let operand = self.operand(value, &[])?;
                let (mask, address) = match inst {
                    Inst::Aligned(_, mask, _) => (mask, operand),
                    _ => (u8::MAX, Operand::Imm(pc)),
                };
                let label = match operand {
                    Operand::Imm(v) if v & u64::from(mask) == 0 => return Ok(()),
                    Operand::Imm(_) => self.asm.always(),
                    Operand::Reg(r) => self.asm.branch_nonzero(r, mask),
                };
                let (fixes, _) = self.fixes(false)?;
                self.raises.push(Raise {
                    label,
                    fault,
                    pc,
                    address,
                    fixes,
                });
            }
            Inst::Raised => {
                let rd = self.define(index, &[])?;
                self.asm.raised(rd);
            }
            Inst::Fence => self.asm.fence(),
            Inst::Vector(op, dst, a, b) => self.asm.vector(op, state + dst, state + a, state + b),
            Inst::Clear(offset, count) => self.asm.clear(state + offset, count),
            Inst::Table(dst, index) => {
                let table = self.block.tables[index as usize];
                let rows = table.rows.map(|offset| state + offset);
                let mut indices = table.indices;
                if let ir::Indices::Field { offset, .. } = &mut indices {
                    *offset += state;
                }
                self.asm.table(state + dst, &rows[..table.count], indices);
            }
            Inst::Arithmetic(op, p, mut form, fields, nan, exact_flush) => {
                match &mut form {
                    ir::FloatForm::Scalar { addend } => *addend += state,
                    ir::FloatForm::Packed { scratch, .. } => *scratch += state,
                }
                if let Some(label) =
                    self.asm
                        .arithmetic(op, p, form, fields.map(|at| state + at), exact_flush)
                {
                    let (fixes, _) = self.fixes(false)?;
                    self.raises.push(Raise {
                        label,
                        fault: nan.into(),
                        pc: self.pcs[index],
                        address: Operand::Imm(self.pcs[index]),
                        fixes,
                    });
                }
            }
            Inst::FloatToInt(offset, precision, conversion) => {
                let rd = self.define(index, &[])?;
                self.asm
                    .float_to_int(ty, rd, state + offset, precision, conversion);
            }
            Inst::IntToFloat(offset, precision, value) => {
                let from = self.block.ty(value);
                let rn = self.reg(value, &[])?;
                self.asm.int_to_float(state + offset, precision, from, rn);
            }
            Inst::Counter => {
                let rd = self.define(index, &[])?;
                self.asm.counter(rd);
            }
            Inst::Crc32c(crc, data) => {
                let size = self.block.ty(data);
                let crc = self.reg(crc, &[])?;
                let data = self.reg(data, &[crc])?;
                let rd = self.define(index, &[Operand::Reg(crc), Operand::Reg(data)])?;
                self.asm.crc32c(size, rd, crc, data);
            }
            Inst::FloatCompare(a, b, precision, signaling) => {
                let rd = self.define(index, &[])?;
                self.asm
                    .float_compare(rd, (state + a, state + b), precision, signaling);
            }
            Inst::Compare(cc, a, b) => {
                let operands = self.block.ty(a);
                let a = self.reg(a, &[])?;
                let b = self.operand(b, &[a])?;
                if self.fused == Some(index) {
                    self.asm.compare(cc, operands, None, a, b);
                    self.flags = Some(cc);
                } else {
                    let rd = self.define(index, &[Operand::Reg(a), b])?;
                    self.asm.compare(cc, operands, Some(rd), a, b);
                }
            }
            Inst::Select(c, a, b) => {
                let c = self.reg(c, &[])?;
                let a = self.operand(a, &[c])?;
                let b = self.operand(b, &registers(&[Operand::Reg(c), a]))?;
                let rd = self.define(index, &[Operand::Reg(c), a, b])?;
                self.asm.select(rd, c, a, b);
            }
            Inst::Zext(value) | Inst::Sext(value) => {
                let signed = matches!(inst, Inst::Sext(_));
                let from = self.block.ty(value);
                if let Loc::Const(constant) = self.loc[value.0 as usize] {
                    let bits = 8 * u32::from(from.bytes());
                    let constant = match signed {
                        true => (((constant << (64 - bits)) as i64) >> (64 - bits)) as u64,
                        false => constant,
                    };
                    self.loc[index] = Loc::Const(constant & mask(ty));
                } else {
                    let rn = self.reg(value, &[])?;
                    let rd = self.define(index, &[Operand::Reg(rn)])?;
                    self.asm.extend(signed, from, rd, rn);
                }
            }
            Inst::Insert(base, value, shift) => {
                let width = self.block.ty(value);
                let base = self.reg(base, &[])?;
                let value = self.reg(value, &[base])?;
                let rd = self.define(index, &[base, value].map(Operand::Reg))?;
                self.asm.insert(rd, base, value, shift, width);
            }
            Inst::Trunc(value) | Inst::Widen(value) => self.truncate(index, ty, value)?,
            Inst::Keep(offset, value) => {
                let field = self
                    .pinned(offset, Type::I64)?
                    .ok_or_else(|| Error("a field kept that is not pinned".into()))?;
                let at = self.kept.iter().position(|keep| match keep {
                    Some((kept, _)) => *kept == field,
                    None => true,
                });
                let at = at.ok_or_else(|| Error("too many fields kept".into()))?;
                self.kept[at] = Some((field, value.0));
            }
            Inst::Call(helper, a, b) | Inst::Read(helper, a, b) => {
                let state = self.codegen.state;
                self.call(
                    index,
                    helper as usize as u64,
                    state,
                    [Some(a), Some(b)],
                    None,
                )?;
            }
            Inst::CallIf(condition, helper, a, b) => {
                let state = self.codegen.state;
                let helper = helper as usize as u64;
                self.call(index, helper, state, [Some(a), Some(b)], Some(condition))?;
            }
            Inst::GetAt(array, at) => {
                self.array(array, ty)?;
                let at = self.reg(at, &[])?;
                let rd = self.define(index, &[Operand::Reg(at)])?;
                self.asm
                    .context_at(false, ty, Operand::Reg(rd), at, array, state);
            }
            Inst::SetAt(array, at, value) => {
                self.array(array, ty)?;
                let at = self.reg(at, &[])?;
                let value = self.operand(value, &[at])?;
                self.asm.context_at(true, ty, value, at, array, state);
            }
            Inst::Flush(address) => {
                let helper = self.helpers.flush as usize as u64;
                self.call(index, helper, 0, [Some(address), None], None)?;
            }
        }
        Ok(())
    }

    /// A guest access `emit` makes inline, with its slow path out of line;
    /// `rd` is the register it defines, if any.
    fn access(
        &mut self,
        index: usize,
        rd: Option<Reg>,
        emit: impl FnOnce(&mut Asm) -> ((Label, Label), Access),
    ) -> Result<(), Error> {
        let saves = self.saves(rd);
        let (fixes, held) = self.fixes(true)?;
        let (labels, access) = emit(&mut self.asm);
        self.slow.push(Slow {
            labels,
            access,
            saves,
            held,
            pc: self.pcs[index],
            fixes,
        });
        Ok(())
    }

    /// Forgets what a fault would find in pinned field `field`, now set.
    fn kept_set(&mut self, field: usize) {
        if let Some(at) = self
            .kept
            .iter()
            .position(|keep| keep.is_some_and(|(kept, _)| kept == field))
        {
            self.kept[at..].rotate_left(1);
            self.kept[KEPT - 1] = None;
        }
    }

    /// Whether the value is the one `define` put in pinned field `field`,
    /// or a view of it.
    fn defined_in(&self, field: usize, value: u32) -> bool {
        let root = match self.block.insts[value as usize].1 {
            Inst::Widen(inner) => inner.0 as usize,
            _ => value as usize,
        };
        self.target[root] == Some(field)
    }

    /// What a fault here must put in the pinned registers, and the
    /// temporaries it takes that from, which a slow path holds on to where
    /// `slow` as its call clobbers them.
    fn fixes(&self, slow: bool) -> Result<(Fixes, u32), Error> {
        let mut fixes = [(0, Fix::Imm(0)); KEPT];
        let (mut count, mut held) = (0, 0);
        for (field, value) in self.kept.iter().flatten() {
            let pinned = self.codegen.pinned[*field].1;
            let fix = match self.loc[*value as usize] {
                Loc::Const(constant) => Fix::Imm(constant),
                Loc::Spill(at) => Fix::Slot(slot(at)),
                Loc::Reg(reg) if self.regs().contains(&reg) && slow => {
                    held |= 1 << self.temp(reg);
                    Fix::Slot(slot(self.temp(reg) as u32))
                }
                Loc::Reg(reg) => Fix::Reg(reg),
                Loc::None => return Err(undefined()),
            };
            fixes[count] = (pinned, fix);
            count += 1;
        }
        Ok(((fixes, count), held))
    }

    /// The temporaries live after this instruction but for `except`, by
    /// index, for a slow path to keep.
    fn saves(&self, except: Option<Reg>) -> u32 {
        (0..self.count)
            .filter(|&i| self.temps[i].is_some_and(|value| self.live(value)))
            .filter(|&i| Some(self.regs[i]) != except)
            .fold(0, |saves, i| saves | 1 << i)
    }

    /// A narrower view of a value, which keeps its register: the bits above
    /// a type are undefined.
    fn truncate(&mut self, index: usize, ty: Type, value: Value) -> Result<(), Error> {
        let field = match self.loc[value.0 as usize] {
            Loc::Const(constant) => {
                self.loc[index] = Loc::Const(constant & mask(ty));
                return Ok(());
            }
            Loc::Reg(reg) => self.pinned_reg(reg),
            _ => None,
        };
        if let Some(field) = field {
            self.loc[index] = Loc::Reg(self.codegen.pinned[field].1);
            self.aliases[field].push(index as u32);
            return Ok(());
        }
        let reg = self.reg(value, &[])?;
        if self.live(value.0) {
            let rd = self.define(index, &[Operand::Reg(reg)])?;
            self.asm.mov(rd, reg);
        } else {
            self.temps[self.temp(reg)] = Some(index as u32);
            self.loc[index] = Loc::Reg(reg);
        }
        Ok(())
    }

    /// A helper called with the context at `offset`, which may read and
    /// change the CPU state: values still needed leave the registers it
    /// clobbers and the pinned ones, which go to the state before it and
    /// come back after. With a `condition`, the call and the pinned
    /// registers' trip are skipped where it is zero.
    fn call(
        &mut self,
        index: usize,
        helper: u64,
        offset: u32,
        values: [Option<Value>; 2],
        condition: Option<Value>,
    ) -> Result<(), Error> {
        for field in 0..self.aliases.len() {
            let pinned = self.codegen.pinned[field].1;
            let mut index = 0;
            while index < self.aliases[field].len() {
                let value = self.aliases[field][index];
                if self.live(value) {
                    self.spill(value, pinned)?;
                    self.aliases[field].swap_remove(index);
                } else {
                    index += 1;
                }
            }
        }
        for i in 0..self.count {
            let reg = self.regs[i];
            let Some(value) = self.temps[i].take() else {
                continue;
            };
            if value != SCRATCH && self.last[value as usize] >= self.now {
                self.spill(value, reg)?;
            }
        }
        let skip = match condition {
            Some(condition) => {
                let skip = self.asm.label();
                let condition = match self.loc[condition.0 as usize] {
                    Loc::Reg(reg) => reg,
                    Loc::Spill(at) => {
                        self.asm.load_context(Type::I64, host::S0, slot(at));
                        host::S0
                    }
                    Loc::Const(constant) => {
                        self.asm.mov_imm(host::S0, constant);
                        host::S0
                    }
                    Loc::None => return Err(undefined()),
                };
                self.asm.branch_zero(condition, skip);
                Some(skip)
            }
            None => None,
        };
        // The unused pinned registers hold values, which are spilled: their
        // fields hold what the helper needs.
        let unused = self.unused;
        let used = || {
            self.codegen
                .pinned
                .iter()
                .enumerate()
                .filter(move |&(field, _)| unused & 1 << field == 0)
                .map(|(_, &pinned)| pinned)
        };
        for (offset, reg) in used() {
            self.asm.store_context(Type::I64, Operand::Reg(reg), offset);
        }
        let mut args = [Arg::Imm(0); 2];
        for (arg, value) in args.iter_mut().zip(values) {
            let Some(value) = value else {
                continue;
            };
            *arg = match self.loc[value.0 as usize] {
                Loc::Const(constant) => Arg::Imm(constant),
                Loc::Reg(reg) => Arg::Reg(reg),
                Loc::Spill(at) => Arg::Slot(slot(at)),
                Loc::None => return Err(undefined()),
            };
        }
        self.asm.call_helper(helper, offset, args);
        for (offset, reg) in used() {
            self.asm.load_context(Type::I64, reg, offset);
        }
        if let Some(skip) = skip {
            self.asm.bind(skip);
        }
        self.temps[self.temp(host::RESULT)] = Some(index as u32);
        self.loc[index] = Loc::Reg(host::RESULT);
        Ok(())
    }

    /// An exit to a fixed address, which may be chained only within the
    /// block's page: an exit across it returns to the dispatcher, which
    /// translates the target's address again.
    fn jump(&mut self, target: u64) {
        if target >> PAGE_BITS == self.pc >> PAGE_BITS {
            self.asm.exit(target);
        } else {
            self.asm.lookup_exit(Operand::Imm(target), true);
        }
    }

    fn exit(&mut self, exit: Exit) -> Result<(), Error> {
        let pc = self.codegen.pc;
        match exit {
            Exit::Jump(target) => self.jump(target),
            Exit::Lookup(target) => self.asm.lookup_exit(Operand::Imm(target), true),
            Exit::Computed(target) | Exit::Dispatch(target) => {
                let probe = matches!(exit, Exit::Computed(_));
                let target = self.operand(target, &[])?;
                self.asm.lookup_exit(target, probe);
            }
            Exit::Branch(condition, taken, fallthrough) => {
                if let Some(cc) = self.flags {
                    let label = self.asm.branch_if(cc);
                    self.jump(fallthrough);
                    self.asm.bind(label);
                    self.jump(taken);
                } else if let Loc::Const(constant) = self.loc[condition.0 as usize] {
                    let target = if constant & 0xff != 0 {
                        taken
                    } else {
                        fallthrough
                    };
                    self.jump(target);
                } else {
                    let condition = self.reg(condition, &[])?;
                    let label = self.asm.branch_nonzero(condition, u8::MAX);
                    self.jump(fallthrough);
                    self.asm.bind(label);
                    self.jump(taken);
                }
            }
            Exit::Stop(reason, address) => self.asm.stop(reason, address, pc),
            Exit::Raise(fault, address) => {
                self.asm.store_context(
                    Type::I64,
                    Operand::Imm(address),
                    offset_of!(Head, fault_address) as u32,
                );
                self.asm.raise(fault, address);
            }
            Exit::System(operation, address) => {
                let at = offset_of!(Head, operation) as u32;
                self.asm
                    .store_context(Type::I64, Operand::Imm(operation), at);
                self.asm.stop(SYSTEM, address, pc);
            }
        }
        Ok(())
    }
}
