pub(crate) mod assembly;
pub mod expansion;
pub mod tessellation;

pub fn viewport(width: u32, height: u32) -> bool {
    (1..=crate::mips::DIMENSION).contains(&width) && (1..=crate::mips::DIMENSION).contains(&height)
}

/// Window-depth slope of the original polygon, including wireframe edges.
pub(crate) fn depth_slope(vertices: [[f32; 4]; 3], width: u32, height: u32, scale: f64) -> f32 {
    if !viewport(width, height)
        || !scale.is_finite()
        || vertices.iter().flatten().any(|v| !v.is_finite())
    {
        return 0.;
    }
    let v = vertices.map(|v| v.map(f64::from));
    let determinant = |a: usize, b: usize, c: usize| {
        v[0][a] * (v[1][b] * v[2][c] - v[1][c] * v[2][b])
            - v[0][b] * (v[1][a] * v[2][c] - v[1][c] * v[2][a])
            + v[0][c] * (v[1][a] * v[2][b] - v[1][b] * v[2][a])
    };
    // Homogeneous determinants also handle vertices on W=0 without division.
    let area = determinant(0, 1, 3);
    if area == 0. {
        return 0.;
    }
    let x = determinant(2, 1, 3) / f64::from(width);
    let y = determinant(0, 2, 3) / f64::from(height);
    (2. * scale.abs() * x.abs().max(y.abs()) / area.abs()).min(f64::from(f32::MAX)) as f32
}

pub(crate) fn wrap_coordinates(
    output: &mut [f32],
    stride: usize,
    offsets: &[[u32; 4]; 16],
    wrap: &[u32; 16],
    points: &[u8],
) -> bool {
    if !(4..=96).contains(&stride)
        || !output.len().is_multiple_of(stride * 3)
        || wrap.iter().any(|&v| v > 15)
        || (!points.is_empty() && points.len() != output.len() / (stride * 3))
        || points.iter().any(|&v| v > 3)
        || offsets
            .iter()
            .flatten()
            .any(|&at| at != u32::MAX && at as usize >= stride)
    {
        return false;
    }
    for (triangle, data) in output.chunks_exact_mut(stride * 3).enumerate() {
        if points.get(triangle) == Some(&1) {
            continue;
        }
        for (indices, &mask) in offsets.iter().zip(wrap) {
            for (lane, &at) in indices.iter().enumerate() {
                if mask & (1 << lane) == 0 || at == u32::MAX {
                    continue;
                }
                let at = at as usize;
                let values = [data[at], data[stride + at], data[stride * 2 + at]];
                if values.iter().any(|v| !v.is_finite()) {
                    return false;
                }
                for corner in 1..3 {
                    data[corner * stride + at] -= (values[corner] - values[0]).round();
                    if !data[corner * stride + at].is_finite() {
                        return false;
                    }
                }
            }
        }
        if points.get(triangle).is_some_and(|&v| v >= 2) {
            data.copy_within(..stride, 2 * stride);
        }
    }
    true
}
