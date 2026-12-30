use crate::bytecode::Opcode;
use zerocopy::FromZeros;
mod constants;
mod programs;
pub use constants::constants;
use constants::{ONE, coefficients};
pub use programs::fixed_programs;

#[repr(C)]
pub struct Operation {
    /// Used ARG1/ARG2/ARG0 bits; MAX denotes an unsupported operation.
    pub arguments: u32,
    /// Argument one, argument two, their product, and the constant bias.
    pub coefficients: [f32; 4],
    /// Unmodified alpha source: factor, current, diffuse or texture; zero otherwise.
    pub weight: u32,
    /// Supported channels: bit zero is RGB, bit one is alpha.
    pub channels: u32,
}

pub fn operation(id: u32) -> Operation {
    let (arguments, coefficients) = match id {
        1 => (0, [1.0, 0.0, 0.0, 0.0]),  // DISABLE: retain incoming diffuse.
        2 => (1, [1.0, 0.0, 0.0, 0.0]),  // SELECTARG1
        3 => (2, [0.0, 1.0, 0.0, 0.0]),  // SELECTARG2
        4 => (3, [0.0, 0.0, 1.0, 0.0]),  // MODULATE
        5 => (3, [1.0, 1.0, 0.0, 0.0]),  // ADD
        6 => (3, [1.0, 1.0, 0.0, -0.5]), // ADDSIGNED
        7 => (3, [1.0, -1.0, 0.0, 0.0]), // SUBTRACT
        8..=11 | 15 | 16 | 20..=23 => (3, [0.0; 4]),
        12 => (3, [0.0, 0.0, 2.0, 0.0]),  // MODULATE2X
        13 => (3, [0.0, 0.0, 4.0, 0.0]),  // MODULATE4X
        17 => (3, [2.0, 2.0, 0.0, -1.0]), // ADDSIGNED2X
        18 => (3, [1.0, 1.0, -1.0, 0.0]), // ADDSMOOTH
        19 => (1, [1.0, 0.0, 0.0, 0.0]),  // PREMODULATE: next-stage CURRENT is separate.
        14 | 24 => (0, [0.0; 4]),         // Bump mapping changes the next sample.
        25 | 26 => (7, [0.0; 4]),         // MULTIPLYADD, LERP (ARG0)
        _ => (u32::MAX, [0.0; 4]),
    };
    Operation {
        arguments,
        coefficients,
        weight: match id {
            8 | 16 => 4,
            9 => 3,
            10 => 2,
            11 => 1,
            _ => 0,
        },
        channels: if arguments == u32::MAX {
            0
        } else if matches!(id, 14 | 20..=24) {
            1
        } else {
            3
        },
    }
}

pub fn stage_required(color: u32, alpha: u32) -> u32 {
    if matches!(color, 1 | 14 | 24) {
        return 1;
    }
    let rgb = operation(color).arguments;
    let alpha = if color == 15 {
        0
    } else {
        operation(alpha).arguments
    };
    (if color == 15 { 1 } else { 9 })
        | ((rgb & 3) << 1)
        | ((alpha & 3) << 4)
        | ((rgb & 4) << 4)
        | ((alpha & 4) << 5)
}

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct FixedState {
    pub stages: [[u32; 8]; 8],
    pub texture: [u32; 8],
    pub coordinate_index: [u32; 8],
    pub transform: [u32; 8],
    pub wrap: [u32; 16],
    pub bump: [[u32; 6]; 8],
    pub specular: u32,
    pub fog_enabled: u32,
    pub fog_mode: u32,
}

impl FixedState {
    fn effective(mut self) -> Self {
        for stage in 0..8 {
            // An unbound stage's default ALPHAARG1 is diffuse, not a texture read.
            if self.texture[stage] == 0 && self.stages[stage][4] & 15 == 4 {
                self.stages[stage][4] = (self.stages[stage][4] & !15) | 3;
            }
        }
        self
    }
}

#[repr(C)]
#[derive(FromZeros)]
pub struct FixedProfile {
    pub sampled: u32,
    pub stages: u32,
    pub specular: u32,
    pub wrap: [u32; 8],
}

pub fn coordinate_slot(stage: usize) -> usize {
    match stage {
        0 => 1,
        1 => 3,
        _ => stage + 5,
    }
}

fn stage_uses(stage: &[u32; 8], argument: u32, channels: u32) -> bool {
    if matches!(stage[0], 14 | 24) {
        return argument == 4;
    }
    for channel in 0..2 {
        if channel == 1 && stage[0] == 15 {
            break;
        }
        if channels & (1 << channel) == 0 {
            continue;
        }
        let at = channel * 3;
        let op = operation(stage[at]);
        if argument == 4 && op.weight == 4
            || op.arguments & 4 != 0 && stage[6 + channel] & 15 == argument
            || (0..2)
                .any(|arg| op.arguments & (1 << arg) != 0 && stage[at + arg + 1] & 15 == argument)
        {
            return true;
        }
    }
    false
}

fn disabled(state: &FixedState, stage: usize) -> bool {
    let values = &state.stages[stage];
    // D3D stops the cascade when COLORARG1 selects an unbound texture.
    values[0] == 1
        || state.texture[stage] == 0 && (matches!(values[0], 14 | 24) || values[1] & 15 == 4)
}

fn premodulate(stage: &[u32; 8]) -> bool {
    stage[0] == 19 || !matches!(stage[0], 14 | 15 | 24) && stage[3] == 19
}

pub fn fixed_profile(state: &FixedState, transformed: bool) -> FixedProfile {
    let state = &state.effective();
    let stages = (0..8).take_while(|&i| !disabled(state, i)).count();
    let mut sampled = 0;
    let mut specular = state.specular != 0;
    for stage in 0..stages {
        let previous = stage.checked_sub(1).map(|i| &state.stages[i]);
        if stage_uses(&state.stages[stage], 4, 3)
            || previous.is_some_and(|s| matches!(s[0], 14 | 24))
            || state.texture[stage] != 0
                && previous.is_some_and(premodulate)
                && stage_uses(&state.stages[stage], 2, 3)
        {
            sampled |= 1 << stage;
        }
        specular |= stage_uses(&state.stages[stage], 5, 3);
    }
    let wrap = std::array::from_fn(|stage| {
        let wrap = state
            .wrap
            .get(state.coordinate_index[stage] as usize)
            .copied()
            .unwrap_or(0);
        if !transformed && state.transform[stage] & 0x8000 != 0 {
            match state.transform[stage] & 15 {
                3 => (wrap & 1) | ((wrap & 2) << 2),
                7 => (wrap & 3) | ((wrap & 4) << 1),
                15 => wrap & 11,
                _ => wrap & 3,
            }
        } else {
            wrap & 3
        }
    });
    FixedProfile {
        sampled,
        stages: stages as u32,
        specular: specular.into(),
        wrap,
    }
}

#[repr(C)]
pub struct Program<const WORDS: usize = 64> {
    pub length: u32,
    pub tokens: [u32; WORDS],
}

impl<const WORDS: usize> Program<WORDS> {
    fn new() -> Self {
        Self {
            length: 0,
            tokens: [0; WORDS],
        }
    }

    fn append(&mut self, words: &[u32]) {
        let at = self.length as usize;
        self.tokens[at..at + words.len()].copy_from_slice(words);
        self.length += words.len() as u32;
    }

    fn words(&self) -> &[u32] {
        &self.tokens[..self.length as usize]
    }

    fn emit(&mut self, opcode: Opcode, destination: u32, sources: &[u32]) {
        let mut lowered = [0; 8];
        let count = crate::ports::sources(
            opcode,
            sources,
            3,
            &mut lowered,
            |dest, source, relative| {
                debug_assert!(relative.is_none());
                self.append(&[0x02000001, dest, source]);
            },
        );
        let sources = &lowered[..count];
        let at = self.length as usize;
        self.tokens[at] = opcode as u32 | ((sources.len() as u32 + 1) << 24);
        self.tokens[at + 1] = destination;
        self.tokens[at + 2..at + 2 + sources.len()].copy_from_slice(sources);
        self.length += sources.len() as u32 + 2;
    }
}

pub fn program(color: u32, alpha: u32, stage: u32) -> Program {
    let mut program = Program::new();
    if stage >= 8 {
        return program;
    }
    let second = stage != 0;
    if matches!(color, 14 | 24) {
        program.emit(
            Opcode::Mov,
            0x800f0005,
            &[if second { 0x80e40005 } else { 0x90e40001 }],
        );
        return program;
    }
    if operation(color).channels & 1 == 0 || color != 15 && operation(alpha).channels & 2 == 0 {
        return program;
    }
    let coefficients = coefficients(stage);
    let one = 0xa0aa0000 | ONE;
    for (channel, id) in [color, alpha].into_iter().enumerate() {
        // D3D9 color DOT3 writes RGBA and overrides the alpha operation.
        if channel == 1 && color == 15 {
            break;
        }
        let op = operation(id);
        let a = 0x80e40000 | (channel as u32 * 2 + 1);
        let b = a + 1;
        let a_alpha = (a & !0x00ff0000) | 0x00ff0000;
        // Preserve CURRENT (r5), and color argument alpha, until both channels finish.
        let destination = if channel == 0 { 0x80170008 } else { 0x80180008 };
        if channel == 1 && id == 1 {
            // D3D leaves enabled-color/disabled-alpha unspecified; retain CURRENT.
            program.emit(
                Opcode::Mov,
                destination,
                &[if second { 0x80ff0005 } else { 0x90ff0001 }],
            );
            continue;
        }
        if op.weight != 0 {
            let weight = match op.weight {
                1 => 0xa0ff0000,
                2 if second => 0x80ff0005,
                2 | 3 => 0x90ff0001,
                _ => 0x80ff0000,
            };
            if id == 16 {
                program.emit(Opcode::Add, 0x800f0006, &[one, weight | 0x01000000]);
                program.emit(Opcode::Mad, destination, &[b, 0x80e40006, a]);
            } else {
                program.emit(Opcode::Lrp, destination, &[weight, a, b]);
            }
        } else {
            match id {
                2 | 19 => program.emit(Opcode::Mov, destination, &[a]),
                3 => program.emit(Opcode::Mov, destination, &[b]),
                15 => {
                    program.emit(Opcode::Add, 0x800f0006, &[one, one]);
                    program.emit(Opcode::Mad, 0x800f000b, &[a, 0x80e40006, one | 0x01000000]);
                    program.emit(Opcode::Mad, 0x800f0006, &[b, 0x80e40006, one | 0x01000000]);
                    program.emit(
                        Opcode::Dp3,
                        if channel == 0 {
                            0x801f0008
                        } else {
                            destination
                        },
                        &[0x80e4000b, 0x80e40006],
                    );
                }
                25 => program.emit(
                    Opcode::Mad,
                    destination,
                    &[a, b, 0x80e40009 + channel as u32],
                ),
                26 => program.emit(
                    Opcode::Lrp,
                    destination,
                    &[0x80e40009 + channel as u32, a, b],
                ),
                20 => program.emit(Opcode::Mad, destination, &[a_alpha, b, a]),
                21 => program.emit(Opcode::Mad, destination, &[a, b, a_alpha]),
                22 | 23 => {
                    let inverse = if id == 22 { a_alpha } else { a };
                    program.emit(Opcode::Add, 0x800f0006, &[one, inverse | 0x01000000]);
                    program.emit(
                        Opcode::Mad,
                        destination,
                        &[0x80e40006, b, if id == 22 { a } else { a_alpha }],
                    );
                }
                _ => {
                    program.emit(Opcode::Mul, 0x800f0006, &[a, b]);
                    program.emit(
                        Opcode::Mad,
                        destination & !0x00100000,
                        &[
                            a,
                            0xa0e40000 | coefficients[0],
                            0xa0e40000 | coefficients[3],
                        ],
                    );
                    program.emit(
                        Opcode::Mad,
                        destination & !0x00100000,
                        &[b, 0xa0e40000 | coefficients[1], 0x80e40008],
                    );
                    program.emit(
                        Opcode::Mad,
                        destination,
                        &[0x80e40006, 0xa0e40000 | coefficients[2], 0x80e40008],
                    );
                }
            }
        }
    }
    program.emit(Opcode::Mov, 0x800f0005, &[0x80e40008]);
    program
}

#[repr(C)]
#[derive(FromZeros)]
pub struct FixedPrograms {
    pub slot: u32,
    pub bytes: [u32; 2],
    pub vertex: [u8; 160 * 4],
    pub pixel: [u8; 2048 * 4],
}
