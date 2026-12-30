use crate::vertex;
use std::{mem::MaybeUninit, slice};

/// # Safety
/// layout/state are initialized aligned metadata. markers borrows count/3 bytes.
/// output borrows count*stride initialized floats, positions count float4s and nonnull
/// coordinates count/3 float4s. Writable allocations are disjoint from all others.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_point_geometry(
    layout: *const vertex::PointLayout,
    state: *const crate::guest::PointState,
    markers: *const u8,
    output: *mut f32,
    positions: *mut [f32; 4],
    coordinates: *mut [f32; 4],
) -> bool {
    if layout.is_null()
        || state.is_null()
        || markers.is_null()
        || output.is_null()
        || positions.is_null()
    {
        return false;
    }
    // SAFETY: Borrowed metadata and disjoint staging allocations supplied above.
    let (layout, state) = unsafe { (&*layout, &*state) };
    if !(3..=crate::draw::VERTICES).contains(&layout.count)
        || !layout.count.is_multiple_of(3)
        || !(4..=256).contains(&layout.stride)
    {
        return false;
    }
    // SAFETY: Checked extents; coordinates may be uninitialized staging storage.
    let (markers, output, positions, coordinates) = unsafe {
        (
            slice::from_raw_parts(markers, layout.count as usize / 3),
            slice::from_raw_parts_mut(output, layout.count as usize * layout.stride as usize),
            slice::from_raw_parts_mut(
                positions.cast::<MaybeUninit<[f32; 4]>>(),
                layout.count as usize,
            ),
            if coordinates.is_null() {
                &mut []
            } else {
                slice::from_raw_parts_mut(
                    coordinates.cast::<MaybeUninit<[f32; 4]>>(),
                    layout.count as usize / 3,
                )
            },
        )
    };
    vertex::expand_points(layout, state, markers, output, positions, coordinates)
}

/// # Safety
/// source borrows vertices*inputs aligned initialized float4s, input_slots borrows
/// 32 initialized aligned words, slots borrows attributes such words. output
/// borrows vertices*attributes writable aligned float4s, disjoint from all
/// inputs. Invalid mappings/extents preserve output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_vertex_pack_attributes(
    source: *const [f32; 4],
    vertices: u32,
    inputs: u32,
    input_slots: *const [u32; crate::draw::ATTRIBUTES],
    slots: *const u32,
    attributes: u32,
    output: *mut [f32; 4],
) -> bool {
    if source.is_null()
        || input_slots.is_null()
        || slots.is_null()
        || output.is_null()
        || !(1..=crate::draw::VERTICES).contains(&vertices)
        || !(1..=crate::draw::ATTRIBUTES as u32).contains(&inputs)
        || attributes > crate::draw::ATTRIBUTES as u32
    {
        return false;
    }
    // SAFETY: Bounded initialized input and disjoint writable staging output.
    let (source, input_slots, slots, output) = unsafe {
        (
            slice::from_raw_parts(source, vertices as usize * inputs as usize),
            &*input_slots,
            slice::from_raw_parts(slots, attributes as usize),
            slice::from_raw_parts_mut(
                output.cast::<MaybeUninit<[f32; 4]>>(),
                vertices as usize * attributes as usize,
            ),
        )
    };
    vertex::pack_attributes(source, inputs as usize, input_slots, slots, output)
}

/// # Safety
/// layout/state/planes borrow initialized aligned records; input contains
/// count*stride floats and optional markers count/3 bytes. A null output performs
/// sizing only. Otherwise capacity vertices, capacity/6 coordinates and count/3+1
/// offsets are writable, aligned and disjoint from all input and info. Failure
/// may modify staging only; info is written only on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_polygon_geometry(
    layout: *const vertex::PolygonLayout,
    state: *const crate::guest::PointState,
    planes: *const [[f32; 4]; 6],
    markers: *const u8,
    input: *const f32,
    capacity: u32,
    output: *mut f32,
    coordinates: *mut [f32; 4],
    offsets: *mut u32,
    info: *mut vertex::PolygonInfo,
) -> bool {
    if layout.is_null() || state.is_null() || planes.is_null() || input.is_null() || info.is_null()
    {
        return false;
    }
    // SAFETY: Caller owns initialized fixed-size layout/state/plane records.
    let (layout, state, planes) = unsafe { (&*layout, &*state, &*planes) };
    let p = &layout.points;
    if !(3..=crate::draw::VERTICES).contains(&p.count)
        || !p.count.is_multiple_of(3)
        || !(4..=256).contains(&p.stride)
        || capacity > crate::draw::VERTICES
        || !capacity.is_multiple_of(6)
        || !output.is_null() && (coordinates.is_null() || offsets.is_null())
    {
        return false;
    }
    // SAFETY: Validated extents bound the disjoint arrays in the call contract.
    let (input, markers, output) = unsafe {
        (
            slice::from_raw_parts(input, p.count as usize * p.stride as usize),
            if markers.is_null() {
                &[][..]
            } else {
                slice::from_raw_parts(markers, p.count as usize / 3)
            },
            if output.is_null() {
                None
            } else {
                Some(vertex::PolygonOutput {
                    vertices: slice::from_raw_parts_mut(
                        output.cast::<MaybeUninit<f32>>(),
                        capacity as usize * p.stride as usize,
                    ),
                    coordinates: slice::from_raw_parts_mut(
                        coordinates.cast::<MaybeUninit<[f32; 4]>>(),
                        capacity as usize / 6,
                    ),
                    offsets: slice::from_raw_parts_mut(
                        offsets.cast::<MaybeUninit<u32>>(),
                        p.count as usize / 3 + 1,
                    ),
                })
            },
        )
    };
    let Some(value) = vertex::polygon_points(layout, state, planes, markers, input, output) else {
        return false;
    };
    // SAFETY: Caller provides disjoint writable info.
    unsafe {
        info.write(value);
    }
    true
}

/// # Safety
/// Initialized layout/planes, count*stride input floats and optional count/3
/// marker bytes are borrowed. Nonnull output, capacity/3 line records and
/// count/3+1 offsets are aligned writable staging, disjoint from inputs/info.
/// Failure may modify staging only; info is written on success only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_line_geometry(
    layout: *const vertex::LineLayout,
    planes: *const [[f32; 4]; 6],
    markers: *const u8,
    input: *const f32,
    capacity: u32,
    output: *mut f32,
    lines: *mut vertex::LineInfo,
    offsets: *mut u32,
    info: *mut vertex::PolygonInfo,
) -> bool {
    if layout.is_null() || planes.is_null() || input.is_null() || info.is_null() {
        return false;
    }
    // SAFETY: Complete borrowed records as specified above.
    let (layout, planes) = unsafe { (&*layout, &*planes) };
    let p = &layout.polygon.points;
    if !(3..=crate::draw::VERTICES).contains(&p.count)
        || !p.count.is_multiple_of(3)
        || !(4..=256).contains(&p.stride)
        || capacity > crate::draw::VERTICES
        || !capacity.is_multiple_of(3)
        || !output.is_null() && (lines.is_null() || offsets.is_null())
    {
        return false;
    }
    // SAFETY: Validated extents bound the disjoint arrays in the call contract.
    let (input, markers, output) = unsafe {
        (
            slice::from_raw_parts(input, p.count as usize * p.stride as usize),
            if markers.is_null() {
                &[][..]
            } else {
                slice::from_raw_parts(markers, p.count as usize / 3)
            },
            if output.is_null() {
                None
            } else {
                Some(vertex::LineOutput {
                    vertices: slice::from_raw_parts_mut(
                        output.cast(),
                        capacity as usize * p.stride as usize,
                    ),
                    lines: slice::from_raw_parts_mut(lines.cast(), capacity as usize / 3),
                    offsets: slice::from_raw_parts_mut(offsets.cast(), p.count as usize / 3 + 1),
                })
            },
        )
    };
    let Some(value) = vertex::line_geometry(layout, planes, markers, input, output) else {
        return false;
    };
    // SAFETY: info is disjoint writable metadata.
    unsafe {
        info.write(value);
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_vertex_pull_format(value: u32) -> vertex::pull::Format {
    vertex::pull::format(value)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_vertex_slice(
    input: vertex::slice::Input,
    first: u32,
    instance: u32,
) -> vertex::slice::Slice {
    vertex::slice::plan(input, first, instance)
}
