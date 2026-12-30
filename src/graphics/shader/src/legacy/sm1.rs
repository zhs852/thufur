use super::register;
use crate::bytecode::*;

mod ps14;
mod texture;

fn emit(body: &mut Vec<u32>, op: Opcode, operands: &[u32]) -> usize {
    if operands.is_empty() {
        let at = body.len();
        body.push(op as u32);
        return at;
    }
    let mut sources = [0; 8];
    let count = crate::ports::sources(
        op,
        &operands[1..],
        2,
        &mut sources,
        |dest, source, relative| {
            body.extend([
                Opcode::Mov as u32 | (2 + u32::from(relative.is_some())) << 24,
                dest,
                source,
            ]);
            if let Some(relative) = relative {
                body.push(relative);
            }
        },
    );
    let write = body.len() + 1;
    body.push(op as u32 | ((count + 1) as u32) << 24);
    body.push(operands[0]);
    body.extend_from_slice(&sources[..count]);
    write
}

// c8 and r6..r11 are outside the guest's constant/temporary/texture banks.
const HALF: u32 = 0xa0000008;
const ONE: u32 = 0xa0550008;
const TWO: u32 = 0xa0aa0008;
const FOUR: u32 = 0xa0ff0008;
const BUMP_FIRST: u32 = 9;
const EIGHT: u32 = 0xa0000015;
const QUARTER: u32 = 0xa0550015;
const EIGHTH: u32 = 0xa0aa0015;

pub fn constants(bump: &[[u32; 6]; 16], output: &mut [[f32; 4]; 256]) {
    for (stage, values) in bump[..6].iter().enumerate() {
        for row in 0..2 {
            output[BUMP_FIRST as usize + stage * 2 + row] = std::array::from_fn(|lane| {
                f32::from_bits(*values.get(row * 4 + lane).unwrap_or(&0))
            });
        }
    }
}

fn source(body: &mut Vec<u32>, token: u32, scratch: usize, mask: u32) -> u32 {
    let modifier = token >> 24 & 15;
    if modifier <= 1 {
        return token;
    }
    let value = token & !0x0f000000;
    let destination = 0x80000000 | mask << 16 | scratch as u32;
    match modifier {
        2 => emit(body, Opcode::Add, &[destination, value, HALF | 0x01000000]),
        3 => emit(body, Opcode::Sub, &[destination, HALF, value]),
        4 => emit(
            body,
            Opcode::Mad,
            &[destination, value, TWO, ONE | 0x01000000],
        ),
        5 => emit(
            body,
            Opcode::Mad,
            &[destination, value | 0x01000000, TWO, ONE],
        ),
        6 => emit(body, Opcode::Sub, &[destination, ONE, value]),
        7 | 8 => emit(
            body,
            Opcode::Mul,
            &[destination, value | (u32::from(modifier == 8) << 24), TWO],
        ),
        _ => unreachable!(),
    };
    0x80e40000 | scratch as u32
}

fn result(body: &mut Vec<u32>, opcode: Opcode, operands: &mut [u32], shift: u32) -> usize {
    if shift == 0 {
        return emit(body, opcode, operands);
    }
    let destination = operands[0] & !0x0f000000;
    operands[0] = (destination & 0x000f0000) | 0x80000009;
    emit(body, opcode, operands);
    emit(
        body,
        Opcode::Mul,
        &[
            destination,
            0x80e40009,
            match shift {
                1 => TWO,
                2 => FOUR,
                3 => EIGHT,
                13 => EIGHTH,
                14 => QUARTER,
                _ => HALF,
            },
        ],
    )
}

pub(crate) fn lower(bytes: &[u8], stage: Stage) -> Result<Vec<u8>, Error> {
    specialize(bytes, stage, None)
}

pub(crate) fn specialize(
    bytes: &[u8],
    stage: Stage,
    sampler_types: Option<u32>,
) -> Result<Vec<u8>, Error> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let fragment = stage == Stage::Fragment;
    let minor = word(0) & 255;
    if word(0) == 0xffff0104 && fragment {
        return ps14::lower(bytes, sampler_types);
    }
    if word(0) & 0xffffff00 != (stage.version() & 0xffff0000) | 0x0100
        || !(1..=if fragment { 3 } else { 1 }).contains(&minor)
    {
        return Err(Error {
            offset: 0,
            kind: ErrorKind::Version,
        });
    }
    let mut body = Vec::new();
    let mut inputs = 0u32;
    let mut textures = texture::Textures::default();
    let mut comparisons = 0;
    let mut slots = [0u32; 2];
    let mut arithmetic_started = false;
    let mut previous: Option<(usize, u32)> = None;
    let mut at = 4;
    let mut ended = false;
    while at + 4 <= bytes.len() {
        let raw = word(at);
        let coissue = raw & 0x40000000 != 0;
        let token = raw & !0x40000000;
        let error = Error {
            offset: at,
            kind: ErrorKind::Domain,
        };
        if raw == 0xffff {
            ended = at + 4 == bytes.len();
            break;
        }
        if raw & 0xffff == 0xfffe {
            let size = (((raw >> 16) & 0x7fff) as usize + 1) * 4;
            if raw & 0x80000000 != 0 || at + size > bytes.len() {
                return Err(error);
            }
            at += size;
            continue;
        }
        if token > 0xffff || coissue && !fragment {
            return Err(error);
        }
        if fragment && let Some(count) = texture::operands(token) {
            if coissue || arithmetic_started {
                return Err(error);
            }
            if at + (count + 1) * 4 > bytes.len() {
                return Err(Error {
                    kind: ErrorKind::Framing,
                    ..error
                });
            }
            let mut operands = [0; 3];
            for (n, operand) in operands[..count].iter_mut().enumerate() {
                *operand = word(at + (n + 1) * 4);
            }
            slots[0] += 1;
            slots[1] += u32::from(token == 68);
            if slots[0] > 4 || slots[1] > 8 {
                return Err(Error {
                    kind: ErrorKind::Budget,
                    ..error
                });
            }
            textures.lower(&mut body, token, &operands[..count], minor, error)?;
            previous = None;
            at += (count + 1) * 4;
            continue;
        }
        if textures.pending() {
            return Err(error);
        }
        let mut op = match token {
            80 if fragment => Opcode::Cmp,
            _ => Opcode::decode(token as u16).ok_or(error)?,
        };
        if if fragment {
            !matches!(
                op,
                Opcode::Nop
                    | Opcode::Mov
                    | Opcode::Add
                    | Opcode::Sub
                    | Opcode::Mad
                    | Opcode::Mul
                    | Opcode::Dp3
                    | Opcode::Lrp
                    | Opcode::Def
                    | Opcode::Cmp
                    | Opcode::Dp4
            )
        } else {
            !matches!(token, 0..=24 | 31 | 78 | 79 | 81)
        } {
            return Err(error);
        }
        if fragment && minor == 1 && matches!(token, 9 | 88) {
            return Err(error);
        }
        if fragment && !matches!(op, Opcode::Nop | Opcode::Def) {
            arithmetic_started = true;
            slots[1] += 1 + u32::from(matches!(token, 9 | 88)) - u32::from(coissue);
            if slots[1] > 8 {
                return Err(Error {
                    kind: ErrorKind::Budget,
                    ..error
                });
            }
        }
        let count = op.operands();
        if at + (count + 1) * 4 > bytes.len() {
            return Err(Error {
                kind: ErrorKind::Framing,
                ..error
            });
        }
        let mut operands = Vec::new();
        let mut reads = [0u32; 4];
        for n in 0..count {
            let mut w = word(at + (n + 1) * 4);
            if op == Opcode::Def && n > 0 || op == Opcode::Dcl && n == 0 {
                operands.push(w);
                continue;
            }
            let kind = regtype(w);
            let index = (w & 2047) as usize;
            if w & 0x80000000 == 0
                || (!fragment && w & 0x0f000000 != 0 && (n == 0 || w >> 24 & 15 != 1))
            {
                return Err(error);
            }
            if fragment {
                if w & 0x2000 != 0
                    || match kind {
                        0 => index >= 2,
                        1 => n == 0 || index >= 2,
                        2 => index >= 8 || n == 0 && op != Opcode::Def,
                        3 => index >= 4,
                        _ => true,
                    }
                {
                    return Err(error);
                }
                if n > 0 {
                    reads[kind as usize] |= 1 << index;
                }
                if op != Opcode::Def {
                    if n == 0 {
                        if !matches!(kind, 0 | 3)
                            || !matches!(w >> 16 & 15, 7 | 8 | 15)
                            || op == Opcode::Dp3 && w >> 16 & 15 == 8
                            || w & 0x00e00000 != 0
                            || !matches!(w >> 24 & 15, 0 | 1 | 2 | 15)
                        {
                            return Err(error);
                        }
                    } else if w >> 24 & 15 > 6
                        || !(matches!(w >> 16 & 255, 0xe4 | 0xff)
                            || w >> 16 & 255 == 0xaa && word(at + 4) >> 16 & 15 == 8)
                    {
                        return Err(error);
                    }
                }
                if kind == 3 {
                    if textures.unavailable & (1 << index) != 0
                        || n != 0 && textures.written & (1 << index) == 0
                        || n != 0 && textures.bump_read & (1 << index) != 0
                    {
                        return Err(error);
                    }
                    w = register(w, 0, index + 2);
                } else if kind == 1 {
                    inputs |= 1 << (index + 8);
                }
            } else if match kind {
                0 => index >= 12,
                1 => index >= 16,
                2 => index >= crate::ports::constants(stage, 1),
                3 => n != 0 || op != Opcode::Mov || index != 0,
                4 => n != 0 || index >= 3,
                5 => n != 0 || index >= 2,
                6 => n != 0 || index >= 8,
                _ => true,
            } {
                return Err(error);
            }
            operands.push(w);
            if w & 0x2000 != 0 {
                if fragment || n == 0 || kind != 2 {
                    return Err(error);
                }
                operands.push(0xb0000000);
            }
        }
        if !fragment && op.executable() {
            if op == Opcode::Frc && !matches!(operands[0] >> 16 & 15, 2 | 3) {
                return Err(error);
            }
            let mut instruction = Instruction {
                op,
                token,
                offset: at,
                count: op.operands(),
                operands: [Operand::default(); 5],
                predicate: None,
                sampler_relative: None,
                resource_shape: None,
                memory_stride: None,
                status: None,
                lod_clamp: None,
                texel_offset: [0; 3],
            };
            let mut source = 0;
            for operand in &mut instruction.operands[..instruction.count] {
                operand.token = operands[source];
                source += 1;
                if operand.token & 0x2000 != 0 {
                    operand.relative = Some(operands[source]);
                    source += 1;
                }
            }
            if !instruction
                .expand_matrix()
                .all(|row| crate::ports::valid(row, stage, 1))
            {
                return Err(error);
            }
        }
        if fragment
            && (reads[2].count_ones() > 2 || reads[3].count_ones() > if minor == 1 { 2 } else { 3 })
        {
            return Err(error);
        }
        if fragment && token == 80 && operands[1] != 0x80ff0000 {
            return Err(error);
        }
        let arithmetic = fragment && !matches!(op, Opcode::Def | Opcode::Dp4) && count != 0;
        let paired = if coissue {
            let (write, destination) = previous.take().ok_or(error)?;
            if !arithmetic || (destination >> 16 & 15) ^ (operands[0] >> 16 & 15) != 15 {
                return Err(error);
            }
            // Commit the first result after both operations have read the old registers.
            body[write] = register(body[write], 0, 10);
            Some(destination & !0x0ff00000)
        } else {
            previous = None;
            None
        };
        if fragment && op != Opcode::Def && count != 0 {
            if token == 80 && word(at + 8) != 0x80ff0000 {
                return Err(error);
            }
            if token == 88 {
                comparisons += 1;
                if comparisons > 3
                    || operands[1..]
                        .iter()
                        .any(|w| w & 0x700007ff == operands[0] & 0x700007ff)
                {
                    return Err(error);
                }
            }
            if token == 80 && coissue && operands[0] >> 16 & 15 == 7 {
                // Coissued RGB CND selects src1; the alpha form retains its comparison.
                op = Opcode::Mov;
                operands = vec![operands[0], operands[2]];
            }
            let mask = match op {
                Opcode::Dp3 => 7,
                Opcode::Dp4 => 15,
                _ => operands[0] >> 16 & 15,
            };
            for (n, operand) in operands.iter_mut().enumerate().skip(1) {
                *operand = source(&mut body, *operand, 5 + n, mask);
            }
            if token == 80 && op == Opcode::Cmp {
                emit(&mut body, Opcode::Sub, &[0x800f0009, HALF, operands[1]]);
                operands[1] = 0x80e40009;
                operands.swap(2, 3);
            }
            if regtype(word(at + 4)) == 3 {
                textures.written |= 1 << (word(at + 4) & 2047);
                if word(at + 4) >> 16 & 15 == 15 {
                    textures.bump_read &= !(1 << (word(at + 4) & 2047));
                }
            }
        }
        let opcode = if !fragment && op == Opcode::Mov && regtype(operands[0]) == 3 {
            Opcode::MovA
        } else {
            op
        };
        let shift = if fragment && count != 0 && op != Opcode::Def {
            operands[0] >> 24 & 15
        } else {
            0
        };
        let write = if !fragment && op == Opcode::ExpP {
            if !matches!(operands[1] >> 16 & 255, 0 | 0x55 | 0xaa | 0xff) {
                return Err(error);
            }
            // VS1.1 EXPP retains floor/fraction/exp/one instead of replicating exp.
            // r12 is outside its guest temporary bank; LIT supplies literal one.
            let mut source = operands.clone();
            source[0] = 0x8002000c;
            emit(&mut body, Opcode::Frc, &source);
            source[0] = 0x8001000c;
            source.push(0x8055000c);
            emit(&mut body, Opcode::Sub, &source);
            source.pop();
            emit(&mut body, Opcode::Exp, &[0x8001000c, 0x8000000c]);
            source[0] = 0x8004000c;
            emit(&mut body, Opcode::Exp, &source);
            source[0] = 0x8008000c;
            emit(&mut body, Opcode::Lit, &source);
            result(&mut body, Opcode::Mov, &mut [operands[0], 0x80e4000c], 0)
        } else {
            result(&mut body, opcode, &mut operands, shift)
        };
        if let Some(destination) = paired {
            emit(&mut body, Opcode::Mov, &[destination, 0x80e4000a]);
        } else if arithmetic && matches!(body[write] >> 16 & 15, 7 | 8) {
            previous = Some((write, body[write]));
        }
        at += (count + 1) * 4;
    }
    if !ended || textures.pending() {
        return Err(Error {
            offset: at,
            kind: ErrorKind::Framing,
        });
    }
    finish(body, stage, textures, inputs, sampler_types, false, at)
}

fn finish(
    body: Vec<u32>,
    stage: Stage,
    textures: texture::Textures,
    mut inputs: u32,
    sampler_types: Option<u32>,
    ps14: bool,
    at: usize,
) -> Result<Vec<u8>, Error> {
    let fragment = stage == Stage::Fragment;
    let mut tokens = vec![(stage.version() & 0xffff0000) | 0x0200];
    if fragment {
        inputs |= textures.inputs;
        for index in 0..10 {
            if inputs & (1 << index) != 0 {
                tokens.extend([
                    0x0200001f,
                    0x80000000,
                    if index < 8 {
                        0xb00f0000 | index
                    } else {
                        0x900f0000 | (index - 8)
                    },
                ]);
            }
        }
        for index in 0..if ps14 { 6 } else { 4 } {
            if textures.samplers & (1 << index) != 0 {
                let three = textures.three_dimensional & (1 << index) != 0;
                let kind = sampler_types.map_or(if three { 3 } else { 2 }, |types| {
                    2 + ((types >> (index * 2)) & 3)
                });
                if kind > 4
                    || three && kind == 2
                    || textures.two_dimensional & (1 << index) != 0 && kind != 2
                {
                    return Err(Error {
                        offset: 0,
                        kind: ErrorKind::Domain,
                    });
                }
                tokens.extend([0x0200001f, 0x80000000 | kind << 27, 0xa00f0800 | index]);
            }
        }
        emit(
            &mut tokens,
            Opcode::Def,
            &[
                0xa00f0008,
                0.5f32.to_bits(),
                1f32.to_bits(),
                2f32.to_bits(),
                4f32.to_bits(),
            ],
        );
        if ps14 {
            emit(
                &mut tokens,
                Opcode::Def,
                &[
                    0xa00f0015,
                    8f32.to_bits(),
                    0.25f32.to_bits(),
                    0.125f32.to_bits(),
                    0,
                ],
            );
        }
    }
    tokens.extend(body);
    if fragment {
        tokens.extend([0x02000001, 0x800f0800, 0x80e40000]);
    }
    tokens.push(0xffff);
    if tokens.len() * 4 > INPUT_BYTES {
        return Err(Error {
            offset: at,
            kind: ErrorKind::Budget,
        });
    }
    Ok(tokens.into_iter().flat_map(u32::to_le_bytes).collect())
}
