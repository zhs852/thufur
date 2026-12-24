//! An LLVM 3.7 module, as far as DXIL uses it: types, values and metadata, and
//! functions as blocks of instructions over value numbers.
use crate::bitstream::{self, Block, Item, Record};
use crate::{Error, Result};
use std::collections::HashMap;

const BLOCK_MODULE: u32 = 8;
const BLOCK_CONSTANTS: u32 = 11;
const BLOCK_FUNCTION: u32 = 12;
const BLOCK_VST: u32 = 14;
const BLOCK_METADATA: u32 = 15;
const BLOCK_TYPE: u32 = 17;

pub type TypeId = u32;
pub type ValueId = u32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Void,
    Half,
    Float,
    Double,
    Label,
    Metadata,
    Opaque,
    Integer(u32),
    Pointer { to: TypeId, space: u32 },
    Array { count: u64, element: TypeId },
    Vector { count: u64, element: TypeId },
    Struct { elements: Vec<TypeId>, name: String },
    Function { result: TypeId, params: Vec<TypeId> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Constant {
    Undef,
    Null,
    Int(i64),
    /// A floating value's bits, in its own width.
    Float(u64),
    Aggregate(Vec<ValueId>),
    /// An array's elements, each in its own width.
    Data(Vec<u64>),
    /// A getelementptr of a global: its base and indices.
    Gep(ValueId, Vec<ValueId>),
    /// A cast of another constant, such as a global's pointer into another
    /// address space.
    Cast(CastOp, ValueId),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Definition {
    Global {
        space: u32,
        value: TypeId,
        init: Option<ValueId>,
    },
    Function(usize),
    Constant(Constant),
    Argument,
    Instruction,
}

#[derive(Clone, Debug)]
pub struct Value {
    pub ty: TypeId,
    pub definition: Definition,
}

/// `Sub`, `Add` and the rest, in LLVM's binary opcode numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    UDiv,
    SDiv,
    URem,
    SRem,
    Shl,
    LShr,
    AShr,
    And,
    Or,
    Xor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastOp {
    Trunc,
    ZExt,
    SExt,
    FpToUi,
    FpToSi,
    UiToFp,
    SiToFp,
    FpTrunc,
    FpExt,
    BitCast,
    AddrSpaceCast,
}

#[derive(Clone, Debug)]
pub enum Instruction {
    Binary {
        op: BinaryOp,
        lhs: ValueId,
        rhs: ValueId,
    },
    Cast {
        op: CastOp,
        value: ValueId,
    },
    /// LLVM's predicate numbering: 0..=15 floating, 32..=41 integer.
    Compare {
        predicate: u32,
        lhs: ValueId,
        rhs: ValueId,
    },
    Select {
        condition: ValueId,
        then: ValueId,
        otherwise: ValueId,
    },
    ExtractValue {
        aggregate: ValueId,
        indices: Vec<u32>,
    },
    Phi {
        incoming: Vec<(ValueId, u32)>,
    },
    Alloca {
        element: TypeId,
    },
    Load {
        pointer: ValueId,
    },
    Store {
        pointer: ValueId,
        value: ValueId,
    },
    Gep {
        base: ValueId,
        indices: Vec<ValueId>,
    },
    Call {
        callee: ValueId,
        args: Vec<ValueId>,
    },
    AtomicRmw {
        pointer: ValueId,
        value: ValueId,
        op: u32,
    },
    CompareExchange {
        pointer: ValueId,
        compare: ValueId,
        value: ValueId,
    },
    Branch {
        target: u32,
    },
    CondBranch {
        condition: ValueId,
        then: u32,
        otherwise: u32,
    },
    Switch {
        condition: ValueId,
        default: u32,
        cases: Vec<(ValueId, u32)>,
    },
    Return,
    Unreachable,
}

impl Instruction {
    pub fn successors(&self) -> Vec<u32> {
        match self {
            Self::Branch { target } => vec![*target],
            Self::CondBranch {
                then, otherwise, ..
            } => vec![*then, *otherwise],
            Self::Switch { default, cases, .. } => {
                let mut out = vec![*default];
                out.extend(cases.iter().map(|&(_, block)| block));
                out
            }
            _ => Vec::new(),
        }
    }

    fn terminates(&self) -> bool {
        matches!(
            self,
            Self::Branch { .. }
                | Self::CondBranch { .. }
                | Self::Switch { .. }
                | Self::Return
                | Self::Unreachable
        )
    }
}

#[derive(Clone, Debug)]
pub struct Located {
    pub result: Option<ValueId>,
    pub instruction: Instruction,
}

#[derive(Clone, Debug, Default)]
pub struct BasicBlock {
    pub instructions: Vec<Located>,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub ty: TypeId,
    pub prototype: bool,
    pub value: ValueId,
    pub blocks: Vec<BasicBlock>,
    pub arguments: Vec<ValueId>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Metadata {
    String(String),
    Value {
        ty: TypeId,
        value: ValueId,
    },
    /// Operands, each a metadata number.
    Node(Vec<Option<u32>>),
    Other,
}

#[derive(Default)]
pub struct Module {
    pub types: Vec<Type>,
    pub values: Vec<Value>,
    pub functions: Vec<Function>,
    pub metadata: Vec<Metadata>,
    pub named: HashMap<String, Vec<u32>>,
    /// The value table as each defined function saw it.
    pub function_values: HashMap<usize, Vec<Value>>,
}

fn malformed<T>(what: &'static str) -> Result<T> {
    Err(Error::Malformed(what))
}

fn text(ops: &[u64]) -> String {
    ops.iter().map(|&c| c as u8 as char).collect()
}

fn signed_vbr(value: u64) -> i64 {
    if value & 1 == 0 {
        (value >> 1) as i64
    } else if value == 1 {
        i64::MIN
    } else {
        -((value >> 1) as i64)
    }
}

/// Reads a function's operands, which count back from the next value.
struct Operands<'a> {
    ops: &'a [u64],
    at: usize,
    next: u32,
}

impl Operands<'_> {
    fn raw(&mut self) -> Result<u64> {
        let value = self.ops.get(self.at).copied();
        self.at += 1;
        value.ok_or(Error::Malformed("instruction ends early"))
    }

    fn remaining(&self) -> usize {
        self.ops.len().saturating_sub(self.at)
    }

    fn value(&mut self) -> Result<ValueId> {
        Ok(self.next.wrapping_sub(self.raw()? as u32))
    }

    /// A value, followed by its type when it is defined later.
    fn typed(&mut self, forward: &mut Vec<(ValueId, TypeId)>) -> Result<ValueId> {
        let value = self.value()?;
        if value >= self.next {
            let ty = self.raw()? as TypeId;
            forward.push((value, ty));
        }
        Ok(value)
    }
}

impl Module {
    pub fn parse(bitcode: &[u8]) -> Result<Self> {
        let blocks = bitstream::read(bitcode)?;
        let module = blocks
            .iter()
            .find(|block| block.id == BLOCK_MODULE)
            .ok_or(Error::Malformed("no module block"))?;
        let mut out = Self::default();
        out.read_module(module)?;
        Ok(out)
    }

    fn pointer_to(&mut self, to: TypeId, space: u32) -> TypeId {
        let wanted = Type::Pointer { to, space };
        match self.types.iter().position(|t| *t == wanted) {
            Some(index) => index as TypeId,
            None => {
                self.types.push(wanted);
                self.types.len() as TypeId - 1
            }
        }
    }

    pub fn ty(&self, id: TypeId) -> Result<&Type> {
        self.types.get(id as usize).ok_or(Error::Malformed("type"))
    }

    /// How many 32-bit scalars a type holds in memory: a 64-bit integer
    /// takes two.
    pub fn scalars(&self, id: TypeId) -> Result<u32> {
        let total = match self.ty(id)? {
            Type::Array { count, element } | Type::Vector { count, element } => {
                count.saturating_mul(self.scalars(*element)?.into())
            }
            Type::Struct { elements, .. } => {
                let mut total = 0;
                for &element in elements {
                    total += u64::from(self.scalars(element)?);
                }
                total
            }
            Type::Integer(64) => 2,
            Type::Double => return Err(Error::Unsupported("double precision")),
            _ => 1,
        };
        // Group shared memory addresses it in bytes.
        u32::try_from(total)
            .ok()
            .filter(|&total| total <= u32::MAX / 4)
            .ok_or(Error::Malformed("type size"))
    }

    pub fn value(&self, id: ValueId) -> Result<&Value> {
        self.values
            .get(id as usize)
            .ok_or(Error::Malformed("value"))
    }

    fn read_types(&mut self, block: &Block) -> Result<()> {
        let mut name = String::new();
        for item in &block.items {
            let Item::Record(Record { code, ops }) = item else {
                continue;
            };
            let word = |at: usize| ops.get(at).copied().ok_or(Error::Malformed("type record"));
            let ty = match code {
                1 => continue,
                2 => Type::Void,
                3 => Type::Float,
                4 => Type::Double,
                5 => Type::Label,
                6 => {
                    name.clear();
                    Type::Opaque
                }
                7 => Type::Integer(word(0)? as u32),
                8 => Type::Pointer {
                    to: word(0)? as TypeId,
                    space: ops.get(1).copied().unwrap_or(0) as u32,
                },
                10 => Type::Half,
                11 => Type::Array {
                    count: word(0)?,
                    element: word(1)? as TypeId,
                },
                12 => Type::Vector {
                    count: word(0)?,
                    element: word(1)? as TypeId,
                },
                16 => Type::Metadata,
                18 | 20 => Type::Struct {
                    elements: ops.iter().skip(1).map(|&t| t as TypeId).collect(),
                    name: core::mem::take(&mut name),
                },
                19 => {
                    name = text(ops);
                    continue;
                }
                21 => Type::Function {
                    result: word(1)? as TypeId,
                    params: ops.iter().skip(2).map(|&t| t as TypeId).collect(),
                },
                _ => return Err(Error::Unsupported("type")),
            };
            // HLSL types never point back, so what one holds comes first.
            let held = match &ty {
                Type::Array { element, .. } | Type::Vector { element, .. } => {
                    core::slice::from_ref(element)
                }
                Type::Struct { elements, .. } => elements,
                _ => &[],
            };
            if held.iter().any(|&id| id as usize >= self.types.len()) {
                return malformed("type order");
            }
            self.types.push(ty);
        }
        Ok(())
    }

    fn read_constants(&mut self, block: &Block) -> Result<()> {
        let mut current = 0;
        for item in &block.items {
            let Item::Record(Record { code, ops }) = item else {
                continue;
            };
            let word = |at: usize| ops.get(at).copied().ok_or(Error::Malformed("constant"));
            let constant = match code {
                1 => {
                    current = word(0)? as TypeId;
                    continue;
                }
                2 => Constant::Null,
                3 => Constant::Undef,
                4 => Constant::Int(signed_vbr(word(0)?)),
                6 => Constant::Float(word(0)?),
                7 => Constant::Aggregate(ops.iter().map(|&v| v as ValueId).collect()),
                // Each GEP operand is a type then a value, after an optional
                // pointee type when the count is odd.
                12 | 20 => {
                    let pairs = if ops.len() % 2 == 1 {
                        &ops[1..]
                    } else {
                        &ops[..]
                    };
                    let mut values = pairs.as_chunks::<2>().0.iter().map(|&[_, v]| v as ValueId);
                    let base = values.next().ok_or(Error::Malformed("constant GEP"))?;
                    Constant::Gep(base, values.collect())
                }
                // A cast's opcode, its operand's type, then the operand.
                11 => Constant::Cast(cast(word(0)?)?, word(2)? as ValueId),
                22 => Constant::Data(ops.clone()),
                // Strings, which only names use.
                8 | 9 => Constant::Aggregate(Vec::new()),
                _ => return Err(Error::Unsupported("constant expression")),
            };
            self.values.push(Value {
                ty: current,
                definition: Definition::Constant(constant),
            });
        }
        Ok(())
    }

    fn read_metadata(&mut self, block: &Block) -> Result<()> {
        let mut name = String::new();
        for item in &block.items {
            let Item::Record(Record { code, ops }) = item else {
                continue;
            };
            let entry = match code {
                1 => Metadata::String(text(ops)),
                2 => Metadata::Value {
                    ty: *ops.first().ok_or(Error::Malformed("metadata"))? as TypeId,
                    value: *ops.get(1).ok_or(Error::Malformed("metadata"))? as ValueId,
                },
                3 | 5 => Metadata::Node(
                    ops.iter()
                        .map(|&op| op.checked_sub(1).map(|id| id as u32))
                        .collect(),
                ),
                4 => {
                    name = text(ops);
                    continue;
                }
                10 => {
                    let nodes = ops.iter().map(|&node| node as u32).collect();
                    self.named.insert(core::mem::take(&mut name), nodes);
                    continue;
                }
                6 => continue,
                _ => Metadata::Other,
            };
            self.metadata.push(entry);
        }
        Ok(())
    }

    fn read_module(&mut self, module: &Block) -> Result<()> {
        // Values number in the order of the records that define them; a
        // global's initializer can only be read back once constants are in.
        for item in &module.items {
            match item {
                Item::Block(block) => match block.id {
                    BLOCK_TYPE => self.read_types(block)?,
                    BLOCK_CONSTANTS => self.read_constants(block)?,
                    BLOCK_METADATA => self.read_metadata(block)?,
                    _ => {}
                },
                Item::Record(record) => self.read_global(record)?,
            }
        }
        for item in &module.items {
            if let Item::Block(block) = item
                && block.id == BLOCK_VST
            {
                self.read_symbols(block)?;
            }
        }
        let bodies: Vec<_> = module
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Block(block) if block.id == BLOCK_FUNCTION => Some(block),
                _ => None,
            })
            .collect();
        let defined: Vec<_> = self
            .functions
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.prototype)
            .map(|(index, _)| index)
            .collect();
        if bodies.len() != defined.len() {
            return malformed("function bodies");
        }
        let globals = self.values.len();
        for (index, body) in defined.into_iter().zip(bodies) {
            self.read_function(index, body)?;
            // Each body's own values share these numbers with the next one's,
            // so the definitions move to the function that made them.
            self.values.truncate(globals);
        }
        Ok(())
    }

    fn read_global(&mut self, record: &Record) -> Result<()> {
        let word = |at: usize| {
            record
                .ops
                .get(at)
                .copied()
                .ok_or(Error::Malformed("global record"))
        };
        match record.code {
            7 => {
                let explicit = word(1)? & 2 != 0;
                let (value, space) = if explicit {
                    (word(0)? as TypeId, (word(1)? >> 2) as u32)
                } else {
                    match self.ty(word(0)? as TypeId)? {
                        Type::Pointer { to, space } => (*to, *space),
                        _ => return malformed("global type"),
                    }
                };
                let init = word(2)?.checked_sub(1).map(|id| id as ValueId);
                let ty = self.pointer_to(value, space);
                self.values.push(Value {
                    ty,
                    definition: Definition::Global { space, value, init },
                });
            }
            8 => {
                let value = self.values.len() as ValueId;
                let ty = word(0)? as TypeId;
                let index = self.functions.len();
                self.functions.push(Function {
                    name: String::new(),
                    ty,
                    prototype: word(2)? != 0,
                    value,
                    blocks: Vec::new(),
                    arguments: Vec::new(),
                });
                let ty = self.pointer_to(ty, 0);
                self.values.push(Value {
                    ty,
                    definition: Definition::Function(index),
                });
            }
            9 => return Err(Error::Unsupported("alias")),
            _ => {}
        }
        Ok(())
    }

    fn read_symbols(&mut self, block: &Block) -> Result<()> {
        for item in &block.items {
            if let Item::Record(Record { code: 1, ops }) = item {
                let id = *ops.first().ok_or(Error::Malformed("symbol"))? as usize;
                if let Some(Definition::Function(index)) =
                    self.values.get(id).map(|v| v.definition.clone())
                {
                    self.functions[index].name = text(&ops[1..]);
                }
            }
        }
        Ok(())
    }

    fn pointee(&self, pointer: TypeId) -> Result<(TypeId, u32)> {
        match self.ty(pointer)? {
            Type::Pointer { to, space } => Ok((*to, *space)),
            _ => malformed("not a pointer"),
        }
    }

    /// The element a getelementptr or extractvalue index reaches.
    pub fn element(&self, of: TypeId, index: Option<u64>) -> Result<TypeId> {
        match self.ty(of)? {
            Type::Array { element, .. } | Type::Vector { element, .. } => Ok(*element),
            Type::Struct { elements, .. } => index
                .and_then(|index| elements.get(index as usize).copied())
                .ok_or(Error::Malformed("struct index")),
            _ => malformed("indexing a scalar"),
        }
    }

    fn constant_index(&self, id: ValueId) -> Option<u64> {
        match self.values.get(id as usize)?.definition {
            Definition::Constant(Constant::Int(value)) => Some(value as u64),
            Definition::Constant(Constant::Null) => Some(0),
            _ => None,
        }
    }

    fn read_function(&mut self, index: usize, body: &Block) -> Result<()> {
        let Type::Function { params, .. } = self.ty(self.functions[index].ty)?.clone() else {
            return malformed("function type");
        };
        let mut arguments = Vec::new();
        for ty in params {
            arguments.push(self.values.len() as ValueId);
            self.values.push(Value {
                ty,
                definition: Definition::Argument,
            });
        }
        for item in &body.items {
            if let Item::Block(block) = item
                && block.id == BLOCK_CONSTANTS
            {
                self.read_constants(block)?;
            }
        }
        let mut blocks: Vec<BasicBlock> = Vec::new();
        let mut current = BasicBlock::default();
        let mut declared = 0;
        for item in &body.items {
            let Item::Record(record) = item else {
                continue;
            };
            match record.code {
                1 => {
                    declared = *record.ops.first().ok_or(Error::Malformed("block count"))?;
                    continue;
                }
                // Debug locations define nothing.
                33 | 35 => continue,
                _ => {}
            }
            let located = self.read_instruction(record)?;
            let ends = located.instruction.terminates();
            current.instructions.push(located);
            if ends {
                blocks.push(core::mem::take(&mut current));
            }
        }
        if blocks.len() as u64 != declared || !current.instructions.is_empty() {
            return malformed("basic blocks");
        }
        let function = &mut self.functions[index];
        function.blocks = blocks;
        function.arguments = arguments;
        // A function's values stay readable through what `values` keeps for it.
        let kept = self.values.clone();
        self.function_values.insert(index, kept);
        Ok(())
    }

    fn read_instruction(&mut self, record: &Record) -> Result<Located> {
        let mut ops = Operands {
            ops: &record.ops,
            at: 0,
            next: self.values.len() as u32,
        };
        let mut forward = Vec::new();
        let mut result_ty = None;
        let instruction = match record.code {
            2 => {
                let lhs = ops.typed(&mut forward)?;
                let rhs = ops.value()?;
                let op = binary(ops.raw()?)?;
                result_ty = Some(self.type_of(lhs, &forward)?);
                Instruction::Binary { op, lhs, rhs }
            }
            3 => {
                let value = ops.typed(&mut forward)?;
                let to = ops.raw()? as TypeId;
                let op = cast(ops.raw()?)?;
                result_ty = Some(to);
                Instruction::Cast { op, value }
            }
            9 | 28 => {
                let lhs = ops.typed(&mut forward)?;
                let rhs = ops.value()?;
                let predicate = ops.raw()? as u32;
                result_ty = Some(self.integer(1));
                Instruction::Compare {
                    predicate,
                    lhs,
                    rhs,
                }
            }
            29 => {
                let then = ops.typed(&mut forward)?;
                let otherwise = ops.value()?;
                let condition = ops.typed(&mut forward)?;
                result_ty = Some(self.type_of(then, &forward)?);
                Instruction::Select {
                    condition,
                    then,
                    otherwise,
                }
            }
            26 => {
                let aggregate = ops.typed(&mut forward)?;
                let mut ty = self.type_of(aggregate, &forward)?;
                let mut indices = Vec::new();
                while ops.remaining() != 0 {
                    let index = ops.raw()?;
                    ty = self.element(ty, Some(index))?;
                    indices.push(index as u32);
                }
                result_ty = Some(ty);
                Instruction::ExtractValue { aggregate, indices }
            }
            16 => {
                let ty = ops.raw()? as TypeId;
                let mut incoming = Vec::new();
                while ops.remaining() >= 2 {
                    let relative = signed_vbr(ops.raw()?);
                    let value = i64::from(ops.next).wrapping_sub(relative);
                    incoming.push((value as ValueId, ops.raw()? as u32));
                }
                result_ty = Some(ty);
                Instruction::Phi { incoming }
            }
            19 => {
                let element = ops.raw()? as TypeId;
                let _size_type = ops.raw()?;
                let _size = ops.raw()?;
                let align = ops.raw()?;
                let (element, space) = if align & (1 << 6) != 0 {
                    (element, 0)
                } else {
                    self.pointee(element)?
                };
                result_ty = Some(self.pointer_to(element, space));
                Instruction::Alloca { element }
            }
            20 => {
                let pointer = ops.typed(&mut forward)?;
                let ty = if ops.remaining() == 3 {
                    ops.raw()? as TypeId
                } else {
                    self.pointee(self.type_of(pointer, &forward)?)?.0
                };
                result_ty = Some(ty);
                Instruction::Load { pointer }
            }
            44 => {
                let pointer = ops.typed(&mut forward)?;
                let value = ops.typed(&mut forward)?;
                Instruction::Store { pointer, value }
            }
            43 => {
                let _inbounds = ops.raw()?;
                let element = ops.raw()? as TypeId;
                let base = ops.typed(&mut forward)?;
                let (_, space) = self.pointee(self.type_of(base, &forward)?)?;
                let mut indices = Vec::new();
                let mut ty = element;
                while ops.remaining() != 0 {
                    let index = ops.typed(&mut forward)?;
                    if !indices.is_empty() {
                        ty = self.element(ty, self.constant_index(index))?;
                    }
                    indices.push(index);
                }
                result_ty = Some(self.pointer_to(ty, space));
                Instruction::Gep { base, indices }
            }
            34 => {
                let _attributes = ops.raw()?;
                let convention = ops.raw()?;
                if convention & (1 << 17) != 0 {
                    let _fast_math = ops.raw()?;
                }
                let explicit = (convention & (1 << 15) != 0).then(|| ops.raw());
                let callee = ops.typed(&mut forward)?;
                let function = match explicit {
                    Some(ty) => ty? as TypeId,
                    None => self.pointee(self.type_of(callee, &forward)?)?.0,
                };
                let Type::Function { result, params } = self.ty(function)?.clone() else {
                    return malformed("call type");
                };
                let mut args = Vec::new();
                for _ in &params {
                    args.push(ops.value()?);
                }
                if !matches!(self.ty(result)?, Type::Void) {
                    result_ty = Some(result);
                }
                Instruction::Call { callee, args }
            }
            38 => {
                let pointer = ops.typed(&mut forward)?;
                let value = ops.value()?;
                let op = ops.raw()? as u32;
                result_ty = Some(self.pointee(self.type_of(pointer, &forward)?)?.0);
                Instruction::AtomicRmw { pointer, value, op }
            }
            46 => {
                let pointer = ops.typed(&mut forward)?;
                let compare = ops.typed(&mut forward)?;
                let value = ops.value()?;
                let element = self.pointee(self.type_of(pointer, &forward)?)?.0;
                let flag = self.integer(1);
                result_ty = Some(self.pair(element, flag));
                Instruction::CompareExchange {
                    pointer,
                    compare,
                    value,
                }
            }
            10 => Instruction::Return,
            15 => Instruction::Unreachable,
            11 => {
                let then = ops.raw()? as u32;
                if ops.remaining() == 0 {
                    Instruction::Branch { target: then }
                } else {
                    let otherwise = ops.raw()? as u32;
                    let condition = ops.value()?;
                    Instruction::CondBranch {
                        condition,
                        then,
                        otherwise,
                    }
                }
            }
            12 => {
                let _ty = ops.raw()?;
                let condition = ops.value()?;
                let default = ops.raw()? as u32;
                let mut cases = Vec::new();
                while ops.remaining() >= 2 {
                    let value = ops.raw()? as ValueId;
                    cases.push((value, ops.raw()? as u32));
                }
                Instruction::Switch {
                    condition,
                    default,
                    cases,
                }
            }
            _ => return Err(Error::Unsupported("instruction")),
        };
        let result = result_ty.map(|ty| {
            let id = self.values.len() as ValueId;
            self.values.push(Value {
                ty,
                definition: Definition::Instruction,
            });
            id
        });
        Ok(Located {
            result,
            instruction,
        })
    }

    fn type_of(&self, value: ValueId, forward: &[(ValueId, TypeId)]) -> Result<TypeId> {
        if let Some(known) = self.values.get(value as usize) {
            return Ok(known.ty);
        }
        forward
            .iter()
            .find(|&&(id, _)| id == value)
            .map(|&(_, ty)| ty)
            .ok_or(Error::Malformed("value without a type"))
    }

    fn integer(&mut self, bits: u32) -> TypeId {
        let wanted = Type::Integer(bits);
        match self.types.iter().position(|t| *t == wanted) {
            Some(index) => index as TypeId,
            None => {
                self.types.push(wanted);
                self.types.len() as TypeId - 1
            }
        }
    }

    fn pair(&mut self, first: TypeId, second: TypeId) -> TypeId {
        let wanted = Type::Struct {
            elements: vec![first, second],
            name: String::new(),
        };
        match self.types.iter().position(|t| *t == wanted) {
            Some(index) => index as TypeId,
            None => {
                self.types.push(wanted);
                self.types.len() as TypeId - 1
            }
        }
    }
}

fn binary(code: u64) -> Result<BinaryOp> {
    use BinaryOp::*;
    Ok(match code {
        0 => Add,
        1 => Sub,
        2 => Mul,
        3 => UDiv,
        4 => SDiv,
        5 => URem,
        6 => SRem,
        7 => Shl,
        8 => LShr,
        9 => AShr,
        10 => And,
        11 => Or,
        12 => Xor,
        _ => return malformed("binary opcode"),
    })
}

fn cast(code: u64) -> Result<CastOp> {
    use CastOp::*;
    Ok(match code {
        0 => Trunc,
        1 => ZExt,
        2 => SExt,
        3 => FpToUi,
        4 => FpToSi,
        5 => UiToFp,
        6 => SiToFp,
        7 => FpTrunc,
        8 => FpExt,
        11 => BitCast,
        12 => AddrSpaceCast,
        _ => return malformed("cast opcode"),
    })
}
