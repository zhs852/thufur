const WEIGHTS: [f32; 3] = [0.2126, 0.7152, 0.0722];

fn unpack(word: u16) -> [f32; 3] {
    let [r, g, b] = [(word >> 11) & 31, (word >> 5) & 63, word & 31];
    [r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2].map(f32::from)
}

fn pack(color: [f32; 3]) -> u16 {
    let [r, g, b] = std::array::from_fn(|c| {
        let maximum = if c == 1 { 63 } else { 31 };
        ((color[c] * (maximum as f32 / 255.)).round() as u32).min(maximum) as u16
    });
    r << 11 | g << 5 | b
}

fn error(a: [f32; 3], b: [f32; 3]) -> f32 {
    (0..3).map(|c| WEIGHTS[c] * (a[c] - b[c]).powi(2)).sum()
}

struct Fit {
    endpoints: [u16; 2],
    bits: u32,
    error: f32,
}

impl Fit {
    fn new(endpoints: [u16; 2], pixels: &[[u8; 4]; 16], mask: u32, bc1: bool, three: bool) -> Self {
        let [mut a, mut b] = endpoints;
        if (three && a > b) || (!three && a < b) {
            std::mem::swap(&mut a, &mut b);
        }
        let three = bc1 && a <= b;
        let [first, last] = [unpack(a), unpack(b)];
        let mut palette = [first, last, [0.; 3], [0.; 3]];
        for c in 0..3 {
            palette[2][c] = if three {
                ((first[c] + last[c]) / 2.).floor()
            } else {
                ((2. * first[c] + last[c]) / 3.).floor()
            };
            palette[3][c] = ((first[c] + 2. * last[c]) / 3.).floor();
        }
        let mut fit = Self {
            endpoints: [a, b],
            bits: 0,
            error: 0.,
        };
        for (i, pixel) in pixels.iter().enumerate() {
            if mask & (1 << i) == 0 {
                continue;
            }
            let index = if bc1 && pixel[3] < 128 {
                3
            } else {
                let color = [pixel[0], pixel[1], pixel[2]].map(f32::from);
                let mut index = 0;
                let mut distance = error(color, palette[0]);
                for (i, &p) in palette.iter().enumerate().skip(1) {
                    let candidate = error(color, p);
                    if (i != 3 || !three) && candidate < distance {
                        index = i;
                        distance = candidate;
                    }
                }
                fit.error += distance;
                index
            };
            fit.bits |= (index as u32) << (2 * i);
        }
        fit
    }

    fn keep(&mut self, candidate: Self) {
        if candidate.error < self.error {
            *self = candidate;
        }
    }

    fn bytes(self) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..2].copy_from_slice(&self.endpoints[0].to_le_bytes());
        bytes[2..4].copy_from_slice(&self.endpoints[1].to_le_bytes());
        bytes[4..].copy_from_slice(&self.bits.to_le_bytes());
        bytes
    }
}

// Generate the same endpoint search at compile time; the four tables total 2 KiB.
const fn uniform_table(maximum: i32, three: bool) -> [[u8; 2]; 256] {
    let mut table = [[0; 2]; 256];
    let (weight, divisor) = if three { (1, 2) } else { (2, 3) };
    let mut value = 0;
    while value < 256 {
        let (mut distance, mut spread) = (i32::MAX, i32::MAX);
        let mut a = 0;
        while a <= maximum {
            let first = if maximum == 63 {
                a << 2 | a >> 4
            } else {
                a << 3 | a >> 2
            };
            let numerator = (divisor * value - weight * first) * maximum;
            let center = (numerator + if numerator >= 0 { 127 } else { -127 }) / 255;
            let mut b = if center > 0 { center - 1 } else { 0 };
            while b <= center + 1 && b <= maximum {
                let last = if maximum == 63 {
                    b << 2 | b >> 4
                } else {
                    b << 3 | b >> 2
                };
                let delta = (weight * first + last) / divisor - value;
                let candidate = delta * delta;
                let range = (first - value) * (first - value) + (last - value) * (last - value);
                if candidate < distance || candidate == distance && range < spread {
                    distance = candidate;
                    spread = range;
                    table[value as usize] = [a as u8, b as u8];
                }
                b += 1;
            }
            a += 1;
        }
        value += 1;
    }
    table
}

fn uniform(color: [f32; 3], three: bool) -> [u16; 2] {
    const RGB5: [[[u8; 2]; 256]; 2] = [uniform_table(31, false), uniform_table(31, true)];
    const RGB6: [[[u8; 2]; 256]; 2] = [uniform_table(63, false), uniform_table(63, true)];
    let [red, green, blue] = [
        RGB5[usize::from(three)][color[0] as usize],
        RGB6[usize::from(three)][color[1] as usize],
        RGB5[usize::from(three)][color[2] as usize],
    ];
    std::array::from_fn(|i| u16::from(red[i]) << 11 | u16::from(green[i]) << 5 | u16::from(blue[i]))
}

fn clusters<const THREE: bool>(points: &mut [([f32; 3], f32)]) -> [u16; 2] {
    let three = THREE;
    let count: f32 = points.iter().map(|p| p.1).sum();
    let mean: [f32; 3] =
        std::array::from_fn(|c| points.iter().map(|p| p.0[c] * p.1).sum::<f32>() / count);
    let covariance: [[f32; 3]; 3] = std::array::from_fn(|i| {
        std::array::from_fn(|j| {
            points
                .iter()
                .map(|p| p.1 * (p.0[i] - mean[i]) * (p.0[j] - mean[j]))
                .sum()
        })
    });
    let channel = (0..3)
        .max_by(|&a, &b| covariance[a][a].total_cmp(&covariance[b][b]))
        .unwrap();
    let mut axis = [0.; 3];
    axis[channel] = 1.;
    for _ in 0..8 {
        let next: [f32; 3] =
            std::array::from_fn(|i| (0..3).map(|j| covariance[i][j] * axis[j]).sum());
        let scale = next.iter().map(|v| v.abs()).fold(0., f32::max);
        if scale == 0. {
            break;
        }
        axis = next.map(|v| v / scale);
    }
    let projection = |p: &[f32; 3]| (0..3).map(|c| p[c] * axis[c]).sum::<f32>();
    points.sort_unstable_by(|a, b| projection(&a.0).total_cmp(&projection(&b.0)));
    let mut sums = [[0.; 3]; 17];
    let mut counts = [0.; 17];
    for (i, &(point, weight)) in points.iter().enumerate() {
        sums[i + 1] = std::array::from_fn(|c| sums[i][c] + point[c] * weight);
        counts[i + 1] = counts[i] + weight;
    }
    let divisor = if three { 2. } else { 3. };
    let mut best = (f32::INFINITY, [pack(mean); 2]);
    for i in 0..=points.len() {
        for j in i..=points.len() {
            for k in if three { points.len() } else { j }..=points.len() {
                let (aa, ab, bb) = if three {
                    (
                        3. * counts[i] + counts[j],
                        counts[j] - counts[i],
                        4. * count - counts[i] - 3. * counts[j],
                    )
                } else {
                    (
                        5. * counts[i] + 3. * counts[j] + counts[k],
                        2. * (counts[k] - counts[i]),
                        9. * count - counts[i] - 3. * counts[j] - 5. * counts[k],
                    )
                };
                let x: [f32; 3] = std::array::from_fn(|c| {
                    sums[i][c] + sums[j][c] + if three { 0. } else { sums[k][c] }
                });
                let y: [f32; 3] = std::array::from_fn(|c| divisor * sums[points.len()][c] - x[c]);
                let determinant = aa * bb - ab * ab;
                if determinant <= 0. {
                    continue;
                }
                let inverse = divisor / determinant;
                let a = pack(std::array::from_fn(|c| (bb * x[c] - ab * y[c]) * inverse));
                let b = pack(std::array::from_fn(|c| (aa * y[c] - ab * x[c]) * inverse));
                let [first, last] = [unpack(a), unpack(b)];
                // Omit the common squared pixel sum and scale by divisor² to avoid divisions.
                let distance: f32 = (0..3)
                    .map(|c| {
                        WEIGHTS[c]
                            * ((aa * first[c] * first[c]
                                + 2. * ab * first[c] * last[c]
                                + bb * last[c] * last[c])
                                - 2. * divisor * (x[c] * first[c] + y[c] * last[c]))
                    })
                    .sum();
                if distance < best.0 {
                    best = (distance, [a, b]);
                }
            }
        }
    }
    best.1
}

pub(super) fn block(pixels: &[[u8; 4]; 16], mask: u32, bc1: bool) -> [u8; 8] {
    let transparent = bc1
        && pixels
            .iter()
            .enumerate()
            .any(|(i, p)| mask & (1 << i) != 0 && p[3] < 128);
    let mut points = [([0.; 3], 0.); 16];
    let mut count = 0;
    for (i, pixel) in pixels.iter().enumerate() {
        if mask & (1 << i) == 0 || bc1 && pixel[3] < 128 {
            continue;
        }
        let color = [pixel[0], pixel[1], pixel[2]].map(f32::from);
        if let Some(point) = points[..count].iter_mut().find(|p| p.0 == color) {
            point.1 += 1.;
        } else {
            points[count] = (color, 1.);
            count += 1;
        }
    }
    if count == 0 {
        return Fit::new([0, 0], pixels, mask, bc1, true).bytes();
    }
    let mut best = Fit {
        endpoints: [0, 0],
        bits: 0,
        error: f32::INFINITY,
    };
    for three in [false, true] {
        if three && !bc1 || !three && transparent {
            continue;
        }
        let endpoints = if count == 1 {
            uniform(points[0].0, three)
        } else if three {
            clusters::<true>(&mut points[..count])
        } else {
            clusters::<false>(&mut points[..count])
        };
        best.keep(Fit::new(endpoints, pixels, mask, bc1, three));
        if best.error == 0. {
            break;
        }
    }
    if best.error == 0. || count == 1 {
        return best.bytes();
    }
    // Refine on the actual integer palette after the continuous cluster solve.
    for _ in 0..4 {
        let previous = best.endpoints;
        for endpoint in 0..2 {
            for (shift, maximum) in [(0, 31), (5, 63), (11, 31)] {
                for delta in [-1, 1] {
                    let mut candidate = best.endpoints;
                    let value = i32::from((candidate[endpoint] >> shift) & maximum);
                    let next = value + delta;
                    if !(0..=i32::from(maximum)).contains(&next) {
                        continue;
                    }
                    candidate[endpoint] =
                        (candidate[endpoint] & !(maximum << shift)) | (next as u16) << shift;
                    let three = bc1 && (transparent || best.endpoints[0] <= best.endpoints[1]);
                    best.keep(Fit::new(candidate, pixels, mask, bc1, three));
                }
            }
        }
        if best.endpoints == previous {
            break;
        }
    }
    best.bytes()
}
