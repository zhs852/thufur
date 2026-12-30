use super::{ONE, TWO, emit, register, source};
use crate::bytecode::*;

pub(super) fn operands(opcode: u32) -> Option<usize> {
    match opcode {
        64..=66 => Some(1),
        67..=74 | 77 | 82..=86 => Some(2),
        76 => Some(3),
        _ => None,
    }
}

struct Matrix {
    opcode: u32,
    next: u32,
    source: u32,
    rows: u32,
}

#[derive(Default)]
pub(super) struct Textures {
    pub inputs: u32,
    pub samplers: u32,
    pub two_dimensional: u32,
    pub three_dimensional: u32,
    pub written: u32,
    pub unavailable: u32,
    pub bump_read: u32,
    matrix: Option<Matrix>,
}

impl Textures {
    pub fn pending(&self) -> bool {
        self.matrix.is_some()
    }

    pub fn lower(
        &mut self,
        body: &mut Vec<u32>,
        opcode: u32,
        operands: &[u32],
        minor: u32,
        error: Error,
    ) -> Result<(), Error> {
        let index = operands[0] & 2047;
        if index >= 4
            || operands[0] != 0xb00f0000 | index
            || self.unavailable & (1 << index) != 0
            || minor == 1 && matches!(opcode, 70 | 82 | 83 | 85 | 86)
            || opcode == 84 && minor != 3
        {
            return Err(error);
        }
        let mut input = 0;
        if operands.len() >= 2 {
            let raw = operands[1];
            let source_index = raw & 2047;
            if source_index >= index
                || self.written & (1 << source_index) == 0
                || self.bump_read & (1 << source_index) != 0 && !matches!(opcode, 67 | 68)
                || raw & !0x04000000 != 0xb0e40000 | source_index
                || raw & 0x04000000 != 0 && matches!(opcode, 67..=70)
            {
                return Err(error);
            }
            if let Some(matrix) = &self.matrix {
                if index != matrix.next
                    || source_index != matrix.source
                    || !matches!(
                        (matrix.opcode, matrix.rows, opcode),
                        (71, 1, 72 | 84) | (73, 1, 73) | (73, 2, 74 | 76 | 77 | 86)
                    )
                {
                    return Err(error);
                }
            } else if matches!(opcode, 72 | 74 | 76 | 77 | 84 | 86) {
                return Err(error);
            }
            if opcode == 76 && operands[2] & !0x04000007 != 0xa0e40000 {
                return Err(error);
            }
            input = source(body, register(raw, 0, source_index as usize + 2), 6, 7);
        } else if self.pending() {
            return Err(error);
        }
        let coordinates = 0xb0e40000 | index;
        let destination = 0x800f0002 + index;
        if !matches!(opcode, 69 | 70 | 82) {
            self.inputs |= 1 << index;
        }
        if matches!(opcode, 67..=70 | 72 | 83) {
            self.two_dimensional |= 1 << index;
        } else if matches!(opcode, 74 | 76 | 77) {
            self.three_dimensional |= 1 << index;
        }
        match opcode {
            64 => {
                emit(body, Opcode::Mov, &[0x80170002 + index, coordinates]);
                emit(body, Opcode::Mov, &[0x80080002 + index, ONE]);
            }
            65 => {
                emit(body, Opcode::TexKill, &[0xb00f0000 | index]);
            }
            66 => self.sample(body, index, destination, coordinates),
            67 | 68 => {
                let matrix = 0xa0000000 | (super::BUMP_FIRST + index * 2);
                emit(
                    body,
                    Opcode::Mad,
                    &[
                        0x8003000b,
                        input & !0x00ff0000,
                        matrix | 0x00440000,
                        coordinates,
                    ],
                );
                emit(
                    body,
                    Opcode::Mad,
                    &[
                        0x8003000b,
                        (input & !0x00ff0000) | 0x00550000,
                        matrix | 0x00ee0000,
                        0x80e4000b,
                    ],
                );
                self.sample(body, index, destination, 0x80e4000b);
                if opcode == 68 {
                    emit(
                        body,
                        Opcode::Mad,
                        &[
                            0x80010009,
                            (input & !0x00ff0000) | 0x00aa0000,
                            matrix + 1,
                            (matrix + 1) | 0x00550000,
                        ],
                    );
                    emit(
                        body,
                        Opcode::Mul,
                        &[destination, 0x80e40002 + index, 0x80000009],
                    );
                }
                self.bump_read |= 1 << (operands[1] & 2047);
            }
            69 | 70 => {
                let swizzle = if opcode == 69 { 0x00330000 } else { 0x00990000 };
                self.sample(body, index, destination, (input & !0x00ff0000) | swizzle);
            }
            82 => self.sample(body, index, destination, input),
            83 => {
                emit(body, Opcode::Sub, &[0x800f000b, ONE, ONE]);
                emit(body, Opcode::Dp3, &[0x8001000b, coordinates, input]);
                self.sample(body, index, destination, 0x80e4000b);
            }
            85 => {
                emit(body, Opcode::Dp3, &[destination, coordinates, input]);
            }
            71..=74 | 76 | 77 | 84 | 86 => {
                let rows = self.matrix.as_ref().map_or(0, |m| m.rows);
                if rows == 0 {
                    emit(body, Opcode::Mov, &[0x800f000b, ONE]);
                }
                emit(
                    body,
                    Opcode::Dp3,
                    &[0x8000000b | (1 << (16 + rows)), coordinates, input],
                );
                // Preserve each original row's Q for the variable eye ray.
                if matches!(opcode, 73 | 77) {
                    emit(
                        body,
                        Opcode::Mov,
                        &[0x80000007 | (1 << (16 + rows)), 0xb0ff0000 | index],
                    );
                }
                if matches!(opcode, 71 | 73) {
                    self.matrix = Some(Matrix {
                        opcode,
                        next: index + 1,
                        source: operands[1] & 2047,
                        rows: rows + 1,
                    });
                } else {
                    self.matrix = None;
                    if matches!(opcode, 72 | 74 | 76 | 77) {
                        if matches!(opcode, 76 | 77) {
                            let eye = if opcode == 76 {
                                source(body, operands[2], 8, 7)
                            } else {
                                0x80e40007
                            };
                            emit(body, Opcode::Dp3, &[0x80010009, 0x80e4000b, eye]);
                            emit(body, Opcode::Dp3, &[0x80020009, 0x80e4000b, 0x80e4000b]);
                            emit(body, Opcode::Rcp, &[0x80020009, 0x80550009]);
                            emit(body, Opcode::Mul, &[0x80010009, 0x80000009, 0x80550009]);
                            emit(body, Opcode::Mul, &[0x80010009, 0x80000009, TWO]);
                            emit(
                                body,
                                Opcode::Mad,
                                &[0x8007000b, 0x80000009, 0x80e4000b, eye | 0x01000000],
                            );
                        }
                        self.sample(body, index, destination, 0x80e4000b);
                    } else if opcode == 84 {
                        emit(body, Opcode::Rcp, &[0x80010009, 0x8055000b]);
                        emit(body, Opcode::Mul, &[0x80010009, 0x8000000b, 0x80000009]);
                        // A zero denominator produces depth one, including 0/0.
                        emit(body, Opcode::Abs, &[0x80020009, 0x8055000b]);
                        emit(
                            body,
                            Opcode::Cmp,
                            &[0x80010009, 0x81550009, ONE, 0x80000009],
                        );
                        emit(body, Opcode::Mov, &[0x900f0800, 0x80000009]);
                        self.unavailable |= 1 << index;
                        self.written &= !(1 << index);
                    } else {
                        emit(body, Opcode::Mov, &[destination, 0x80e4000b]);
                    }
                }
            }
            _ => unreachable!(),
        }
        if !matches!(opcode, 65 | 71 | 73 | 84) {
            self.written |= 1 << index;
            self.bump_read &= !(1 << index);
        }
        Ok(())
    }

    fn sample(&mut self, body: &mut Vec<u32>, index: u32, destination: u32, coordinates: u32) {
        self.samplers |= 1 << index;
        emit(
            body,
            Opcode::TexLd,
            &[destination, coordinates, 0xa0e40800 | index],
        );
    }
}
