use super::points::Points;
use super::{
    Captured, Emitted, Interface, capture_variables, output_variables, store_captures,
    store_outputs, vertex_stream,
};
use crate::bytecode::{Error, Instruction};
use crate::spirv::{Emitter, Linkage, failure};
use rspirv::spirv::{self, BuiltIn, ExecutionMode, ExecutionModel, StorageClass, Word};

#[derive(Default)]
pub(super) struct State {
    inputs: Points,
    emitted: Vec<Emitted>,
    captured: Vec<Captured>,
    raster: u32,
    /// Whether the shader emits on streams other than 0.
    streams: bool,
}

pub(super) fn declare(
    e: &mut Emitter,
    linkage: &Linkage,
    interface: &Interface,
) -> Result<(), Error> {
    let p = e.p;
    let g = &p.dx.as_ref().ok_or_else(failure)?.geometry;
    let raster = interface.raster;
    let streams = g.streams() & !1 != 0;
    if raster >= 4 || g.streams() & 1 << raster == 0 {
        return Err(failure());
    }
    e.b.capability(spirv::Capability::Geometry);
    if streams {
        e.b.capability(spirv::Capability::GeometryStreams);
    }
    let vertices = g.input_vertices();
    if vertices == 0 {
        return Err(failure());
    }
    let inputs = Points::new(e, vertices, super::extent(&p.inputs));
    let emitted = output_variables(e, linkage, &g.raster_outputs(p.major, raster)?)?;
    let captured = capture_variables(e, linkage, interface)?;
    e.dx.geometry = State {
        inputs,
        emitted,
        captured,
        raster,
        streams,
    };
    Ok(())
}

pub(super) fn inputs(e: &mut Emitter) -> Result<(), Error> {
    let inputs = e.dx.geometry.inputs;
    let registers = e.p.inputs.keys().map(|&r| u32::from(r));
    inputs.fill(e, registers, inputs.count)
}

pub(super) fn entry(
    e: &mut Emitter,
    main: Word,
    interface: Vec<Word>,
    captured: bool,
) -> Result<(), Error> {
    let g = &e.p.dx.as_ref().ok_or_else(failure)?.geometry;
    let input = match g.input {
        1 => ExecutionMode::InputPoints,
        2 => ExecutionMode::InputLines,
        3 => ExecutionMode::Triangles,
        6 => ExecutionMode::InputLinesAdjacency,
        7 => ExecutionMode::InputTrianglesAdjacency,
        _ => return Err(failure()),
    };
    let output = match g.output {
        1 => ExecutionMode::OutputPoints,
        3 => ExecutionMode::OutputLineStrip,
        5 => ExecutionMode::OutputTriangleStrip,
        _ => return Err(failure()),
    };
    let (vertices, instances) = (g.vertices, g.instances());
    e.b.entry_point(ExecutionModel::Geometry, main, "main", interface);
    e.b.execution_mode(main, input, []);
    e.b.execution_mode(main, output, []);
    e.b.execution_mode(main, ExecutionMode::OutputVertices, [vertices]);
    e.b.execution_mode(main, ExecutionMode::Invocations, [instances]);
    if captured {
        e.b.execution_mode(main, ExecutionMode::Xfb, []);
    }
    Ok(())
}

impl Emitter<'_> {
    pub(in crate::spirv) fn geometry_input(&mut self, index: usize) -> Result<Word, Error> {
        let inputs = self.dx.geometry.inputs;
        inputs.read(self, index)
    }

    pub(in crate::spirv) fn geometry_input_load(
        &mut self,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let inputs = self.dx.geometry.inputs;
        inputs.load(self, sources)
    }

    /// The primitive's ID or, for index 1, the invocation's, as bits: a
    /// geometry shader's instance or a hull shader's control point.
    pub(in crate::spirv) fn primitive_input(&mut self, index: usize) -> Result<Word, Error> {
        let variable = self.stage_id(index)?;
        let value = self.load(self.t.int, variable)?;
        let value = self
            .b
            .bitcast(self.t.float, None, value)
            .map_err(|_| failure())?;
        self.splat(self.t.vec4, value)
    }

    pub(in crate::spirv) fn stage_id(&mut self, index: usize) -> Result<Word, Error> {
        if let Some(variable) = *self.dx.ids.get(index).ok_or_else(failure)? {
            return Ok(variable);
        }
        let builtin = if index == 0 {
            BuiltIn::PrimitiveId
        } else {
            BuiltIn::InvocationId
        };
        let variable = self.builtin(self.t.int, StorageClass::Input, builtin);
        self.dx.ids[index] = Some(variable);
        Ok(variable)
    }

    pub(in crate::spirv) fn geometry_emit(&mut self, i: &Instruction) -> Result<(), Error> {
        let stream = i.operands[0].token;
        let State {
            raster, streams, ..
        } = self.dx.geometry;
        let vertex = self.uint(vertex_stream(stream, raster));
        if i.op == crate::bytecode::Opcode::Cut {
            return if streams {
                self.b.end_stream_primitive(vertex)
            } else {
                self.b.end_primitive()
            }
            .map_err(|_| failure());
        }
        if stream == raster {
            let emitted = std::mem::take(&mut self.dx.geometry.emitted);
            store_outputs(self, &emitted)?;
            self.dx.geometry.emitted = emitted;
        }
        let captured = std::mem::take(&mut self.dx.geometry.captured);
        let stored = store_captures(self, &captured, stream);
        self.dx.geometry.captured = captured;
        stored?;
        if streams {
            self.b.emit_stream_vertex(vertex)
        } else {
            self.b.emit_vertex()
        }
        .map_err(|_| failure())
    }
}
