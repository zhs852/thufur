//! Logical shader operands. Framing is checked before any operand is read.
pub const INPUT_BYTES: usize = 256 * 1024;
pub const EXECUTABLES: usize = 4096;
pub const OPCODES: usize = 8192;
pub const BRANCH_DEPTH: usize = 32;
pub const LOOP_DEPTH: usize = 4;
pub const CALL_DEPTH: usize = 4;
pub(crate) const DX_FLOW_DEPTH: usize = 64;
pub(crate) const DX_CALL_DEPTH: usize = 32;
pub const VISITS: u64 = 65536;

/// Legacy 2D_SHADOW fetches raw depth; its sampling footprint remains 2D.
pub(crate) fn sampler_dimension(token: u32) -> u8 {
    match (token >> 27) & 15 {
        5 => 2,
        kind => kind as u8,
    }
}
// Tessellation-only kinds reuse register types rejected by legacy decoding.
pub(crate) const PATCH_CONSTANT: u32 = 12;
pub(crate) const TESS_SYSTEM: u32 = 13;
pub(crate) const CONTROL_POINT_INPUT: u32 = 16;
pub(crate) const CONTROL_POINT_OUTPUT: u32 = 18;
pub(crate) const INDEXABLE: u32 = 20;
pub(crate) const IMMEDIATE: u32 = 21;
pub(crate) const IMMEDIATE_BUFFER: u32 = 15;
pub(crate) const GEOMETRY_INPUT: u32 = 22;
pub(crate) const PRIMITIVE_ID: u32 = 23;
pub(crate) const RASTERIZER: u32 = 24;
pub(crate) const COVERAGE_OUTPUT: u32 = 25;
pub(crate) const COMPUTE_INPUT: u32 = 26;
pub(crate) const STORAGE: u32 = 27;
pub(crate) const SHARED: u32 = 28;
pub(crate) const COVERAGE_INPUT: u32 = 29;
pub(crate) const THIS: u32 = 30;
pub(crate) const INTERFACE_TABLE: u32 = 31;
pub const CLASS_INSTANCES: usize = 253;
/// Storage keys run through the SRVs, the UAVs and then the constant buffers.
pub const DX_SRVS: u32 = 128;
pub(crate) const CONSTANT_STORAGE_BASE: u32 = DX_SRVS + 64;
/// DX comparison flag on TexLd/TexLdl; operand 3 holds the reference.
/// Legacy validation rejects this reserved token bit.
pub(crate) const COMPARISON: u32 = 1 << 29;
/// Logical DX sampler slot, separate from the resource operand.
pub(crate) const DX_SAMPLER_SHIFT: u32 = 24;
pub(crate) const GATHER_COMPONENT_SHIFT: u32 = 28;
// Kinds 7 and 8 are reserved for the DX operand-lane proof's 1D shapes.
pub(crate) const TEXTURE_2D_MS: u8 = 9;
pub(crate) const TEXTURE_2D_MS_ARRAY: u8 = 10;
pub(crate) const TEXTURE_CUBE_ARRAY: u8 = 11;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Vertex,
    Fragment,
    Geometry,
    Compute,
    Hull,
    Domain,
}

impl Stage {
    pub fn from_abi(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Vertex),
            1 => Some(Self::Fragment),
            2 => Some(Self::Geometry),
            3 => Some(Self::Hull),
            4 => Some(Self::Domain),
            5 => Some(Self::Compute),
            _ => None,
        }
    }
    pub fn version(self) -> u32 {
        match self {
            Self::Vertex => 0xfffe0300,
            Self::Fragment => 0xffff0300,
            Self::Geometry => 0x00020040,
            Self::Compute => 0x00050050,
            Self::Hull => 0x00030050,
            Self::Domain => 0x00040050,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum Opcode {
    Nop = 0,
    Mov = 1,
    Add = 2,
    Sub = 3,
    Mad = 4,
    Mul = 5,
    Rcp = 6,
    Rsq = 7,
    Dp3 = 8,
    Dp4 = 9,
    Min = 10,
    Max = 11,
    Slt = 12,
    Sge = 13,
    Exp = 14,
    Log = 15,
    Lit = 16,
    Dst = 17,
    Lrp = 18,
    Frc = 19,
    M4x4 = 20,
    M4x3 = 21,
    M3x4 = 22,
    M3x3 = 23,
    M3x2 = 24,
    Call = 25,
    CallNz = 26,
    Loop = 27,
    Ret = 28,
    EndLoop = 29,
    Label = 30,
    Dcl = 31,
    Pow = 32,
    Crs = 33,
    Sgn = 34,
    Abs = 35,
    Nrm = 36,
    SinCos = 37,
    Rep = 38,
    EndRep = 39,
    If = 40,
    IfC = 41,
    Else = 42,
    EndIf = 43,
    Break = 44,
    BreakC = 45,
    MovA = 46,
    DefB = 47,
    DefI = 48,
    TexKill = 65,
    TexLd = 66,
    ExpP = 78,
    LogP = 79,
    Def = 81,
    Cmp = 88,
    Dp2Add = 90,
    Dsx = 91,
    Dsy = 92,
    TexLdd = 93,
    SetP = 94,
    TexLdl = 95,
    BreakP = 96,
    Div = 256,
    Exp4,
    Log4,
    Rsq4,
    Sqrt,
    Round,
    Floor,
    Ceil,
    Trunc,
    MovC,
    Eq,
    Ge,
    Lt,
    Ne,
    IAdd,
    IMad,
    IMax,
    IMin,
    INeg,
    IEq,
    IGe,
    ILt,
    INe,
    And,
    Or,
    Xor,
    Not,
    Shl,
    IShr,
    UShr,
    IToF,
    UToF,
    FToI,
    FToU,
    UMax,
    UMin,
    UMad,
    ULt,
    UGe,
    IfZero,
    IfNonzero,
    DiscardZero,
    DiscardNonzero,
    TexLoad,
    TexInfo,
    BufferLoad,
    While,
    EndWhile,
    BreakZero,
    BreakNonzero,
    Exit,
    /// DX switch on an integer; Case keeps its label in operand 0's token.
    Switch,
    Case,
    Default,
    EndSwitch,
    Continue,
    ContinueZero,
    ContinueNonzero,
    Sin4,
    Cos4,
    IMul,
    IMulHi,
    UMulHi,
    UDiv,
    URem,
    Emit,
    Cut,
    TexLoadMs,
    SampleInfo,
    RasterInfo,
    SamplePos,
    RasterPos,
    TexLod,
    Gather4,
    Rcp4,
    F32ToF16,
    F16ToF32,
    UAddCarry,
    ISub,
    USubBorrow,
    CountBits,
    FirstBitHi,
    FirstBitLo,
    FirstBitShi,
    Ubfe,
    Ibfe,
    Bfi,
    Bfrev,
    SwapInverse,
    DsxCoarse,
    DsxFine,
    DsyCoarse,
    DsyFine,
    RawLoad,
    TypedLoad,
    ImageLoad,
    StructuredLoad,
    RawStore,
    TypedStore,
    ImageStore,
    StructuredStore,
    Barrier,
    AtomicAdd,
    AtomicAnd,
    AtomicOr,
    AtomicXor,
    AtomicExchange,
    AtomicCompareExchange,
    AtomicIMin,
    AtomicIMax,
    AtomicUMin,
    AtomicUMax,
    BufferInfo,
    CounterAllocate,
    CounterConsume,
    Gather4Compare,
    Gather4Offset,
    Gather4OffsetCompare,
    ConstantLoad,
    EvalCentroid,
    EvalSampleIndex,
    EvalSnapped,
    ConstantLoadIndexed,
    GeometryInputLoad,
    ControlPointLoad,
    // Wave and quad operations over the SIMD group, which the guest driver
    // lowers from DXIL into the private opcode `dx::wave::OPCODE`.
    WaveIsFirst,
    WaveLaneIndex,
    WaveAnyTrue,
    WaveAllTrue,
    WaveAllEqual,
    WaveAllEqualFloat,
    WaveBallot,
    WaveReadFirst,
    WaveReadLane,
    WaveSumFloat,
    WaveSum,
    WaveProductFloat,
    WaveProduct,
    WaveMinFloat,
    WaveIMin,
    WaveUMin,
    WaveMaxFloat,
    WaveIMax,
    WaveUMax,
    WaveAnd,
    WaveOr,
    WaveXor,
    WavePrefixSumFloat,
    WavePrefixSum,
    WavePrefixProductFloat,
    WavePrefixProduct,
    WavePrefixCount,
    QuadReadLane,
    QuadSwapX,
    QuadSwapY,
    QuadSwapDiagonal,
    WaveIsHelper,
    // A 64-bit atomic on a UAV or groupshared memory, the private opcode
    // `dx12::atomic::OPCODE`, whose operation is the token's bits 20 to 23.
    WideAtomic,
    WideAtomicCompareExchange,
}

impl Opcode {
    pub fn wave(self) -> bool {
        (Self::WaveIsFirst as u32..=Self::WaveIsHelper as u32).contains(&(self as u32))
    }
    pub(crate) fn signed_sources(self) -> bool {
        use Opcode::*;
        matches!(
            self,
            IAdd | IMad | IMul | IMulHi | IMax | IMin | INeg | IEq | IGe | ILt | INe | IToF
        )
    }
    pub(crate) fn atomic(self) -> bool {
        use Opcode::*;
        matches!(
            self,
            AtomicAdd
                | AtomicAnd
                | AtomicOr
                | AtomicXor
                | AtomicExchange
                | AtomicCompareExchange
                | AtomicIMin
                | AtomicIMax
                | AtomicUMin
                | AtomicUMax
                | WideAtomic
                | WideAtomicCompareExchange
        )
    }
    pub(crate) fn decode(value: u16) -> Option<Self> {
        use Opcode::*;
        Some(match value {
            0 => Nop,
            1 => Mov,
            2 => Add,
            3 => Sub,
            4 => Mad,
            5 => Mul,
            6 => Rcp,
            7 => Rsq,
            8 => Dp3,
            9 => Dp4,
            10 => Min,
            11 => Max,
            12 => Slt,
            13 => Sge,
            14 => Exp,
            15 => Log,
            16 => Lit,
            17 => Dst,
            18 => Lrp,
            19 => Frc,
            20 => M4x4,
            21 => M4x3,
            22 => M3x4,
            23 => M3x3,
            24 => M3x2,
            25 => Call,
            26 => CallNz,
            27 => Loop,
            28 => Ret,
            29 => EndLoop,
            30 => Label,
            31 => Dcl,
            32 => Pow,
            33 => Crs,
            34 => Sgn,
            35 => Abs,
            36 => Nrm,
            37 => SinCos,
            38 => Rep,
            39 => EndRep,
            40 => If,
            41 => IfC,
            42 => Else,
            43 => EndIf,
            44 => Break,
            45 => BreakC,
            46 => MovA,
            47 => DefB,
            48 => DefI,
            65 => TexKill,
            66 => TexLd,
            78 => ExpP,
            79 => LogP,
            81 => Def,
            88 => Cmp,
            90 => Dp2Add,
            91 => Dsx,
            92 => Dsy,
            93 => TexLdd,
            94 => SetP,
            95 => TexLdl,
            96 => BreakP,
            _ => return None,
        })
    }
    pub fn operands(self) -> usize {
        use Opcode::*;
        match self {
            Nop | Ret | EndLoop | EndRep | Else | EndIf | Break | While | EndWhile | Exit
            | Case | Default | EndSwitch | Continue | Emit | Cut | Barrier => 0,
            TexKill | Rep | If | BreakP | Call | Label | IfZero | IfNonzero | DiscardZero
            | DiscardNonzero | BreakZero | BreakNonzero | Switch | ContinueZero
            | ContinueNonzero | RasterInfo | WaveIsFirst | WaveLaneIndex | WaveIsHelper => 1,
            Mov
            | Rcp
            | Rsq
            | ExpP
            | LogP
            | Exp
            | Log
            | Lit
            | Frc
            | Abs
            | Nrm
            | Sgn
            | SinCos
            | Dcl
            | IfC
            | MovA
            | Dsx
            | Dsy
            | Loop
            | BreakC
            | DefB
            | CallNz
            | Exp4
            | Log4
            | Rsq4
            | Sqrt
            | Round
            | Floor
            | Ceil
            | Trunc
            | INeg
            | Not
            | IToF
            | UToF
            | FToI
            | FToU
            | Sin4
            | Cos4
            | SampleInfo
            | RasterPos
            | Rcp4
            | F32ToF16
            | F16ToF32
            | CountBits
            | FirstBitHi
            | FirstBitLo
            | FirstBitShi
            | Bfrev
            | DsxCoarse
            | DsxFine
            | DsyCoarse
            | DsyFine
            | BufferInfo
            | CounterAllocate
            | CounterConsume
            | EvalCentroid
            | WaveAnyTrue
            | WaveAllTrue
            | WaveAllEqual
            | WaveAllEqualFloat
            | WaveBallot
            | WaveReadFirst
            | WaveSumFloat
            | WaveSum
            | WaveProductFloat
            | WaveProduct
            | WaveMinFloat
            | WaveIMin
            | WaveUMin
            | WaveMaxFloat
            | WaveIMax
            | WaveUMax
            | WaveAnd
            | WaveOr
            | WaveXor
            | WavePrefixSumFloat
            | WavePrefixSum
            | WavePrefixProductFloat
            | WavePrefixProduct
            | WavePrefixCount
            | QuadSwapX
            | QuadSwapY
            | QuadSwapDiagonal => 2,
            Add | Sub | Mul | Dp3 | Dp4 | Min | Max | Slt | Sge | Dst | Pow | Crs | TexLd
            | SetP | TexLdl | M4x4 | M4x3 | M3x4 | M3x3 | M3x2 | Div | Eq | Ge | Lt | Ne | IAdd
            | IMax | IMin | IEq | IGe | ILt | INe | And | Or | Xor | Shl | IShr | UShr | UMax
            | UMin | ULt | UGe | TexLoad | TexInfo | BufferLoad | IMul | IMulHi | UMulHi | UDiv
            | URem | SamplePos | TexLod | Gather4 | UAddCarry | ISub | USubBorrow | RawLoad
            | RawStore | TypedLoad | TypedStore | ImageLoad | ImageStore | EvalSampleIndex
            | EvalSnapped | WaveReadLane | QuadReadLane => 3,
            Mad | Lrp | Cmp | Dp2Add | MovC | IMad | UMad | TexLoadMs | Ubfe | Ibfe
            | SwapInverse | StructuredLoad | StructuredStore | AtomicAdd | AtomicAnd | AtomicOr
            | AtomicXor | AtomicExchange | AtomicIMin | AtomicIMax | AtomicUMin | AtomicUMax
            | Gather4Compare | Gather4Offset | ConstantLoad | ConstantLoadIndexed
            | GeometryInputLoad | WideAtomic => 4,
            DefI
            | Def
            | TexLdd
            | Bfi
            | AtomicCompareExchange
            | WideAtomicCompareExchange
            | Gather4OffsetCompare
            | ControlPointLoad => 5,
        }
    }
    pub fn executable(self) -> bool {
        !matches!(
            self,
            Self::Dcl | Self::DefI | Self::DefB | Self::Def | Self::Label
        )
    }
    pub fn matrix(self) -> Option<(usize, usize)> {
        use Opcode::*;
        Some(match self {
            M4x4 => (4, 4),
            M4x3 => (4, 3),
            M3x4 => (3, 4),
            M3x3 => (3, 3),
            M3x2 => (3, 2),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Operand {
    pub token: u32,
    pub relative: Option<u32>,
    pub(crate) index: Option<usize>,
}

impl Operand {
    pub fn kind(self) -> u32 {
        regtype(self.token)
    }
    pub fn index(self) -> usize {
        self.index
            .unwrap_or(((self.token & 2047) | ((self.token & 0xc000) >> 3)) as usize)
    }
    /// Preserve compact register tokens for relative operands; DX constants and
    /// routine labels retain their full index independently of that encoding.
    pub(crate) fn with_index(mut self, index: usize) -> Self {
        self.token = (self.token & !0xc7ff) | (index as u32 & 2047) | ((index as u32 & 6144) << 3);
        self.index = Some(index);
        self
    }
    pub fn mask(self) -> u8 {
        ((self.token >> 16) & 15) as u8
    }
    pub fn swizzle(self) -> u32 {
        (self.token >> 16) & 255
    }
    pub(crate) fn read_mask(self, lanes: u8) -> u8 {
        (0..4)
            .filter(|lane| lanes & (1 << lane) != 0)
            .fold(0, |mask, lane| {
                mask | (1 << ((self.swizzle() >> (lane * 2)) & 3))
            })
    }
}

impl From<u32> for Operand {
    fn from(token: u32) -> Self {
        Self {
            token,
            relative: None,
            index: None,
        }
    }
}

pub fn regtype(token: u32) -> u32 {
    ((token >> 28) & 7) | ((token >> 8) & 24)
}

/// SM5 instructions retain their view type independently of the selected slot.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ResourceShape {
    pub dimension: u8,
    pub returns: u8,
}

impl ResourceShape {
    pub(crate) fn kind(self) -> u8 {
        match self.dimension {
            4 => TEXTURE_2D_MS,
            5 => 4,
            6 => 3,
            7 | 8 => 5,
            9 => TEXTURE_2D_MS_ARRAY,
            10 => TEXTURE_CUBE_ARRAY,
            _ => 2,
        }
    }

    pub(crate) fn one_dimensional(self) -> bool {
        matches!(self.dimension, 2 | 7)
    }

    pub(crate) fn index(self) -> u8 {
        (self.dimension - 1) * 3 + self.returns
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Instruction {
    pub offset: usize,
    pub token: u32,
    pub op: Opcode,
    pub operands: [Operand; 5],
    pub predicate: Option<Operand>,
    /// SM5 register added to the sampler slot encoded in the instruction.
    pub sampler_relative: Option<Operand>,
    pub resource_shape: Option<ResourceShape>,
    /// Expected raw (zero) or structured stride for an SM5 SRV load.
    pub memory_stride: Option<u32>,
    pub texel_offset: [i8; 3],
    pub count: usize,
    /// Where a tiled resource feedback instruction reports its access.
    pub status: Option<Operand>,
    pub lod_clamp: Option<Operand>,
}

impl Instruction {
    pub(crate) fn resource_operand(self) -> Option<usize> {
        use Opcode::*;
        let index = if self.op.atomic() {
            1
        } else {
            match self.op {
                TexLd | TexLdl | TexLdd | TexLod | TexInfo | TexLoad | TexLoadMs | BufferLoad
                | Gather4 | Gather4Compare | Gather4Offset | Gather4OffsetCompare | ImageLoad => 2,
                SampleInfo | SamplePos | BufferInfo => 1,
                ImageStore => 0,
                _ => return None,
            }
        };
        (self.operands[index].kind() == 10).then_some(index)
    }

    pub(crate) fn resource_kind(self, samplers: &[u8]) -> u8 {
        self.resource_shape.map_or_else(
            || samplers.get(self.operands[2].index()).copied().unwrap_or(2),
            |shape| {
                if shape.one_dimensional() {
                    if shape.dimension == 2 { 7 } else { 8 }
                } else {
                    shape.kind()
                }
            },
        )
    }
    pub(crate) fn uniform_comparison(self) -> bool {
        matches!(self.op, Opcode::IfC | Opcode::BreakC)
            && self.operands[..2]
                .iter()
                .all(|a| a.kind() == 2 && a.relative.is_none())
    }

    pub(crate) fn literal_comparison(
        self,
        mut literal: impl FnMut(usize) -> Option<[u32; 4]>,
    ) -> Option<bool> {
        if !self.uniform_comparison() {
            return None;
        }
        let mut values = [0.; 2];
        for (value, source) in values.iter_mut().zip(self.operands) {
            *value = f32::from_bits(literal(source.index())?[(source.swizzle() & 3) as usize]);
            *value = match (source.token >> 24) & 15 {
                0 => *value,
                1 => -*value,
                11 => value.abs(),
                12 => -value.abs(),
                _ => return None,
            };
        }
        let [left, right] = values;
        Some(match (self.token >> 16) & 255 {
            1 => left > right,
            2 => left == right,
            3 => left >= right,
            4 => left < right,
            5 => left != right,
            6 => left <= right,
            _ => return None,
        })
    }

    /// SM3 slot weights bound the shared normalized SM1/2/3 domain.
    pub fn cost(self, samplers: &[u8]) -> usize {
        if !self.op.executable() {
            return 0;
        }
        (match self.op {
            Opcode::Call => 2,
            Opcode::CallNz
            | Opcode::Lit
            | Opcode::Nrm
            | Opcode::Pow
            | Opcode::Sgn
            | Opcode::If
            | Opcode::IfC
            | Opcode::Loop
            | Opcode::Rep
            | Opcode::BreakC
            | Opcode::BreakP
            | Opcode::TexLdd => 3,
            Opcode::Crs
            | Opcode::Lrp
            | Opcode::Dp2Add
            | Opcode::Dsx
            | Opcode::Dsy
            | Opcode::EndLoop
            | Opcode::EndRep
            | Opcode::TexKill => 2,
            Opcode::SinCos | Opcode::Sin4 | Opcode::Cos4 => 8,
            Opcode::Gather4
            | Opcode::Gather4Compare
            | Opcode::Gather4Offset
            | Opcode::Gather4OffsetCompare => 4,
            Opcode::TexLd | Opcode::TexLdl => {
                let cube = self.resource_kind(samplers) == 3;
                if self.op == Opcode::TexLdl {
                    if cube { 5 } else { 2 }
                } else {
                    match (self.token >> 16) & 255 {
                        2 => 6, // Bias carries its own footprint calculation.
                        1 if !cube => 3,
                        _ if cube => 4,
                        _ => 1,
                    }
                }
            }
            _ => self.op.matrix().map_or(1, |(_, rows)| rows),
        }) + usize::from(self.predicated())
    }
    pub fn writes(self) -> bool {
        use Opcode::*;
        !matches!(
            self.op,
            Nop | Dcl
                | Def
                | DefI
                | DefB
                | Call
                | CallNz
                | Ret
                | Label
                | Loop
                | EndLoop
                | Rep
                | EndRep
                | If
                | IfC
                | Else
                | EndIf
                | Break
                | BreakC
                | BreakP
                | TexKill
                | IfZero
                | IfNonzero
                | DiscardZero
                | DiscardNonzero
                | While
                | EndWhile
                | BreakZero
                | BreakNonzero
                | Exit
                | Switch
                | Case
                | Default
                | EndSwitch
                | Continue
                | ContinueZero
                | ContinueNonzero
                | Emit
                | Cut
                | RawStore
                | TypedStore
                | ImageStore
                | StructuredStore
                | Barrier
        )
    }
    /// Matrix opcodes expand to ordered dot products on consecutive registers.
    /// Call only after shared validation has checked the complete source span.
    pub fn expand_matrix(self) -> impl Iterator<Item = Self> {
        let shape = self.op.matrix();
        (0..shape.map_or(1, |(_, rows)| rows)).map(move |row| {
            let Some((width, _)) = shape else { return self };
            let mut dot = self;
            dot.op = if width == 3 { Opcode::Dp3 } else { Opcode::Dp4 };
            dot.token = (self.token & 0x1f000000) | dot.op as u32;
            dot.operands[0].token = (self.operands[0].token & !0xf0000) | (1 << (16 + row));
            dot.operands[2] = dot.operands[2].with_index(dot.operands[2].index() + row);
            dot
        })
    }
    pub fn predicated(self) -> bool {
        self.predicate.is_some()
    }
    pub fn predicate_mask(self) -> u8 {
        if self.op == Opcode::Nop {
            15
        } else if self.op == Opcode::TexKill {
            7
        } else if self.writes() && self.operands[0].kind() == 9 {
            1
        } else {
            self.operands[0].mask()
        }
    }
    pub fn is_source(self, index: usize) -> bool {
        use Opcode::*;
        if matches!(
            self.op,
            Loop | Rep | Dcl | DefI | DefB | Def | Else | EndIf | Call | Label
        ) {
            return false;
        }
        matches!(
            self.op,
            If | IfC
                | BreakC
                | BreakP
                | TexKill
                | IfZero
                | IfNonzero
                | DiscardZero
                | DiscardNonzero
                | BreakZero
                | BreakNonzero
                | Switch
                | ContinueZero
                | ContinueNonzero
        ) || index > 0
    }
    /// Macro scratch/coefficient operands validate but native operations do not read them.
    pub(crate) fn value_source(self, index: usize) -> bool {
        self.is_source(index)
            && !matches!(self.operands[index].kind(), STORAGE | SHARED)
            && !(index >= 2 && matches!(self.op, Opcode::Sgn | Opcode::SinCos))
            && !(self.op == Opcode::ControlPointLoad && index == 4)
    }
    pub(crate) fn read_mask(self, index: usize, samplers: &[u8]) -> u8 {
        if self.op == Opcode::TexKill {
            7 // TEXKILL uses a destination token but consumes physical XYZ.
        } else {
            self.operands[index].read_mask(self.source_lanes(index, samplers))
        }
    }
    /// Components consumed after source swizzling.
    pub(crate) fn source_lanes(self, index: usize, samplers: &[u8]) -> u8 {
        use Opcode::*;
        if self.op.atomic() {
            let wide = matches!(self.op, WideAtomic | WideAtomicCompareExchange);
            return match index {
                1 => 0,
                2 => ((self.token >> 16) & 15) as u8,
                _ if wide => 3,
                _ => 1,
            };
        }
        let mask = if self.operands[0].kind() == 9 {
            1
        } else {
            self.operands[0].mask()
        };
        match self.op {
            EvalSampleIndex if index == 2 => 1,
            EvalSnapped if index == 2 => 3,
            BufferInfo | CounterAllocate | CounterConsume => 0,
            ImageLoad | ImageStore => match index {
                1 => ((self.token >> 16) & 15) as u8,
                2 if self.op == ImageStore => 15,
                _ => 0,
            },
            RawLoad | TypedLoad => {
                if index == 1 {
                    1
                } else {
                    0
                }
            }
            ConstantLoad => {
                if index == 2 {
                    0
                } else {
                    1
                }
            }
            ControlPointLoad if index == 4 => 0,
            GeometryInputLoad | ControlPointLoad => {
                if index == 3 {
                    15
                } else {
                    1
                }
            }
            ConstantLoadIndexed => {
                if index == 3 {
                    3
                } else {
                    1
                }
            }
            StructuredLoad => {
                if index == 3 {
                    0
                } else {
                    1
                }
            }
            RawStore | TypedStore => {
                if index == 1 {
                    1
                } else {
                    mask
                }
            }
            StructuredStore => {
                if index < 3 {
                    1
                } else {
                    mask
                }
            }
            IfZero | IfNonzero | DiscardZero | DiscardNonzero | BreakZero | BreakNonzero
            | Switch | ContinueZero | ContinueNonzero => 1,
            Dp3 => 7,
            Nrm => 7 | (mask & 8),
            Crs => match mask {
                1 => 6,
                2 => 5,
                4 => 3,
                _ => 7,
            },
            Dp4 => 15,
            M4x4 | M4x3 => 15,
            M3x4 | M3x3 | M3x2 => 7,
            Rcp | Rsq | Exp | ExpP | Log | LogP | Pow | SinCos | IfC | BreakC => 1,
            Dp2Add => {
                if index == 3 {
                    1
                } else {
                    3
                }
            }
            Lit => {
                if mask & 4 != 0 {
                    11
                } else {
                    (mask & 2) >> 1
                }
            }
            Dst => {
                if index == 1 {
                    mask & 6
                } else {
                    mask & 10
                }
            }
            BufferLoad | TexInfo => 1,
            Gather4 | Gather4Compare | Gather4Offset | Gather4OffsetCompare => match index {
                1 => match self.resource_kind(samplers) {
                    2 => 3,
                    TEXTURE_CUBE_ARRAY => 15,
                    _ => 7,
                },
                3 if matches!(self.op, Gather4Offset | Gather4OffsetCompare) => 3,
                2 => 0,
                _ => 1,
            },
            TexLoadMs => match index {
                1 if self.resource_kind(samplers) == TEXTURE_2D_MS => 3,
                1 => 7,
                _ => 1,
            },
            // DX kinds 7 and 8 (1D, 1D array) only reach lane checks in dx.rs.
            TexLoad => match self.resource_kind(samplers) {
                2 | 8 if index == 1 => 11,
                7 if index == 1 => 9,
                _ => 15,
            },
            TexLd | TexLdl | TexLdd | TexLod => {
                if matches!(self.op, TexLd | TexLdl) && index == 3 {
                    return 1;
                }
                let kind = self.resource_kind(samplers);
                if self.op == TexLdd && index >= 3 {
                    match kind {
                        5 => return 3,
                        7 | 8 => return 1,
                        _ => {}
                    }
                }
                let coordinates = match kind {
                    TEXTURE_CUBE_ARRAY if index == 1 && self.op != TexLod => 15,
                    7 => 1,
                    2 | 8 => 3,
                    _ => 7,
                };
                coordinates
                    | if index == 1
                        && ((self.op == TexLdl && self.count == 3)
                            || (self.token >> 16) & 255 == 1
                            || ((self.token >> 16) & 255 == 2 && self.count == 3))
                    {
                        8
                    } else {
                        0
                    }
            }
            _ => mask,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    Framing,
    Version,
    Opcode,
    Operands,
    Domain,
    Flow,
    Budget,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error {
    pub offset: usize,
    pub kind: ErrorKind,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} error at byte {}", self.kind, self.offset)
    }
}

pub struct Decoder<'a> {
    bytes: std::borrow::Cow<'a, [u8]>,
    offset: usize,
    ended: bool,
    stage: Stage,
    pub major: u8,
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

impl<'a> Decoder<'a> {
    pub fn new(bytes: &'a [u8], stage: Stage) -> Result<Self, Error> {
        if !matches!(stage, Stage::Vertex | Stage::Fragment) {
            return Err(Error {
                offset: 0,
                kind: ErrorKind::Version,
            });
        }
        if !(8..=INPUT_BYTES).contains(&bytes.len()) || !bytes.len().is_multiple_of(4) {
            return Err(Error {
                offset: 0,
                kind: ErrorKind::Framing,
            });
        }
        let bytes = if matches!(word(bytes) & 0xffff, 0x0101..=0x0104) {
            std::borrow::Cow::Owned(crate::legacy::sm1(bytes, stage)?)
        } else {
            std::borrow::Cow::Borrowed(bytes)
        };
        let version = word(&bytes);
        let major = ((version >> 8) & 255) as u8;
        if version & 0xffff0000 != stage.version() & 0xffff0000
            || !matches!(version & 0xffff, 0x0200 | 0x0201 | 0x0300)
        {
            return Err(Error {
                offset: 0,
                kind: ErrorKind::Version,
            });
        }
        Ok(Self {
            bytes,
            offset: 4,
            ended: false,
            stage,
            major,
        })
    }
    pub fn read(&mut self) -> Result<Option<Instruction>, Error> {
        if self.ended {
            return Ok(None);
        }
        // Compiler metadata/comments have no executable or register semantics.
        loop {
            let bytes = &self.bytes[self.offset..];
            if bytes.len() < 4 || word(bytes) & 0xffff != 0xfffe {
                break;
            }
            let token = word(bytes);
            let size = (((token >> 16) & 0x7fff) as usize + 1) * 4;
            if token & 0x80000000 != 0 || size > bytes.len() {
                return Err(Error {
                    offset: self.offset,
                    kind: ErrorKind::Framing,
                });
            }
            self.offset += size;
        }
        let offset = self.offset;
        let fail = |kind| Error { offset, kind };
        let bytes = &self.bytes[offset..];
        if bytes.len() < 4 {
            return Err(fail(ErrorKind::Framing));
        }
        let token = word(bytes);
        if token == 0xffff {
            if bytes.len() != 4 {
                return Err(fail(ErrorKind::Framing));
            }
            self.ended = true;
            return Ok(None);
        }
        let op = Opcode::decode(token as u16).ok_or(fail(ErrorKind::Opcode))?;
        let predicated = token & 0x10000000 != 0;
        let count = if self.major == 2 && matches!(op, Opcode::Sgn | Opcode::SinCos) {
            4
        } else {
            op.operands()
        };
        let length = ((token >> 24) & 15) as usize;
        if bytes.len() < (length + 1) * 4 {
            return Err(fail(ErrorKind::Framing));
        }
        let mut result = Instruction {
            offset,
            token,
            op,
            operands: [Operand::default(); 5],
            predicate: None,
            sampler_relative: None,
            resource_shape: None,
            memory_stride: None,
            status: None,
            lod_clamp: None,
            texel_offset: [0; 3],
            count,
        };
        let mut at = 1;
        for index in 0..count + usize::from(predicated) {
            if at > length {
                return Err(fail(ErrorKind::Operands));
            }
            let token = word(&bytes[at * 4..]);
            at += 1;
            if predicated && (index == 1 || count == 0) {
                result.predicate = Some(Operand::from(token));
                continue;
            }
            let index = index - usize::from(predicated && index > 1);
            let relative = if token & 0x2000 != 0
                && (result.is_source(index) || (index == 0 && result.writes()))
            {
                if at > length {
                    return Err(fail(ErrorKind::Operands));
                }
                let r = word(&bytes[at * 4..]);
                at += 1;
                if r == 0 {
                    return Err(fail(ErrorKind::Operands));
                }
                Some(r)
            } else {
                None
            };
            result.operands[index] = Operand {
                index: None,
                token,
                relative,
            };
        }
        // Windows retains SGN scratch operands in SM3; Wine also accepts the
        // compact form. Relative operands are already consumed above.
        if self.major == 3 && op == Opcode::Sgn && at + 2 == length + 1 {
            for operand in &mut result.operands[2..4] {
                operand.token = word(&bytes[at * 4..]);
                at += 1;
            }
            result.count = 4;
        }
        if at != length + 1 {
            return Err(fail(ErrorKind::Operands));
        }
        // Windows 8 minimum-precision operands may execute at full precision.
        // Apply this only to floating register operands, never declaration
        // semantics, immediates, samplers or integer/predicate registers.
        for index in 0..result.count {
            let operand = result.operands[index];
            if (result.is_source(index)
                || (index == 0 && result.writes())
                || (op == Opcode::Dcl && index == 1))
                && (matches!(operand.kind(), 0..=2 | 4..=6 | 8..=9 | 17)
                    || (self.stage == Stage::Fragment && operand.kind() == 3))
            {
                match operand.token & 0xc000 {
                    0x4000 | 0x8000 => result.operands[index].token &= !0xc000,
                    0xc000 => return Err(fail(ErrorKind::Domain)),
                    _ => {}
                }
            }
        }
        if self.major == 2 {
            crate::legacy::normalize(&mut result, self.stage)?;
        }
        // Partial precision permits full-precision floating-point execution.
        if self.stage == Stage::Fragment
            && ((result.writes() && op != Opcode::SetP)
                || (op == Opcode::Dcl && result.operands[1].kind() == 1))
        {
            let at = usize::from(op == Opcode::Dcl);
            result.operands[at].token &= !0x00200000;
        }
        self.offset += (length + 1) * 4;
        Ok(Some(result))
    }
}
