/// Operand kinds, as a token's bits 12 to 19 hold them.
pub mod kind {
    pub const TEMP: u32 = 0;
    pub const INPUT: u32 = 1;
    pub const OUTPUT: u32 = 2;
    pub const INDEXABLE: u32 = 3;
    pub const IMMEDIATE: u32 = 4;
    pub const SAMPLER: u32 = 6;
    pub const RESOURCE: u32 = 7;
    pub const CONSTANT_BUFFER: u32 = 8;
    pub const IMMEDIATE_BUFFER: u32 = 9;
    pub const PRIMITIVE_ID: u32 = 11;
    pub const OUTPUT_DEPTH: u32 = 12;
    pub const NULL: u32 = 13;
    pub const RASTERIZER: u32 = 14;
    pub const OUTPUT_COVERAGE: u32 = 15;
    pub const STREAM: u32 = 16;
    pub const INPUT_CONTROL_POINT: u32 = 25;
    pub const OUTPUT_CONTROL_POINT: u32 = 26;
    pub const PATCH_CONSTANT: u32 = 27;
    pub const DOMAIN_POINT: u32 = 28;
    pub const UAV: u32 = 30;
    pub const SHARED: u32 = 31;
    pub const THREAD_ID: u32 = 32;
    pub const GROUP_ID: u32 = 33;
    pub const THREAD_ID_IN_GROUP: u32 = 34;
    pub const COVERAGE: u32 = 35;
    pub const THREAD_INDEX_IN_GROUP: u32 = 36;
    pub const GS_INSTANCE_ID: u32 = 37;
    pub const OUTPUT_DEPTH_GE: u32 = 38;
    pub const OUTPUT_DEPTH_LE: u32 = 39;
    pub const OUTPUT_CONTROL_POINT_ID: u32 = 22;
}

const XYZW: u32 = 0xe4;

#[derive(Clone, Debug, PartialEq)]
pub enum Index {
    Immediate(u32),
    Relative(u32, Box<Operand>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Components {
    None,
    One,
    Mask(u32),
    Swizzle(u32),
    Select(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Operand {
    pub kind: u32,
    pub components: Components,
    pub indices: Vec<Index>,
    /// 1 negates, 2 takes the absolute value, 3 both.
    pub modifier: u32,
    pub literal: Vec<u32>,
}

impl Operand {
    pub fn new(kind: u32, components: Components, indices: Vec<Index>) -> Self {
        Self {
            kind,
            components,
            indices,
            modifier: 0,
            literal: Vec::new(),
        }
    }

    pub fn null() -> Self {
        Self::new(kind::NULL, Components::None, Vec::new())
    }

    pub fn literal(bits: u32) -> Self {
        Self {
            kind: kind::IMMEDIATE,
            components: Components::One,
            indices: Vec::new(),
            modifier: 0,
            literal: vec![bits],
        }
    }

    pub fn register(kind: u32, register: u32, components: Components) -> Self {
        Self::new(kind, components, vec![Index::Immediate(register)])
    }

    pub fn temp_lane(register: u32, lane: u32) -> Self {
        Self::register(kind::TEMP, register, Components::Select(lane))
    }

    pub fn temp_write(register: u32, mask: u32) -> Self {
        Self::register(kind::TEMP, register, Components::Mask(mask))
    }

    pub fn temp_vector(register: u32) -> Self {
        Self::register(kind::TEMP, register, Components::Swizzle(XYZW))
    }

    pub fn with_modifier(mut self, modifier: u32) -> Self {
        self.modifier = modifier;
        self
    }

    fn encode(&self, out: &mut Vec<u32>) {
        let components = match self.components {
            Components::None => 0,
            Components::One => 1,
            Components::Mask(mask) => 2 | (mask & 15) << 4,
            Components::Swizzle(swizzle) => 2 | 1 << 2 | (swizzle & 255) << 4,
            Components::Select(lane) => 2 | 2 << 2 | (lane & 3) << 4,
        };
        let mut token = components | self.kind << 12 | (self.indices.len() as u32) << 20;
        for (dimension, index) in self.indices.iter().enumerate() {
            let representation = match index {
                Index::Immediate(_) => 0,
                Index::Relative(..) => 3,
            };
            token |= representation << (22 + dimension as u32 * 3);
        }
        if self.modifier != 0 {
            out.push(token | 1 << 31);
            out.push(1 | self.modifier << 6);
        } else {
            out.push(token);
        }
        for index in &self.indices {
            match index {
                Index::Immediate(value) => out.push(*value),
                Index::Relative(value, relative) => {
                    out.push(*value);
                    relative.encode(out);
                }
            }
        }
        out.extend(&self.literal);
    }
}

#[derive(Default)]
pub struct Writer {
    pub words: Vec<u32>,
}

impl Writer {
    pub fn with_extensions(
        &mut self,
        opcode: u32,
        control: u32,
        extensions: &[u32],
        operands: &[&Operand],
    ) {
        let start = self.words.len();
        self.words.push(0);
        self.words.extend(extensions);
        for operand in operands {
            operand.encode(&mut self.words);
        }
        let length = (self.words.len() - start) as u32;
        self.words[start] =
            opcode | control << 11 | length << 24 | u32::from(!extensions.is_empty()) << 31;
    }

    pub fn emit(&mut self, opcode: u32, operands: &[&Operand]) {
        self.with_extensions(opcode, 0, &[], operands);
    }

    pub fn control(&mut self, opcode: u32, control: u32, operands: &[&Operand]) {
        self.with_extensions(opcode, control, &[], operands);
    }

    pub fn declare(&mut self, opcode: u32, control: u32, operand: Option<&Operand>, words: &[u32]) {
        let start = self.words.len();
        self.words.push(0);
        if let Some(operand) = operand {
            operand.encode(&mut self.words);
        }
        self.words.extend(words);
        let length = (self.words.len() - start) as u32;
        self.words[start] = opcode | control << 11 | length << 24;
    }
}

pub mod op {
    pub const ADD: u32 = 0;
    pub const AND: u32 = 1;
    pub const BREAK: u32 = 2;
    pub const CONTINUE: u32 = 7;
    pub const DISCARD: u32 = 13;
    pub const DIV: u32 = 14;
    pub const DP2: u32 = 15;
    pub const DP3: u32 = 16;
    pub const DP4: u32 = 17;
    pub const ELSE: u32 = 18;
    pub const END_IF: u32 = 21;
    pub const END_LOOP: u32 = 22;
    pub const EQ: u32 = 24;
    pub const EXP: u32 = 25;
    pub const FRC: u32 = 26;
    pub const FTOI: u32 = 27;
    pub const FTOU: u32 = 28;
    pub const GE: u32 = 29;
    pub const IADD: u32 = 30;
    pub const IF: u32 = 31;
    pub const IEQ: u32 = 32;
    pub const IGE: u32 = 33;
    pub const ILT: u32 = 34;
    pub const IMAD: u32 = 35;
    pub const IMAX: u32 = 36;
    pub const IMIN: u32 = 37;
    pub const IMUL: u32 = 38;
    pub const INE: u32 = 39;
    pub const INEG: u32 = 40;
    pub const ISHL: u32 = 41;
    pub const ISHR: u32 = 42;
    pub const ITOF: u32 = 43;
    pub const LD: u32 = 45;
    pub const LD_MS: u32 = 46;
    pub const LOG: u32 = 47;
    pub const LOOP: u32 = 48;
    pub const LT: u32 = 49;
    pub const MAD: u32 = 50;
    pub const MIN: u32 = 51;
    pub const MAX: u32 = 52;
    pub const CUSTOM_DATA: u32 = 53;
    pub const MOV: u32 = 54;
    pub const MOVC: u32 = 55;
    pub const MUL: u32 = 56;
    pub const NE: u32 = 57;
    pub const NOT: u32 = 59;
    pub const OR: u32 = 60;
    pub const RESINFO: u32 = 61;
    pub const RET: u32 = 62;
    pub const ROUND_NE: u32 = 64;
    pub const ROUND_NI: u32 = 65;
    pub const ROUND_PI: u32 = 66;
    pub const ROUND_Z: u32 = 67;
    pub const RSQ: u32 = 68;
    pub const SAMPLE: u32 = 69;
    pub const SAMPLE_C: u32 = 70;
    pub const SAMPLE_C_LZ: u32 = 71;
    pub const SAMPLE_L: u32 = 72;
    pub const SAMPLE_D: u32 = 73;
    pub const SAMPLE_B: u32 = 74;
    pub const SQRT: u32 = 75;
    pub const SINCOS: u32 = 77;
    pub const UDIV: u32 = 78;
    pub const ULT: u32 = 79;
    pub const UGE: u32 = 80;
    pub const UMUL: u32 = 81;
    pub const UMAD: u32 = 82;
    pub const UMAX: u32 = 83;
    pub const UMIN: u32 = 84;
    pub const USHR: u32 = 85;
    pub const UTOF: u32 = 86;
    pub const XOR: u32 = 87;
    pub const DCL_RESOURCE: u32 = 88;
    pub const DCL_CONSTANT_BUFFER: u32 = 89;
    pub const DCL_SAMPLER: u32 = 90;
    pub const DCL_INDEX_RANGE: u32 = 91;
    pub const DCL_GS_OUTPUT_TOPOLOGY: u32 = 92;
    pub const DCL_GS_INPUT: u32 = 93;
    pub const DCL_MAX_OUTPUT_VERTICES: u32 = 94;
    pub const DCL_INPUT: u32 = 95;
    pub const DCL_INPUT_SGV: u32 = 96;
    pub const DCL_INPUT_SIV: u32 = 97;
    pub const DCL_INPUT_PS: u32 = 98;
    pub const DCL_INPUT_PS_SGV: u32 = 99;
    pub const DCL_INPUT_PS_SIV: u32 = 100;
    pub const DCL_OUTPUT: u32 = 101;
    pub const DCL_OUTPUT_SGV: u32 = 102;
    pub const DCL_OUTPUT_SIV: u32 = 103;
    pub const DCL_TEMPS: u32 = 104;
    pub const DCL_INDEXABLE_TEMP: u32 = 105;
    pub const DCL_GLOBAL_FLAGS: u32 = 106;
    pub const LOD: u32 = 108;
    pub const GATHER4: u32 = 109;
    pub const SAMPLE_POS: u32 = 110;
    pub const SAMPLE_INFO: u32 = 111;
    pub const HS_DECLS: u32 = 113;
    pub const HS_CONTROL_POINT_PHASE: u32 = 114;
    pub const HS_FORK_PHASE: u32 = 115;
    pub const EMIT_STREAM: u32 = 117;
    pub const CUT_STREAM: u32 = 118;
    pub const EMIT_THEN_CUT_STREAM: u32 = 119;
    pub const BUFINFO: u32 = 121;
    pub const DERIV_RTX_COARSE: u32 = 122;
    pub const DERIV_RTX_FINE: u32 = 123;
    pub const DERIV_RTY_COARSE: u32 = 124;
    pub const DERIV_RTY_FINE: u32 = 125;
    pub const GATHER4_C: u32 = 126;
    pub const GATHER4_PO: u32 = 127;
    pub const GATHER4_PO_C: u32 = 128;
    pub const F32_TO_F16: u32 = 130;
    pub const F16_TO_F32: u32 = 131;
    pub const UADDC: u32 = 132;
    pub const USUBB: u32 = 133;
    pub const COUNTBITS: u32 = 134;
    pub const FIRSTBIT_HI: u32 = 135;
    pub const FIRSTBIT_LO: u32 = 136;
    pub const FIRSTBIT_SHI: u32 = 137;
    pub const UBFE: u32 = 138;
    pub const IBFE: u32 = 139;
    pub const BFI: u32 = 140;
    pub const BFREV: u32 = 141;
    pub const DCL_STREAM: u32 = 143;
    pub const DCL_INPUT_CONTROL_POINTS: u32 = 147;
    pub const DCL_OUTPUT_CONTROL_POINTS: u32 = 148;
    pub const DCL_TESS_DOMAIN: u32 = 149;
    pub const DCL_TESS_PARTITIONING: u32 = 150;
    pub const DCL_TESS_OUTPUT_PRIMITIVE: u32 = 151;
    pub const DCL_MAX_TESS_FACTOR: u32 = 152;
    pub const DCL_THREAD_GROUP: u32 = 155;
    pub const DCL_UAV_TYPED: u32 = 156;
    pub const DCL_UAV_RAW: u32 = 157;
    pub const DCL_UAV_STRUCTURED: u32 = 158;
    pub const DCL_SHARED_RAW: u32 = 159;
    pub const DCL_RESOURCE_RAW: u32 = 161;
    pub const DCL_RESOURCE_STRUCTURED: u32 = 162;
    pub const LD_UAV_TYPED: u32 = 163;
    pub const STORE_UAV_TYPED: u32 = 164;
    pub const LD_RAW: u32 = 165;
    pub const STORE_RAW: u32 = 166;
    pub const LD_STRUCTURED: u32 = 167;
    pub const STORE_STRUCTURED: u32 = 168;
    pub const ALLOC: u32 = 178;
    pub const CONSUME: u32 = 179;
    pub const ATOMIC_IADD: u32 = 180;
    pub const ATOMIC_AND: u32 = 181;
    pub const ATOMIC_OR: u32 = 182;
    pub const ATOMIC_XOR: u32 = 183;
    pub const ATOMIC_EXCHANGE: u32 = 184;
    pub const ATOMIC_COMPARE_EXCHANGE: u32 = 185;
    pub const ATOMIC_IMAX: u32 = 186;
    pub const ATOMIC_IMIN: u32 = 187;
    pub const ATOMIC_UMAX: u32 = 188;
    pub const ATOMIC_UMIN: u32 = 189;
    pub const SYNC: u32 = 190;
    pub const EVAL_SNAPPED: u32 = 203;
    pub const EVAL_SAMPLE_INDEX: u32 = 204;
    pub const EVAL_CENTROID: u32 = 205;
    pub const DCL_GS_INSTANCES: u32 = 206;
    pub const SAMPLE_CLAMP_FEEDBACK: u32 = 230;
    pub const SAMPLE_B_CLAMP_FEEDBACK: u32 = 231;
    pub const SAMPLE_D_CLAMP_FEEDBACK: u32 = 232;
    pub const SAMPLE_C_CLAMP_FEEDBACK: u32 = 233;
    pub const GATHER4_FEEDBACK: u32 = 219;
    pub const GATHER4_C_FEEDBACK: u32 = 220;
    pub const GATHER4_PO_FEEDBACK: u32 = 221;
    pub const GATHER4_PO_C_FEEDBACK: u32 = 222;
    pub const LD_FEEDBACK: u32 = 223;
    pub const LD_MS_FEEDBACK: u32 = 224;
    pub const SAMPLE_L_FEEDBACK: u32 = 228;
    pub const SAMPLE_C_LZ_FEEDBACK: u32 = 229;
    pub const CHECK_ACCESS_FULLY_MAPPED: u32 = 234;
}
