use crate::container;
use crate::entry::{Class, Element, Entry, Resource};
use crate::lower::{Lower, Shared};
use crate::module::{Constant, Definition, Instruction, Module};
use crate::tokens::{Components, Index, Operand, Writer, kind, op};
use crate::{Error, Result};
use std::collections::HashMap;
use thufur_driver_protocol::dx12::VIEW_SPACE;

const PIXEL: u32 = 0;
const VERTEX: u32 = 1;
const GEOMETRY: u32 = 2;
const HULL: u32 = 3;
const DOMAIN: u32 = 4;
const COMPUTE: u32 = 5;

struct Body {
    code: Vec<u32>,
    temporaries: u32,
    arrays: Vec<u32>,
    uses: Uses,
}

#[derive(Default)]
struct Uses {
    thread_id: bool,
    group_id: bool,
    thread_in_group: bool,
    thread_index: bool,
    coverage: bool,
    sample_index: bool,
    primitive: bool,
    gs_instance: bool,
    domain: bool,
    control_point_id: bool,
    inputs: bool,
    output_control_points: bool,
    indexed: Vec<(Signature, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signature {
    Inputs,
    Outputs,
    ControlPoints,
    Patch,
}

impl Uses {
    fn of(module: &Module, function: usize) -> Result<Self> {
        let mut uses = Self::default();
        let values = module
            .function_values
            .get(&function)
            .ok_or(Error::Malformed("function without values"))?;
        for block in &module.functions[function].blocks {
            for located in &block.instructions {
                let Instruction::Call { args, .. } = &located.instruction else {
                    continue;
                };
                let constant = |at: usize| {
                    args.get(at)
                        .and_then(|&id| match &values.get(id as usize)?.definition {
                            Definition::Constant(Constant::Int(number)) => Some(*number),
                            Definition::Constant(Constant::Null) => Some(0),
                            _ => None,
                        })
                };
                let number = constant(0);
                let signature = match number {
                    Some(4 | 87..=89) => Some(Signature::Inputs),
                    Some(5) => Some(Signature::Outputs),
                    Some(103) => Some(Signature::ControlPoints),
                    Some(104 | 106) => Some(Signature::Patch),
                    _ => None,
                };
                if let (Some(signature), Some(id), None) = (signature, constant(1), constant(2))
                    && !uses.indexed.contains(&(signature, id as u32))
                {
                    uses.indexed.push((signature, id as u32));
                }
                match number {
                    Some(4) => uses.inputs = true,
                    Some(90) => uses.sample_index = true,
                    Some(91) => uses.coverage = true,
                    Some(93) => uses.thread_id = true,
                    Some(94) => uses.group_id = true,
                    Some(95) => uses.thread_in_group = true,
                    Some(96) => uses.thread_index = true,
                    Some(100) => uses.gs_instance = true,
                    Some(103) => uses.output_control_points = true,
                    Some(105) => uses.domain = true,
                    Some(107) => uses.control_point_id = true,
                    Some(108) => uses.primitive = true,
                    _ => {}
                }
            }
        }
        Ok(uses)
    }
}

pub fn lower(part: &[u8]) -> Result<Vec<u32>> {
    let program = container::program(part)?;
    let module = Module::parse(program.bitcode)?;
    let entry = Entry::read(&module)?;
    let stage = program.kind;
    let mut shared = Shared::default();
    let first = match entry.function {
        Some(main) => {
            let index = function_index(&module, main)?;
            Some(body(&module, &entry, stage, index, false, &mut shared)?)
        }
        None if stage == HULL => None,
        None => return Err(Error::Malformed("no entry function")),
    };
    let patch = match entry.tessellation.patch_function {
        Some(function) if stage == HULL => {
            let index = function_index(&module, function)?;
            Some(body(&module, &entry, stage, index, true, &mut shared)?)
        }
        _ => None,
    };
    let mut out = Writer::default();
    out.words.extend([stage << 16 | 0x51, 0]);
    if stage == HULL {
        out.words.push(op::HS_DECLS | 1 << 24);
    }
    // Refactoring unless the program forbids it, and raw and structured buffers.
    let mut flags = u32::from(entry.flags & 2 == 0) | 1 << 3;
    if entry.early_depth {
        flags |= 1 << 2;
    }
    out.declare(op::DCL_GLOBAL_FLAGS, flags, None, &[]);
    for resource in entry.resources.iter().chain(&shared.heap) {
        declare_resource(resource, &mut out);
    }
    if shared.view {
        let words = Operand::new(
            kind::CONSTANT_BUFFER,
            Components::Swizzle(0xe4),
            vec![
                Index::Immediate(view_buffer(&entry)),
                Index::Immediate(0),
                Index::Immediate(0),
            ],
        );
        out.declare(op::DCL_CONSTANT_BUFFER, 0, Some(&words), &[1, VIEW_SPACE]);
    }
    if !shared.immediates.is_empty() {
        out.words.push(op::CUSTOM_DATA | 3 << 11);
        out.words.push(shared.immediates.len() as u32 + 2);
        out.words.extend(&shared.immediates);
    }
    for (memory, &global) in shared.memories.iter().enumerate() {
        let Definition::Global { value, .. } = module.value(global)?.definition else {
            return Err(Error::Malformed("group shared memory"));
        };
        let register = Operand::register(kind::SHARED, memory as u32, Components::None);
        out.declare(
            op::DCL_SHARED_RAW,
            0,
            Some(&register),
            &[module.scalars(value)? * 4],
        );
    }
    let domain = entry.tessellation.domain;
    match stage {
        GEOMETRY => declare_geometry(&entry, &mut out),
        HULL | DOMAIN => declare_tessellation(&entry, stage, &mut out),
        COMPUTE => {
            let group = entry
                .threads
                .ok_or(Error::Malformed("no thread group size"))?;
            out.declare(op::DCL_THREAD_GROUP, 0, None, &group);
        }
        _ => {}
    }
    // A hull shader without its own control point phase passes them through.
    if let Some(first) = first {
        if stage == HULL {
            out.words.push(op::HS_CONTROL_POINT_PHASE | 1 << 24);
        }
        declare_interface(&entry, stage, false, &first.uses, domain, &mut out);
        finish(first, &mut out);
    }
    if let Some(patch) = patch {
        out.words.push(op::HS_FORK_PHASE | 1 << 24);
        declare_interface(&entry, stage, true, &patch.uses, domain, &mut out);
        finish(patch, &mut out);
    }
    out.words[1] = out.words.len() as u32;
    Ok(out.words)
}

/// The range ID of the constant buffer that holds the view words, the first
/// the program's own leave free.
pub(crate) fn view_buffer(entry: &Entry) -> u32 {
    let taken =
        |id| (entry.resources.iter()).any(|r| r.class == Class::ConstantBuffer && r.id == id);
    (0..).find(|&id| !taken(id)).unwrap_or(0)
}

const NATIVE_LOW_PRECISION: u64 = 1 << 23;

fn function_index(module: &Module, value: u32) -> Result<usize> {
    match module.value(value)?.definition {
        Definition::Function(index) => Ok(index),
        _ => Err(Error::Malformed("entry point")),
    }
}

fn body(
    module: &Module,
    entry: &Entry,
    stage: u32,
    index: usize,
    in_patch_function: bool,
    shared: &mut Shared,
) -> Result<Body> {
    let values = module
        .function_values
        .get(&index)
        .ok_or(Error::Malformed("function without values"))?;
    let mut lower = Lower {
        module,
        entry,
        kind: stage,
        values,
        function: &module.functions[index],
        out: Writer::default(),
        shared,
        locations: HashMap::new(),
        next_lane: 0,
        arrays: Vec::new(),
        used: HashMap::new(),
        branching: None,
        stack: Vec::new(),
        in_patch_function,
        native16: entry.flags & NATIVE_LOW_PRECISION != 0,
    };
    lower.run()?;
    let mut code = lower.out.words;
    Ok(Body {
        temporaries: crate::registers::pack(&mut code, lower.next_lane.div_ceil(4))?,
        code,
        arrays: lower.arrays,
        uses: Uses::of(module, index)?,
    })
}

fn finish(body: Body, out: &mut Writer) {
    out.declare(op::DCL_TEMPS, 0, None, &[body.temporaries]);
    for (array, &count) in body.arrays.iter().enumerate() {
        out.declare(op::DCL_INDEXABLE_TEMP, 0, None, &[array as u32, count, 1]);
    }
    out.words.extend(body.code);
}

fn declare_resource(r: &Resource, out: &mut Writer) {
    let range = |file: u32, components: Components| {
        Operand::new(
            file,
            components,
            vec![
                Index::Immediate(r.id),
                Index::Immediate(r.lower),
                Index::Immediate(r.upper),
            ],
        )
    };
    let xyzw = Components::Swizzle(0xe4);
    let returned = r.returns * 0x1111;
    match r.class {
        Class::ConstantBuffer => out.declare(
            op::DCL_CONSTANT_BUFFER,
            0,
            Some(&range(kind::CONSTANT_BUFFER, xyzw)),
            &[r.size.div_ceil(16), r.space],
        ),
        Class::Sampler => out.declare(
            op::DCL_SAMPLER,
            u32::from(r.comparison),
            Some(&range(kind::SAMPLER, Components::None)),
            &[r.space],
        ),
        Class::ShaderResource => match r.shape {
            11 => out.declare(
                op::DCL_RESOURCE_RAW,
                0,
                Some(&range(kind::RESOURCE, Components::None)),
                &[r.space],
            ),
            12 => out.declare(
                op::DCL_RESOURCE_STRUCTURED,
                0,
                Some(&range(kind::RESOURCE, Components::None)),
                &[r.size, r.space],
            ),
            shape => out.declare(
                op::DCL_RESOURCE,
                dimension(shape) | r.samples << 5,
                Some(&range(kind::RESOURCE, xyzw)),
                &[returned, r.space],
            ),
        },
        Class::UnorderedAccess => {
            let coherent = u32::from(r.coherent) << 5;
            match r.shape {
                11 => out.declare(
                    op::DCL_UAV_RAW,
                    coherent,
                    Some(&range(kind::UAV, Components::None)),
                    &[r.space],
                ),
                12 => out.declare(
                    op::DCL_UAV_STRUCTURED,
                    coherent | u32::from(r.counter) << 12,
                    Some(&range(kind::UAV, Components::None)),
                    &[r.size, r.space],
                ),
                shape => out.declare(
                    op::DCL_UAV_TYPED,
                    dimension(shape) | coherent,
                    Some(&range(kind::UAV, Components::None)),
                    &[returned, r.space],
                ),
            }
        }
    }
}

pub(crate) fn dimension(shape: u32) -> u32 {
    match shape {
        1..=9 => shape + 1,
        11 => 11,
        12 => 12,
        _ => 1,
    }
}

fn declare_geometry(entry: &Entry, out: &mut Writer) {
    let g = &entry.geometry;
    out.declare(op::DCL_GS_INPUT, g.input, None, &[]);
    if g.instances > 1 {
        out.declare(op::DCL_GS_INSTANCES, 0, None, &[g.instances]);
    }
    out.declare(op::DCL_MAX_OUTPUT_VERTICES, 0, None, &[g.max_vertices]);
    for stream in (0..4).filter(|stream| g.stream_mask & (1 << stream) != 0) {
        let register = Operand::register(kind::STREAM, stream, Components::None);
        out.declare(op::DCL_STREAM, 0, Some(&register), &[]);
        out.declare(op::DCL_GS_OUTPUT_TOPOLOGY, g.topology, None, &[]);
        for element in entry.outputs.iter().filter(|e| e.stream == stream) {
            declare_output(element, GEOMETRY, 0, out);
        }
    }
}

fn declare_tessellation(entry: &Entry, stage: u32, out: &mut Writer) {
    let t = &entry.tessellation;
    out.declare(op::DCL_INPUT_CONTROL_POINTS, t.input_points, None, &[]);
    out.declare(op::DCL_TESS_DOMAIN, t.domain, None, &[]);
    if stage == HULL {
        out.declare(op::DCL_OUTPUT_CONTROL_POINTS, t.output_points, None, &[]);
        out.declare(op::DCL_TESS_PARTITIONING, t.partitioning, None, &[]);
        out.declare(op::DCL_TESS_OUTPUT_PRIMITIVE, t.primitive, None, &[]);
        out.declare(op::DCL_MAX_TESS_FACTOR, 0, None, &[t.max_factor_bits]);
    }
}

fn declare_interface(
    entry: &Entry,
    stage: u32,
    patch_function: bool,
    uses: &Uses,
    domain: u32,
    out: &mut Writer,
) {
    let system = |file: u32, components: Components, out: &mut Writer| {
        let register = Operand::new(file, components, Vec::new());
        out.declare(op::DCL_INPUT, 0, Some(&register), &[]);
    };
    let xyz = Components::Mask(7);
    if uses.thread_id {
        system(kind::THREAD_ID, xyz, out);
    }
    if uses.group_id {
        system(kind::GROUP_ID, xyz, out);
    }
    if uses.thread_in_group {
        system(kind::THREAD_ID_IN_GROUP, xyz, out);
    }
    if uses.thread_index {
        system(kind::THREAD_INDEX_IN_GROUP, Components::One, out);
    }
    if uses.coverage {
        system(kind::COVERAGE, Components::One, out);
    }
    if uses.primitive {
        system(kind::PRIMITIVE_ID, Components::One, out);
    }
    if uses.gs_instance {
        system(kind::GS_INSTANCE_ID, Components::One, out);
    }
    if uses.control_point_id {
        system(kind::OUTPUT_CONTROL_POINT_ID, Components::One, out);
    }
    if uses.domain {
        let lanes = if domain == 2 { 7 } else { 3 };
        system(kind::DOMAIN_POINT, Components::Mask(lanes), out);
    }
    match stage {
        PIXEL | VERTEX | GEOMETRY => {
            for element in &entry.inputs {
                declare_input(entry, element, stage, out);
            }
            if stage == PIXEL && uses.sample_index {
                let register =
                    Operand::register(kind::INPUT, entry.sample_index_row(), Components::Mask(1));
                out.declare(op::DCL_INPUT_PS_SGV, 1, Some(&register), &[system_name(12)]);
            }
        }
        // A patch function reads inputs only if it says so.
        HULL if !patch_function || uses.inputs => {
            let file = if patch_function {
                kind::INPUT_CONTROL_POINT
            } else {
                kind::INPUT
            };
            for element in &entry.inputs {
                declare_control_points(element, file, entry.tessellation.input_points, out);
            }
        }
        DOMAIN => {
            for element in &entry.inputs {
                declare_control_points(
                    element,
                    kind::INPUT_CONTROL_POINT,
                    entry.tessellation.input_points,
                    out,
                );
            }
            for element in &entry.patch {
                declare_patch(element, domain, op::DCL_INPUT, kind::PATCH_CONSTANT, out);
            }
        }
        _ => {}
    }
    if stage == HULL && uses.output_control_points {
        for element in &entry.outputs {
            declare_control_points(
                element,
                kind::OUTPUT_CONTROL_POINT,
                entry.tessellation.output_points,
                out,
            );
        }
    }
    if patch_function {
        for element in &entry.patch {
            declare_patch(element, domain, op::DCL_OUTPUT, kind::OUTPUT, out);
        }
    } else if stage != GEOMETRY {
        for element in &entry.outputs {
            declare_output(element, stage, 0, out);
        }
    }
    declare_ranges(entry, stage, patch_function, uses, out);
}

fn declare_ranges(entry: &Entry, stage: u32, patch_function: bool, uses: &Uses, out: &mut Writer) {
    let t = &entry.tessellation;
    for &(signature, id) in &uses.indexed {
        let elements = match signature {
            Signature::Inputs => &entry.inputs,
            Signature::Outputs | Signature::ControlPoints => &entry.outputs,
            Signature::Patch => &entry.patch,
        };
        let Some(element) = elements.iter().find(|e| e.id == id) else {
            continue;
        };
        if element.rows < 2 || element.start_row == u32::MAX {
            continue;
        }
        let row = Index::Immediate(element.start_row);
        let (file, indices) = match (signature, stage) {
            (Signature::Inputs, GEOMETRY) => (
                kind::INPUT,
                vec![Index::Immediate(input_vertices(entry.geometry.input)), row],
            ),
            (Signature::Inputs, HULL) if !patch_function => {
                (kind::INPUT, vec![Index::Immediate(t.input_points), row])
            }
            (Signature::Inputs, HULL | DOMAIN) => (
                kind::INPUT_CONTROL_POINT,
                vec![Index::Immediate(t.input_points), row],
            ),
            (Signature::ControlPoints, _) => (
                kind::OUTPUT_CONTROL_POINT,
                vec![Index::Immediate(t.output_points), row],
            ),
            (Signature::Inputs, _) => (kind::INPUT, vec![row]),
            (Signature::Patch, DOMAIN) => (kind::PATCH_CONSTANT, vec![row]),
            (Signature::Outputs | Signature::Patch, _) => (kind::OUTPUT, vec![row]),
        };
        let register = Operand::new(file, lanes(element), indices);
        out.declare(op::DCL_INDEX_RANGE, 0, Some(&register), &[element.rows]);
    }
}

/// The rows an element has registers for: a system value not given any has none.
fn rows(element: &Element) -> impl Iterator<Item = u32> + use<> {
    let (start, count) = if element.start_row == u32::MAX {
        (0, 0)
    } else {
        (element.start_row, element.rows)
    };
    start..start + count
}

fn lanes(element: &Element) -> Components {
    let columns = (1u32 << element.columns.min(4)) - 1;
    Components::Mask(columns.checked_shl(element.start_column).unwrap_or(0) & 15)
}

fn declare_input(entry: &Entry, element: &Element, stage: u32, out: &mut Writer) {
    let lanes = lanes(element);
    let name = system_name(element.semantic);
    for row in rows(element) {
        let register = if stage == GEOMETRY {
            Operand::new(
                kind::INPUT,
                lanes,
                vec![
                    Index::Immediate(input_vertices(entry.geometry.input)),
                    Index::Immediate(row),
                ],
            )
        } else {
            Operand::register(kind::INPUT, row, lanes)
        };
        match (stage, element.semantic) {
            (PIXEL, 3..=7) => out.declare(
                op::DCL_INPUT_PS_SIV,
                interpolation(element),
                Some(&register),
                &[name],
            ),
            (PIXEL, 10 | 12 | 13) => out.declare(
                op::DCL_INPUT_PS_SGV,
                element.interpolation,
                Some(&register),
                &[name],
            ),
            (PIXEL, _) => out.declare(
                op::DCL_INPUT_PS,
                interpolation(element),
                Some(&register),
                &[],
            ),
            (VERTEX, 1 | 2) => out.declare(op::DCL_INPUT_SGV, 0, Some(&register), &[name]),
            (GEOMETRY, 3) => out.declare(op::DCL_INPUT_SIV, 0, Some(&register), &[name]),
            _ => out.declare(op::DCL_INPUT, 0, Some(&register), &[]),
        }
    }
}

/// Undefined interpolation (from runtime DXBC conversion) defaults to DXC's choice.
fn interpolation(element: &Element) -> u32 {
    match (element.interpolation, element.semantic, element.float) {
        (0, 3, _) => 4,
        (0, 0 | 6 | 7, true) => 2,
        (0, 0, false) => 1,
        (mode, ..) => mode,
    }
}

fn input_vertices(primitive: u32) -> u32 {
    match primitive {
        6 => 4,
        7 => 6,
        other => other,
    }
}

fn declare_control_points(element: &Element, file: u32, count: u32, out: &mut Writer) {
    for row in rows(element) {
        let register = Operand::new(
            file,
            lanes(element),
            vec![Index::Immediate(count), Index::Immediate(row)],
        );
        let name = system_name(element.semantic);
        if element.semantic == 3 {
            out.declare(op::DCL_INPUT_SIV, 0, Some(&register), &[name]);
        } else {
            out.declare(op::DCL_INPUT, 0, Some(&register), &[]);
        }
    }
}

fn factor_name(semantic: u32, row: u32, domain: u32) -> u32 {
    match (semantic, domain) {
        (25, 1) => 21 + row,
        (25, 2) => 17 + row,
        (25, _) => 11 + row,
        (26, 2) => 20,
        (_, _) => 15 + row,
    }
}

fn declare_patch(element: &Element, domain: u32, opcode: u32, file: u32, out: &mut Writer) {
    for (row, register) in rows(element).enumerate() {
        let operand = Operand::register(file, register, lanes(element));
        if matches!(element.semantic, 25 | 26) {
            let name = factor_name(element.semantic, element.index + row as u32, domain);
            out.declare(opcode + 2, 0, Some(&operand), &[name]);
        } else {
            out.declare(opcode, 0, Some(&operand), &[]);
        }
    }
}

fn declare_output(element: &Element, stage: u32, control: u32, out: &mut Writer) {
    let single = |file: u32, out: &mut Writer| {
        let register = Operand::new(file, Components::One, Vec::new());
        out.declare(op::DCL_OUTPUT, control, Some(&register), &[]);
    };
    match element.semantic {
        14 => return single(kind::OUTPUT_COVERAGE, out),
        17 => return single(kind::OUTPUT_DEPTH, out),
        18 => return single(kind::OUTPUT_DEPTH_LE, out),
        19 => return single(kind::OUTPUT_DEPTH_GE, out),
        _ => {}
    }
    let name = system_name(element.semantic);
    for row in rows(element) {
        let register = Operand::register(kind::OUTPUT, row, lanes(element));
        match element.semantic {
            3..=7 if stage != PIXEL => {
                out.declare(op::DCL_OUTPUT_SIV, control, Some(&register), &[name]);
            }
            10 if stage == GEOMETRY => {
                out.declare(op::DCL_OUTPUT_SGV, control, Some(&register), &[name]);
            }
            _ => out.declare(op::DCL_OUTPUT, control, Some(&register), &[]),
        }
    }
}

fn system_name(semantic: u32) -> u32 {
    match semantic {
        1 => 6,
        2 => 8,
        3 => 1,
        4 => 4,
        5 => 5,
        6 => 2,
        7 => 3,
        10 => 7,
        12 => 10,
        13 => 9,
        _ => 0,
    }
}
