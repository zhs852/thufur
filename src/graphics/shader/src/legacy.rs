use crate::bytecode::*;

fn register(token: u32, kind: u32, index: usize) -> u32 {
    (token & !0x70001fff) | ((kind & 7) << 28) | ((kind & 24) << 8) | index as u32
}

mod sm1;
pub use sm1::constants;
pub(crate) use sm1::lower as sm1;
pub(crate) use sm1::specialize;

pub(crate) fn normalize(i: &mut Instruction, stage: Stage) -> Result<(), Error> {
    use Opcode::*;
    let error = Error {
        offset: i.offset,
        kind: ErrorKind::Domain,
    };
    let fragment = stage == Stage::Fragment;
    if i.op == TexLdl || (fragment && i.op == Loop) {
        return Err(error);
    }
    if !fragment && i.writes() && i.operands[0].token & 0x00100000 != 0 {
        return Err(error); // Vertex saturation starts with SM3.
    }
    if fragment
        && i.op == TexLd
        && (i.operands[0].kind() != 0
            || i.operands[0].mask() != 15
            || !matches!(i.operands[1].kind(), 0 | 3)
            || i.operands[1].swizzle() != 0xe4
            || i.operands[2].swizzle() != 0xe4)
    {
        return Err(error);
    }
    if i.op == SinCos
        && i.predicate
            .is_some_and(|p| p.swizzle() != (p.swizzle() & 3) * 0x55)
    {
        return Err(error);
    }
    if matches!(i.op, Call | CallNz | Label) && i.operands[0].index() >= 16 {
        return Err(error);
    }
    if i.op == Dcl {
        let a = &mut i.operands;
        if fragment && matches!(a[1].kind(), 1 | 3) {
            if a[0].token != 0x80000000 {
                return Err(error);
            }
            let index = a[1].index();
            let color = a[1].kind() == 1;
            if index >= if color { 2 } else { 8 } || (color && a[1].token & 0x00600000 != 0) {
                return Err(error);
            }
            a[0].token = 0x80000000 | if color { 10 } else { 5 } | (index as u32) << 16;
            a[1].token = register(a[1].token, 1, index + if color { 8 } else { 0 });
        } else if !fragment && a[1].kind() != 1 {
            return Err(error);
        }
    }
    let source0 = i.operands[1];
    for at in 0..i.count {
        let source = i.is_source(at);
        let destination = i.writes() && at == 0;
        let operand = &mut i.operands[at];
        let kind = operand.kind();
        let index = operand.index();
        if !(source || destination || (i.op == Def && at == 0)) {
            continue;
        }
        if source && matches!((operand.token >> 24) & 15, 11 | 12) {
            return Err(error); // Absolute source modifiers start with SM3.
        }
        if operand.relative.is_some() && (fragment || kind != 2) {
            return Err(error);
        }
        if kind == 17 || (fragment && kind == 2 && index >= 32) {
            return Err(error);
        }
        if source && fragment {
            operand.token = match kind {
                1 if index < 2 => register(operand.token, 1, index + 8),
                3 if index < 8 => register(operand.token, 1, index),
                1 | 3 => return Err(error),
                _ => operand.token,
            };
        }
        if destination && !fragment {
            let output = match (kind, index) {
                (4, 0) => Some(0),
                (4, 1) if operand.mask() == 15 || operand.mask().count_ones() == 1 => Some(12),
                // Native DX bytecode also uses the default mask for scalar oPts.
                (4, 2) if operand.mask() == 15 || operand.mask().count_ones() == 1 => Some(11),
                (5, 0..=1) => Some(index + 1),
                (6, 0..=7) => Some(index + 3),
                (4..=6, _) => return Err(error),
                _ => None,
            };
            if let Some(output) = output {
                operand.token = register(operand.token, 6, output);
            }
        }
        if destination
            && fragment
            && kind == 8
            && (i.op != Mov
                || operand.token & !0x00200003 != 0x800f0800
                || source0.swizzle() != 0xe4
                || (source0.token >> 24) & 15 != 0)
        {
            return Err(error);
        }
        if destination
            && fragment
            && kind == 9
            && (i.op != Mov
                || operand.token != 0x900f0800
                || i.predicate.is_some()
                || (source0.token >> 24) & 15 != 0)
        {
            return Err(error);
        }
    }
    Ok(())
}

/// Preserve declaration-time validation while specializing sampling to a bound
/// lower-dimensional image. Cube/volume coordinates may sample a 2D image.
pub fn sampling(bytes: &[u8], stage: u32, types: u32) -> Result<Vec<u8>, Error> {
    let stage_kind = Stage::from_abi(stage).ok_or(Error {
        offset: 0,
        kind: ErrorKind::Version,
    })?;
    if stage_kind == Stage::Fragment && bytes.get(1) == Some(&1) {
        return specialize(bytes, stage_kind, (types != u32::MAX).then_some(types));
    }
    crate::program::Program::parse(bytes, stage)?;
    let mut result = bytes.to_vec();
    let mut decoder = Decoder::new(bytes, stage_kind)?;
    while let Some(i) = decoder.read()? {
        if i.op != Opcode::Dcl || i.operands[1].kind() != 10 || types == u32::MAX {
            continue;
        }
        let declared = (i.operands[0].token >> 27) & 15;
        let actual = 2 + ((types >> (2 * i.operands[1].index())) & 3);
        if declared == 5 && actual == 2 {
            continue;
        }
        if actual != declared {
            if actual != 2 || !matches!(declared, 3 | 4) {
                return Err(Error {
                    offset: i.offset,
                    kind: ErrorKind::Domain,
                });
            }
            let token = (i.operands[0].token & !0x78000000) | (actual << 27);
            result[i.offset + 4..i.offset + 8].copy_from_slice(&token.to_le_bytes());
        }
    }
    Ok(result)
}
