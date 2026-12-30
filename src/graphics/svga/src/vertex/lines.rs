use super::{PolygonInfo, PolygonLayout, clipping};
use crate::guest::LineState;
use std::mem::MaybeUninit;

#[repr(C)]
pub(crate) struct LineLayout {
    pub polygon: PolygonLayout,
    pub state: LineState,
    pub fill: [u32; 2],
    pub cull: u32,
    pub last: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct LineInfo {
    pub positions: [[f32; 4]; 2],
    pub pattern: [f32; 4],
    pub segment: [f32; 4],
    pub face: u32,
    pub last: u32,
}
pub(crate) struct LineOutput<'a> {
    pub vertices: &'a mut [MaybeUninit<f32>],
    pub lines: &'a mut [MaybeUninit<LineInfo>],
    pub offsets: &'a mut [MaybeUninit<u32>],
}

// Only the endpoint columns can be omitted by the diamond-exit rule.
fn samples(window: [[f64; 2]; 2], axis: usize, sign: f64) -> (f64, f64) {
    let covered = |major: f64| {
        let minor = (window[0][1 - axis]
            + (major - window[0][axis]) * (window[1][1 - axis] - window[0][1 - axis])
                / (window[1][axis] - window[0][axis]))
            .round();
        (-1..=1).any(|offset| {
            let center = if axis == 0 {
                [major, minor + f64::from(offset)]
            } else {
                [minor + f64::from(offset), major]
            };
            let [a, b] = window.map(|p| [p[0] - center[0], p[1] - center[1]]);
            if b[0].abs() + b[1].abs() < 0.5 {
                return false;
            }
            let mut interval = [0_f64, 1_f64];
            for direction in [-1., 1.] {
                let u = a[0] + direction * a[1];
                let v = b[0] + direction * b[1];
                if u == v {
                    if u.abs() >= 0.5 {
                        return false;
                    }
                } else {
                    let ends = [(-0.5 - u) / (v - u), (0.5 - u) / (v - u)];
                    interval[0] = interval[0].max(ends[0].min(ends[1]));
                    interval[1] = interval[1].min(ends[0].max(ends[1]));
                }
            }
            interval[0] < interval[1]
        })
    };
    if window[0] == window[1] {
        return (window[0][axis].round(), 0.);
    }
    let mut start = window[0][axis].round();
    if !covered(start) {
        start += sign;
    }
    let mut end = window[1][axis].round();
    if !covered(end) {
        end -= sign;
    }
    (start, ((end - start) * sign + 1.).max(0.))
}

pub(crate) fn line_geometry(
    layout: &LineLayout,
    planes: &[[f32; 4]; 6],
    markers: &[u8],
    input: &[f32],
    mut output: Option<LineOutput<'_>>,
) -> Option<PolygonInfo> {
    let polygon = &layout.polygon;
    let p = &polygon.points;
    let stride = p.stride as usize;
    let count = p.count as usize;
    if !(4..=256).contains(&stride)
        || count == 0
        || !count.is_multiple_of(3)
        || input.len() != count * stride
        || p.position as usize + 4 > stride
        || p.native_position as usize + 4 > stride
        || polygon
            .colors
            .iter()
            .any(|&at| at != u32::MAX && at as usize >= stride)
        || polygon.flat > 1
        || !matches!(polygon.winding, 1 | 2)
        || !(1..=4).contains(&layout.cull)
        || layout.last > 1
        || layout.fill.iter().any(|&v| v > 2)
        || !layout.state.valid()
        || !matches!(p.yflip, -1. | 1.)
        || p.clip_disabled > 1
        || p.clip
            .iter()
            .chain(planes.iter().flatten())
            .any(|v| !v.is_finite())
        || !markers.is_empty() && markers.len() != count / 3
        || markers.iter().any(|&v| v > 3)
        || output
            .as_ref()
            .is_some_and(|out| out.offsets.len() != count / 3 + 1)
    {
        return None;
    }
    let width = f64::from(f32::from_bits(layout.state.width))
        .round()
        .clamp(1., 64.) as u32;
    let period = f64::from((layout.state.pattern & 65535).max(1) * 16);
    let mut phase = 0_f64;
    let mut info = PolygonInfo::default();
    for (primitive, data) in input.chunks_exact(stride * 3).enumerate() {
        let viewport = p.viewport(data)?;

        if let Some(out) = &mut output {
            out.offsets[primitive].write(info.vertices);
        }
        if viewport[2] == 0. || viewport[3] == 0. {
            continue;
        }
        let kind = markers.get(primitive).copied().unwrap_or(0);
        if kind != 3 {
            phase = 0.;
        }
        if kind == 1 {
            continue;
        }
        let positions = std::array::from_fn::<_, 3, _>(|i| {
            std::array::from_fn(|k| f64::from(data[i * stride + p.position as usize + k]))
        });
        let used = if kind >= 2 { 2 } else { 3 };
        if positions[..used].iter().flatten().any(|v| v.is_nan()) {
            continue;
        }
        if positions[..used].iter().flatten().any(|v| !v.is_finite()) {
            return None;
        }
        let mut vertices = [[0.; 3]; 16];
        let (n, face, last) = if kind >= 2 {
            let Some(pair) =
                clipping::line([positions[0], positions[1]], planes, p.clip_disabled == 0)
            else {
                continue;
            };
            vertices[..2].copy_from_slice(&pair);
            (2, 0, layout.last)
        } else {
            let area = clipping::area(positions);
            let front = if polygon.winding == 1 {
                area < 0.
            } else {
                area > 0.
            };
            let face = if front { 1 } else { 2 };
            if layout.fill[usize::from(!front)] != 1 || layout.cull == 4 || layout.cull == face + 1
            {
                continue;
            }
            let clipped = clipping::polygon(positions, planes, p.clip_disabled == 0)?;
            vertices = clipped.0;
            (clipped.1, face, 0)
        };
        let interpolate = |weights, at| clipping::interpolate(data, stride, weights, at);
        for edge in 0..if kind >= 2 { 1 } else { n } {
            let weights = [vertices[edge], vertices[(edge + 1) % n]];
            let raw: [[f32; 4]; 2] =
                weights.map(|w| std::array::from_fn(|k| interpolate(w, p.position as usize + k)));
            if raw.iter().any(|v| v[3] <= 0.) {
                continue;
            }
            let window = raw.map(|v| {
                [
                    f64::from(viewport[0])
                        + (f64::from(v[0]) / f64::from(v[3]) + 1.) * f64::from(viewport[2]) / 2.,
                    f64::from(viewport[1])
                        + (1. - f64::from(v[1]) / f64::from(v[3])) * f64::from(viewport[3]) / 2.,
                ]
            });
            let delta = [window[1][0] - window[0][0], window[1][1] - window[0][1]];
            let axis = usize::from(delta[1].abs() > delta[0].abs());
            let sign = if delta[axis] < 0. { -1. } else { 1. };
            let (start, steps) = samples(window, axis, sign);
            let pattern = [axis as f32, start as f32, sign as f32, phase as f32];
            if layout.state.antialias != 0 {
                let length = delta[0].hypot(delta[1]);
                if length == 0. {
                    continue;
                }
                let tangent = delta.map(|v| v / length);
                let normal = [-tangent[1], tangent[0]];
                let half = f64::from(f32::from_bits(layout.state.width)).clamp(1., 64.) / 2. + 1.;
                let maximum_w = f64::from(raw[0][3].max(raw[1][3]));
                // Separate caps retain endpoint attributes. The body preserves
                // perspective interpolation along the original segment.
                for ends in [(0, 0, -1., 0.), (0, 1, 0., 0.), (1, 1, 0., 1.)] {
                    let indices = [ends.0, ends.0, ends.1, ends.1];
                    let mut native = [[0.; 4]; 4];
                    for (corner, value) in native.iter_mut().enumerate() {
                        let endpoint = indices[corner];
                        let along = if corner < 2 { ends.2 } else { ends.3 };
                        let across = if corner % 2 == 0 { -half } else { half };
                        let position = std::array::from_fn::<_, 2, _>(|i| {
                            window[endpoint][i] + tangent[i] * along + normal[i] * across
                        });
                        let w = f64::from(raw[endpoint][3]) / maximum_w;
                        *value = [
                            (((position[0] - f64::from(viewport[0])) * 2. / f64::from(viewport[2])
                                - 1.
                                + f64::from(p.clip[0]))
                                * w) as f32,
                            ((1. - (position[1] - f64::from(viewport[1])) * 2.
                                / f64::from(viewport[3])
                                + f64::from(p.clip[1]))
                                * f64::from(p.yflip)
                                * w) as f32,
                            ((f64::from(raw[endpoint][2]) / f64::from(raw[endpoint][3])
                                * f64::from(p.clip[2])
                                + f64::from(p.clip[3]))
                                * w) as f32,
                            w as f32,
                        ];
                    }
                    if native
                        .iter()
                        .any(|v| v[3] <= 0. || v.iter().any(|v| !v.is_finite()))
                    {
                        continue;
                    }
                    let corners = [0, 2, 1, 1, 2, 3];
                    let first = info.vertices as usize;
                    info.vertices = info.vertices.checked_add(6)?;
                    if info.vertices > crate::draw::VERTICES {
                        return None;
                    }
                    if let Some(out) = &mut output {
                        for (record, &corner) in out
                            .vertices
                            .get_mut(first * stride..info.vertices as usize * stride)?
                            .chunks_exact_mut(stride)
                            .zip(&corners)
                        {
                            for (at, value) in record.iter_mut().enumerate() {
                                value.write(
                                    if p.viewport_index == at as u32 + 1
                                        || polygon.flat != 0
                                            && polygon.colors.contains(&(at as u32))
                                    {
                                        data[at]
                                    } else {
                                        interpolate(weights[indices[corner]], at)
                                    },
                                );
                            }
                            for (at, &value) in native[corner].iter().enumerate() {
                                record[p.native_position as usize + at].write(value);
                            }
                        }
                        let record = LineInfo {
                            positions: [native[0], native[2]],
                            pattern,
                            segment: [
                                window[0][0] as f32,
                                window[0][1] as f32,
                                window[1][0] as f32,
                                window[1][1] as f32,
                            ],
                            face,
                            last: 0,
                        };
                        out.lines.get_mut(first / 3)?.write(record);
                        out.lines.get_mut(first / 3 + 1)?.write(record);
                    }
                }
                phase = (phase + steps + f64::from(last)).rem_euclid(period);
                continue;
            }
            for copy in 0..width {
                let shift = f64::from(copy) - f64::from(width - 1) / 2.;
                let mut native = raw;
                for value in &mut native {
                    // Normalize before offsetting so finite extreme W stays finite.
                    let w = f64::from(value[3]);
                    for component in &mut value[..3] {
                        *component = (f64::from(*component) / w) as f32;
                    }
                    value[3] = 1.;
                    if axis == 0 {
                        value[1] -= (2. * shift / f64::from(viewport[3])) as f32;
                    } else {
                        value[0] += (2. * shift / f64::from(viewport[2])) as f32;
                    }
                    value[0] += p.clip[0];
                    value[1] = (value[1] + p.clip[1]) * p.yflip;
                    value[2] = value[2] * p.clip[2] + p.clip[3];
                }
                // A common homogeneous normalization preserves relative W and
                // perspective interpolation without overflowing wide offsets.
                let maximum_w = f64::from(raw[0][3].max(raw[1][3]));
                for (v, original) in native.iter_mut().zip(raw) {
                    let w = f64::from(original[3]) / maximum_w;
                    for component in v {
                        *component = (f64::from(*component) * w) as f32;
                    }
                }
                if native
                    .iter()
                    .any(|v| v[3] <= 0. || v.iter().any(|v| !v.is_finite()))
                {
                    continue;
                }
                let first = info.vertices as usize;
                info.vertices = info.vertices.checked_add(3)?;
                if info.vertices > crate::draw::VERTICES {
                    return None;
                }
                if let Some(out) = &mut output {
                    for (corner, record) in out
                        .vertices
                        .get_mut(first * stride..info.vertices as usize * stride)?
                        .chunks_exact_mut(stride)
                        .enumerate()
                    {
                        let corner = corner % 2;
                        for (at, value) in record.iter_mut().enumerate() {
                            value.write(
                                if p.viewport_index == at as u32 + 1
                                    || polygon.flat != 0 && polygon.colors.contains(&(at as u32))
                                {
                                    data[at]
                                } else {
                                    interpolate(weights[corner], at)
                                },
                            );
                        }
                        for (at, &value) in native[corner].iter().enumerate() {
                            record[p.native_position as usize + at].write(value);
                        }
                    }
                    out.lines.get_mut(first / 3)?.write(LineInfo {
                        positions: native,
                        pattern,
                        segment: [0.; 4],
                        face,
                        last,
                    });
                }
            }
            phase = (phase + steps + f64::from(last)).rem_euclid(period);
        }
    }
    if let Some(out) = output {
        out.offsets[count / 3].write(info.vertices);
    }
    Some(info)
}
