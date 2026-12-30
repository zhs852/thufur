use super::points::Points;
use super::{Interface, output_register};
use crate::bytecode::{
    CONTROL_POINT_INPUT, CONTROL_POINT_OUTPUT, Error, Instruction, Operand as Register,
    PATCH_CONSTANT, Stage,
};
use crate::dx::tessellation::{PhaseKind, Tessellation};
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{self, BuiltIn, Decoration, ExecutionMode, ExecutionModel, StorageClass, Word};
use std::collections::BTreeMap;

const PATCH_REGISTERS: u32 = 32;
/// The length of a control or evaluation shader's per-point inputs, as
/// glslang sizes them.
const MAX_POINTS: u32 = 32;

#[derive(Default)]
pub(super) struct State {
    /// The control points read: the patch's, and in a hull shader's fork
    /// and join phases those the control-point phase wrote.
    inputs: Points,
    registers: u32,
    outputs: Points,
    written: BTreeMap<u32, Word>,
    patch: Word,
    instance: Word,
    coord: Option<Word>,
}

fn tessellation<'a>(e: &Emitter<'a>) -> Result<&'a Tessellation, Error> {
    Ok(&e.p.dx.as_ref().ok_or_else(failure)?.tessellation)
}

fn written(e: &Emitter, interface: &Interface) -> Result<Vec<u32>, Error> {
    let t = tessellation(e)?;
    Ok(if control_phase(t).is_some() {
        e.p.outputs.keys().map(|&r| u32::from(r)).collect()
    } else {
        (0..32).filter(|r| interface.points & 1 << r != 0).collect()
    })
}

fn control_phase(t: &Tessellation) -> Option<usize> {
    t.phases
        .iter()
        .find(|p| p.kind == PhaseKind::ControlPoint)
        .map(|p| p.label)
}

pub(super) fn declare(e: &mut Emitter, interface: &Interface) -> Result<(), Error> {
    let p = e.p;
    let t = tessellation(e)?;
    e.b.capability(spirv::Capability::Tessellation);
    let mut registers = p.inputs.keys().fold(0u32, |mask, &r| mask | 1 << r);
    // A hull shader with no control-point phase need not declare the
    // registers it forwards unchanged to the domain shader.
    if p.stage == Stage::Hull && control_phase(t).is_none() {
        registers |= interface.points;
    }
    let inputs = Points::new(e, t.input_points, (32 - registers.leading_zeros()).max(1));
    let zero = e.vec4([0.; 4]);
    let length = e.uint(PATCH_REGISTERS);
    let array = e.b.type_array(e.t.vec4, length);
    let initial =
        e.b.constant_composite(array, vec![zero; PATCH_REGISTERS as usize]);
    let patch = e.private(array, initial);
    let first = e.uint(0);
    let instance = e.private(e.t.uint, first);
    let mut state = State {
        inputs,
        registers,
        patch,
        instance,
        ..State::default()
    };
    if p.stage == Stage::Hull {
        let registers = written(e, interface)?;
        let length = e.uint(t.output_points);
        let array = e.b.type_array(e.t.vec4, length);
        for &register in &registers {
            let variable = e.interface(array, StorageClass::Output);
            e.decorate(variable, Decoration::Location, &[register]);
            state.written.insert(register, variable);
        }
        let count = registers.last().map_or(1, |r| r + 1);
        state.outputs = Points::new(e, t.output_points, count);
    }
    e.dx.tessellation = state;
    Ok(())
}

pub(super) fn inputs(e: &mut Emitter) -> Result<(), Error> {
    let State {
        inputs,
        registers,
        patch,
        ..
    } = e.dx.tessellation;
    inputs.fill(e, (0..32).filter(|r| registers & 1 << r != 0), MAX_POINTS)?;
    if e.p.stage != Stage::Domain {
        return Ok(());
    }
    let mut registers: Vec<u32> = tessellation(e)?
        .patch_inputs
        .iter()
        .map(|d| u32::from(d.register))
        .collect();
    registers.dedup();
    for register in registers {
        let variable = e.interface(e.t.vec4, StorageClass::Input);
        e.decorate(variable, Decoration::Location, &[register]);
        e.decorate(variable, Decoration::Patch, &[]);
        let value = e.load(e.t.vec4, variable)?;
        let at = e.int(register as i32);
        let pointer = e.chain(e.t.vec4, StorageClass::Private, patch, &[at])?;
        e.store(pointer, value)?;
    }
    Ok(())
}

pub(super) fn hull(e: &mut Emitter, routines: &BTreeMap<usize, Word>) -> Result<(), Error> {
    let t = tessellation(e)?;
    inputs(e)?;
    let invocation = e.stage_id(1)?;
    let point = e.load(e.t.int, invocation)?;
    let State {
        inputs, outputs, ..
    } = e.dx.tessellation;
    let written = e.dx.tessellation.written.clone();
    let control = control_phase(t);
    if let Some(label) = control {
        call(e, routines, label)?;
    }
    for (&register, &variable) in &written {
        let value = match control {
            Some(_) => output_register(e, register)?,
            None => inputs.at(e, point, register)?,
        };
        let pointer = e.chain(e.t.vec4, StorageClass::Output, variable, &[point])?;
        e.store(pointer, value)?;
    }
    let (workgroup, invocation, none) = (e.uint(2), e.uint(4), e.uint(0));
    e.b.control_barrier(workgroup, invocation, none)
        .map_err(|_| failure())?;
    let first = e.int(0);
    let leader =
        e.b.i_equal(e.t.boolean, None, point, first)
            .map_err(|_| failure())?;
    e.when(leader, |e| {
        let length = e.uint(t.output_points);
        let array = e.b.type_array(e.t.vec4, length);
        for (&register, &variable) in &written {
            let values = e.load(array, variable)?;
            for point in 0..t.output_points {
                let value = e.lane(e.t.vec4, values, point)?;
                outputs.store(e, point, register, value)?;
            }
        }
        let instance = e.dx.tessellation.instance;
        for phase in t
            .phases
            .iter()
            .filter(|p| p.kind != PhaseKind::ControlPoint)
        {
            for k in 0..phase.instances {
                let k = e.uint(k);
                e.store(instance, k)?;
                call(e, routines, phase.label)?;
            }
        }
        patch_outputs(e, t)
    })
}

fn call(e: &mut Emitter, routines: &BTreeMap<usize, Word>, label: usize) -> Result<(), Error> {
    let function = *routines.get(&label).ok_or_else(failure)?;
    e.b.function_call(e.t.void, None, function, [])
        .map_err(|_| failure())?;
    Ok(())
}

fn patch_outputs(e: &mut Emitter, t: &Tessellation) -> Result<(), Error> {
    let patch = e.dx.tessellation.patch;
    let mut registers: Vec<u8> = t.patch_outputs.iter().map(|d| d.register).collect();
    registers.sort_unstable();
    registers.dedup();
    for register in registers {
        let at = e.int(i32::from(register));
        let pointer = e.chain(e.t.vec4, StorageClass::Private, patch, &[at])?;
        let value = e.load(e.t.vec4, pointer)?;
        let variable = e.interface(e.t.vec4, StorageClass::Output);
        e.decorate(variable, Decoration::Location, &[u32::from(register)]);
        e.decorate(variable, Decoration::Patch, &[]);
        e.store(variable, value)?;
    }
    let mut levels = [None, None];
    for d in &t.patch_outputs {
        // D3D's edges and insides are in Vulkan's order; a line's density
        // counts its lines, Vulkan's first outer level.
        let (inner, level) = match (t.domain, d.semantic) {
            (3, s @ 11..=14) => (false, s - 11),
            (3, s @ 15..=16) => (true, s - 15),
            (2, s @ 17..=19) => (false, s - 17),
            (2, 20) => (true, 0),
            (1, 22) => (false, 0),
            (1, 21) => (false, 1),
            (_, 0) => continue,
            _ => return Err(failure()),
        };
        let variable = match levels[usize::from(inner)] {
            Some(variable) => variable,
            None => {
                let (count, builtin) = if inner {
                    (2, BuiltIn::TessLevelInner)
                } else {
                    (4, BuiltIn::TessLevelOuter)
                };
                let count = e.uint(count);
                let array = e.b.type_array(e.t.float, count);
                let variable = e.builtin(array, StorageClass::Output, builtin);
                e.decorate(variable, Decoration::Patch, &[]);
                levels[usize::from(inner)] = Some(variable);
                variable
            }
        };
        let at = e.int(i32::from(d.register));
        let pointer = e.chain(e.t.vec4, StorageClass::Private, patch, &[at])?;
        let value = e.load(e.t.vec4, pointer)?;
        let mut value = e.lane(e.t.float, value, d.mask.trailing_zeros().min(3))?;
        // Keep a NaN, which culls the patch.
        if let Some(maximum) = t.maximum {
            let maximum = e.float(maximum);
            let above =
                e.b.f_ord_greater_than(e.t.boolean, None, value, maximum)
                    .map_err(|_| failure())?;
            value = e.select(e.t.float, above, maximum, value)?;
        }
        let at = e.int(i32::from(level));
        let pointer = e.chain(e.t.float, StorageClass::Output, variable, &[at])?;
        e.store(pointer, value)?;
    }
    Ok(())
}

pub(super) fn entry(
    e: &mut Emitter,
    main: Word,
    interface: Vec<Word>,
    captured: bool,
) -> Result<(), Error> {
    let t = tessellation(e)?;
    let domain = match t.domain {
        1 => ExecutionMode::Isolines,
        2 => ExecutionMode::Triangles,
        3 => ExecutionMode::Quads,
        _ => return Err(failure()),
    };
    if e.p.stage == Stage::Domain {
        e.b.entry_point(
            ExecutionModel::TessellationEvaluation,
            main,
            "main",
            interface,
        );
        e.b.execution_mode(main, domain, []);
        if captured {
            e.b.execution_mode(main, ExecutionMode::Xfb, []);
        }
        return Ok(());
    }
    let spacing = match t.partitioning {
        // Power-of-two rounding belongs to the hull shader (D3D11.3 §11.7.7.1).
        1 | 2 => ExecutionMode::SpacingEqual,
        3 => ExecutionMode::SpacingFractionalOdd,
        4 => ExecutionMode::SpacingFractionalEven,
        _ => return Err(failure()),
    };
    e.b.entry_point(ExecutionModel::TessellationControl, main, "main", interface);
    e.b.execution_mode(main, domain, []);
    e.b.execution_mode(main, spacing, []);
    e.b.execution_mode(main, ExecutionMode::OutputVertices, [t.output_points]);
    match t.output {
        1 => e.b.execution_mode(main, ExecutionMode::PointMode, []),
        2 => {}
        3 => e.b.execution_mode(main, ExecutionMode::VertexOrderCw, []),
        4 => e.b.execution_mode(main, ExecutionMode::VertexOrderCcw, []),
        _ => return Err(failure()),
    }
    Ok(())
}

impl Emitter<'_> {
    pub(in crate::spirv) fn tessellation_input(&mut self, a: Register) -> Result<Word, Error> {
        let State {
            inputs,
            outputs,
            patch,
            instance,
            ..
        } = self.dx.tessellation;
        let index = a.index();
        match a.kind() {
            CONTROL_POINT_INPUT => inputs.read(self, index),
            CONTROL_POINT_OUTPUT => outputs.read(self, index),
            PATCH_CONSTANT => {
                let range = self.patch_range(a, 27)?;
                let (at, inside) = self.patch_index(a, range)?;
                let pointer = self.chain(self.t.vec4, StorageClass::Private, patch, &[at])?;
                let value = self.load(self.t.vec4, pointer)?;
                let zero = self.vec4([0.; 4]);
                let inside = self.splat(self.t.bvec4, inside)?;
                self.select(self.t.vec4, inside, value, zero)
            }
            _ => match index {
                0 => self.primitive_input(1),
                1 | 2 => {
                    let value = self.load(self.t.uint, instance)?;
                    let value = self
                        .b
                        .bitcast(self.t.float, None, value)
                        .map_err(|_| failure())?;
                    self.splat(self.t.vec4, value)
                }
                3 => {
                    let vec3 = self.t.vec3;
                    let coord = match self.dx.tessellation.coord {
                        Some(coord) => coord,
                        None => {
                            let coord = self.builtin(vec3, StorageClass::Input, BuiltIn::TessCoord);
                            self.dx.tessellation.coord = Some(coord);
                            coord
                        }
                    };
                    let value = self.load(vec3, coord)?;
                    let zero = self.vec4([0.; 4]);
                    self.shuffle(self.t.vec4, value, zero, &[0, 1, 2, 3])
                }
                _ => Err(failure()),
            },
        }
    }

    fn patch_index(
        &mut self,
        a: Register,
        range: std::ops::Range<u8>,
    ) -> Result<(Word, Word), Error> {
        let mut at = self.int(a.index() as i32);
        if let Some(token) = a.relative {
            let value = self.source(Register::from(token))?;
            let x = self.lane(self.t.float, value, 0)?;
            let x = self.b.bitcast(self.t.int, None, x).map_err(|_| failure())?;
            at = self
                .b
                .i_add(self.t.int, None, at, x)
                .map_err(|_| failure())?;
        }
        let (start, end) = (self.int(range.start.into()), self.int(range.end.into()));
        let low = self
            .b
            .s_greater_than_equal(self.t.boolean, None, at, start)
            .map_err(|_| failure())?;
        let high = self
            .b
            .s_less_than(self.t.boolean, None, at, end)
            .map_err(|_| failure())?;
        let inside = self
            .b
            .logical_and(self.t.boolean, None, low, high)
            .map_err(|_| failure())?;
        let last = self.int(i32::from(range.end) - 1);
        let at = self.glsl(self.t.int, spirv::GlslStd450Op::SClamp, &[at, start, last])?;
        Ok((at, inside))
    }

    fn patch_range(&self, a: Register, bank: u32) -> Result<std::ops::Range<u8>, Error> {
        let index = a.index() as u8;
        let range = match a.relative {
            Some(_) => tessellation(self)?
                .range(None, bank, u32::from(index))
                .ok_or_else(failure)?,
            None => index..index + 1,
        };
        if u32::from(range.end) > PATCH_REGISTERS {
            return Err(failure());
        }
        Ok(range)
    }

    pub(in crate::spirv) fn patch_write(
        &mut self,
        a: Register,
        value: Word,
        guard: Option<Word>,
    ) -> Result<(), Error> {
        let patch = self.dx.tessellation.patch;
        let range = self.patch_range(a, 2)?;
        let (at, inside) = self.patch_index(a, range)?;
        self.when(inside, |e| {
            let pointer = e.chain(e.t.vec4, StorageClass::Private, patch, &[at])?;
            e.masked_store(e.t.vec4, pointer, value, a.mask(), guard)
        })
    }

    pub(in crate::spirv) fn control_point_load(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let State {
            inputs, outputs, ..
        } = self.dx.tessellation;
        let points = if i.operands[4].kind() == CONTROL_POINT_INPUT {
            inputs
        } else {
            outputs
        };
        points.load(self, sources)
    }
}
