use crate::bytecode::{
    COMPARISON, COMPUTE_INPUT, CONSTANT_STORAGE_BASE, CONTROL_POINT_INPUT, CONTROL_POINT_OUTPUT,
    COVERAGE_INPUT, COVERAGE_OUTPUT, Error, ErrorKind, GEOMETRY_INPUT, IMMEDIATE, IMMEDIATE_BUFFER,
    INDEXABLE, INTERFACE_TABLE, Instruction, Opcode, Operand, PATCH_CONSTANT, PRIMITIVE_ID,
    RASTERIZER, ResourceShape, SHARED, STORAGE, Stage, TESS_SYSTEM, TEXTURE_2D_MS,
    TEXTURE_2D_MS_ARRAY, TEXTURE_CUBE_ARRAY, THIS,
};
use crate::program::{Declaration, Program};
use std::collections::BTreeMap;

mod atomics;
mod declarations;
mod evaluation;
mod geometry;
use geometry::Geometry;
mod immediate;
mod indexing;
mod linkage;
mod operands;
mod resources;
pub mod root;
mod storage;
mod tables;
pub(crate) mod tessellation;
mod tessellation_indexing;
mod typed;
pub(crate) mod wave;
pub const RESOURCE_BINDINGS: usize = CONSTANT_STORAGE_BASE as usize;
pub(crate) const TEMP_REGISTERS: usize = 4096;
pub(crate) const RESOURCE_WRITE: u32 = 1 << 11;
pub(crate) const RESOURCE_READ: u32 = 1 << 12;
pub(crate) const RESOURCE_COHERENT: u32 = 1 << 13;
pub(crate) const RESOURCE_ATOMIC: u32 = 1 << 14;
pub(crate) const RESOURCE_INDEXED_SAMPLER: u32 = 1 << 15;
/// A D3D12 UAV range array whose element a register selects at run time.
pub(crate) const RESOURCE_INDEXED: u32 = 1 << 29;
pub(crate) const RESOURCE_SOURCE_ONLY: u32 = RESOURCE_INDEXED_SAMPLER | RESOURCE_INDEXED;
pub(crate) const INDEXED_SAMPLE_QUERY: u32 = 1 << 30;
// Four constant-buffer sources, or three with paired addresses and results.
const TEMP_SCRATCH: usize = 7;

#[derive(Clone, Copy)]
pub struct Resource {
    pub index: u8,
    pub samplers: u16,
    pub one_dimensional: bool,
    pub access: u32,
}

#[derive(Default)]
pub struct Bindings {
    pub model: u8,
    pub early_depth_stencil: bool,
    pub input_ranges: Vec<std::ops::Range<u8>>,
    pub output_ranges: Vec<std::ops::Range<u8>>,
    pub(crate) linkage: linkage::Linkage,
    pub indexed_shapes: u32,
    pub(crate) geometry: Geometry,
    pub(crate) compute: Compute,
    pub(crate) tessellation: tessellation::Tessellation,
    pub buffers: BTreeMap<u32, Buffer>,
    /// Constant bank slot -> (constant buffer, float4 offset), or an immediate.
    pub constants: Vec<Option<[u32; 2]>>,
    pub immediate_buffer: Option<Vec<[u32; 4]>>,
    /// Indexable temporaries read as constant tables, by first register.
    pub(crate) tables: BTreeMap<usize, Vec<[u32; 4]>>,
    pub resources: Vec<Resource>,
    /// Logical sampler slots declared for comparison.
    pub comparisons: u16,
    pub root: Option<root::Root>,
}

impl Bindings {
    /// A stage without interfaces ignores class instances left by another shader.
    pub fn classes<'a>(&self, instances: &'a [[u32; 2]]) -> Option<&'a [[u32; 2]]> {
        if self.linkage.slots() == 0 {
            Some(&[])
        } else {
            self.linkage.valid(instances).then_some(instances)
        }
    }

    /// Whether compute needs a derivative group, including a square group
    /// for quad reads whose lanes must match the thread layout.
    pub fn compute_derivatives(&self) -> bool {
        self.compute.derivatives || self.compute.quads
    }

    /// A geometry shader's most vertices an invocation emits, and its
    /// invocations a primitive.
    pub fn geometry_output(&self) -> (u32, u32) {
        (self.geometry.vertices, self.geometry.instances())
    }

    /// The streams a geometry shader emits on, bit by stream.
    pub fn geometry_streams(&self) -> u32 {
        self.geometry.streams()
    }

    pub fn tessellates_triangles(&self) -> bool {
        matches!(self.tessellation.domain, 2 | 3) && matches!(self.tessellation.output, 3 | 4)
    }

    /// The outputs a geometry shader rasterizes from `stream`, which its
    /// program's outputs leave out.
    pub fn rasterized(
        &self,
        major: u8,
        stream: u32,
    ) -> Result<BTreeMap<u8, Vec<Declaration>>, Error> {
        self.geometry.raster_outputs(major, stream)
    }
}

#[derive(Default)]
pub(crate) struct Compute {
    pub group: Option<[u32; 3]>,
    /// Whether quads are 2x2 threads of the group, which the kernel's threads
    /// take four at a time, rather than four threads in a row.
    pub quads: bool,
    derivatives: bool,
    pub inputs: [u8; 4],
    pub shared: BTreeMap<u32, Shared>,
}

#[derive(Default)]
pub struct Buffer {
    pub indexed: bool,
    /// A D3D12 UAV range array whose element a register selects.
    pub element: bool,
    pub stride: u32,
    pub typed: Option<u32>,
    pub typed_read: bool,
    pub counter: Counter,
    pub(crate) counter_operation: Option<CounterOperation>,
    pub coherent: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum Counter {
    #[default]
    None,
    Ordered,
    Append,
}

impl Counter {
    pub fn from_abi(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::Ordered),
            2 => Some(Self::Append),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CounterOperation {
    Allocate,
    Consume,
}

pub(crate) struct Shared {
    pub stride: u32,
    pub words: u32,
}

pub fn is_program(bytes: &[u8]) -> bool {
    bytes.get(..4).is_some_and(|b| {
        let v = u32::from_le_bytes(b.try_into().unwrap());
        v >> 16 <= 5 && (v >> 4) & 15 >= 4
    })
}

struct Parser<'a> {
    words: &'a [u32],
    at: usize,
    end: usize,
    stage: Stage,
    declarations: Vec<Instruction>,
    code: Vec<Instruction>,
    bindings: Bindings,
    constants: BTreeMap<[u32; 2], usize>,
    literals: BTreeMap<[u32; 4], usize>,
    buffers: [Option<u32>; root::RANGE_IDS as usize],
    buffer_bases: [Option<usize>; root::RANGE_IDS as usize],
    /// Dynamically indexed buffers read through buffer loads.
    loaded_buffers: u64,
    routines: bool,
    /// Scratch temporaries used by the current instruction's buffer loads.
    scratch: usize,
    resources: [u8; 192],
    uav_images: BTreeMap<u32, typed::Image>,
    feedback: bool,
    samplers: u16,
    comparison_samplers: u16,
    one_dimensional: [bool; 192],
    temps: Option<u32>,
    branches: Vec<Flow>,
    arrays: BTreeMap<u32, Array>,
    primitive_id: bool,
    minimum_precision: bool,
    refactoring_allowed: bool,
    raw_buffers: bool,
    depth_output: u32,
    coverage_input: bool,
    coverage_output: bool,
    geometry_extent: Option<u32>,
    stream_declared: bool,
    phase_start: usize,
    labels: BTreeMap<(u32, u32), usize>,
    function_tables: BTreeMap<u32, Vec<usize>>,
    indexed_resources: bool,
    indexed_buffers: bool,
}

struct Array {
    base: usize,
    lanes: u8,
    count: usize,
}

struct RawOperand {
    kind: u32,
    indices: [u32; 2],
    value: Operand,
    additional_relative: Option<u32>,
}

enum Flow {
    Branch(bool), // Else seen.
    Loop,
    Switch(bool, bool), // Default seen, case seen.
}

/// SM3 label register encoding shared with the legacy subroutine frontend.
const LABEL: u32 = 0xa0e41000;

fn operand(kind: u32, index: usize, components: u32) -> Operand {
    Operand::from(0x80000000 | ((kind & 7) << 28) | ((kind & 24) << 8) | (components << 16))
        .with_index(index)
}

fn instruction(op: Opcode, a: &[Operand], offset: usize) -> Instruction {
    let mut operands = [Operand::default(); 5];
    operands[..a.len()].copy_from_slice(a);
    Instruction {
        offset,
        token: op as u32,
        op,
        operands,
        predicate: None,
        sampler_relative: None,
        resource_shape: None,
        memory_stride: None,
        texel_offset: [0; 3],
        count: a.len(),
        status: None,
        lod_clamp: None,
    }
}

/// What a tiled resource feedback opcode is otherwise. Its status operand
/// follows the destination.
fn feedback_base(opcode: u32) -> Option<u32> {
    Some(match opcode {
        219 => 109,
        220 => 126,
        221 => 127,
        222 => 128,
        223 => 45,
        224 => 46,
        228 => 72,
        229 => 71,
        230 => 69,
        231 => 74,
        232 => 73,
        233 => 70,
        _ => return None,
    })
}

impl Parser<'_> {
    fn stream_index(&mut self) -> Result<u32, Error> {
        if self.read()? != (16 << 12 | 1 << 20) {
            return Err(self.error(ErrorKind::Domain));
        }
        let stream = self.read()?;
        if stream >= 4 {
            return Err(self.error(ErrorKind::Domain));
        }
        Ok(stream)
    }
    fn temporary_count(&self) -> usize {
        self.temps.unwrap_or(0) as usize + self.arrays.values().map(|a| a.count).sum::<usize>()
    }

    fn scratch_register(&mut self, mask: u8) -> Result<Operand, Error> {
        if self.scratch >= TEMP_SCRATCH {
            return Err(self.error(ErrorKind::Budget));
        }
        let index = self.temps.unwrap_or(0) as usize + self.scratch;
        self.scratch += 1;
        Ok(operand(0, index, u32::from(mask)))
    }
    fn error(&self, kind: ErrorKind) -> Error {
        Error {
            offset: self.at * 4,
            kind,
        }
    }

    fn read(&mut self) -> Result<u32, Error> {
        if self.at >= self.end {
            return Err(self.error(ErrorKind::Framing));
        }
        let value = self.words[self.at];
        self.at += 1;
        Ok(value)
    }

    fn literal(&mut self, value: [u32; 4]) -> Result<usize, Error> {
        if let Some(&slot) = self.literals.get(&value) {
            return Ok(slot);
        }
        let slot = self.literals.len();
        self.literals.insert(value, slot);
        let a = [
            operand(IMMEDIATE, slot, 15),
            Operand::from(value[0]),
            Operand::from(value[1]),
            Operand::from(value[2]),
            Operand::from(value[3]),
        ];
        self.declarations
            .push(instruction(Opcode::Def, &a, self.at * 4));
        Ok(slot)
    }

    /// Split a two-output SM4 instruction into one IR instruction per output,
    /// ordered so neither output overwrites a source lane the other reads.
    fn paired(&mut self, ops: [Opcode; 2], token: u32) -> Result<(), Error> {
        let mut outputs = [None; 2];
        for output in &mut outputs {
            let encoded = *self
                .words
                .get(self.at)
                .ok_or(self.error(ErrorKind::Framing))?;
            if encoded == 0x0000d000 {
                self.read()?;
                continue;
            }
            let mut dest = self.destination()?;
            dest.token |= ((token >> 13) & 1) << 20;
            *output = Some(dest);
        }
        let sources = match ops[0] {
            Opcode::Sin4 => 1,
            Opcode::MovC => 3,
            _ => 2,
        };
        let mut a = [Operand::default(); 3];
        for source in &mut a[..sources] {
            *source = self.source()?;
        }
        if outputs.iter().flatten().any(|a| a.kind() == INDEXABLE)
            || a[..sources].iter().any(|a| a.kind() == INDEXABLE)
        {
            // Snapshot both addresses and results before either output can alias them.
            for output in outputs.iter_mut().flatten() {
                if let Some(token) = output.relative {
                    let saved = self.scratch_register(1)?;
                    self.emit(instruction(
                        Opcode::Mov,
                        &[saved, Operand::from(token)],
                        self.at * 4,
                    ))?;
                    output.relative = Some(operand(0, saved.index(), 0).token);
                }
            }
            let mut results = [None; 2];
            for (n, output) in outputs.iter().enumerate() {
                if let Some(output) = output {
                    let mut saved = self.scratch_register(output.mask())?;
                    saved.token |= output.token & (1 << 20);
                    let mut operands = vec![saved];
                    operands.extend_from_slice(&a[..sources]);
                    self.emit(instruction(ops[n], &operands, self.at * 4))?;
                    results[n] = Some(operand(0, saved.index(), 0xe4));
                }
            }
            for (output, result) in outputs.into_iter().zip(results) {
                if let (Some(mut output), Some(result)) = (output, result) {
                    output.token &= !(1 << 20);
                    self.emit(instruction(Opcode::Mov, &[output, result], self.at * 4))?;
                }
            }
            return if results.iter().all(Option::is_none) {
                Err(self.error(ErrorKind::Domain))
            } else {
                Ok(())
            };
        }
        let clobbers = |written: Operand, reader: Operand| {
            a[..sources].iter().any(|s| {
                s.kind() == written.kind()
                    && s.index() == written.index()
                    && s.read_mask(reader.mask()) & written.mask() != 0
                    || s.relative.is_some_and(|token| {
                        let address = Operand::from(token);
                        address.kind() == written.kind()
                            && address.index() == written.index()
                            && address.read_mask(1) & written.mask() != 0
                    })
            })
        };
        let order = match outputs {
            [Some(first), Some(second)] if clobbers(first, second) => {
                if clobbers(second, first) {
                    let mut saved = self.scratch_register(first.mask())?;
                    let scratch = saved.index();
                    saved.token |= first.token & (1 << 20);
                    let mut operands = vec![saved];
                    operands.extend_from_slice(&a[..sources]);
                    self.emit(instruction(ops[0], &operands, self.at * 4))?;
                    let mut operands = vec![second];
                    operands.extend_from_slice(&a[..sources]);
                    self.emit(instruction(ops[1], &operands, self.at * 4))?;
                    return self.emit(instruction(
                        Opcode::Mov,
                        &[
                            Operand {
                                token: first.token & !(1 << 20),
                                ..first
                            },
                            operand(0, scratch, 0xe4),
                        ],
                        self.at * 4,
                    ));
                }
                [1, 0]
            }
            [None, None] => return Err(self.error(ErrorKind::Domain)),
            _ => [0, 1],
        };
        for n in order {
            if let Some(dest) = outputs[n] {
                let mut operands = vec![dest];
                operands.extend_from_slice(&a[..sources]);
                self.emit(instruction(ops[n], &operands, self.at * 4))?;
            }
        }
        Ok(())
    }

    fn execute(
        &mut self,
        opcode: u32,
        token: u32,
        texel_offset: [i32; 3],
        resource: storage::ResourceExtension,
    ) -> Result<(), Error> {
        use Opcode::*;
        self.scratch = 0;
        let precise = token & 0x0078_0000;
        if precise != 0 && !self.refactoring_allowed {
            return Err(self.error(ErrorKind::Operands));
        }
        // Metal lowering preserves instruction boundaries for every DX value.
        let token = token & !precise;
        if opcode == 120 {
            return self.interface_call(token);
        }
        if opcode == 121 {
            return self.buffer_info(token, resource);
        }
        if matches!(opcode, 163 | 164) {
            return self.typed_instruction(opcode, token, resource);
        }
        if matches!(opcode, 169..=177 | 180..=189) {
            return self.atomic_instruction(opcode, token);
        }
        if matches!(opcode, 178 | 179) {
            return self.counter_instruction(opcode, token);
        }
        if opcode == thufur_driver_protocol::dx12::atomic::OPCODE {
            return self.wide_atomic_instruction(token);
        }
        if matches!(opcode, 165..=168 | 190) {
            return self.storage_instruction(opcode, token, resource);
        }
        let controls = match opcode {
            wave::OPCODE => wave::CONTROLS,
            thufur_driver_protocol::dx12::atomic::OPCODE => {
                thufur_driver_protocol::dx12::atomic::CONTROLS
            }
            3 | 5 | 8 | 13 | 31 | 63 => 1 << 18,
            2 | 4 | 6 | 7 | 9 | 10 | 18 | 19 | 20 | 21 | 22 | 23 | 44 | 48 | 58 | 62 => 0,
            61 | 111 => 3 << 11 | 1 << 13,
            _ => 1 << 13,
        };
        if token & 0x00fff800 & !controls != 0 {
            return Err(self.error(ErrorKind::Operands));
        }
        if let Some(ops) = match opcode {
            38 => Some([IMulHi, IMul]),
            77 => Some([Sin4, Cos4]),
            78 => Some([UDiv, URem]),
            81 => Some([UMulHi, IMul]),
            132 if self.bindings.model == 0x50 => Some([IAdd, UAddCarry]),
            133 if self.bindings.model == 0x50 => Some([ISub, USubBorrow]),
            142 if self.bindings.model == 0x50 => Some([MovC, SwapInverse]),
            _ => None,
        } {
            return self.paired(ops, token);
        }
        let nonzero = token & (1 << 18) != 0;
        match opcode {
            9 | 19 | 20 | 117..=119 => {
                let explicit = opcode >= 117;
                if self.stage != Stage::Geometry
                    || token & 0x00fff800 != 0
                    || explicit != self.stream_declared
                    || explicit && self.bindings.model != 0x50
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                let stream = if explicit { self.stream_index()? } else { 0 };
                if self.bindings.geometry.streams() & (1 << stream) == 0 {
                    return Err(self.error(ErrorKind::Domain));
                }
                if !matches!(opcode, 9 | 118) {
                    let mut emit = instruction(Emit, &[], self.at * 4);
                    emit.operands[0].token = stream;
                    self.emit(emit)?;
                }
                if !matches!(opcode, 19 | 117) {
                    let mut cut = instruction(Cut, &[], self.at * 4);
                    cut.operands[0].token = stream;
                    self.emit(cut)?;
                }
                return Ok(());
            }
            76 => {
                let selector = self.source()?;
                return self.emit(instruction(Switch, &[selector], self.at * 4));
            }
            6 => {
                if self.read()? != 0x00004001 {
                    return Err(self.error(ErrorKind::Operands));
                }
                let mut i = instruction(Case, &[], self.at * 4);
                i.operands[0].token = self.read()?;
                return self.emit(i);
            }
            7 => return self.emit(instruction(Continue, &[], self.at * 4)),
            10 => return self.emit(instruction(Default, &[], self.at * 4)),
            23 => return self.emit(instruction(EndSwitch, &[], self.at * 4)),
            8 => {
                let condition = self.source()?;
                let op = if nonzero {
                    ContinueNonzero
                } else {
                    ContinueZero
                };
                return self.emit(instruction(op, &[condition], self.at * 4));
            }
            // Conditional calls and returns become a branch around the plain form.
            4 | 5 | 63 => {
                let condition = if opcode == 4 {
                    None
                } else {
                    Some(self.source()?)
                };
                let body = if opcode == 63 {
                    instruction(Exit, &[], self.at * 4)
                } else {
                    instruction(Call, &[self.label()?], self.at * 4)
                };
                if let Some(condition) = condition {
                    let op = if nonzero { IfNonzero } else { IfZero };
                    self.emit(instruction(op, &[condition], self.at * 4))?;
                }
                self.emit(body)?;
                if opcode != 4 {
                    self.emit(instruction(EndIf, &[], self.at * 4))?;
                }
                return Ok(());
            }
            44 => {
                if !self.branches.is_empty() {
                    return Err(self.error(ErrorKind::Flow));
                }
                let label = self.label()?;
                if self.stage == Stage::Hull {
                    let t = &mut self.bindings.tessellation;
                    t.current_function = Some(label.index());
                    t.functions.insert(label.index(), 0);
                    let count = t.phases.iter().map(|p| p.temporaries).max().unwrap_or(0);
                    self.temps = Some(count);
                }
                let mut i = instruction(Label, &[label], self.at * 4);
                i.token = 0x0100001e;
                self.routines = true;
                return self.emit(i);
            }
            _ => {}
        }
        if opcode == 62 {
            let label = self.words.get(self.at).is_some_and(|t| {
                t & 2047 == 44 || self.stage == Stage::Hull && (114..=116).contains(&(t & 2047))
            });
            if (self.at == self.words.len() || label) && self.branches.is_empty() {
                // Routine boundaries keep the shared subroutine terminator.
                if self.routines || label || self.stage == Stage::Hull {
                    self.emit(instruction(Opcode::Ret, &[], self.at * 4))?;
                }
                return Ok(());
            }
            return self.emit(instruction(Opcode::Exit, &[], self.at * 4));
        }
        let op = match opcode {
            0 => Add,
            1 => And,
            2 => Break,
            3 => {
                if token & (1 << 18) == 0 {
                    BreakZero
                } else {
                    BreakNonzero
                }
            }
            11 => Dsx,
            12 => Dsy,
            14 => Div,
            15 => Dp2Add,
            16 => Dp3,
            17 => Dp4,
            18 => Else,
            21 => EndIf,
            22 => EndWhile,
            24 => Eq,
            25 => Exp4,
            26 => Frc,
            27 => FToI,
            28 => FToU,
            29 => Ge,
            30 => IAdd,
            32 => IEq,
            33 => IGe,
            34 => ILt,
            35 => IMad,
            36 => IMax,
            37 => IMin,
            39 => INe,
            40 => INeg,
            41 => Shl,
            42 => IShr,
            43 => IToF,
            45 => TexLoad,
            46 => TexLoadMs,
            61 => TexInfo,
            108 if self.bindings.model >= 0x41 => TexLod,
            109 if self.bindings.model >= 0x41 => Gather4,
            126..=128 if self.bindings.model == 0x50 => match opcode {
                126 => Gather4Compare,
                127 => Gather4Offset,
                _ => Gather4OffsetCompare,
            },
            110 if self.bindings.model >= 0x41 => SamplePos,
            111 if self.bindings.model >= 0x41 => SampleInfo,
            47 => Log4,
            48 => While,
            49 => Lt,
            50 => Mad,
            51 => Min,
            52 => Max,
            54 => Mov,
            55 => MovC,
            56 => Mul,
            57 => Ne,
            58 => Nop,
            59 => Not,
            60 => Or,
            64 => Round,
            65 => Floor,
            66 => Ceil,
            67 => Trunc,
            68 => Rsq4,
            75 => Sqrt,
            79 => ULt,
            80 => UGe,
            83 => UMax,
            84 => UMin,
            82 => UMad,
            85 => UShr,
            86 => UToF,
            87 => Xor,
            122..=125 if self.bindings.model == 0x50 => match opcode {
                122 => DsxCoarse,
                123 => DsxFine,
                124 => DsyCoarse,
                _ => DsyFine,
            },
            129..=141 if self.bindings.model == 0x50 => match opcode {
                129 => Rcp4,
                130 => F32ToF16,
                131 => F16ToF32,
                134 => CountBits,
                135 => FirstBitHi,
                136 => FirstBitLo,
                137 => FirstBitShi,
                138 => Ubfe,
                139 => Ibfe,
                140 => Bfi,
                141 => Bfrev,
                _ => unreachable!(),
            },
            203..=205 if self.bindings.model == 0x50 && self.stage == Stage::Fragment => {
                match opcode {
                    203 => EvalSnapped,
                    204 => EvalSampleIndex,
                    _ => EvalCentroid,
                }
            }
            13 if self.stage == Stage::Fragment => {
                if token & (1 << 18) == 0 {
                    DiscardZero
                } else {
                    DiscardNonzero
                }
            }
            31 => {
                if token & (1 << 18) == 0 {
                    IfZero
                } else {
                    IfNonzero
                }
            }
            69..=74 => TexLd,
            234 => INe,
            wave::OPCODE if self.bindings.model == 0x50 => {
                wave::operation(token, self.stage).ok_or(self.error(ErrorKind::Opcode))?
            }
            _ => return Err(self.error(ErrorKind::Opcode)),
        };
        if !matches!(self.stage, Stage::Fragment | Stage::Compute)
            && matches!(op, Dsx | Dsy | DsxCoarse | DsxFine | DsyCoarse | DsyFine)
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let mut a = Vec::new();
        if !matches!(op, Else | EndIf | Nop | While | EndWhile | Break) {
            if matches!(
                op,
                IfZero | IfNonzero | DiscardZero | DiscardNonzero | BreakZero | BreakNonzero
            ) {
                a.push(self.source()?);
            } else {
                let mut dest = self.destination()?;
                if dest.kind() == PATCH_CONSTANT
                    && dest.relative.is_some()
                    && self
                        .tessellation_index_range(2, dest.index() as u32)
                        .is_none()
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                if dest.kind() == 6
                    && dest.relative.is_some()
                    && !self
                        .bindings
                        .output_ranges
                        .iter()
                        .any(|range| range.contains(&(dest.index() as u8)))
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                if token & (1 << 13) != 0 {
                    dest.token |= 1 << 20;
                }
                a.push(dest);
                // A status nothing reads is a null operand.
                let status = if !self.feedback {
                    None
                } else if self
                    .words
                    .get(self.at)
                    .is_some_and(|w| (w >> 12) & 255 == 13)
                {
                    self.at += 1;
                    None
                } else {
                    let RawOperand { kind, value, .. } = self.raw_operand()?;
                    if kind != 0 || value.mask().count_ones() != 1 {
                        return Err(self.error(ErrorKind::Operands));
                    }
                    Some(value)
                };
                if opcode == 45 {
                    let mut i = self.load(dest, resource)?;
                    i.status = status;
                    return self.emit(i);
                }
                if opcode == 46 {
                    let mut i = self.load_ms(dest, texel_offset, resource)?;
                    i.status = status;
                    return self.emit(i);
                }
                if opcode == 61 {
                    let i = self.info(dest, token, resource)?;
                    return self.emit(i);
                }
                if matches!(opcode, 110 | 111) {
                    let i = self.sample_query(dest, token, opcode == 110)?;
                    return self.emit(i);
                }
                if matches!(opcode, 69..=74 | 108 | 109 | 126..=128) {
                    let mut i = self.sample(opcode, dest, texel_offset, resource)?;
                    i.status = status;
                    // Feedback sampling may end in a clamp, then a zero word.
                    while self.feedback && self.at < self.end {
                        if self.words[self.at] == 0 {
                            self.at += 1;
                        } else {
                            i.lod_clamp = Some(self.source()?);
                        }
                    }
                    return self.emit(i);
                }
                for _ in 1..match opcode {
                    15 => 3,
                    234 => 2,
                    _ => op.operands(),
                } {
                    a.push(self.source()?);
                }
                if matches!(opcode, 15 | 234) {
                    let zero = self.literal([0; 4])?;
                    a.push(operand(IMMEDIATE, zero, 0xe4));
                }
            }
        }
        self.emit(instruction(op, &a, self.at * 4))
    }

    fn emit(&mut self, i: Instruction) -> Result<(), Error> {
        use Opcode::*;
        if i.writes() && i.operands[0].kind() == INDEXABLE {
            let dest = i.operands[0];
            let array = self
                .arrays
                .values()
                .find(|a| (a.base..a.base + a.count).contains(&dest.index()))
                .unwrap();
            if dest.mask() & !array.lanes != 0 {
                return Err(self.error(ErrorKind::Domain));
            }
        }
        let integer_sources = i.op.atomic()
            || i.op.wave()
            || matches!(
                i.op,
                IAdd | IMad
                    | IMul
                    | IMulHi
                    | UMulHi
                    | UDiv
                    | URem
                    | IMax
                    | IMin
                    | INeg
                    | IEq
                    | IGe
                    | ILt
                    | INe
                    | And
                    | Or
                    | Xor
                    | Not
                    | Shl
                    | IShr
                    | UShr
                    | UMax
                    | UMin
                    | UMad
                    | ULt
                    | UGe
                    | IToF
                    | UToF
                    | IfZero
                    | IfNonzero
                    | DiscardZero
                    | DiscardNonzero
                    | TexLoad
                    | TexLoadMs
                    | TexInfo
                    | SamplePos
                    | RasterPos
                    | BufferLoad
                    | BreakZero
                    | BreakNonzero
                    | UAddCarry
                    | ISub
                    | USubBorrow
                    | CountBits
                    | FirstBitHi
                    | FirstBitLo
                    | FirstBitShi
                    | Ubfe
                    | Ibfe
                    | Bfi
                    | Bfrev
                    | F16ToF32
                    | RawLoad
                    | StructuredLoad
                    | RawStore
                    | StructuredStore
                    | BufferInfo
                    | CounterAllocate
                    | CounterConsume
            );
        let integer_result = integer_sources
            && !matches!(i.op, IToF | UToF | F16ToF32 | SamplePos | RasterPos)
            || matches!(i.op, SampleInfo | RasterInfo) && i.token & (1 << 16) != 0
            || matches!(i.op, FToI | FToU | F32ToF16 | Eq | Ge | Lt | Ne);
        if i.writes() && integer_result && i.operands[0].token & (1 << 20) != 0 {
            return Err(self.error(ErrorKind::Operands));
        }
        let types = self.types();
        for (n, &a) in i.operands[..i.count].iter().enumerate() {
            if matches!(i.op, EvalSampleIndex | EvalSnapped) && n == 2 && a.token & 0x0f000000 != 0
            {
                return Err(self.error(ErrorKind::Operands));
            }
            if i.is_source(n)
                && a.kind() == COMPUTE_INPUT
                && a.read_mask(i.source_lanes(n, &types)) & !self.bindings.compute.inputs[a.index()]
                    != 0
            {
                return Err(self.error(ErrorKind::Domain));
            }
            if i.is_source(n)
                && (integer_sources
                    || matches!(
                        i.op,
                        MovC | SwapInverse | TypedLoad | TypedStore | ImageLoad | ImageStore
                    ) && n == 1
                    || i.op == TypedStore
                        && n == 2
                        && self.bindings.buffers[&(i.operands[0].index() as u32)].typed != Some(5)
                    || i.op == ImageStore
                        && n == 2
                        && self.resources
                            [usize::from(self.bindings.resources[i.operands[0].index()].index)]
                            >> 4
                            != 0)
                && a.token & 0x0f000000 != 0
                && !((i.op.signed_sources() || i.op == F16ToF32) && (a.token >> 24) & 15 == 1)
            {
                return Err(self.error(ErrorKind::Operands));
            }
            if i.is_source(n) && a.kind() == INDEXABLE {
                let mask = a.read_mask(i.source_lanes(n, &types));
                let array = self
                    .arrays
                    .values()
                    .find(|array| (array.base..array.base + array.count).contains(&a.index()))
                    .unwrap();
                if mask & !array.lanes != 0 {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
        }
        // Only case labels may start a switch body.
        if matches!(self.branches.last(), Some(Flow::Switch(_, false)))
            && !matches!(i.op, Case | Default)
        {
            return Err(self.error(ErrorKind::Flow));
        }
        match i.op {
            IfZero | IfNonzero | Switch | While => {
                if self.branches.len() == crate::bytecode::DX_FLOW_DEPTH {
                    return Err(self.error(ErrorKind::Budget));
                }
                self.branches.push(match i.op {
                    Switch => Flow::Switch(false, false),
                    While => Flow::Loop,
                    _ => Flow::Branch(false),
                });
            }
            Case | Default => {
                let Some(Flow::Switch(default, started)) = self.branches.last_mut() else {
                    return Err(self.error(ErrorKind::Flow));
                };
                if i.op == Default && std::mem::replace(default, true) {
                    return Err(self.error(ErrorKind::Flow));
                }
                *started = true;
            }
            EndIf | EndSwitch | EndWhile => {
                if !matches!(
                    (i.op, self.branches.pop()),
                    (EndIf, Some(Flow::Branch(_)))
                        | (EndSwitch, Some(Flow::Switch(..)))
                        | (EndWhile, Some(Flow::Loop))
                ) {
                    return Err(self.error(ErrorKind::Flow));
                }
            }
            Continue | ContinueZero | ContinueNonzero => {
                if !self.branches.iter().any(|f| matches!(f, Flow::Loop)) {
                    return Err(self.error(ErrorKind::Flow));
                }
            }
            Break | BreakZero | BreakNonzero => {
                if !self
                    .branches
                    .iter()
                    .any(|f| matches!(f, Flow::Loop | Flow::Switch(..)))
                {
                    return Err(self.error(ErrorKind::Flow));
                }
            }
            Else => {
                let Some(Flow::Branch(seen)) = self.branches.last_mut() else {
                    return Err(self.error(ErrorKind::Flow));
                };
                if std::mem::replace(seen, true) {
                    return Err(self.error(ErrorKind::Flow));
                }
            }
            _ => {}
        }
        self.code.push(i);
        Ok(())
    }
}

/// A D3D12 shader's tokens without their root layout, as SM5.0, and the layout.
fn root_prepare(mut words: Vec<u32>) -> Result<(Vec<u32>, Option<root::Root>), Error> {
    let framing = Error {
        offset: 0,
        kind: ErrorKind::Framing,
    };
    let length = *words.get(1).ok_or(framing)? as usize;
    let tail = words.get(length..).ok_or(framing)?;
    let signature = match tail {
        [0x08a9_2d12, inputs, outputs, ..] => 4 + (inputs + outputs) as usize * 5,
        _ => 0,
    };
    let Some(mut layout) = tail.get(signature..).and_then(root::Root::decode) else {
        return if words[0] & 255 == 0x51 {
            Err(Error {
                offset: 0,
                kind: ErrorKind::Version,
            })
        } else {
            Ok((words, None))
        };
    };
    words.truncate(length + signature);
    if words[0] & 255 == 0x51 {
        let (mut lowered, ranges) = root::lower_sm51(&words)?;
        lowered.extend_from_slice(&words[length..]);
        layout.ranges = ranges;
        words = lowered;
    }
    Ok((words, Some(layout)))
}

pub fn parse(bytes: &[u8], stage: u32) -> Result<Program, Error> {
    let error = |kind| Error { offset: 0, kind };
    if bytes.len() < 12 || !bytes.len().is_multiple_of(4) {
        return Err(error(ErrorKind::Framing));
    }
    let words: Vec<_> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect();
    let stage = Stage::from_abi(stage).ok_or(error(ErrorKind::Version))?;
    let (words, root) = root_prepare(words)?;
    if words[0] >> 16
        != (match stage {
            Stage::Vertex => 1,
            Stage::Fragment => 0,
            Stage::Geometry => 2,
            Stage::Compute => 5,
            Stage::Hull => 3,
            Stage::Domain => 4,
        })
        || !matches!(words[0] & 0xffff, 0x40 | 0x41 | 0x50)
        || matches!(stage, Stage::Hull | Stage::Domain) && words[0] & 0xffff != 0x50
    {
        return Err(error(ErrorKind::Version));
    }
    let length = words[1] as usize;
    if length < 3 || length > words.len() {
        return Err(error(ErrorKind::Framing));
    }
    if length < words.len() {
        let tail = &words[length..];
        let wide = words[0] & 255 >= 0x41;
        if tail.len() < 4
            || tail[0] != 0x08a92d12
            || tail[1] > if wide { 32 } else { 16 }
            || tail[2] > if wide { 32 } else { 13 }
            || tail[3] != 0
            || tail.len() != 4 + (tail[1] + tail[2]) as usize * 5
        {
            return Err(error(ErrorKind::Framing));
        }
        for (i, signature) in tail[4..].as_chunks::<5>().0.iter().enumerate() {
            let output = i >= tail[1] as usize;
            let limit = match (stage, output) {
                (Stage::Fragment, true) => 8,
                _ if wide => 32,
                (Stage::Vertex, false) => 16,
                _ => 13,
            };
            if signature[0] >= limit
                || signature[1] > 1
                || !(1..=15).contains(&signature[2])
                || signature[3] != 0
                || signature[4] != 0
            {
                return Err(error(ErrorKind::Domain));
            }
        }
    }
    let mut p = Parser {
        words: &words[..length],
        at: 2,
        end: length,
        stage,
        declarations: Vec::new(),
        code: Vec::new(),
        bindings: Bindings {
            model: (words[0] & 255) as u8,
            root,
            ..Bindings::default()
        },
        constants: BTreeMap::new(),
        literals: BTreeMap::new(),
        buffers: [None; root::RANGE_IDS as usize],
        buffer_bases: [None; root::RANGE_IDS as usize],
        loaded_buffers: 0,
        routines: false,
        scratch: 0,
        resources: [0; 192],
        uav_images: BTreeMap::new(),
        feedback: false,
        samplers: 0,
        comparison_samplers: 0,
        one_dimensional: [false; 192],
        temps: None,
        branches: Vec::new(),
        arrays: BTreeMap::new(),
        primitive_id: false,
        minimum_precision: false,
        refactoring_allowed: false,
        raw_buffers: words[0] & 255 == 0x50 || stage == Stage::Compute,
        depth_output: 0,
        coverage_input: false,
        coverage_output: false,
        geometry_extent: None,
        stream_declared: false,
        phase_start: 0,
        labels: BTreeMap::new(),
        function_tables: BTreeMap::new(),
        indexed_resources: false,
        indexed_buffers: false,
    };
    while p.at < length {
        let start = p.at;
        let token = p.read()?;
        let opcode = token & 2047;
        p.feedback = feedback_base(opcode).is_some();
        let opcode = feedback_base(opcode).unwrap_or(opcode);
        let extended_linkage = token >> 31 != 0 && matches!(opcode, 120 | 144..=146);
        let custom = opcode == 53;
        let count = if extended_linkage || custom {
            p.read()? as usize
        } else {
            ((token >> 24) & 127) as usize
        };
        if count == 0 || count > length - start || custom && count < 2 {
            return Err(p.error(ErrorKind::Framing));
        }
        p.end = start + count;
        let (texel_offset, resource) = if extended_linkage || custom {
            ([0; 3], storage::ResourceExtension::default())
        } else {
            p.extensions(opcode, token)?
        };
        if custom {
            p.immediate_declaration(token)?;
        } else if (113..=116).contains(&opcode) {
            p.hull_phase(opcode, token)?;
        } else if (88..=106).contains(&opcode) || (143..=162).contains(&opcode) || opcode == 206 {
            p.declaration(opcode, token)?;
        } else {
            p.execute(opcode, token, texel_offset, resource)?;
        }
        if p.at != p.end {
            return Err(p.error(ErrorKind::Framing));
        }
        p.end = length;
    }
    if !p.branches.is_empty() {
        return Err(p.error(ErrorKind::Flow));
    }
    if words.get(length - 1) != Some(&0x0100003e) {
        return Err(p.error(ErrorKind::Flow));
    }
    if stage == Stage::Geometry {
        let g = &p.bindings.geometry;
        let components: u32 = p
            .declarations
            .iter()
            .filter(|i| i.op == Opcode::Dcl && i.operands[1].kind() == 6)
            .map(|i| i.operands[1].mask().count_ones())
            .sum();
        if g.input_vertices() == 0
            || p.geometry_extent
                .is_some_and(|count| count != g.input_vertices())
            || (0..4).any(|stream| g.streams() & (1 << stream) != 0 && g.topologies[stream] == 0)
            || g.streams().count_ones() > 1 && g.topologies.iter().any(|t| *t != 0 && *t != 1)
            || g.vertices == 0
            || g.vertices * g.instances() > 1024
            || components.saturating_mul(g.vertices) > 1024
        {
            return Err(p.error(ErrorKind::Budget));
        }
    }
    p.validate_tessellation()?;
    if stage == Stage::Compute {
        let Some([x, y, z]) = p.bindings.compute.group else {
            return Err(p.error(ErrorKind::Domain));
        };
        // Shader model 6.6's quads in compute: four threads in a row where
        // only X is wider than one, otherwise 2x2 threads. Derivatives need
        // one or the other; quad reads, which come before 6.6, do not.
        use Opcode::*;
        let derivatives = p.code.iter().any(|i| {
            matches!(
                i.op,
                Dsx | Dsy | DsxCoarse | DsxFine | DsyCoarse | DsyFine | TexLd | TexLod
            )
        });
        let quads = derivatives || p.code.iter().any(|i| wave::quad(i.op));
        let row = x % 4 == 0 && y == 1 && z == 1;
        let square = x % 2 == 0 && y % 2 == 0;
        if derivatives && !row && !square {
            return Err(p.error(ErrorKind::Domain));
        }
        p.bindings.compute.quads = quads && !row && square;
        p.bindings.compute.derivatives = derivatives;
    }
    p.validate_evaluation()?;
    p.validate_linkage()?;
    p.normalize_indexed_resources()?;
    p.normalize_indexed_buffers();
    p.declarations.extend(p.code);
    let major = ((words[0] >> 4) & 15) as u8;
    let mut program = Program::from_code(stage, major, p.declarations)?;
    if stage == Stage::Hull {
        p.bindings.tessellation.validate_calls(&program)?;
    }
    if p.depth_output != 0 && !program.depth_written
        || p.coverage_output && !program.coverage_written
    {
        return Err(Error {
            offset: length * 4,
            kind: ErrorKind::Domain,
        });
    }
    program.dx = Some(p.bindings);
    tables::constant_tables(&mut program);
    if program.dx.as_ref().is_some_and(|b| b.early_depth_stencil) {
        // Forced early testing ignores shader depth writes (spec 16.12.1).
        program.depth_written = false;
    }
    if stage != Stage::Fragment {
        // D3D stage linkage leaves missing components undefined (spec 4.4.3.2).
        // Export the initialized register so native pipelines can link wider inputs.
        for d in program.outputs.values_mut().flatten() {
            if !d.semantic.system() {
                d.mask = 15;
            }
        }
    }
    if program.relative_constants {
        program
            .uniforms
            .extend(0..program.dx.as_ref().unwrap().constants.len() as u16);
    }
    Ok(program)
}
