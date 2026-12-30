#![forbid(unsafe_code)]
use crate::guest::PointState;
use crate::lighting::{self, Lighting, Prepared};
use std::ffi::CStr;
use std::mem::MaybeUninit;
use zerocopy::FromZeros;

pub(crate) const FIXED: u32 = 1;
pub(crate) const SAMPLED: u32 = 2;
pub(crate) const TRANSFORMED: u32 = 4;
pub(crate) const LIT: u32 = 8;
pub(crate) const FOG: u32 = 16;
pub(crate) const TEXTURE: u32 = 32;
pub(crate) const VERTICES: u32 = 64;
pub(crate) const UNIT_POSITIONT: u32 = 128;
pub(crate) const SPECULAR: u32 = 512;
pub(crate) const LOCAL_VIEWER: u32 = 1024;
pub(crate) const COORDINATES: u32 = 2048;
pub(crate) const INDEXED_BLEND: u32 = 4096;
pub(crate) const GENERATED_NORMAL: u32 = 8192;
pub(crate) const POLYGON_POINTS: u32 = 16384;
pub(crate) const CLIP_DISABLED: u32 = 32768;
pub(crate) const ZERO_INDEX: u32 = 65536;
pub(crate) const DX_INPUTS: u32 = 131072;

#[repr(C)]
#[derive(FromZeros)]
pub struct Coordinates {
    pub index: [u32; 8],
    pub generation: [u32; 8],
    pub transform: [u32; 8],
    pub matrix: [[u32; 16]; 8],
    pub wrap: [u32; 8],
    pub sampled: u32,
}

pub struct Batch<'a> {
    pub flags: u32,
    pub blend: u32,
    pub tween_factor: f32,
    pub inputs: usize,
    pub inactive: u32,
    pub first: u32,
    pub declarations: &'a [[u32; 9]],
    pub ranges: &'a [[u32; 7]],
    pub divisors: &'a [u32],
    pub buffers: &'a [&'a [u8]],
    pub viewport: &'a [u32; 4],
    pub transforms: &'a [[u32; 16]; 6],
    pub texture: &'a [u32; 16],
    pub material: &'a [u32; 17],
    pub back_material: &'a [u32; 17],
    pub winding: u32,
    pub lighting: Option<(&'a Lighting, &'a Prepared)>,
    pub coordinates: Option<&'a Coordinates>,
    pub points: &'a PointState,
    pub fog: Option<&'a crate::fog::State>,
}

mod blend;
pub(crate) use blend::{TWEENING, ZERO_WEIGHTS, valid as blend_valid};
mod clipping;
mod coordinates;
mod formats;
mod guest;
mod lines;
mod points;
mod polygons;
pub(crate) mod pull;
pub(crate) mod slice;
use coordinates::{generate, positiont, texture, texture_coordinates};
pub use formats::size;
pub(crate) use formats::{VERTEX_ID, fetch, half};
pub(crate) use guest::divisor_instances;
pub use guest::{GuestDraw, GuestState, guest_draw, guest_state};
pub(crate) use lines::{LineInfo, LineLayout, LineOutput, line_geometry};
use points::point_quad;
pub(crate) use points::{PointLayout, expand_points};
pub(crate) use polygons::{PolygonInfo, PolygonLayout, PolygonOutput, polygon_points};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, FromZeros)]
pub struct Report {
    pub reused: u32,
    pub declaration: u32,
    pub index: i64,
    pub fetch: i32,
    pub positiont: u32,
    pub bits: [u32; 4],
    pub positiont_index: i64,
}

fn expand_positiont(
    batch: &Batch<'_>,
    output: &mut [MaybeUninit<[f32; 4]>],
    report: &mut Report,
) -> Result<(), &'static CStr> {
    if batch.inputs != 2
        || batch.declarations.len() != 2
        || batch.ranges.len() != 1
        || batch.ranges[0][0] != 1
        || batch.ranges[0][1] as usize * 3 != output.len() / 2
        || batch.ranges[0][2] != u32::MAX
        || batch.ranges[0][3..].iter().any(|&v| v != 0)
    {
        return Err(c"invalid POSITIONT batch layout");
    }
    let p = usize::from(batch.declarations[0][2] != 9);
    let c = 1 - p;
    let pd = &batch.declarations[p];
    let cd = &batch.declarations[c];
    if pd[0] != 3 || pd[2] != 9 || cd[0] != 4 || cd[2] != 10 {
        return Err(c"invalid POSITIONT batch declarations");
    }
    for (index, out) in output.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let mut read = |column: usize, format| {
            let d = &batch.declarations[column];
            fetch(batch.buffers[column], format, d[5], d[6], index as i64)
                .map(|v| v.0)
                .map_err(|error| {
                    report.declaration = column as u32;
                    report.index = index as i64;
                    report.fetch = error;
                    c"POSITIONT buffer range invalid"
                })
        };
        let position = read(p, 3)?;
        out[p].write(positiont(position, batch.viewport, true)?);
        out[c].write(read(c, 4)?);
    }
    Ok(())
}

#[inline]
fn fetch_plain(buffer: &[u8], d: &[u32; 9], index: i64) -> Result<[f32; 4], i32> {
    let (format, offset, stride) = (d[0], d[5] as usize, d[6] as usize);
    if format > 4 {
        let (mut value, components) = fetch(buffer, format, d[5], d[6], index)?;
        if components < 4 {
            value[3] = default_w(format);
        }
        return Ok(value);
    }
    if index < 0 {
        return Err(0);
    }
    let start = if stride == 0 {
        offset
    } else {
        usize::try_from(index)
            .ok()
            .and_then(|i| i.checked_mul(stride))
            .and_then(|i| i.checked_add(offset))
            .ok_or(0)?
    };
    let bytes = if format == 4 {
        4
    } else {
        (format as usize + 1) * 4
    };
    let data = buffer
        .get(start..start.checked_add(bytes).ok_or(0)?)
        .ok_or(0)?;
    if format == 4 {
        return Ok([2, 1, 0, 3].map(|i| f32::from(data[i]) / 255.));
    }
    let mut value = [0., 0., 0., 1.];
    for (value, word) in value.iter_mut().zip(data.as_chunks::<4>().0) {
        *value = f32::from_bits(u32::from_le_bytes(*word));
    }
    Ok(value)
}

/// The w an element without one reads: integer one for an integer format.
fn default_w(format: u32) -> f32 {
    if format & 0x100 != 0 && crate::pixels::texel_type(format & 255) != 0 {
        f32::from_bits(1)
    } else {
        1.
    }
}

pub fn expand(
    batch: &Batch<'_>,
    output: &mut [MaybeUninit<[f32; 4]>],
    point_coordinates: &mut [MaybeUninit<[f32; 4]>],
    report: &mut Report,
) -> Result<(), &'static CStr> {
    point_coordinates.fill(MaybeUninit::new([0.; 4]));
    if batch.flags & UNIT_POSITIONT != 0 && batch.divisors.is_empty() && batch.first == 0 {
        return expand_positiont(batch, output, report);
    }
    let fixed = batch.flags & FIXED != 0;
    let fog_column = (batch.flags & TRANSFORMED != 0)
        .then(|| batch.declarations.iter().position(|d| d[2] == 11))
        .flatten();
    let blending = blend::Blend::new(batch)?;
    let mut prepared = batch.lighting.map(|(_, draw)| *draw);
    let points = batch.ranges.iter().any(|r| r[0] == 2);
    let dual_material = batch.flags & LIT != 0 && batch.material != batch.back_material;
    if dual_material && !matches!(batch.winding, 1 | 2) {
        return Err(c"invalid material front winding");
    }
    let mut face_positions = [[0.; 4]; 3];
    let mut back_colors = [[[0.; 4]; 2]; 3];
    let vertices = output.len() / batch.inputs;
    if !output.len().is_multiple_of(batch.inputs)
        || (!fixed && batch.flags & (LIT | SPECULAR | COORDINATES | GENERATED_NORMAL) != 0)
        || (fixed && batch.inputs < if batch.flags & SPECULAR != 0 { 5 } else { 3 })
        || ((points || batch.flags & POLYGON_POINTS != 0) && !batch.points.valid())
        || (batch.flags & POLYGON_POINTS != 0 && (!fixed || batch.inputs < 7))
        || (batch.flags & FOG != 0
            && (batch.fog.is_none_or(|fog| !fog.valid()) || fixed && batch.inputs < 6))
        || (points && batch.points.values[0] != 0 && point_coordinates.len() != vertices / 3)
    {
        return Err(c"invalid vertex batch layout");
    }
    let mut instances = None;
    if !batch.divisors.is_empty() && batch.divisors.len() != batch.declarations.len() {
        return Err(c"invalid vertex divisor count");
    }
    for &divisor in batch.divisors {
        let count = divisor_instances(divisor);
        if count == 0 {
            return Err(c"invalid vertex divisor");
        }
        if divisor >> 30 == 1 {
            if instances.is_some_and(|n| n != count) {
                return Err(c"inconsistent vertex instance counts");
            }
            instances = Some(count);
        }
    }
    let instances = instances.unwrap_or(1) as usize;
    let wrapping = batch
        .coordinates
        .is_some_and(|c| (0..8).any(|stage| c.wrap[stage] != 0 && c.sampled & (1 << stage) != 0));
    // A programmable vertex's inputs are its declarations' decoded values in
    // their own columns, with nothing derived from them.
    let derived = FIXED
        | SAMPLED
        | TRANSFORMED
        | LIT
        | FOG
        | VERTICES
        | UNIT_POSITIONT
        | SPECULAR
        | COORDINATES
        | GENERATED_NORMAL
        | POLYGON_POINTS
        | DX_INPUTS;
    let plain = batch.flags & derived == 0
        && batch.divisors.is_empty()
        && batch.coordinates.is_none()
        && !points
        && batch.declarations.len() <= batch.inputs;
    let mut triangle = [[[0.; 4]; 8]; 3];
    let mut reuse = Vec::new();
    let reusable = batch.flags & ZERO_INDEX != 0
        || batch.ranges.len() > 1
        || batch.ranges.iter().any(|r| r[0] != 1 || r[2] != u32::MAX);
    // Wrapped coordinates and face materials depend on the complete triangle.
    if reusable && !wrapping && !points && !dual_material && vertices >= 6 {
        let slots = vertices.next_power_of_two().min(4096);
        if reuse.try_reserve_exact(slots).is_ok() {
            reuse.resize(slots, (0_i64, 0_usize, 0_usize));
        }
    }
    let mut vertex = 0;
    let range_count = batch.ranges.len();
    for ordinal in 0..range_count * instances {
        let (range_index, instance) = if batch.flags & DX_INPUTS != 0 {
            (ordinal % range_count, ordinal / range_count)
        } else {
            (ordinal / instances, ordinal % instances)
        };
        let range = &batch.ranges[range_index];
        let indices = batch.buffers[batch.declarations.len() + range_index];
        let point = range[0] == 2;
        let adjacency = batch.flags & DX_INPUTS != 0 && (7..=10).contains(&range[0]);
        let primitive_vertices = if point || adjacency { 6 } else { 3 };
        if !(1..=if batch.flags & DX_INPUTS != 0 { 10 } else { 6 }).contains(&range[0])
            || range[1] == 0
            || range[1] as usize > (vertices - vertex) / primitive_vertices
        {
            return Err(c"invalid vertex primitive range");
        }
        for n in 0..range[1] as usize * if point { 1 } else { primitive_vertices } {
            let source = if adjacency {
                crate::geometry::assembly::adjacent(range[0], n / 6, range[1] as usize)[n % 6]
            } else {
                match range[0] {
                    3 => n / 3 * 2 + n % 3 % 2,
                    4 => n / 3 + n % 3 % 2,
                    6 => {
                        if n % 3 == 2 {
                            0
                        } else {
                            n / 3 + n % 3 + 1
                        }
                    }
                    5 => {
                        n / 3
                            + if n / 3 % 2 != 0 && n % 3 > 0 {
                                3 - n % 3
                            } else {
                                n % 3
                            }
                    }
                    _ => n,
                }
            };
            let index = if range[2] == u32::MAX {
                if batch.flags & ZERO_INDEX != 0 {
                    0
                } else {
                    source as i64 + i64::from(batch.first)
                }
            } else {
                let size = range[5] as usize;
                if !matches!(size, 1 | 2 | 4) {
                    return Err(c"index buffer layout or range invalid");
                }
                let at = (source * size)
                    .checked_add(range[3] as usize)
                    .ok_or(c"index buffer layout or range invalid")?;
                let end = at
                    .checked_add(size)
                    .ok_or(c"index buffer layout or range invalid")?;
                let bytes = indices
                    .get(at..end)
                    .ok_or(c"index buffer layout or range invalid")?;
                match size {
                    1 => i64::from(bytes[0]),
                    2 => i64::from(u16::from_le_bytes(bytes.try_into().unwrap())),
                    _ => i64::from(u32::from_le_bytes(bytes.try_into().unwrap())),
                }
            } + i64::from(range[6] as i32);
            let slot = if reuse.is_empty() {
                0
            } else {
                (index as usize).wrapping_add(instance) & (reuse.len() - 1)
            };
            let start = vertex * batch.inputs;
            if !reuse.is_empty()
                && reuse[slot].2 != 0
                && reuse[slot].0 == index
                && reuse[slot].1 == instance
            {
                // A few vectors: an element loop, not a memmove call.
                let prior = (reuse[slot].2 - 1) * batch.inputs;
                for k in 0..batch.inputs {
                    output[start + k] = output[prior + k];
                }
                report.reused += 1;
                vertex += 1;
                continue;
            }
            let data = &mut output[start..start + batch.inputs];
            if plain {
                for (j, column) in data.iter_mut().enumerate() {
                    let Some(d) = batch.declarations.get(j) else {
                        column.write([0.; 4]);
                        continue;
                    };
                    if batch.inactive & (1 << j) != 0 {
                        column.write([0.; 4]);
                        continue;
                    }
                    match fetch_plain(batch.buffers[j], d, index) {
                        Ok(value) => {
                            column.write(value);
                        }
                        Err(error) => {
                            (report.declaration, report.index, report.fetch) =
                                (j as u32, index, error);
                            return Err(c"vertex buffer range invalid");
                        }
                    }
                }
                if !reuse.is_empty() {
                    reuse[slot] = (index, instance, vertex + 1);
                }
                vertex += 1;
                continue;
            }
            data.fill(MaybeUninit::new([0.; 4]));
            if fixed {
                data[2].write([1.; 4]);
            }
            if batch.flags & VERTICES != 0 {
                data[0].write([0., 0., 0., 1.]);
                data[1].write([0., 0., 0., 1.]);
            }
            let mut object = [0.; 4];
            let mut tween_position = None;
            let mut tween_normal = None;
            let mut weights = None;
            let mut blend_indices = None;
            let mut normal = None;
            let mut color = None;
            let mut secondary = None;
            let mut fog_factor = None;
            let mut eye = [0.; 4];
            let mut coordinates = [[0.; 4]; 8];
            let mut dimensions = [0; 8];
            let mut position = None;
            let mut point_size = f32::from_bits(batch.points.values[2]);
            for (j, (d, buffer)) in batch.declarations.iter().zip(batch.buffers).enumerate() {
                if batch.inactive & (1 << j) != 0 {
                    continue;
                }
                let divisor = batch.divisors.get(j).copied().unwrap_or(1);
                let frequency = i64::from(divisor & 0x3fff_ffff);
                let fetch_index = match divisor >> 30 {
                    2 => instance as i64 / frequency,
                    0 if index >= 0 => index / frequency,
                    _ => index,
                };
                let read = if batch.flags & DX_INPUTS != 0 {
                    formats::fetch_dx(buffer, d[0], d[5], d[6], fetch_index)
                } else {
                    fetch(buffer, d[0], d[5], d[6], fetch_index)
                };
                let (mut value, components) = match read {
                    Ok(v) => v,
                    Err(error) => {
                        report.declaration = j as u32;
                        report.index = fetch_index;
                        report.fetch = error;
                        return Err(if batch.flags & UNIT_POSITIONT != 0 {
                            c"POSITIONT buffer range invalid"
                        } else {
                            c"vertex buffer range invalid"
                        });
                    }
                };
                if components < 4 {
                    value[3] = default_w(d[0]);
                }
                if fixed && d[2] == 4 {
                    point_size = value[0];
                    continue;
                }
                if Some(j) == fog_column {
                    fog_factor = Some(value[0]);
                    if fixed {
                        continue;
                    }
                }
                if (fixed || batch.flags & (UNIT_POSITIONT | TRANSFORMED) != 0) && d[2] == 9 {
                    if report.positiont == 0 && value[3] <= 0. {
                        report.positiont = 1;
                        report.bits = value.map(f32::to_bits);
                        report.positiont_index = index;
                    }
                    value = positiont(value, batch.viewport, batch.flags & UNIT_POSITIONT != 0)?;
                } else if fixed && d[2] == 0 {
                    if d[3] == 0 {
                        object = value;
                        position = Some(value);
                    } else {
                        tween_position = Some(value);
                    }
                    continue;
                } else if fixed && d[2] == 1 {
                    weights = Some((value, components));
                    continue;
                } else if fixed && d[2] == 2 {
                    blend_indices = Some(value);
                    continue;
                } else if fixed && batch.coordinates.is_some() && d[2] == 5 {
                    let index = d[3] as usize;
                    if index >= coordinates.len() {
                        return Err(c"invalid texture coordinate index");
                    }
                    coordinates[index] = value;
                    dimensions[index] = components;
                    continue;
                } else if batch.flags & (SAMPLED | TRANSFORMED | TEXTURE) == SAMPLED | TEXTURE
                    && d[2] == 5
                    && d[3] == 0
                {
                    value = texture(value, batch.texture);
                } else if batch.flags & (LIT | GENERATED_NORMAL) != 0 && d[2] == 3 {
                    if d[3] == 0 || !fixed {
                        normal = Some(value);
                    } else if batch.blend == TWEENING {
                        tween_normal = Some(value);
                    }
                } else if (fixed || batch.flags & TRANSFORMED != 0) && d[2] == 10 {
                    if d[3] == 0 {
                        color = Some(value);
                    } else {
                        secondary = Some(value);
                    }
                }
                if fixed && d[2] == 3 {
                    continue;
                }
                if (fixed && d[2] == 0) || d[2] == 9 {
                    position = Some(value);
                }
                if fixed && d[2] == 10 && d[3] == 1 && batch.flags & SPECULAR == 0 {
                    continue;
                }
                let column = if fixed {
                    match d[2] {
                        0 | 9 => 0,
                        5 => {
                            if d[3] == 0 {
                                1
                            } else {
                                3
                            }
                        }
                        10 if d[3] == 1 => 4,
                        _ => 2,
                    }
                } else if batch.flags & VERTICES != 0 {
                    usize::from(d[2] != 0)
                } else {
                    j
                };
                if column >= batch.inputs {
                    return Err(c"invalid vertex batch column");
                }
                data[column].write(value);
            }
            if fixed && batch.flags & TRANSFORMED == 0 {
                object = blending.tween(object, tween_position);
                if let Some(second) = tween_normal {
                    normal = Some(blending.tween(
                        normal.ok_or(c"normal tweening requires NORMAL0")?,
                        Some(second),
                    ));
                }
                let weights = blending.weights(weights)?;
                let indices = blending.indices(blend_indices)?;
                let (clip, view) = blending.position(object, &weights, &indices, batch.transforms);
                position = Some(clip);
                eye = view;
                data[0].write(clip);
                if let Some(draw) = prepared.as_mut() {
                    blending.lighting(&weights, &indices, draw)?;
                }
            }
            let lighting = batch
                .lighting
                .zip(prepared.as_ref())
                .map(|((state, _), draw)| (state, draw));
            if let Some(state) = batch.coordinates {
                for (stage, triangle_coordinate) in triangle[n % 3].iter_mut().enumerate() {
                    if state.sampled & (1 << stage) == 0 {
                        continue;
                    }
                    if point && batch.points.values[0] != 0 {
                        data[thufur_shader::combiner::coordinate_slot(stage)]
                            .write([0., 0., 0., 1.]);
                        continue;
                    }
                    let index = state.index[stage] as usize;
                    if index >= coordinates.len() || state.generation[stage] > 4 {
                        return Err(c"invalid texture coordinate state");
                    }
                    if state.wrap[stage] & !11 != 0 {
                        return Err(c"invalid texture wrapping mask");
                    }
                    let generated = batch.flags & TRANSFORMED == 0 && state.generation[stage] != 0;
                    let (input, dimension) = if generated {
                        let input = if state.generation[stage] == 1 {
                            [eye[0], eye[1], eye[2], 1.]
                        } else {
                            let (lighting, draw) =
                                lighting.ok_or(c"undefined texture normal transform")?;
                            generate(
                                state.generation[stage],
                                &eye,
                                &normal.ok_or(c"undefined texture normal")?,
                                draw,
                                lighting.normalize,
                            )
                            .ok_or(c"texture coordinate generation overflow")?
                        };
                        (input, 4)
                    } else {
                        (coordinates[index], dimensions[index])
                    };
                    if dimension == 0 {
                        return Err(c"undefined texture coordinate input");
                    }
                    let value = if batch.flags & TRANSFORMED == 0 && state.transform[stage] != 0 {
                        texture_coordinates(
                            input,
                            dimension,
                            &state.matrix[stage],
                            state.transform[stage],
                        )
                        .ok_or(c"texture transform overflow")?
                    } else {
                        input
                    };
                    let column = thufur_shader::combiner::coordinate_slot(stage);
                    *triangle_coordinate = value;
                    data.get_mut(column)
                        .ok_or(c"invalid texture coordinate column")?
                        .write(value);
                }
            }
            if batch.flags & FOG != 0 {
                let fog = batch.fog.ok_or(c"undefined vertex fog")?;
                let clip = position.ok_or(c"undefined fog position")?;
                data[if fixed {
                    5
                } else {
                    fog_column.unwrap_or(batch.inputs - 1)
                }]
                .write(fog.coordinate(
                    eye,
                    clip,
                    fog_factor.unwrap_or_else(|| secondary.map_or(0., |color| color[3])),
                    batch.flags & TRANSFORMED != 0,
                ));
            }
            if batch.flags & LIT != 0 {
                let (state, draw) = lighting.ok_or(c"undefined vertex lighting")?;
                let light = |material| {
                    lighting::vertex(
                        state,
                        draw,
                        material,
                        &object,
                        &normal.unwrap_or([0.; 4]),
                        [color.as_ref(), secondary.as_ref()],
                        (batch.flags & SPECULAR != 0).then_some(batch.flags & LOCAL_VIEWER != 0),
                    )
                    .ok_or(c"nonfinite or undefined vertex lighting")
                };
                let colors = light(batch.material)?;
                if dual_material && matches!(range[0], 1 | 5 | 6) {
                    face_positions[n % 3] = position
                        .ok_or(c"undefined material position")?
                        .map(f64::from);
                    back_colors[n % 3] = light(batch.back_material)?;
                }
                data[2].write(colors[0]);
                if batch.flags & SPECULAR != 0 {
                    data[4].write(colors[1]);
                }
            }
            if batch.flags & POLYGON_POINTS != 0 {
                let size = points::point_size(
                    point_size,
                    eye,
                    &batch.viewport.map(|v| v as f32),
                    batch.points,
                    batch.flags & TRANSFORMED != 0,
                );
                data[6].write([size as f32, 0., 0., 1.]);
            }
            if !reuse.is_empty() {
                reuse[slot] = (index, instance, vertex + 1);
            }
            if point {
                if !fixed {
                    for corner in 1..6 {
                        output.copy_within(
                            start..start + batch.inputs,
                            start + corner * batch.inputs,
                        );
                    }
                    vertex += 6;
                    continue;
                }
                let (positions, coordinates) = point_quad(
                    position.ok_or(c"undefined point position")?,
                    point_size,
                    eye,
                    &batch.viewport.map(|v| v as f32),
                    batch.points,
                    batch.flags & TRANSFORMED != 0,
                    batch.flags & CLIP_DISABLED == 0,
                );
                if batch.points.values[0] != 0 {
                    point_coordinates[vertex / 3..vertex / 3 + 2]
                        .fill(MaybeUninit::new(coordinates));
                }
                for (corner, position) in positions.into_iter().enumerate() {
                    let at = start + corner * batch.inputs;
                    if corner != 0 {
                        output.copy_within(start..start + batch.inputs, at);
                    }
                    output[at].write(position);
                    if batch.points.values[0] != 0 {
                        let [u, v] =
                            [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]][corner];
                        for stage in 0..8 {
                            if batch
                                .coordinates
                                .is_some_and(|state| state.sampled & (1 << stage) != 0)
                            {
                                output[at + thufur_shader::combiner::coordinate_slot(stage)]
                                    .write([u, v, 0., 1.]);
                            }
                        }
                    }
                }
                vertex += 6;
                continue;
            }
            vertex += 1;
            if dual_material && matches!(range[0], 1 | 5 | 6) && n % 3 == 2 {
                let area = clipping::area(face_positions);
                let front = if batch.winding == 1 {
                    area < 0.
                } else {
                    area > 0.
                };
                if !front {
                    for (i, colors) in back_colors.iter().enumerate() {
                        let at = (vertex - 3 + i) * batch.inputs;
                        output[at + 2].write(colors[0]);
                        if batch.flags & SPECULAR != 0 {
                            output[at + 4].write(colors[1]);
                        }
                    }
                }
            }
            if wrapping && n % 3 == 2 {
                let state = batch.coordinates.unwrap();
                for stage in 0..8 {
                    if state.sampled & (1 << stage) == 0 {
                        continue;
                    }
                    for component in 0..4 {
                        if state.wrap[stage] & (1 << component) != 0 {
                            let threshold = triangle
                                .iter()
                                .map(|v| v[stage][component])
                                .fold(f32::NEG_INFINITY, f32::max)
                                - 0.5;
                            for v in &mut triangle {
                                if v[stage][component] < threshold {
                                    v[stage][component] += 1.;
                                }
                            }
                        }
                    }
                    let column = thufur_shader::combiner::coordinate_slot(stage);
                    for (i, value) in triangle.iter().enumerate() {
                        output[(vertex - 3 + i) * batch.inputs + column].write(value[stage]);
                    }
                }
            }
        }
    }
    if vertex != vertices {
        return Err(c"invalid vertex batch count");
    }
    Ok(())
}

pub(crate) fn pack_attributes(
    source: &[[f32; 4]],
    inputs: usize,
    input_slots: &[u32; crate::draw::ATTRIBUTES],
    slots: &[u32],
    output: &mut [MaybeUninit<[f32; 4]>],
) -> bool {
    if !(1..=crate::draw::ATTRIBUTES).contains(&inputs) || slots.len() > crate::draw::ATTRIBUTES {
        return false;
    }
    let keys = &input_slots[..inputs];
    if [keys, slots].iter().any(|keys| {
        keys.iter()
            .enumerate()
            .any(|(i, &key)| key > 225 || keys[..i].contains(&key))
    }) {
        return false;
    }
    if slots.is_empty() {
        return true;
    }
    let mut offsets = [usize::MAX; crate::draw::ATTRIBUTES];
    for (&slot, offset) in slots.iter().zip(&mut offsets) {
        *offset = keys
            .iter()
            .position(|&key| key == slot)
            .unwrap_or(usize::MAX);
    }
    for (vertex, out) in source
        .chunks_exact(inputs)
        .zip(output.chunks_exact_mut(slots.len()))
    {
        for (&offset, out) in offsets.iter().zip(out) {
            out.write(vertex.get(offset).copied().unwrap_or([0., 0., 0., 1.]));
        }
    }
    true
}
