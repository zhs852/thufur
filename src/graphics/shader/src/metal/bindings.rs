//! DX resources and samplers share an argument table, not texture-unit pairs.
use super::textures::{load_only, texture_type};
use crate::bytecode::{DX_SAMPLER_SHIFT, Error, Instruction};
use crate::program::Program;
use std::fmt::Write;

pub(super) fn arguments(p: &Program, plain: &mut String, bound: &mut String, args: &mut String) {
    if p.dx.as_ref().is_some_and(|b| !b.resources.is_empty()) {
        plain.push_str(", constant MetalDXBindings &thufur_dx");
        bound.push_str(", constant MetalDXBindings &thufur_dx [[buffer(9)]]");
        args.push_str(", thufur_dx");
    }
}

pub(super) fn member(p: &Program, name: &str) -> String {
    if super::heap::root(p).is_some() {
        format!("thufur_dx.{name}()")
    } else {
        format!("thufur_dx.{name}")
    }
}

pub(super) fn resource_params(p: &Program, resource: &str) -> String {
    if super::heap::root(p).is_some() {
        format!("thufur_dx.resource({resource})")
    } else {
        format!("thufur_dx.params->resources[{resource}]")
    }
}

pub(super) fn sampler_state(p: &Program, unit: &str) -> String {
    if super::heap::root(p).is_some() {
        format!("thufur_dx.sampler_state({unit})")
    } else {
        format!("thufur_dx.params->samplers[{unit}]")
    }
}

/// Whether a resource also binds as a depth texture: a plain 2D image that a
/// level-zero comparison samples, which a depth format answers in hardware.
pub(super) fn compared(p: &Program, resource: usize) -> bool {
    let Some(dx) = p.dx.as_ref() else {
        return false;
    };
    super::heap::root(p).is_none()
        && dx.indexed_shapes == 0
        && p.sampler_types[resource] == 2
        && !dx.resources[resource].one_dimensional
        && p.code.iter().any(|i| compares(p, i, resource))
}

pub(super) fn compares(p: &Program, i: &Instruction, resource: usize) -> bool {
    i.op == crate::bytecode::Opcode::TexLdl
        && i.token & crate::bytecode::COMPARISON != 0
        && i.operands[2].index() == resource
        && i.operands[2].relative.is_none()
        && i.sampler_relative.is_none()
        && i.texel_offset == [0; 3]
        && p.dx.is_some()
}

pub(super) fn declarations(p: &Program, text: &mut String) {
    if let Some(root) = super::heap::root(p) {
        super::heap::resources(p, root, text);
        return;
    }
    if p.dx.as_ref().is_none_or(|b| b.resources.is_empty()) {
        return;
    }
    text.push_str("struct MetalDXResource { uint flags, elements, shadow, reserved; };\nstruct MetalDXSampler { uint4 state; float bias; uint addressW, shadow; float minLod, maxLod; uint anisotropy, hardware, reserved; };\n");
    writeln!(
        text,
        "struct MetalDXParams {{ MetalDXResource resources[{}]; MetalDXSampler samplers[16]; float4 borders[{}]; }};",
        p.dx.as_ref().unwrap().resources.len(),
        p.dx.as_ref().unwrap().resources.iter().map(|r| r.samplers.count_ones()).sum::<u32>().max(1)
    )
    .unwrap();
    text.push_str("struct MetalDXBindings { constant MetalDXParams *params [[id(0)]];\n");
    let mut next = 1;
    let mut samplers = 0;
    for (resource, binding) in p.dx.as_ref().unwrap().resources.iter().enumerate() {
        let texture = texture_type(p, resource as u8);
        writeln!(text, "{texture} t{resource} [[id({next})]];").unwrap();
        next += 1;
        if !load_only(p, resource as u8) {
            let kind = match p.sampler_types[resource] {
                3 | 5 | crate::bytecode::TEXTURE_CUBE_ARRAY => "2d_array",
                4 => "3d",
                _ => "2d",
            };
            writeln!(
                text,
                "texture{kind}<float> coverage{resource} [[id({next})]];"
            )
            .unwrap();
            next += 1;
        }
        if compared(p, resource) {
            writeln!(text, "depth2d<float> compared{resource} [[id({next})]];").unwrap();
            next += 1;
        }
        samplers |= binding.samplers;
    }
    super::indexing::declarations(p, text, &mut next);
    for sampler in 0..16 {
        if samplers & (1 << sampler) != 0 {
            writeln!(text, "sampler s{sampler} [[id({next})]];").unwrap();
            next += 1;
        }
    }
    text.push_str("};\n");
}

pub(super) fn border(p: &Program, resource: usize, sampler: usize) -> String {
    if super::heap::root(p).is_some() {
        return format!("{}.border", sampler_state(p, &sampler.to_string()));
    }
    let resources = &p.dx.as_ref().unwrap().resources;
    let base = resources[..resource]
        .iter()
        .map(|r| r.samplers.count_ones())
        .sum::<u32>();
    let index = base + (resources[resource].samplers & ((1 << sampler) - 1)).count_ones();
    format!("thufur_dx.params->borders[{index}]")
}

pub(super) struct Sampler {
    pub unit: String,
    pub sampling: String,
    pub border: String,
}

pub(super) fn sampler(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
    selected: &super::indexing::Resource,
) -> Result<Sampler, Error> {
    let base = ((i.token >> DX_SAMPLER_SHIFT) & 15) as usize;
    let resource = i.operands[2].index();
    if super::heap::root(p).is_some() {
        // An array's sampler: its range and the element a register holds,
        // packed as the heap's records resolve them.
        if let Some(relative) = i.sampler_relative {
            let value = super::instructions::source(p, relative, true)?;
            let unit = format!("sampler{at}");
            writeln!(
                text,
                "uint {unit} = {}u << {}u | min(as_type<uint4>({value}).x, 0xffffffu);",
                base + 1,
                crate::dx::root::ELEMENT_BITS
            )
            .unwrap();
            return Ok(Sampler {
                sampling: format!("thufur_dx.sampler_at({unit})"),
                border: format!("{}.border", sampler_state(p, &unit)),
                unit,
            });
        }
        return Ok(Sampler {
            unit: base.to_string(),
            sampling: member(p, &format!("s{base}")),
            border: border(p, resource, base),
        });
    }
    let Some(relative) = i.sampler_relative else {
        return Ok(Sampler {
            unit: base.to_string(),
            sampling: format!("thufur_dx.s{base}"),
            border: if selected.indexed {
                let mask = p.dx.as_ref().unwrap().resources[0].samplers;
                format!(
                    "thufur_dx.params->borders[{} * {}u + {}u]",
                    selected.index,
                    mask.count_ones(),
                    (mask & ((1 << base) - 1)).count_ones()
                )
            } else {
                border(p, resource, base)
            },
        });
    };
    let value = super::instructions::source(p, relative, true)?;
    let unit = format!("sampler{at}");
    writeln!(text, "uint {unit} = ({base}u + as_type<uint4>({value}).x) & 15u;\nconst sampler samplers{at}[16] = {{").unwrap();
    for slot in 0..16 {
        write!(text, "thufur_dx.s{slot},").unwrap();
    }
    text.push_str("};\n");
    let first = p.dx.as_ref().unwrap().resources[..resource]
        .iter()
        .map(|r| r.samplers.count_ones())
        .sum::<u32>();
    Ok(Sampler {
        sampling: format!("samplers{at}[{unit}]"),
        border: if selected.indexed {
            format!(
                "thufur_dx.params->borders[{} * 16u + {unit}]",
                selected.index
            )
        } else {
            format!("thufur_dx.params->borders[{first}u + {unit}]")
        },
        unit,
    })
}
