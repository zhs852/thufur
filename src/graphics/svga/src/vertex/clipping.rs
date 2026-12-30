pub(super) fn polygon(
    positions: [[f64; 4]; 3],
    planes: &[[f32; 4]; 6],
    clip: bool,
) -> Option<([[f64; 3]; 16], usize)> {
    let mut a = [[0.; 3]; 16];
    for (i, v) in a[..3].iter_mut().enumerate() {
        v[i] = 1.;
    }
    let mut n = 3;
    let plane_count = if clip { 12 } else { 4 };
    for plane in 0..plane_count {
        if n == 0 {
            break;
        }
        let distances = positions.map(|v| distance(v, planes, plane));
        let d = |w: [f64; 3]| w.iter().zip(distances).map(|(&w, d)| w * d).sum::<f64>();
        let mut b = [[0.; 3]; 16];
        let mut used = 0;
        for i in 0..n {
            let v = a[i];
            let u = a[(i + 1) % n];
            let dv = d(v);
            let du = d(u);
            if dv >= 0. {
                *b.get_mut(used)? = v;
                used += 1;
            }
            if dv < 0. && du > 0. || dv > 0. && du < 0. {
                let t = dv / (dv - du);
                *b.get_mut(used)? = std::array::from_fn(|k| v[k] + t * (u[k] - v[k]));
                used += 1;
            }
        }
        a = b;
        n = used;
    }
    Some((a, n))
}
fn distance(v: [f64; 4], planes: &[[f32; 4]; 6], plane: usize) -> f64 {
    if plane < 6 {
        if plane == 4 {
            v[2]
        } else {
            v[3] + if plane.is_multiple_of(2) {
                v[plane / 2]
            } else {
                -v[plane / 2]
            }
        }
    } else {
        v.iter()
            .zip(planes[plane - 6])
            .map(|(&v, c)| v * f64::from(c))
            .sum()
    }
}
pub(super) fn line(
    positions: [[f64; 4]; 2],
    planes: &[[f32; 4]; 6],
    clip: bool,
) -> Option<[[f64; 3]; 2]> {
    let mut interval = [0_f64, 1_f64];
    let plane_count = if clip { 12 } else { 4 };
    for plane in 0..plane_count {
        let [a, b] = positions.map(|v| distance(v, planes, plane));
        if a < 0. && b < 0. {
            return None;
        }
        if (a < 0.) != (b < 0.) {
            let t = a / (a - b);
            if a < 0. {
                interval[0] = interval[0].max(t);
            } else {
                interval[1] = interval[1].min(t);
            }
        }
    }
    (interval[0] <= interval[1]).then(|| interval.map(|t| [1. - t, t, 0.]))
}
pub(super) fn interpolate(data: &[f32], stride: usize, weights: [f64; 3], at: usize) -> f32 {
    weights
        .iter()
        .enumerate()
        .filter(|&(_, &w)| w != 0.)
        .map(|(i, &w)| w * f64::from(data[i * stride + at]))
        .sum::<f64>() as f32
}
pub(super) fn area([a, b, c]: [[f64; 4]; 3]) -> f64 {
    a[0] * (b[1] * c[3] - b[3] * c[1]) - a[1] * (b[0] * c[3] - b[3] * c[0])
        + a[3] * (b[0] * c[1] - b[1] * c[0])
}
