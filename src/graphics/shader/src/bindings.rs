use crate::{
    bytecode::{Error, ErrorKind},
    program,
};
use zerocopy::FromZeros;

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct ResourceBinding {
    pub index: u32,
    pub samplers: u32,
    pub one_dimensional: u32,
    pub access: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct ShaderBindings {
    pub constant_count: u32,
    pub resource_count: u32,
    pub vertex_id: u32,
    pub instance_id: u32,
    pub primitive_id: u32,
    pub comparisons: u32,
    pub vertex_inputs: u32,
    pub constants: [[u32; 2]; 256],
    pub resources: [ResourceBinding; crate::dx::RESOURCE_BINDINGS],
    pub storage_count: u32,
    pub indexed_shapes: u32,
    pub root_bound: u32,
    pub pixel_profile: u32,
}

pub fn dx(tokens: &[u8], stage: u32) -> Result<ShaderBindings, Error> {
    if tokens.len() < 8 || !tokens.len().is_multiple_of(4) {
        return Err(Error {
            offset: 0,
            kind: ErrorKind::Framing,
        });
    }
    let program = crate::dx::parse(tokens, stage)?;
    let system = |index| {
        program
            .inputs
            .values()
            .flatten()
            .find_map(|d| {
                (d.semantic == program::Semantic::Usage(14, index)).then_some(u32::from(d.register))
            })
            .unwrap_or(u32::MAX)
    };
    let (vertex_id, instance_id) = (system(0), system(1));
    let pixel_profile = if stage == 1 {
        program::dx_pixel_profile(&program)
    } else {
        0
    };
    let bindings = program.dx.ok_or(Error {
        offset: 0,
        kind: ErrorKind::Version,
    })?;
    let direct = u32::from(bindings.root.is_none());
    Ok(ShaderBindings {
        constant_count: bindings.constants.len() as u32 * direct,
        resource_count: bindings.resources.len() as u32 * direct,
        storage_count: bindings.buffers.len() as u32 * direct,
        indexed_shapes: bindings.indexed_shapes * direct,
        root_bound: 1 - direct,
        pixel_profile,
        vertex_id,
        instance_id,
        primitive_id: system(3),
        comparisons: u32::from(bindings.comparisons),
        vertex_inputs: program.inputs.values().flatten().fold(0, |mask, d| {
            mask | if matches!(d.semantic, program::Semantic::TexCoord(_)) {
                1 << d.register
            } else {
                0
            }
        }),
        constants: std::array::from_fn(|n| {
            bindings
                .constants
                .get(n)
                .and_then(|entry| *entry)
                .unwrap_or([u32::MAX; 2])
        }),
        resources: std::array::from_fn(|n| {
            bindings.resources.get(n).map_or(
                ResourceBinding {
                    index: u32::MAX,
                    samplers: 0,
                    one_dimensional: 0,
                    access: 0,
                },
                |resource| ResourceBinding {
                    index: u32::from(resource.index),
                    samplers: u32::from(resource.samplers),
                    one_dimensional: u32::from(resource.one_dimensional),
                    access: resource.access & !crate::dx::RESOURCE_INDEXED,
                },
            )
        }),
    })
}
