//! Lowers a program's functions to SM5.1 tokens: each SSA value takes a lane of
//! a temporary, phis copy on their edges, and structured statements become
//! `if` and `loop`.
use crate::entry::{Class, Entry, Resource};
use crate::module::{
    BinaryOp, CastOp, Constant, Definition, Function, Instruction, Module, Type, TypeId, Value,
    ValueId,
};
use crate::structure::{Label, Statement, structure};
use crate::tokens::{Components, Index, Operand, Writer, kind, op};
use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use thufur_driver_protocol::dx12::atomic::Operation;

const MAX_POINTER_DEPTH: u32 = 16;

#[derive(Default)]
pub(crate) struct Shared {
    /// The immediate buffer, whose rows hold a scalar each.
    pub immediates: Vec<u32>,
    pub immediate_bases: HashMap<ValueId, u32>,
    /// Group shared globals, by the register each takes.
    pub memories: Vec<ValueId>,
    /// Some function reads the view's index.
    pub view: bool,
    /// The ranges of the heaps' registers that `createHandleFromHeap` reads,
    /// one for each resource type an annotation gives.
    pub heap: Vec<Resource>,
}

impl Shared {
    /// The range of the heap registers of `kind`'s type, declared once.
    pub fn heap_range(&mut self, entry: &Entry, kind: Resource) -> Result<u32> {
        let same = |r: &&Resource| {
            Resource {
                id: r.id,
                ..kind.clone()
            } == **r
        };
        if let Some(r) = self.heap.iter().find(same) {
            return Ok(r.id);
        }
        // The first ID the program's own ranges, the view words' constant
        // buffer and the other heap ranges leave free, under the device's
        // limits for each class.
        let limit = match kind.class {
            Class::ConstantBuffer | Class::UnorderedAccess => 64,
            Class::ShaderResource => 128,
            Class::Sampler => 16,
        };
        let view = crate::declare::view_buffer(entry);
        let taken = |id: u32| {
            entry
                .resources
                .iter()
                .chain(&self.heap)
                .any(|r| r.class == kind.class && r.id == id)
                || kind.class == Class::ConstantBuffer && id == view
        };
        let id = (0..limit)
            .find(|&id| !taken(id))
            .ok_or(Error::Unsupported("heap resource types"))?;
        self.heap.push(Resource { id, ..kind });
        Ok(id)
    }
}

/// A `dx.op` call's operands, its number first. Reads are only checked ones,
/// since a module can give any number of them.
#[derive(Clone, Copy)]
pub(crate) struct Arguments<'a>(&'a [ValueId]);

impl<'a> Arguments<'a> {
    pub fn new(values: &'a [ValueId]) -> Self {
        Self(values)
    }

    pub fn at(self, at: usize) -> Result<ValueId> {
        self.0.get(at).copied().ok_or(MISSING)
    }

    pub fn range(self, range: Range<usize>) -> Result<&'a [ValueId]> {
        self.0.get(range).ok_or(MISSING)
    }
}

const MISSING: Error = Error::Malformed("dx.op argument");

/// A resource a handle names: its range, and its register there.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Handle {
    pub class: Class,
    pub id: u32,
    pub index: Index,
}

#[derive(Clone, Debug)]
pub(crate) enum Pointer {
    /// An element of an indexable temporary, counted in scalars.
    Local { array: u32, index: Index },
    /// An element of the immediate buffer.
    Immediate { index: Index },
    /// A byte address in group shared memory.
    Shared { memory: u32, offset: Index },
}

#[derive(Clone, Debug)]
pub(crate) enum Location {
    Scalar(Operand),
    /// A register's four lanes, and the lane holding any status.
    Aggregate {
        register: u32,
        status: Option<Operand>,
    },
    /// Fields each in their own lane.
    Fields(Vec<Operand>),
    /// A 64-bit integer's low and high words.
    Wide(crate::wide::Pair),
    Handle(Handle),
    /// `createHandleFromHeap`'s descriptor, which takes its type from the
    /// annotation that follows: its register, and whether of the sampler heap.
    HeapHandle {
        index: Index,
        sampler: bool,
    },
    Pointer(Pointer),
}

pub(crate) struct Lower<'a> {
    pub module: &'a Module,
    pub entry: &'a Entry,
    pub kind: u32,
    pub values: &'a [Value],
    pub function: &'a Function,
    pub out: Writer,
    pub shared: &'a mut Shared,
    pub locations: HashMap<ValueId, Location>,
    pub next_lane: u32,
    /// Indexable temporaries, as how many scalars each holds.
    pub arrays: Vec<u32>,
    /// Which fields of each aggregate are read.
    pub used: HashMap<ValueId, u32>,
    /// A lane that says where a multilevel branch is going.
    pub branching: Option<(u32, u32)>,
    pub stack: Vec<Breakable>,
    pub in_patch_function: bool,
    /// Shader model 6.2's native 16-bit types, which the shader flags ask for:
    /// an f16 value is its f32 rounded to f16, an i16 one its low 16 bits.
    /// Without them 16-bit types are minimum precision and keep 32 bits.
    pub native16: bool,
}

/// A construct a `break` can leave.
pub(crate) struct Breakable {
    pub label: Label,
    pub is_loop: bool,
    pub exits: Vec<Label>,
    /// Something inside jumps past this construct.
    pub crossed: bool,
}

pub(crate) fn temp_write(lane: (u32, u32)) -> Operand {
    Operand::temp_write(lane.0, 1 << lane.1)
}

pub(crate) fn temp_read(lane: (u32, u32)) -> Operand {
    Operand::temp_lane(lane.0, lane.1)
}

fn unsupported<T>(what: &'static str) -> Result<T> {
    Err(Error::Unsupported(what))
}

impl Lower<'_> {
    pub fn lane(&mut self) -> (u32, u32) {
        let lane = self.next_lane;
        self.next_lane += 1;
        (lane / 4, lane % 4)
    }

    /// A whole register, for what writes four lanes.
    pub fn register(&mut self) -> u32 {
        let start = self.next_lane.next_multiple_of(4);
        self.next_lane = start + 4;
        start / 4
    }

    pub fn ty(&self, id: ValueId) -> Result<&Type> {
        let ty = self.value(id)?.ty;
        self.module.ty(ty)
    }

    fn value(&self, id: ValueId) -> Result<&Value> {
        self.values
            .get(id as usize)
            .ok_or(Error::Malformed("value"))
    }

    pub fn constant(&self, id: ValueId) -> Option<&Constant> {
        match &self.values.get(id as usize)?.definition {
            Definition::Constant(constant) => Some(constant),
            _ => None,
        }
    }

    pub fn constant_int(&self, id: ValueId) -> Option<i64> {
        match self.constant(id)? {
            Constant::Int(value) => Some(*value),
            Constant::Null => Some(0),
            _ => None,
        }
    }

    pub fn is_zero(&self, id: ValueId) -> bool {
        matches!(
            self.constant(id),
            Some(Constant::Null | Constant::Int(0) | Constant::Float(0))
        )
    }

    pub fn is_undef(&self, id: ValueId) -> bool {
        matches!(self.constant(id), Some(Constant::Undef))
    }

    fn literal(&self, id: ValueId, constant: &Constant) -> Result<Operand> {
        let ty = self.value(id)?.ty;
        Ok(Operand::literal(match (constant, self.module.ty(ty)?) {
            (Constant::Undef | Constant::Null, _) => 0,
            (Constant::Int(value), Type::Integer(1)) => {
                if *value != 0 {
                    u32::MAX
                } else {
                    0
                }
            }
            (Constant::Int(_), Type::Integer(64)) => return unsupported("64-bit integers"),
            (Constant::Int(value), Type::Integer(16)) if self.native16 => *value as u32 & 0xffff,
            (Constant::Int(value), _) => *value as u32,
            (Constant::Float(bits), Type::Float) => *bits as u32,
            (Constant::Float(bits), Type::Half) => half_to_float(*bits as u16),
            (Constant::Float(_), _) => return unsupported("double precision"),
            (Constant::Cast(..), _) => return unsupported("a scalar constant expression"),
            _ => return Err(Error::Malformed("constant as a scalar")),
        }))
    }

    pub fn source(&mut self, id: ValueId) -> Result<Operand> {
        if let Some(constant) = self.constant(id).cloned() {
            return self.literal(id, &constant);
        }
        match self.locations.get(&id) {
            Some(Location::Scalar(operand)) => Ok(operand.clone()),
            Some(_) => Err(Error::Malformed("not a scalar value")),
            None => Err(Error::Malformed("value used before it is defined")),
        }
    }

    pub fn handle(&self, id: ValueId) -> Result<Handle> {
        match self.locations.get(&id) {
            Some(Location::Handle(handle)) => Ok(handle.clone()),
            _ => Err(Error::Malformed("not a handle")),
        }
    }

    pub fn resource(&self, handle: &Handle) -> Result<&Resource> {
        (self.entry.resources.iter())
            .chain(&self.shared.heap)
            .find(|r| r.class == handle.class && r.id == handle.id)
            .ok_or(Error::Malformed("handle of no resource"))
    }

    pub fn resource_operand(&self, handle: &Handle, components: Components) -> Operand {
        let kind = match handle.class {
            Class::ShaderResource => kind::RESOURCE,
            Class::UnorderedAccess => kind::UAV,
            Class::ConstantBuffer => kind::CONSTANT_BUFFER,
            Class::Sampler => kind::SAMPLER,
        };
        Operand::new(
            kind,
            components,
            vec![Index::Immediate(handle.id), handle.index.clone()],
        )
    }

    pub fn index(&mut self, id: ValueId, base: u32) -> Result<Index> {
        if let Some(value) = self.constant_int(id) {
            return Ok(Index::Immediate(base.wrapping_add(value as u32)));
        }
        let mut source = self.source(id)?;
        // A relative index is always a temporary's lane.
        if source.kind != kind::TEMP {
            let lane = self.lane();
            self.out.emit(op::MOV, &[&temp_write(lane), &source]);
            source = temp_read(lane);
        }
        Ok(Index::Relative(base, Box::new(source)))
    }

    /// A new scalar for a value, returned for writing.
    pub fn define(&mut self, id: ValueId) -> Operand {
        let lane = self.lane();
        self.locations.insert(id, Location::Scalar(temp_read(lane)));
        temp_write(lane)
    }

    /// A register holding these scalars in its first lanes.
    pub fn vector(&mut self, lanes: &[Operand]) -> u32 {
        let register = self.register();
        for (at, lane) in lanes.iter().enumerate() {
            let dest = Operand::temp_write(register, 1 << at);
            self.out.emit(op::MOV, &[&dest, lane]);
        }
        register
    }

    pub fn vector_of(&mut self, ids: &[ValueId]) -> Result<u32> {
        let mut lanes = Vec::with_capacity(ids.len());
        for &id in ids {
            lanes.push(if self.is_undef(id) {
                Operand::literal(0)
            } else {
                self.source(id)?
            });
        }
        Ok(self.vector(&lanes))
    }

    fn instruction(&mut self, result: Option<ValueId>, instruction: &Instruction) -> Result<()> {
        match instruction {
            Instruction::Binary {
                op: binary,
                lhs,
                rhs,
            } => {
                let result = result.ok_or(Error::Malformed("binary without a result"))?;
                self.binary(result, *binary, *lhs, *rhs)
            }
            Instruction::Cast { op: cast, value } => {
                let result = result.ok_or(Error::Malformed("cast without a result"))?;
                self.cast(result, *cast, *value)
            }
            Instruction::Compare {
                predicate,
                lhs,
                rhs,
            } => {
                let result = result.ok_or(Error::Malformed("compare without a result"))?;
                self.compare(result, *predicate, *lhs, *rhs)
            }
            Instruction::Select {
                condition,
                then,
                otherwise,
            } => {
                let result = result.ok_or(Error::Malformed("select without a result"))?;
                if self.is_wide(result)? {
                    return self.wide_select(result, *condition, *then, *otherwise);
                }
                let (c, a, b) = (
                    self.source(*condition)?,
                    self.source(*then)?,
                    self.source(*otherwise)?,
                );
                let dest = self.define(result);
                self.out.emit(op::MOVC, &[&dest, &c, &a, &b]);
                Ok(())
            }
            Instruction::ExtractValue { aggregate, indices } => {
                let result = result.ok_or(Error::Malformed("extract without a result"))?;
                let &[index] = indices.as_slice() else {
                    return unsupported("nested extractvalue");
                };
                let wide = self.is_wide(result)?;
                if matches!(self.locations.get(aggregate), Some(Location::Fields(_))) {
                    // Fields hold a 64-bit member as two lanes, low word first.
                    let Type::Struct { elements, .. } = self.ty(*aggregate)? else {
                        return Err(Error::Malformed("extract from a scalar"));
                    };
                    let before = elements
                        .get(..index as usize)
                        .ok_or(Error::Malformed("field"))?;
                    let mut first = 0;
                    for &element in before {
                        first += self.module.scalars(element)? as usize;
                    }
                    let Some(Location::Fields(fields)) = self.locations.get(aggregate) else {
                        unreachable!()
                    };
                    let field =
                        |lane: usize| fields.get(lane).cloned().ok_or(Error::Malformed("field"));
                    let location = if wide {
                        Location::Wide([field(first)?, field(first + 1)?])
                    } else {
                        Location::Scalar(field(first)?)
                    };
                    self.locations.insert(result, location);
                    return Ok(());
                }
                let Some(Location::Aggregate { register, status }) = self.locations.get(aggregate)
                else {
                    return Err(Error::Malformed("extract from a scalar"));
                };
                if wide {
                    if index >= 2 {
                        return Err(Error::Malformed("64-bit field"));
                    }
                    // A 64-bit field takes two lanes, low word first.
                    let pair = [2 * index, 2 * index + 1].map(|lane| temp_read((*register, lane)));
                    self.locations.insert(result, Location::Wide(pair));
                    return Ok(());
                }
                let location = if index < 4 {
                    Operand::temp_lane(*register, index)
                } else {
                    status.clone().ok_or(Error::Malformed("no status field"))?
                };
                self.locations.insert(result, Location::Scalar(location));
                Ok(())
            }
            // Phis take their lanes before the code runs.
            Instruction::Phi { .. } => Ok(()),
            Instruction::Alloca { element } => {
                let result = result.ok_or(Error::Malformed("alloca without a result"))?;
                let count = self.module.scalars(*element)?;
                let array = self.arrays.len() as u32;
                self.arrays.push(count);
                self.locations.insert(
                    result,
                    Location::Pointer(Pointer::Local {
                        array,
                        index: Index::Immediate(0),
                    }),
                );
                Ok(())
            }
            Instruction::Gep { base, indices } => {
                let result = result.ok_or(Error::Malformed("gep without a result"))?;
                self.gep(result, *base, indices)
            }
            Instruction::Load { pointer } => {
                let result = result.ok_or(Error::Malformed("load without a result"))?;
                let target = self.pointer(*pointer)?;
                if self.is_wide(result)? {
                    return self.wide_load(result, target);
                }
                self.load(result, target)
            }
            Instruction::Store { pointer, value } => {
                let target = self.pointer(*pointer)?;
                if self.is_wide(*value)? {
                    return self.wide_store(target, *value);
                }
                let value = self.source(*value)?;
                self.store(target, &value)
            }
            Instruction::Call { callee, args } => self.call(result, *callee, args),
            Instruction::AtomicRmw {
                pointer,
                value,
                op: operation,
            } => {
                let result = result.ok_or(Error::Malformed("atomic without a result"))?;
                let Pointer::Shared { memory, offset } = self.pointer(*pointer)? else {
                    return unsupported("atomic on local memory");
                };
                let address = self.address(&offset);
                let memory = Operand::register(kind::SHARED, memory, Components::None);
                let (opcode, operation) = match operation {
                    0 => (op::ATOMIC_EXCHANGE, Operation::Exchange),
                    1 => (op::ATOMIC_IADD, Operation::Add),
                    3 => (op::ATOMIC_AND, Operation::And),
                    5 => (op::ATOMIC_OR, Operation::Or),
                    6 => (op::ATOMIC_XOR, Operation::Xor),
                    7 => (op::ATOMIC_IMAX, Operation::IMax),
                    8 => (op::ATOMIC_IMIN, Operation::IMin),
                    9 => (op::ATOMIC_UMAX, Operation::UMax),
                    10 => (op::ATOMIC_UMIN, Operation::UMin),
                    _ => return unsupported("atomic operation"),
                };
                if self.is_wide(*value)? {
                    let pair = self.wide_atomic(operation, [&memory, &address], &[*value])?;
                    self.locations.insert(result, Location::Wide(pair));
                    return Ok(());
                }
                let value = self.source(*value)?;
                let dest = self.define(result);
                self.out.emit(opcode, &[&dest, &memory, &address, &value]);
                Ok(())
            }
            Instruction::CompareExchange {
                pointer,
                compare,
                value,
            } => {
                let result = result.ok_or(Error::Malformed("exchange without a result"))?;
                let Pointer::Shared { memory, offset } = self.pointer(*pointer)? else {
                    return unsupported("atomic on local memory");
                };
                let address = self.address(&offset);
                let memory = Operand::register(kind::SHARED, memory, Components::None);
                // The result pairs the old value with whether it was the
                // compared one.
                if self.is_wide(*value)? {
                    let [low, high] = self.wide_atomic(
                        Operation::CompareExchange,
                        [&memory, &address],
                        &[*compare, *value],
                    )?;
                    let [compare_low, compare_high] = self.wide(*compare)?;
                    let same = [
                        self.compute(op::IEQ, &[&low, &compare_low]),
                        self.compute(op::IEQ, &[&high, &compare_high]),
                    ];
                    let same = self.compute(op::AND, &[&same[0], &same[1]]);
                    self.locations
                        .insert(result, Location::Fields(vec![low, high, same]));
                    return Ok(());
                }
                let (compare, value) = (self.source(*compare)?, self.source(*value)?);
                let (old, same) = (self.lane(), self.lane());
                self.out.emit(
                    op::ATOMIC_COMPARE_EXCHANGE,
                    &[&temp_write(old), &memory, &address, &compare, &value],
                );
                self.out
                    .emit(op::IEQ, &[&temp_write(same), &temp_read(old), &compare]);
                self.locations.insert(
                    result,
                    Location::Fields(vec![temp_read(old), temp_read(same)]),
                );
                Ok(())
            }
            Instruction::Branch { .. }
            | Instruction::CondBranch { .. }
            | Instruction::Switch { .. }
            | Instruction::Return
            | Instruction::Unreachable => Ok(()),
        }
    }

    /// Whether an instruction's 16-bit result needs narrowing: copies of
    /// narrowed values, and fields this front end narrows itself, do not.
    fn makes_16bit(&self, instruction: &Instruction) -> bool {
        match instruction {
            Instruction::Phi { .. }
            | Instruction::Select { .. }
            | Instruction::Load { .. }
            | Instruction::Alloca { .. }
            | Instruction::Gep { .. } => false,
            Instruction::ExtractValue { aggregate, .. } => {
                !matches!(self.locations.get(aggregate), Some(Location::Fields(_)))
            }
            _ => true,
        }
    }

    /// Rounds a native f16 result to f16, or truncates an i16 one to its 16
    /// bits, into a fresh lane the value then names.
    fn narrow(&mut self, id: ValueId) -> Result<()> {
        let half = match self.ty(id)? {
            Type::Half => true,
            Type::Integer(16) => false,
            _ => return Ok(()),
        };
        if !matches!(self.locations.get(&id), Some(Location::Scalar(_))) {
            return Ok(());
        }
        let source = self.source(id)?;
        let narrowed = if half {
            let bits = self.compute(op::F32_TO_F16, &[&source]);
            self.compute(op::F16_TO_F32, &[&bits])
        } else {
            self.compute(op::AND, &[&source, &Operand::literal(0xffff)])
        };
        self.locations.insert(id, Location::Scalar(narrowed));
        Ok(())
    }

    /// A native i16 value sign-extended to 32 bits, for the operations that
    /// read it as signed; any other value as it is.
    pub(crate) fn signed_source(&mut self, id: ValueId) -> Result<Operand> {
        let source = self.source(id)?;
        if !(self.native16 && *self.ty(id)? == Type::Integer(16)) {
            return Ok(source);
        }
        let [width, offset] = [16, 0].map(Operand::literal);
        Ok(self.compute(op::IBFE, &[&width, &offset, &source]))
    }

    fn pointer(&mut self, id: ValueId) -> Result<Pointer> {
        if let Some(Location::Pointer(pointer)) = self.locations.get(&id) {
            return Ok(pointer.clone());
        }
        self.global_pointer(id, 0)
    }

    /// A global, or a constant getelementptr of one.
    fn global_pointer(&mut self, id: ValueId, depth: u32) -> Result<Pointer> {
        // A module can name a constant within itself.
        if depth > MAX_POINTER_DEPTH {
            return Err(Error::Malformed("pointer depth"));
        }
        match &self.value(id)?.definition {
            Definition::Global { space, init, .. } => {
                let (space, init) = (*space, *init);
                match space {
                    3 => {
                        let memories = &mut self.shared.memories;
                        let memory = memories
                            .iter()
                            .position(|&global| global == id)
                            .unwrap_or_else(|| {
                                memories.push(id);
                                memories.len() - 1
                            });
                        Ok(Pointer::Shared {
                            memory: memory as u32,
                            offset: Index::Immediate(0),
                        })
                    }
                    // Constants, and the immediate buffer as the runtime's
                    // conversion of DXBC places it.
                    0 | 5 => {
                        let base = self.immediate_base(id, init)?;
                        Ok(Pointer::Immediate {
                            index: Index::Immediate(base),
                        })
                    }
                    _ => unsupported("global in this address space"),
                }
            }
            Definition::Constant(Constant::Gep(base, indices)) => {
                let (base, indices) = (*base, indices.clone());
                let pointer = self.global_pointer(base, depth + 1)?;
                let ty = self.value(base)?.ty;
                self.step(pointer, ty, &indices)
            }
            // A pointer cast names the memory its operand does.
            &Definition::Constant(Constant::Cast(
                CastOp::BitCast | CastOp::AddrSpaceCast,
                base,
            )) => self.global_pointer(base, depth + 1),
            _ => Err(Error::Malformed("not a pointer")),
        }
    }

    /// A constant global's place in the immediate buffer, adding its scalars.
    fn immediate_base(&mut self, id: ValueId, init: Option<ValueId>) -> Result<u32> {
        if let Some(&base) = self.shared.immediate_bases.get(&id) {
            return Ok(base);
        }
        let base = self.shared.immediates.len() as u32 / 4;
        let init = init.ok_or(Error::Unsupported("global with no initializer"))?;
        let mut scalars = Vec::new();
        self.flatten(init, &mut scalars)?;
        for scalar in scalars {
            self.shared.immediates.extend([scalar, 0, 0, 0]);
        }
        self.shared.immediate_bases.insert(id, base);
        Ok(base)
    }

    fn flatten(&self, id: ValueId, out: &mut Vec<u32>) -> Result<()> {
        let value = self.module.value(id)?;
        let Definition::Constant(constant) = &value.definition else {
            return Err(Error::Malformed("initializer"));
        };
        match constant {
            Constant::Aggregate(elements) => {
                for (index, &element) in elements.iter().enumerate() {
                    // Types hold only earlier ones, which ends the descent.
                    let ty = self.module.element(value.ty, Some(index as u64))?;
                    if self.module.value(element)?.ty != ty {
                        return Err(Error::Malformed("initializer type"));
                    }
                    self.flatten(element, out)?;
                }
                Ok(())
            }
            Constant::Int(v) => {
                out.push(*v as u32);
                if matches!(self.module.ty(value.ty)?, Type::Integer(64)) {
                    out.push((*v as u64 >> 32) as u32);
                }
                Ok(())
            }
            Constant::Float(bits) => {
                out.push(match self.module.ty(value.ty)? {
                    Type::Half => half_to_float(*bits as u16),
                    _ => *bits as u32,
                });
                Ok(())
            }
            Constant::Null | Constant::Undef => {
                for _ in 0..self.module.scalars(value.ty)? {
                    out.push(0);
                }
                Ok(())
            }
            Constant::Data(words) => {
                let element = match self.module.ty(value.ty)? {
                    Type::Array { element, .. } | Type::Vector { element, .. } => *element,
                    _ => return Err(Error::Malformed("initializer")),
                };
                match self.module.ty(element)? {
                    Type::Half => out.extend(words.iter().map(|&word| half_to_float(word as u16))),
                    Type::Integer(64) => {
                        for &word in words {
                            out.extend([word as u32, (word >> 32) as u32]);
                        }
                    }
                    _ => out.extend(words.iter().map(|&word| word as u32)),
                }
                Ok(())
            }
            Constant::Gep(..) | Constant::Cast(..) => Err(Error::Malformed("initializer")),
        }
    }

    fn gep(&mut self, result: ValueId, base: ValueId, indices: &[ValueId]) -> Result<()> {
        let pointer = self.pointer(base)?;
        let ty = self.value(base)?.ty;
        let stepped = self.step(pointer, ty, indices)?;
        self.locations.insert(result, Location::Pointer(stepped));
        Ok(())
    }

    fn step(&mut self, pointer: Pointer, ty: TypeId, indices: &[ValueId]) -> Result<Pointer> {
        let Type::Pointer { to, .. } = self.module.ty(ty)? else {
            return Err(Error::Malformed("gep of no pointer"));
        };
        let mut current = *to;
        let unit = if matches!(pointer, Pointer::Shared { .. }) {
            4
        } else {
            1
        };
        let mut pointer = pointer;
        for (at, &index) in indices.iter().enumerate() {
            let size = if at == 0 {
                self.module.scalars(current)?
            } else {
                match self.module.ty(current)?.clone() {
                    Type::Array { element, .. } | Type::Vector { element, .. } => {
                        current = element;
                        self.module.scalars(element)?
                    }
                    Type::Struct { elements, .. } => {
                        let field = self
                            .constant_int(index)
                            .ok_or(Error::Malformed("struct index"))?
                            as usize;
                        let mut before = 0;
                        for &element in elements.iter().take(field) {
                            before += self.module.scalars(element)?;
                        }
                        current = *elements
                            .get(field)
                            .ok_or(Error::Malformed("struct index"))?;
                        pointer = advance_by(pointer, before * unit, None, self)?;
                        continue;
                    }
                    _ => return Err(Error::Malformed("gep of a scalar")),
                }
            };
            if let Some(constant) = self.constant_int(index) {
                pointer = advance_by(
                    pointer,
                    (constant as u32).wrapping_mul(size * unit),
                    None,
                    self,
                )?;
            } else {
                let scaled = self.scaled(index, size * unit)?;
                pointer = advance_by(pointer, 0, Some(scaled), self)?;
            }
        }
        Ok(pointer)
    }

    fn scaled(&mut self, index: ValueId, size: u32) -> Result<Operand> {
        let value = self.source(index)?;
        // A relative index is always a temporary's lane.
        if size == 1 && value.kind == kind::TEMP {
            return Ok(value);
        }
        if size == 1 {
            let lane = self.lane();
            self.out.emit(op::MOV, &[&temp_write(lane), &value]);
            return Ok(temp_read(lane));
        }
        let lane = self.lane();
        self.out.emit(
            op::IMUL,
            &[
                &Operand::null(),
                &temp_write(lane),
                &value,
                &Operand::literal(size),
            ],
        );
        Ok(temp_read(lane))
    }

    fn load(&mut self, result: ValueId, pointer: Pointer) -> Result<()> {
        let word = self.load_word(pointer)?;
        let dest = self.define(result);
        self.out.emit(op::MOV, &[&dest, &word]);
        Ok(())
    }

    /// The scalar a pointer points at, read into a fresh lane.
    pub(crate) fn load_word(&mut self, pointer: Pointer) -> Result<Operand> {
        let lane = self.lane();
        let dest = temp_write(lane);
        match pointer {
            Pointer::Local { array, index } => {
                let source = Operand::new(
                    kind::INDEXABLE,
                    Components::Select(0),
                    vec![Index::Immediate(array), index],
                );
                self.out.emit(op::MOV, &[&dest, &source]);
            }
            Pointer::Immediate { index } => {
                let source =
                    Operand::new(kind::IMMEDIATE_BUFFER, Components::Select(0), vec![index]);
                self.out.emit(op::MOV, &[&dest, &source]);
            }
            Pointer::Shared { memory, offset } => {
                // The word at the address, whichever lane takes it.
                let source = Operand::register(kind::SHARED, memory, Components::Swizzle(0));
                let address = self.address(&offset);
                self.out.emit(op::LD_RAW, &[&dest, &address, &source]);
            }
        }
        Ok(temp_read(lane))
    }

    pub(crate) fn store(&mut self, pointer: Pointer, value: &Operand) -> Result<()> {
        match pointer {
            Pointer::Local { array, index } => {
                let dest = Operand::new(
                    kind::INDEXABLE,
                    Components::Mask(1),
                    vec![Index::Immediate(array), index],
                );
                self.out.emit(op::MOV, &[&dest, value]);
            }
            Pointer::Immediate { .. } => return Err(Error::Malformed("store to a constant")),
            Pointer::Shared { memory, offset } => {
                let dest = Operand::register(kind::SHARED, memory, Components::Mask(1));
                let address = self.address(&offset);
                self.out.emit(op::STORE_RAW, &[&dest, &address, value]);
            }
        }
        Ok(())
    }

    fn address(&mut self, index: &Index) -> Operand {
        match index {
            Index::Immediate(value) => Operand::literal(*value),
            Index::Relative(0, operand) => (**operand).clone(),
            Index::Relative(value, operand) => {
                let lane = self.lane();
                self.out.emit(
                    op::IADD,
                    &[&temp_write(lane), operand, &Operand::literal(*value)],
                );
                temp_read(lane)
            }
        }
    }

    pub(crate) fn is_float(&self, id: ValueId) -> Result<bool> {
        Ok(match self.ty(id)? {
            Type::Half | Type::Float => true,
            Type::Double => return unsupported("double precision"),
            Type::Integer(64) => return unsupported("64-bit integers"),
            _ => false,
        })
    }

    fn binary(
        &mut self,
        result: ValueId,
        binary: BinaryOp,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<()> {
        if self.is_wide(result)? {
            return self.wide_binary(result, binary, lhs, rhs);
        }
        let float = self.is_float(lhs)?;
        let (a, b) = if matches!(binary, BinaryOp::AShr | BinaryOp::SDiv | BinaryOp::SRem) {
            (self.signed_source(lhs)?, self.signed_source(rhs)?)
        } else {
            (self.source(lhs)?, self.source(rhs)?)
        };
        let dest = self.define(result);
        if float {
            match binary {
                BinaryOp::Add => self.out.emit(op::ADD, &[&dest, &a, &b]),
                BinaryOp::Sub => self.out.emit(op::ADD, &[&dest, &a, &negated(&b)]),
                BinaryOp::Mul => self.out.emit(op::MUL, &[&dest, &a, &b]),
                BinaryOp::SDiv => self.out.emit(op::DIV, &[&dest, &a, &b]),
                BinaryOp::SRem => {
                    // a - b * trunc(a / b).
                    let quotient = self.lane();
                    self.out.emit(op::DIV, &[&temp_write(quotient), &a, &b]);
                    self.out
                        .emit(op::ROUND_Z, &[&temp_write(quotient), &temp_read(quotient)]);
                    self.out
                        .emit(op::MAD, &[&dest, &negated(&temp_read(quotient)), &b, &a]);
                }
                _ => return Err(Error::Malformed("integer operation on a float")),
            }
            return Ok(());
        }
        match binary {
            BinaryOp::Add => self.out.emit(op::IADD, &[&dest, &a, &b]),
            BinaryOp::Sub => {
                let negated = self.lane();
                self.out.emit(op::INEG, &[&temp_write(negated), &b]);
                self.out.emit(op::IADD, &[&dest, &a, &temp_read(negated)]);
            }
            BinaryOp::Mul => {
                self.out.emit(op::IMUL, &[&Operand::null(), &dest, &a, &b]);
            }
            BinaryOp::UDiv => {
                self.out.emit(op::UDIV, &[&dest, &Operand::null(), &a, &b]);
            }
            BinaryOp::URem => {
                self.out.emit(op::UDIV, &[&Operand::null(), &dest, &a, &b]);
            }
            BinaryOp::SDiv | BinaryOp::SRem => self.signed_divide(binary, &dest, &a, &b),
            BinaryOp::Shl => self.out.emit(op::ISHL, &[&dest, &a, &b]),
            BinaryOp::LShr => self.out.emit(op::USHR, &[&dest, &a, &b]),
            BinaryOp::AShr => self.out.emit(op::ISHR, &[&dest, &a, &b]),
            BinaryOp::And => self.out.emit(op::AND, &[&dest, &a, &b]),
            BinaryOp::Or => self.out.emit(op::OR, &[&dest, &a, &b]),
            BinaryOp::Xor => self.out.emit(op::XOR, &[&dest, &a, &b]),
        }
        Ok(())
    }

    /// Signed division through unsigned, on magnitudes.
    fn signed_divide(&mut self, binary: BinaryOp, dest: &Operand, a: &Operand, b: &Operand) {
        let (minus_a, minus_b, abs_a, abs_b, out, negative, flip) = (
            self.lane(),
            self.lane(),
            self.lane(),
            self.lane(),
            self.lane(),
            self.lane(),
            self.lane(),
        );
        let zero = Operand::literal(0);
        self.out.emit(op::INEG, &[&temp_write(minus_a), a]);
        self.out
            .emit(op::IMAX, &[&temp_write(abs_a), a, &temp_read(minus_a)]);
        self.out.emit(op::INEG, &[&temp_write(minus_b), b]);
        self.out
            .emit(op::IMAX, &[&temp_write(abs_b), b, &temp_read(minus_b)]);
        if binary == BinaryOp::SDiv {
            self.out.emit(
                op::UDIV,
                &[
                    &temp_write(out),
                    &Operand::null(),
                    &temp_read(abs_a),
                    &temp_read(abs_b),
                ],
            );
            self.out.emit(op::XOR, &[&temp_write(negative), a, b]);
        } else {
            self.out.emit(
                op::UDIV,
                &[
                    &Operand::null(),
                    &temp_write(out),
                    &temp_read(abs_a),
                    &temp_read(abs_b),
                ],
            );
            self.out.emit(op::MOV, &[&temp_write(negative), a]);
        }
        self.out.emit(
            op::ILT,
            &[&temp_write(negative), &temp_read(negative), &zero],
        );
        self.out
            .emit(op::INEG, &[&temp_write(flip), &temp_read(out)]);
        self.out.emit(
            op::MOVC,
            &[
                dest,
                &temp_read(negative),
                &temp_read(flip),
                &temp_read(out),
            ],
        );
    }

    fn cast(&mut self, result: ValueId, cast: CastOp, value: ValueId) -> Result<()> {
        if matches!(cast, CastOp::BitCast | CastOp::AddrSpaceCast)
            && matches!(self.ty(result)?, Type::Pointer { .. })
        {
            let pointer = self.pointer(value)?;
            self.locations.insert(result, Location::Pointer(pointer));
            return Ok(());
        }
        let from = self.ty(value)?.clone();
        let to = self.ty(result)?.clone();
        if matches!(from, Type::Integer(64) | Type::Double)
            || matches!(to, Type::Integer(64) | Type::Double)
        {
            return self.wide_cast(result, cast, value);
        }
        let source = if cast == CastOp::SiToFp {
            self.signed_source(value)?
        } else {
            self.source(value)?
        };
        let dest = self.define(result);
        match cast {
            // An f16's bits and back, which a native value's lane holds as
            // its f32 and its low 16 bits.
            CastOp::BitCast if self.native16 && from == Type::Half && to == Type::Integer(16) => {
                self.out.emit(op::F32_TO_F16, &[&dest, &source]);
            }
            CastOp::BitCast if self.native16 && from == Type::Integer(16) && to == Type::Half => {
                self.out.emit(op::F16_TO_F32, &[&dest, &source]);
            }
            CastOp::Trunc => match to {
                Type::Integer(1) => {
                    let low = self.lane();
                    self.out
                        .emit(op::AND, &[&temp_write(low), &source, &Operand::literal(1)]);
                    self.out
                        .emit(op::INE, &[&dest, &temp_read(low), &Operand::literal(0)]);
                }
                // Minimum precision values stay in their 32 bits.
                _ => self.out.emit(op::MOV, &[&dest, &source]),
            },
            CastOp::ZExt => {
                let bits = match from {
                    Type::Integer(bits) => bits,
                    _ => 32,
                };
                let mask = Operand::literal(if bits >= 32 {
                    u32::MAX
                } else {
                    (1 << bits) - 1
                });
                self.out.emit(op::AND, &[&dest, &source, &mask]);
            }
            CastOp::SExt => match from {
                // A true boolean is all ones already.
                Type::Integer(1) => self.out.emit(op::MOV, &[&dest, &source]),
                Type::Integer(bits) if bits < 32 => {
                    let width = Operand::literal(bits);
                    let offset = Operand::literal(0);
                    self.out.emit(op::IBFE, &[&dest, &width, &offset, &source]);
                }
                _ => self.out.emit(op::MOV, &[&dest, &source]),
            },
            CastOp::FpToUi => self.out.emit(op::FTOU, &[&dest, &source]),
            CastOp::FpToSi => self.out.emit(op::FTOI, &[&dest, &source]),
            CastOp::UiToFp | CastOp::SiToFp => {
                let opcode = if cast == CastOp::UiToFp {
                    op::UTOF
                } else {
                    op::ITOF
                };
                if from == Type::Integer(1) {
                    let low = self.lane();
                    self.out
                        .emit(op::AND, &[&temp_write(low), &source, &Operand::literal(1)]);
                    self.out.emit(op::UTOF, &[&dest, &temp_read(low)]);
                } else {
                    self.out.emit(opcode, &[&dest, &source]);
                }
            }
            CastOp::FpTrunc | CastOp::FpExt | CastOp::BitCast | CastOp::AddrSpaceCast => {
                self.out.emit(op::MOV, &[&dest, &source]);
            }
        }
        Ok(())
    }

    fn compare(
        &mut self,
        result: ValueId,
        predicate: u32,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<()> {
        if self.is_wide(lhs)? {
            return self.wide_compare(result, predicate, lhs, rhs);
        }
        let _ = self.is_float(lhs)?;
        let (a, b) = if (38..=41).contains(&predicate) {
            (self.signed_source(lhs)?, self.signed_source(rhs)?)
        } else {
            (self.source(lhs)?, self.source(rhs)?)
        };
        let dest = self.define(result);
        // Each is an opcode, whether to swap, and whether to invert after.
        let (opcode, swap, invert) = match predicate {
            1 => (op::EQ, false, false),
            2 => (op::LT, true, false),
            3 => (op::GE, false, false),
            4 => (op::LT, false, false),
            5 => (op::GE, true, false),
            9 => (op::NE, false, true), // Handled below for NaNs.
            10 => (op::GE, true, true),
            11 => (op::LT, false, true),
            12 => (op::GE, false, true),
            13 => (op::LT, true, true),
            14 => (op::NE, false, false),
            32 => (op::IEQ, false, false),
            33 => (op::INE, false, false),
            34 => (op::ULT, true, false),
            35 => (op::UGE, false, false),
            36 => (op::ULT, false, false),
            37 => (op::UGE, true, false),
            38 => (op::ILT, true, false),
            39 => (op::IGE, false, false),
            40 => (op::ILT, false, false),
            41 => (op::IGE, true, false),
            0 => {
                self.out.emit(op::MOV, &[&dest, &Operand::literal(0)]);
                return Ok(());
            }
            15 => {
                self.out
                    .emit(op::MOV, &[&dest, &Operand::literal(u32::MAX)]);
                return Ok(());
            }
            // One: less or greater. Ord and uno: each side equals itself.
            6..=8 => {
                let (x, y) = (self.lane(), self.lane());
                if predicate == 6 {
                    self.out.emit(op::LT, &[&temp_write(x), &a, &b]);
                    self.out.emit(op::LT, &[&temp_write(y), &b, &a]);
                    self.out
                        .emit(op::OR, &[&dest, &temp_read(x), &temp_read(y)]);
                } else if predicate == 7 {
                    self.out.emit(op::EQ, &[&temp_write(x), &a, &a]);
                    self.out.emit(op::EQ, &[&temp_write(y), &b, &b]);
                    self.out
                        .emit(op::AND, &[&dest, &temp_read(x), &temp_read(y)]);
                } else {
                    self.out.emit(op::NE, &[&temp_write(x), &a, &a]);
                    self.out.emit(op::NE, &[&temp_write(y), &b, &b]);
                    self.out
                        .emit(op::OR, &[&dest, &temp_read(x), &temp_read(y)]);
                }
                return Ok(());
            }
            _ => return Err(Error::Malformed("compare predicate")),
        };
        // Ueq: neither less nor greater.
        if predicate == 9 {
            let (x, y, z) = (self.lane(), self.lane(), self.lane());
            self.out.emit(op::LT, &[&temp_write(x), &a, &b]);
            self.out.emit(op::LT, &[&temp_write(y), &b, &a]);
            self.out
                .emit(op::OR, &[&temp_write(z), &temp_read(x), &temp_read(y)]);
            self.out.emit(op::NOT, &[&dest, &temp_read(z)]);
            return Ok(());
        }
        let (first, second) = if swap { (&b, &a) } else { (&a, &b) };
        if invert {
            let inner = self.lane();
            self.out.emit(opcode, &[&temp_write(inner), first, second]);
            self.out.emit(op::NOT, &[&dest, &temp_read(inner)]);
        } else {
            self.out.emit(opcode, &[&dest, first, second]);
        }
        Ok(())
    }

    /// Gives every phi its lane before any code refers to it.
    fn place_phis(&mut self) {
        for block in &self.function.blocks {
            for located in &block.instructions {
                if let (Instruction::Phi { .. }, Some(result)) =
                    (&located.instruction, located.result)
                {
                    let mut lane = || {
                        let lane = (self.next_lane / 4, self.next_lane % 4);
                        self.next_lane += 1;
                        temp_read(lane)
                    };
                    let wide = self
                        .module
                        .value(result)
                        .and_then(|value| self.module.ty(value.ty))
                        .is_ok_and(|ty| *ty == Type::Integer(64));
                    let location = if wide {
                        Location::Wide([lane(), lane()])
                    } else {
                        Location::Scalar(lane())
                    };
                    self.locations.insert(result, location);
                }
            }
        }
    }

    /// Copies a branch's values into its target's phis, all at once.
    fn edge(&mut self, from: u32, to: u32) -> Result<()> {
        let block = self
            .function
            .blocks
            .get(to as usize)
            .ok_or(Error::Malformed("branch target"))?;
        let mut copies = Vec::new();
        for located in &block.instructions {
            let Instruction::Phi { incoming } = &located.instruction else {
                continue;
            };
            let result = located
                .result
                .ok_or(Error::Malformed("phi without a result"))?;
            let source = incoming
                .iter()
                .find(|&&(_, block)| block == from)
                .map(|&(value, _)| value)
                .ok_or(Error::Malformed("phi without this edge"))?;
            copies.push((result, source));
        }
        if copies.is_empty() {
            return Ok(());
        }
        let targets: HashSet<ValueId> = copies.iter().map(|&(result, _)| result).collect();
        // Sources that are themselves being overwritten go through scratch.
        let staged = copies.iter().any(|(_, source)| targets.contains(source));
        let mut sources = Vec::with_capacity(copies.len());
        for &(result, source) in &copies {
            let parts = if self.is_wide(result)? {
                self.wide(source)?.to_vec()
            } else {
                vec![self.source(source)?]
            };
            let mut staged_parts = Vec::with_capacity(parts.len());
            for value in parts {
                if staged {
                    let lane = self.lane();
                    self.out.emit(op::MOV, &[&temp_write(lane), &value]);
                    staged_parts.push(temp_read(lane));
                } else {
                    staged_parts.push(value);
                }
            }
            sources.push(staged_parts);
        }
        for (&(result, _), parts) in copies.iter().zip(&sources) {
            let lanes = match self.locations.get(&result) {
                Some(Location::Scalar(lane)) => vec![lane.clone()],
                Some(Location::Wide(pair)) => pair.to_vec(),
                _ => return Err(Error::Malformed("phi without a lane")),
            };
            for (lane, source) in lanes.iter().zip(parts) {
                let (Index::Immediate(register), Components::Select(at)) =
                    (&lane.indices[0], lane.components)
                else {
                    return Err(Error::Malformed("phi without a lane"));
                };
                let dest = Operand::temp_write(*register, 1 << at);
                self.out.emit(op::MOV, &[&dest, source]);
            }
        }
        Ok(())
    }

    /// Lowers a list. `tail` says nothing runs after it but the function's
    /// end, so a return closing it is left out: a `ret` inside a construct
    /// makes the device guard every instruction after it, which costs the host's
    /// compiler seconds over a large shader, and LLVM duplicates returns into
    /// branches.
    fn statements(&mut self, statements: &[Statement], tail: bool) -> Result<()> {
        for (at, statement) in statements.iter().enumerate() {
            let last = tail && at + 1 == statements.len();
            if last && matches!(statement, Statement::Return) {
                break;
            }
            self.statement(statement, last)?;
        }
        Ok(())
    }

    fn id_of(label: Label) -> u32 {
        label + 1
    }

    fn statement(&mut self, statement: &Statement, tail: bool) -> Result<()> {
        match statement {
            Statement::Code(block) => {
                let block = self
                    .function
                    .blocks
                    .get(*block as usize)
                    .ok_or(Error::Malformed("block"))?;
                for located in &block.instructions {
                    self.instruction(located.result, &located.instruction)?;
                    if let Some(result) = located.result
                        && self.native16
                        && self.makes_16bit(&located.instruction)
                    {
                        self.narrow(result)?;
                    }
                }
            }
            Statement::Edge { from, to } => self.edge(*from, *to)?,
            Statement::If {
                condition,
                then,
                otherwise,
            } => {
                let condition = self.source(*condition)?;
                self.out.control(op::IF, 1 << 7, &[&condition]);
                self.statements(then, tail)?;
                if !otherwise.is_empty() {
                    self.out.emit(op::ELSE, &[]);
                    self.statements(otherwise, tail)?;
                }
                self.out.emit(op::END_IF, &[]);
            }
            Statement::Switch {
                condition,
                cases,
                default,
            } => {
                let value = self.source(*condition)?;
                let mut depth = 0;
                for (values, arm) in cases {
                    let mut matched: Option<(u32, u32)> = None;
                    for &case in values {
                        let bits = self.source(case)?;
                        let lane = self.lane();
                        self.out.emit(op::IEQ, &[&temp_write(lane), &value, &bits]);
                        if let Some(previous) = matched {
                            self.out.emit(
                                op::OR,
                                &[&temp_write(lane), &temp_read(lane), &temp_read(previous)],
                            );
                        }
                        matched = Some(lane);
                    }
                    let matched = matched.ok_or(Error::Malformed("empty switch case"))?;
                    self.out.control(op::IF, 1 << 7, &[&temp_read(matched)]);
                    self.statements(arm, tail)?;
                    self.out.emit(op::ELSE, &[]);
                    depth += 1;
                }
                self.statements(default, tail)?;
                for _ in 0..depth {
                    self.out.emit(op::END_IF, &[]);
                }
            }
            Statement::Loop { label, body, exits } => {
                self.out.emit(op::LOOP, &[]);
                self.stack.push(Breakable {
                    label: *label,
                    is_loop: true,
                    exits: exits.clone(),
                    crossed: false,
                });
                self.statements(body, false)?;
                self.out.emit(op::END_LOOP, &[]);
                let closed = self.stack.pop().ok_or(Error::Malformed("loop stack"))?;
                self.after_breakable(&closed)?;
            }
            Statement::Region { label, body } => {
                self.out.emit(op::LOOP, &[]);
                self.stack.push(Breakable {
                    label: *label,
                    is_loop: false,
                    exits: Vec::new(),
                    crossed: false,
                });
                // A region runs once: past its end a path that returned finds
                // the branch flag clear, so its tail is the region's.
                self.statements(body, tail)?;
                self.out.emit(op::BREAK, &[]);
                self.out.emit(op::END_LOOP, &[]);
                let closed = self.stack.pop().ok_or(Error::Malformed("region stack"))?;
                self.after_breakable(&closed)?;
            }
            Statement::Break(label) => self.jump(*label, false)?,
            Statement::Continue(label) => self.jump(*label, true)?,
            Statement::Return => {
                self.out.emit(op::RET, &[]);
            }
        }
        Ok(())
    }

    /// Leaves for a label, through any constructs in the way.
    fn jump(&mut self, label: Label, is_continue: bool) -> Result<()> {
        let Some(top) = self.stack.last_mut() else {
            return Err(Error::Malformed("branch outside any construct"));
        };
        if top.label == label && top.is_loop == is_continue {
            let opcode = if is_continue { op::CONTINUE } else { op::BREAK };
            self.out.emit(opcode, &[]);
            return Ok(());
        }
        if !is_continue && top.is_loop && top.exits.contains(&label) {
            self.out.emit(op::BREAK, &[]);
            return Ok(());
        }
        top.crossed = true;
        let flag = self.flag();
        for frame in self.stack.iter_mut().rev().skip(1) {
            if frame.label == label && frame.is_loop == is_continue {
                break;
            }
            frame.crossed = true;
        }
        let target = Self::id_of(label) << 1 | u32::from(is_continue);
        self.out
            .emit(op::MOV, &[&temp_write(flag), &Operand::literal(target)]);
        self.out.emit(op::BREAK, &[]);
        Ok(())
    }

    fn flag(&mut self) -> (u32, u32) {
        if let Some(flag) = self.branching {
            return flag;
        }
        let flag = self.lane();
        self.branching = Some(flag);
        flag
    }

    /// After a construct something jumped past: finishes that jump.
    fn after_breakable(&mut self, closed: &Breakable) -> Result<()> {
        if !closed.crossed {
            return Ok(());
        }
        let flag = self.flag();
        let Some(enclosing) = self.stack.last() else {
            return Err(Error::Malformed("branch past the function"));
        };
        let (label, is_loop) = (enclosing.label, enclosing.is_loop);
        // Set only by a jump in flight, and cleared where it lands.
        let pending = self.lane();
        self.out.emit(
            op::INE,
            &[&temp_write(pending), &temp_read(flag), &Operand::literal(0)],
        );
        self.out.control(op::IF, 1 << 7, &[&temp_read(pending)]);
        let here_break = Self::id_of(label) << 1;
        let is_here = self.lane();
        if is_loop {
            let here = here_break | 1;
            self.out.emit(
                op::IEQ,
                &[
                    &temp_write(is_here),
                    &temp_read(flag),
                    &Operand::literal(here),
                ],
            );
            self.out.control(op::IF, 1 << 7, &[&temp_read(is_here)]);
            self.out
                .emit(op::MOV, &[&temp_write(flag), &Operand::literal(0)]);
            self.out.emit(op::CONTINUE, &[]);
            self.out.emit(op::END_IF, &[]);
        } else {
            self.out.emit(
                op::IEQ,
                &[
                    &temp_write(is_here),
                    &temp_read(flag),
                    &Operand::literal(here_break),
                ],
            );
            self.out.control(op::IF, 1 << 7, &[&temp_read(is_here)]);
            self.out
                .emit(op::MOV, &[&temp_write(flag), &Operand::literal(0)]);
            self.out.emit(op::END_IF, &[]);
        }
        self.out.emit(op::BREAK, &[]);
        self.out.emit(op::END_IF, &[]);
        Ok(())
    }

    fn scan_uses(&mut self) {
        for block in &self.function.blocks {
            for located in &block.instructions {
                if let Instruction::ExtractValue { aggregate, indices } = &located.instruction
                    && let Some(&index) = indices.first()
                {
                    *self.used.entry(*aggregate).or_default() |= 1 << index;
                }
            }
        }
    }

    pub fn run(&mut self) -> Result<()> {
        self.scan_uses();
        self.place_phis();
        let tree = structure(&self.function.blocks)?;
        self.statements(&tree, true)?;
        // Every return in tail position ends here.
        self.out.emit(op::RET, &[]);
        // Constructs test the branch flag as they close, so it starts clear.
        if let Some(flag) = self.branching {
            let mut start = Writer::default();
            start.emit(op::MOV, &[&temp_write(flag), &Operand::literal(0)]);
            start.words.append(&mut self.out.words);
            self.out = start;
        }
        Ok(())
    }
}

fn advance_by(
    pointer: Pointer,
    amount: u32,
    relative: Option<Operand>,
    lower: &mut Lower<'_>,
) -> Result<Pointer> {
    let moved = |index: Index, lower: &mut Lower<'_>| -> Result<Index> {
        Ok(match (index, relative.clone()) {
            (Index::Immediate(value), None) => Index::Immediate(value.wrapping_add(amount)),
            (Index::Immediate(value), Some(operand)) => {
                Index::Relative(value.wrapping_add(amount), Box::new(operand))
            }
            (Index::Relative(value, operand), None) => {
                Index::Relative(value.wrapping_add(amount), operand)
            }
            (Index::Relative(value, first), Some(second)) => {
                let lane = lower.lane();
                lower
                    .out
                    .emit(op::IADD, &[&temp_write(lane), &first, &second]);
                Index::Relative(value.wrapping_add(amount), Box::new(temp_read(lane)))
            }
        })
    };
    Ok(match pointer {
        Pointer::Local { array, index } => Pointer::Local {
            array,
            index: moved(index, lower)?,
        },
        Pointer::Immediate { index } => Pointer::Immediate {
            index: moved(index, lower)?,
        },
        Pointer::Shared { memory, offset } => Pointer::Shared {
            memory,
            offset: moved(offset, lower)?,
        },
    })
}

pub(crate) fn negated(source: &Operand) -> Operand {
    match source.literal.as_slice() {
        &[bits] => Operand::literal(bits ^ 0x8000_0000),
        _ => source.clone().with_modifier(1),
    }
}

fn half_to_float(bits: u16) -> u32 {
    let sign = u32::from(bits >> 15) << 31;
    let exponent = u32::from(bits >> 10) & 31;
    let mantissa = u32::from(bits & 1023);
    sign | match exponent {
        0 if mantissa == 0 => 0,
        0 => {
            let shift = mantissa.leading_zeros() - 21;
            ((113 - shift) << 23) | ((mantissa << (shift + 13)) & 0x7f_ffff)
        }
        31 => 0x7f80_0000 | (mantissa << 13),
        _ => ((exponent + 112) << 23) | (mantissa << 13),
    }
}
