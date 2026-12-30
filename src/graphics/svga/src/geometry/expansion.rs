use std::ffi::CStr;

#[repr(C)]
pub struct Input {
    pub vertices: u32,
    pub step: u32,
    pub input: u32,
    pub output: u32,
    pub maximum: u32,
    pub attribute_bytes: u32,
    pub vertex_bytes: u32,
    pub output_bytes: u32,
    pub source: u32,
    pub instances: u32,
    /// Bytes in one raw source vertex and one raw emitted vertex.
    pub source_stride: u32,
    pub output_stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Plan {
    pub primitives: u32,
    pub width: u32,
    pub emitted: u32,
    pub vertices: u32,
    pub bytes: u64,
    pub invocations: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Attributes,
    Fetch,
    Primitives,
}

pub fn plan(p: Input) -> Result<Plan, &'static CStr> {
    let source = match p.source {
        0 => Source::Attributes,
        1 => Source::Fetch,
        2 => Source::Primitives,
        _ => return Err(c"invalid geometry input source"),
    };
    let input = match p.input {
        1 => 1,
        2 => 2,
        3 => 3,
        6 => 4,
        7 => 6,
        _ => 0,
    };
    let width = match p.output {
        1 => 1,
        3 => 2,
        5 => 3,
        _ => 0,
    };
    if input == 0
        || width == 0
        || !matches!(p.step, 3 | 6)
        || input > p.step
        || p.vertices == 0
        || source != Source::Primitives && p.vertices > crate::draw::VERTICES
        || !p.vertices.is_multiple_of(p.step)
        || !(1..=1024).contains(&p.maximum)
        || !(1..=32).contains(&p.instances)
        || p.maximum * p.instances > 1024
        || p.attribute_bytes > crate::draw::ATTRIBUTES as u32 * 16
        || source != Source::Primitives && p.vertex_bytes == 0
        || source == Source::Primitives && (p.vertex_bytes != 0 || p.attribute_bytes != 0)
        || p.vertex_bytes > 1024
        || p.output_bytes > 1024
        || p.source_stride > 512
        || !(16..=512).contains(&p.output_stride)
        || source != Source::Primitives && p.source_stride == 0
        || [
            p.attribute_bytes,
            p.vertex_bytes,
            p.output_bytes,
            p.source_stride,
            p.output_stride,
        ]
        .iter()
        .any(|v| !v.is_multiple_of(16))
    {
        return Err(c"invalid geometry expansion layout");
    }
    let primitives = u64::from(p.vertices / p.step);
    let invocations = primitives * u64::from(p.instances);
    let emitted = invocations * u64::from(p.maximum);
    let vertices = invocations * u64::from(p.maximum.saturating_sub(width - 1)) * u64::from(width);
    let vertices_in = u64::from(p.vertices);
    let bytes: u64 = [
        vertices_in * u64::from(p.attribute_bytes),
        vertices_in * 16,
        vertices_in * u64::from(p.vertex_bytes),
        vertices_in * u64::from(p.source_stride),
        primitives * u64::from(input) * u64::from(p.source_stride),
        emitted * u64::from(p.output_stride),
        emitted * 4,
        invocations * 4,
        invocations * 16,
        invocations * 16,
        64,
        vertices * u64::from(p.output_stride),
        vertices.max(1) * u64::from(p.output_bytes),
    ]
    .into_iter()
    .enumerate()
    .filter(|(i, _)| source != Source::Primitives || *i >= 5)
    .map(|(_, bytes)| bytes.max(16))
    .sum::<u64>()
        + 160
        + 16; // SO capture span and guarded DRAW_AUTO arguments.
    if bytes > crate::memory::TRANSIENT_BYTES {
        return Err(c"geometry expansion exceeds staging budget");
    }
    Ok(Plan {
        primitives: primitives as u32,
        invocations: invocations as u32,
        width,
        emitted: emitted as u32,
        vertices: vertices as u32,
        bytes,
    })
}

/// Reserve the padded, initialized staging used by existing raster emulation.
pub fn legacy(p: Plan, stride: u32) -> Result<(u32, u64), &'static CStr> {
    if !(1..=3).contains(&p.width) || stride == 0 || stride > 1024 || !stride.is_multiple_of(16) {
        return Err(c"invalid retained geometry expansion layout");
    }
    let count = u64::from(p.vertices / p.width).max(1) * if p.width == 1 { 6 } else { 3 };
    let old = (u64::from(p.vertices).max(1) * u64::from(stride)).max(16);
    let bytes = p
        .bytes
        .checked_sub(old)
        .and_then(|bytes| bytes.checked_add((count * u64::from(stride)).max(16) + count * 16))
        .ok_or(c"retained geometry staging exceeds its budget")?;
    if count > u64::from(crate::draw::VERTICES) || bytes > crate::memory::TRANSIENT_BYTES {
        return Err(c"retained geometry staging exceeds its budget");
    }
    Ok((count as u32, bytes))
}
