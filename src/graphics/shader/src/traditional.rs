use crate::{bytecode, legacy, program};

fn tokens(tokens: &[u8]) -> Option<&[u8]> {
    (tokens.len() >= 8 && tokens.len().is_multiple_of(4)).then_some(tokens)
}

pub fn texture_mask(source: &[u8], stage: u32) -> Result<u32, bytecode::Error> {
    let source = tokens(source).ok_or(bytecode::Error {
        offset: 0,
        kind: bytecode::ErrorKind::Framing,
    })?;
    let lowered;
    let source = if stage == 1 && source[1] == 1 {
        lowered = legacy::sm1(source, bytecode::Stage::Fragment)?;
        &lowered
    } else {
        source
    };
    let p = program::Program::parse(source, stage)?;
    if let Some(bindings) = &p.dx {
        // Traditional contexts can also bind SM4 bytecode. Project its
        // dependencies into their units; DX contexts use the full metadata.
        let limit = if stage == 0 { 4 } else { 16 };
        return Ok(p.samplers.iter().fold(0, |mask, &physical| {
            let resource = bindings.resources[usize::from(physical)].index;
            mask | if resource < limit { 1 << resource } else { 0 }
        }));
    }
    use bytecode::Opcode::*;
    Ok(p.code
        .iter()
        .filter(|i| {
            matches!(
                i.op,
                TexLd | TexLdd | TexLdl | TexLoad | TexLoadMs | TexInfo | BufferLoad
            )
        })
        .fold(0, |mask, i| mask | (1 << i.operands[2].index())))
}

pub fn vertex_inputs(source: &[u8]) -> Option<[u32; 8]> {
    program::Program::parse(tokens(source)?, 0)
        .ok()
        .map(|p| p.input_semantics())
}

pub fn pixel_profile(source: &[u8]) -> u32 {
    tokens(source)
        .and_then(|source| program::pixel_profile(source).ok())
        .unwrap_or(0)
}
