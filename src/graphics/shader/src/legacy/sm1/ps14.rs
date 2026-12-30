use super::{BUMP_FIRST, HALF, ONE, emit, finish, register, result, source, texture::Textures};
use crate::bytecode::*;

fn instructions(bytes: &[u8]) -> Result<Vec<(u32, Vec<u32>, Error)>, Error> {
    let word = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut code = Vec::new();
    let mut at = 4;
    while at + 4 <= bytes.len() {
        let raw = word(at);
        let error = Error {
            offset: at,
            kind: ErrorKind::Framing,
        };
        if raw == 0xffff && at + 4 == bytes.len() {
            return Ok(code);
        }
        if raw & 0xffff == 0xfffe {
            let size = (((raw >> 16) & 0x7fff) as usize + 1) * 4;
            if raw & 0x80000000 != 0 || at + size > bytes.len() {
                return Err(error);
            }
            at += size;
            continue;
        }
        let count = match raw & !0x40000000 {
            0 | 0xfffd => 0,
            65 | 87 => 1,
            1 | 64 | 66 => 2,
            2 | 3 | 5 | 8 | 9 | 89 => 3,
            4 | 18 | 80 | 88 => 4,
            81 => 5,
            _ => {
                return Err(Error {
                    kind: ErrorKind::Opcode,
                    ..error
                });
            }
        };
        if at + (count + 1) * 4 > bytes.len() {
            return Err(error);
        }
        code.push((
            raw,
            (0..count).map(|n| word(at + (n + 1) * 4)).collect(),
            error,
        ));
        at += (count + 1) * 4;
    }
    Err(Error {
        offset: at,
        kind: ErrorKind::Framing,
    })
}

fn read(token: u32, mask: u32, written: &[u32; 6], unavailable: bool) -> bool {
    let index = (token & 2047) as usize;
    if regtype(token) != 0 {
        return true;
    }
    index < 6
        && !(index == 5 && unavailable)
        && (0..4).all(|lane| {
            mask & (1 << lane) == 0 || written[index] & (1 << ((token >> (16 + lane * 2)) & 3)) != 0
        })
}

pub(super) fn lower(bytes: &[u8], sampler_types: Option<u32>) -> Result<Vec<u8>, Error> {
    let code = instructions(bytes)?;
    let has_phase = code.iter().any(|(raw, _, _)| *raw == 0xfffd);
    let mut first = has_phase;
    let mut slots = [0u32; 2];
    let mut written = [0; 6];
    let mut entry = [0; 6];
    let mut selectors = [0u32; 6];
    let mut unavailable = false;
    let mut bem = false;
    let mut divides = 0;
    let mut inputs = 0;
    let mut textures = Textures::default();
    let mut body = Vec::new();
    let mut previous: Option<(usize, u32, [u32; 6])> = None;
    for (raw, mut a, mut error) in code {
        error.kind = ErrorKind::Domain;
        let op = raw & !0x40000000;
        let coissue = raw != op;
        if op == 0xfffd {
            if coissue || !first || slots == [0, 0] {
                return Err(error);
            }
            first = false;
            slots = [0, 0];
            for mask in &mut written {
                *mask &= 7;
            }
            entry = written;
            previous = None;
            continue;
        }
        if op == 81 {
            if coissue || a[0] & !7 != 0xa00f0000 {
                return Err(error);
            }
            emit(&mut body, Opcode::Def, &a);
            previous = None;
            continue;
        }
        if op == 0 {
            if coissue {
                return Err(error);
            }
            emit(&mut body, Opcode::Nop, &[]);
            previous = None;
            continue;
        }
        let index = (a[0] & 2047) as usize;
        let mask = a[0] >> 16 & 15;
        if (a[0] & !0x0f1f0007 != 0x80000000 && !(op == 65 && a[0] & !7 == 0xb00f0000))
            || index >= 6
            || mask == 0
            || index == 5 && unavailable
        {
            return Err(error);
        }
        if matches!(op, 64..=66 | 87) {
            if coissue || slots[1] != 0 || a[0] & 0x0ff00000 != 0 {
                return Err(error);
            }
            previous = None;
            slots[0] += 1;
            if slots[0] > 6 {
                return Err(Error {
                    kind: ErrorKind::Budget,
                    ..error
                });
            }
            if op == 87 {
                if !has_phase || first || a[0] != 0x800f0005 || written[5] & 3 != 3 {
                    return Err(error);
                }
                emit(&mut body, Opcode::Rcp, &[0x80010009, 0x80550005]);
                emit(
                    &mut body,
                    Opcode::Mul,
                    &[0x80010009, 0x80000005, 0x80000009],
                );
                emit(&mut body, Opcode::Abs, &[0x80020009, 0x80550005]);
                emit(
                    &mut body,
                    Opcode::Cmp,
                    &[0x80010009, 0x81550009, ONE, 0x80000009],
                );
                emit(&mut body, Opcode::Mov, &[0x900f0800, 0x80000009]);
                unavailable = true;
                continue;
            }
            if op == 65 {
                if mask != 15
                    || !read(0x80e40000 | index as u32, 7, &written, unavailable)
                        && regtype(a[0]) == 0
                {
                    return Err(error);
                }
                if regtype(a[0]) == 3 {
                    textures.inputs |= 1 << index;
                }
                emit(&mut body, Opcode::TexKill, &a);
                continue;
            }
            let input = a[1];
            let source_index = (input & 2047) as usize;
            let kind = regtype(input);
            let swizzle = input >> 16 & 255;
            let modifier = input >> 24 & 15;
            if source_index >= 6
                || input & 0x8000f800 != 0x80000000
                || !(matches!(
                    (kind, swizzle, modifier),
                    (3, 0xe4 | 0xf4, 0) | (3, 0xf4, 10)
                ) || op == 66
                    && !first
                    && kind == 0
                    && swizzle == 0xe4
                    && matches!(modifier, 0 | 9))
                || kind == 0 && (entry[source_index] & 7 != 7 || source_index == 5 && unavailable)
            {
                return Err(error);
            }
            if kind == 3 {
                let selector = if swizzle == 0xf4 { 2 } else { 1 };
                if selectors[source_index] != 0 && selectors[source_index] != selector {
                    return Err(error);
                }
                selectors[source_index] = selector;
                textures.inputs |= 1 << source_index;
            }
            let mut coordinate = input & !0x0f000000;
            if modifier != 0 {
                divides += u32::from(modifier == 9);
                if divides > 2 {
                    return Err(error);
                }
                let denominator = (coordinate & !0x00ff0000)
                    | if modifier == 9 {
                        0x00aa0000
                    } else {
                        0x00ff0000
                    };
                emit(&mut body, Opcode::Rcp, &[0x8001000b, denominator]);
                emit(
                    &mut body,
                    Opcode::Mul,
                    &[0x8003000b, coordinate, 0x8000000b],
                );
                emit(&mut body, Opcode::Abs, &[0x80020009, denominator]);
                emit(
                    &mut body,
                    Opcode::Cmp,
                    &[0x8003000b, 0x81550009, ONE, 0x80e4000b],
                );
                coordinate = 0x80e4000b;
            }
            if op == 64 {
                if mask != if modifier == 0 { 7 } else { 3 } {
                    return Err(error);
                }
                emit(&mut body, Opcode::Mov, &[a[0], coordinate]);
                written[index] = mask;
            } else {
                if mask != 15 {
                    return Err(error);
                }
                textures.samplers |= 1 << index;
                if modifier != 0 {
                    textures.two_dimensional |= 1 << index;
                }
                emit(
                    &mut body,
                    Opcode::TexLd,
                    &[a[0], coordinate, 0xa0e40800 | index as u32],
                );
                written[index] = 15;
            }
            entry[index] = 0;
            continue;
        }
        if !matches!(a[0] >> 24 & 15, 0..=3 | 13..=15) {
            return Err(error);
        }
        let opcode = if matches!(op, 80 | 89) {
            Opcode::Cmp
        } else {
            Opcode::decode(op as u16).ok_or(error)?
        };
        let pair = if coissue {
            let pair = previous.take().ok_or(error)?;
            let old_mask = pair.1 >> 16 & 15;
            if matches!(op, 9 | 89)
                || !((mask == 8 && old_mask & 8 == 0) || (old_mask == 8 && mask & 8 == 0))
            {
                return Err(error);
            }
            Some(pair)
        } else {
            previous = None;
            None
        };
        let before = pair.map_or(written, |p| p.2);
        let consumed = match op {
            8 => 7,
            9 => 15,
            89 => 3,
            _ => mask,
        };
        let mut reads = [0u32; 3];
        for token in a.iter_mut().skip(1) {
            let kind = regtype(*token);
            let index = (*token & 2047) as usize;
            let swizzle = *token >> 16 & 255;
            if *token & 0x8000f800 != 0x80000000
                || *token >> 24 & 15 > 8
                || kind == 2 && *token & 0x0f000000 != 0
                || !matches!(swizzle, 0xe4 | 0 | 0x55 | 0xaa | 0xff)
                || match kind {
                    0 => index >= 6,
                    1 => first || index >= 2,
                    2 => index >= 8,
                    _ => true,
                }
                || !read(*token, consumed, &before, unavailable)
            {
                return Err(error);
            }
            reads[kind as usize] |= 1 << index;
            if kind == 1 {
                inputs |= 1 << (index + 8);
            }
        }
        if reads[2].count_ones() > 2 {
            return Err(error);
        }
        slots[1] += 1 + u32::from(op == 89) - u32::from(coissue);
        if slots[1] > 8 {
            return Err(Error {
                kind: ErrorKind::Budget,
                ..error
            });
        }
        for (n, token) in a.iter_mut().enumerate().skip(1) {
            *token = source(&mut body, *token, 5 + n, consumed);
        }
        if op == 80 {
            emit(
                &mut body,
                Opcode::Sub,
                &[0x80000009 | consumed << 16, HALF, a[1]],
            );
            a[1] = 0x80e40009;
            a.swap(2, 3);
        }
        if let Some((write, _, _)) = pair {
            body[write] = register(body[write], 0, 10);
        }
        if op == 89 {
            if !first || bem || mask != 3 || coissue {
                return Err(error);
            }
            bem = true;
            let matrix = 0xa0000000 | (BUMP_FIRST + index as u32 * 2);
            emit(
                &mut body,
                Opcode::Mad,
                &[
                    0x8003000b,
                    (a[2] & !0x00ff0000) | ((a[2] >> 16 & 3) * 0x55) << 16,
                    matrix | 0x00440000,
                    a[1],
                ],
            );
            let shift = a[0] >> 24 & 15;
            let mut operands = [
                a[0],
                (a[2] & !0x00ff0000) | ((a[2] >> 18 & 3) * 0x55) << 16,
                matrix | 0x00ee0000,
                0x80e4000b,
            ];
            result(&mut body, Opcode::Mad, &mut operands, shift);
            previous = None;
        } else {
            let shift = a[0] >> 24 & 15;
            let write = result(&mut body, opcode, &mut a, shift);
            if let Some((_, destination, _)) = pair {
                emit(
                    &mut body,
                    Opcode::Mov,
                    &[destination & !0x0ff00000, 0x80e4000a],
                );
            } else if op != 9 && (mask == 8 || mask & 8 == 0) {
                previous = Some((write, body[write], before));
            }
        }
        written[index] |= mask;
    }
    if first || slots == [0, 0] || written[0] != 15 {
        return Err(Error {
            offset: bytes.len() - 4,
            kind: ErrorKind::Flow,
        });
    }
    finish(
        body,
        Stage::Fragment,
        textures,
        inputs,
        sampler_types,
        true,
        bytes.len() - 4,
    )
}
