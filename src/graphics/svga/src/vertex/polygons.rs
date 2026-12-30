use super::{PointLayout, clipping, point_quad};
use crate::guest::PointState;
use std::mem::MaybeUninit;

#[repr(C)]
pub(crate) struct PolygonLayout {
    pub points: PointLayout,
    pub flat: u32,
    pub winding: u32,
    pub colors: [u32; 7],
}
#[repr(C)]
#[derive(Default)]
pub(crate) struct PolygonInfo {
    pub vertices: u32,
}
pub(crate) struct PolygonOutput<'a> {
    pub vertices: &'a mut [MaybeUninit<f32>],
    pub coordinates: &'a mut [MaybeUninit<[f32; 4]>],
    pub offsets: &'a mut [MaybeUninit<u32>],
}

pub(crate) fn polygon_points(
    layout: &PolygonLayout,
    state: &PointState,
    planes: &[[f32; 4]; 6],
    markers: &[u8],
    input: &[f32],
    mut output: Option<PolygonOutput<'_>>,
) -> Option<PolygonInfo> {
    let p = &layout.points;
    let stride = p.stride as usize;
    let count = p.count as usize;
    if !(4..=256).contains(&stride)
        || count == 0
        || !count.is_multiple_of(3)
        || input.len() != count * stride
        || p.position as usize + 4 > stride
        || p.native_position as usize + 4 > stride
        || p.point_size != u32::MAX && p.point_size as usize >= stride
        || layout
            .colors
            .iter()
            .any(|&at| at != u32::MAX && at as usize >= stride)
        || layout.flat > 1
        || !matches!(layout.winding, 1 | 2)
        || !state.valid()
        || p.clip
            .iter()
            .chain(planes.iter().flatten())
            .any(|v| !v.is_finite())
        || !matches!(p.yflip, -1. | 1.)
        || p.clip_disabled > 1
        || !markers.is_empty() && markers.len() != count / 3
        || markers.iter().any(|&v| v > 3)
        || output
            .as_ref()
            .is_some_and(|out| out.offsets.len() != count / 3 + 1)
    {
        return None;
    }
    let mut info = PolygonInfo::default();
    for (primitive, triangle) in input.chunks_exact(stride * 3).enumerate() {
        let viewport = p.viewport(triangle)?;

        if let Some(out) = &mut output {
            out.offsets[primitive].write(info.vertices);
        }
        if viewport[2] == 0. || viewport[3] == 0. {
            continue;
        }
        if markers.get(primitive).is_some_and(|&v| v != 0) {
            continue;
        }
        let positions: [[f64; 4]; 3] = std::array::from_fn(|i| {
            std::array::from_fn(|k| f64::from(triangle[i * stride + p.position as usize + k]))
        });
        if positions.iter().flatten().any(|v| v.is_nan()) {
            continue;
        }
        if positions.iter().flatten().any(|v| !v.is_finite()) {
            return None;
        }
        let (a, n) = clipping::polygon(positions, planes, p.clip_disabled == 0)?;
        let interpolate = |weights, at| clipping::interpolate(triangle, stride, weights, at);
        let area = clipping::area(positions);
        for weights in &a[..n] {
            let position = std::array::from_fn(|k| interpolate(*weights, p.position as usize + k));
            let size = if p.point_size == u32::MAX {
                f32::from_bits(state.values[2])
            } else {
                interpolate(*weights, p.point_size as usize)
            };
            if !size.is_finite() {
                return None;
            }
            let (mut quad, coordinates) = point_quad(
                position,
                size,
                [0.; 4],
                &viewport,
                state,
                true,
                p.clip_disabled == 0,
            );
            // Zero-area polygons still emit points and are always back-facing.
            if area > 0. || area == 0. && layout.winding == 1 {
                quad.swap(1, 2);
                quad.swap(4, 5);
            }
            for value in &mut quad {
                value[0] += p.clip[0] * value[3];
                value[1] = (value[1] + p.clip[1] * value[3]) * p.yflip;
                value[2] = value[2] * p.clip[2] + p.clip[3] * value[3];
            }
            let first = info.vertices as usize;
            info.vertices = info.vertices.checked_add(6)?;
            if info.vertices > crate::draw::VERTICES {
                return None;
            }
            if let Some(out) = &mut output {
                let target = out
                    .vertices
                    .get_mut(first * stride..info.vertices as usize * stride)?;
                for (corner, record) in target.chunks_exact_mut(stride).enumerate() {
                    for (at, value) in record.iter_mut().enumerate() {
                        value.write(
                            if p.viewport_index == at as u32 + 1
                                || layout.flat != 0 && layout.colors.contains(&(at as u32))
                            {
                                triangle[at]
                            } else {
                                interpolate(*weights, at)
                            },
                        );
                    }
                    for (at, &value) in quad[corner].iter().enumerate() {
                        record[p.native_position as usize + at].write(value);
                    }
                }
                out.coordinates
                    .get_mut(first / 6)?
                    .write(if state.values[0] != 0 {
                        coordinates
                    } else {
                        [0.; 4]
                    });
            }
        }
    }
    if let Some(out) = output {
        out.offsets[count / 3].write(info.vertices);
    }
    Some(info)
}
