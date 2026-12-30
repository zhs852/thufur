//! Pixel outputs run in the order the Metal fragment finishes: kill,
//! conditional color, fog, alpha test, then outputs.
use super::{Emitter, Linkage, failure};
use crate::bytecode::{Error, Opcode, Stage};
use crate::program::Semantic;
use rspirv::spirv::{
    BuiltIn, Decoration, ExecutionMode, ExecutionModel, GlslStd450Op as GLOp, StorageClass, Word,
};

pub(super) fn translate(e: &mut Emitter, linkage: &Linkage) -> Result<(), Error> {
    e.declare()?;
    let p = e.p;
    let procedure = e.b.type_function(e.t.void, []);
    let routines = e.routine_ids();
    let main = e.b.id();
    e.begin_routine(main, procedure)?;
    if p.stage == Stage::Vertex {
        vertex_inputs(e)?;
    } else {
        pixel_inputs(e, linkage)?;
    }
    e.body(&p.code[p.routines.main.clone()], &routines)?;
    if p.stage == Stage::Vertex {
        vertex_outputs(e, linkage)?;
    } else {
        pixel_outputs(e, linkage)?;
    }
    e.end_routine()?;
    e.subroutines(procedure, &routines)?;
    let interface = std::mem::take(&mut e.interface);
    if p.stage == Stage::Vertex {
        e.b.entry_point(ExecutionModel::Vertex, main, "main", interface);
    } else {
        e.b.entry_point(ExecutionModel::Fragment, main, "main", interface);
        e.b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
        if p.depth_written {
            e.b.execution_mode(main, ExecutionMode::DepthReplacing, []);
        }
    }
    Ok(())
}

fn varying(
    e: &mut Emitter,
    linkage: &Linkage,
    semantic: Semantic,
    class: StorageClass,
) -> Option<Word> {
    let location = linkage.location(semantic)?;
    let variable = e.interface(e.t.vec4, class);
    e.decorate(variable, Decoration::Location, &[location]);
    if linkage.flat && matches!(semantic, Semantic::Color(_)) {
        e.decorate(variable, Decoration::Flat, &[]);
    }
    Some(variable)
}

fn vertex_inputs(e: &mut Emitter) -> Result<(), Error> {
    let registers: Vec<u8> = e.p.inputs.keys().copied().collect();
    for r in registers {
        let variable = e.interface(e.t.vec4, StorageClass::Input);
        e.decorate(variable, Decoration::Location, &[u32::from(r)]);
        let value = e.load(e.t.vec4, variable)?;
        let at = e.int(i32::from(r));
        let pointer = e.chain(e.t.vec4, StorageClass::Private, e.r.inputs, &[at])?;
        e.store(pointer, value)?;
    }
    Ok(())
}

pub(super) fn output(e: &mut Emitter, r: u8) -> Result<Word, Error> {
    let at = e.int(i32::from(r));
    e.chain(e.t.vec4, StorageClass::Private, e.r.outputs, &[at])
}

fn vertex_outputs(e: &mut Emitter, linkage: &Linkage) -> Result<(), Error> {
    let p = e.p;
    let declarations: Vec<_> = p.outputs.values().flatten().copied().collect();
    if p.major == 2 {
        // Legacy colors and fog clamp unless the fixed pipeline passes them.
        let clamp = e.control_bits(3, super::VERTEX_CLAMP)?;
        let clamped: Vec<u8> = declarations
            .iter()
            .filter(|d| matches!(d.semantic, Semantic::Color(_) | Semantic::Fog))
            .map(|d| d.register)
            .collect();
        for r in clamped {
            let pointer = output(e, r)?;
            let value = e.load(e.t.vec4, pointer)?;
            let (zero, one) = (e.vec4([0.; 4]), e.vec4([1.; 4]));
            let saturated = e.glsl(e.t.vec4, GLOp::FClamp, &[value, zero, one])?;
            let clamp =
                e.b.composite_construct(e.t.bvec4, None, [clamp; 4])
                    .map_err(|_| failure())?;
            let value = e.select(e.t.vec4, clamp, saturated, value)?;
            e.store(pointer, value)?;
        }
    }
    for d in &declarations {
        if let Some(variable) = varying(e, linkage, d.semantic, StorageClass::Output) {
            let pointer = output(e, d.register)?;
            let value = e.load(e.t.vec4, pointer)?;
            e.store(variable, value)?;
        }
    }
    let position = declarations
        .iter()
        .find(|d| d.semantic == Semantic::Position)
        .ok_or_else(failure)?
        .register;
    let pointer = output(e, position)?;
    let position = e.load(e.t.vec4, pointer)?;
    let (position, clip) = e.vertex_fixed(linkage, position)?;
    // xy += clip.xy * w moves D3D9's pixel centers onto Vulkan's;
    // z = z * clip.z + w * clip.w folds a depth offset.
    let w = e.lane(e.t.float, position, 3)?;
    let w = e.splat(e.t.vec4, w)?;
    let (ones, zeros) = (e.vec4([1.; 4]), e.vec4([0.; 4]));
    let scale = e.shuffle(e.t.vec4, ones, clip, &[0, 1, 6, 3])?;
    let offset = e.shuffle(e.t.vec4, clip, zeros, &[0, 1, 3, 4])?;
    let offset =
        e.b.f_mul(e.t.vec4, None, offset, w)
            .map_err(|_| failure())?;
    let scaled =
        e.b.f_mul(e.t.vec4, None, position, scale)
            .map_err(|_| failure())?;
    let adapted =
        e.b.f_add(e.t.vec4, None, scaled, offset)
            .map_err(|_| failure())?;
    let builtin = e.builtin(e.t.vec4, StorageClass::Output, BuiltIn::Position);
    e.store(builtin, adapted)
}

fn pixel_inputs(e: &mut Emitter, linkage: &Linkage) -> Result<(), Error> {
    let p = e.p;
    if p.depth_written {
        let coord = e.coord()?;
        let z = e.lane(e.t.float, coord, 2)?;
        let z = e.splat(e.t.vec4, z)?;
        e.store(e.r.depth, z)?;
    }
    for (&r, declarations) in &p.inputs {
        let alpha = p.major == 2
            && declarations
                .iter()
                .any(|d| matches!(d.semantic, Semantic::Color(_)));
        let initial = e.vec4([0., 0., 0., f32::from(u8::from(alpha))]);
        let at = e.int(i32::from(r));
        let pointer = e.chain(e.t.vec4, StorageClass::Private, e.r.inputs, &[at])?;
        e.store(pointer, initial)?;
        for d in declarations {
            let Some(variable) = varying(e, linkage, d.semantic, StorageClass::Input) else {
                continue;
            };
            if d.centroid {
                e.decorate(variable, Decoration::Centroid, &[]);
            }
            let value = e.load(e.t.vec4, variable)?;
            e.masked_store(e.t.vec4, pointer, value, d.mask, None)?;
        }
    }
    e.point_sprite(linkage)
}

/// The alpha test: SVGA's comparison 1..8 of color 0's alpha against the
/// reference; 8, always, also stands for a disabled test.
fn alpha_test(e: &mut Emitter) -> Result<Word, Error> {
    let boolean = e.t.boolean;
    let color = e.load(e.t.vec4, e.r.colors[0])?;
    let alpha = e.lane(e.t.float, color, 3)?;
    let function = e.control(1)?;
    let reference = e.control(2)?;
    let reference =
        e.b.bitcast(e.t.float, None, reference)
            .map_err(|_| failure())?;
    let less = e.compare(boolean, 4, alpha, reference)?;
    let equal = e.compare(boolean, 2, alpha, reference)?;
    let greater = e.compare(boolean, 1, alpha, reference)?;
    let or = |e: &mut Emitter, a, b| e.b.logical_or(boolean, None, a, b).map_err(|_| failure());
    let less_equal = or(e, less, equal)?;
    let greater_equal = or(e, greater, equal)?;
    let not_equal =
        e.b.logical_not(boolean, None, equal)
            .map_err(|_| failure())?;
    let never = e.boolean(false);
    let mut passed = e.boolean(true);
    for (value, outcome) in [
        never,
        less,
        equal,
        less_equal,
        greater,
        not_equal,
        greater_equal,
    ]
    .into_iter()
    .enumerate()
    {
        let value = e.uint(value as u32 + 1);
        let chosen =
            e.b.i_equal(boolean, None, function, value)
                .map_err(|_| failure())?;
        passed = e.select(boolean, chosen, outcome, passed)?;
    }
    Ok(passed)
}

fn pixel_outputs(e: &mut Emitter, linkage: &Linkage) -> Result<(), Error> {
    let p = e.p;
    let boolean = e.t.boolean;
    if p.code.iter().any(|i| i.op == Opcode::TexKill) {
        let killed = e.load(boolean, e.r.killed)?;
        e.kill_when(killed)?;
    }
    if p.conditional_color {
        let colored = e.load(boolean, e.r.colored)?;
        let uncolored =
            e.b.logical_not(boolean, None, colored)
                .map_err(|_| failure())?;
        let drop_uncolored = e.control_bits(3, super::PIXEL_DISCARD_UNCOLORED)?;
        let drop_colored = e.control_bits(3, super::PIXEL_DISCARD_COLORED)?;
        let and =
            |e: &mut Emitter, a, b| e.b.logical_and(boolean, None, a, b).map_err(|_| failure());
        let first = and(e, uncolored, drop_uncolored)?;
        let second = and(e, colored, drop_colored)?;
        let dropped =
            e.b.logical_or(boolean, None, first, second)
                .map_err(|_| failure())?;
        e.kill_when(dropped)?;
    }
    e.fog(linkage)?;
    let clamp = e.control_bits(3, super::PIXEL_CLAMP)?;
    let color = e.load(e.t.vec4, e.r.colors[0])?;
    let (zero, one) = (e.vec4([0.; 4]), e.vec4([1.; 4]));
    let saturated = e.glsl(e.t.vec4, GLOp::FClamp, &[color, zero, one])?;
    let clamp =
        e.b.composite_construct(e.t.bvec4, None, [clamp; 4])
            .map_err(|_| failure())?;
    let color = e.select(e.t.vec4, clamp, saturated, color)?;
    e.store(e.r.colors[0], color)?;
    let passed = alpha_test(e)?;
    let failed =
        e.b.logical_not(boolean, None, passed)
            .map_err(|_| failure())?;
    e.kill_when(failed)?;
    for k in 0..4 {
        if p.color_mask & linkage.targets & (1 << k) == 0 {
            continue;
        }
        let variable = e.interface(e.t.vec4, StorageClass::Output);
        e.decorate(variable, Decoration::Location, &[k]);
        let value = e.load(e.t.vec4, e.r.colors[k as usize])?;
        e.store(variable, value)?;
    }
    if p.depth_written {
        let variable = e.builtin(e.t.float, StorageClass::Output, BuiltIn::FragDepth);
        let depth = e.load(e.t.vec4, e.r.depth)?;
        let depth = e.lane(e.t.float, depth, 0)?;
        let (zero, one) = (e.float(0.), e.float(1.));
        let depth = e.glsl(e.t.float, GLOp::FClamp, &[depth, zero, one])?;
        e.store(variable, depth)?;
    }
    Ok(())
}
