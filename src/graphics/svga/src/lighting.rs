use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes};

const LIGHTS: usize = 8;
const POINT: u32 = 1;
const SPOT1: u32 = 2;
const SPOT2: u32 = 3;
const DIRECTIONAL: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, FromBytes, IntoBytes, Immutable)]
pub struct Light {
    pub kind: u32,
    pub world: u32,
    pub diffuse: [f32; 4],
    pub specular: [f32; 4],
    pub ambient: [f32; 4],
    pub position: [f32; 4],
    pub direction: [f32; 4],
    pub range: f32,
    pub falloff: f32,
    pub attenuation: [f32; 3],
    pub theta: f32,
    pub phi: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, FromZeros)]
pub struct Lighting {
    pub enabled: bool,
    pub normalize: bool,
    pub vertex_color: bool,
    pub ambient: u32,
    pub source: [u32; 4],
    pub defined: u32,
    pub active: u32,
    pub lights: [Light; LIGHTS],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, FromZeros)]
pub struct Prepared {
    pub world_view: [f64; 16],
    pub normal: [f64; 9],
    pub lights: [Light; LIGHTS],
}

impl Light {
    pub(crate) fn from_words(w: &[u32; 29]) -> Self {
        Self {
            kind: w[0],
            world: w[1],
            diffuse: std::array::from_fn(|i| f32::from_bits(w[2 + i])),
            specular: std::array::from_fn(|i| f32::from_bits(w[6 + i])),
            ambient: std::array::from_fn(|i| f32::from_bits(w[10 + i])),
            position: std::array::from_fn(|i| f32::from_bits(w[14 + i])),
            direction: std::array::from_fn(|i| f32::from_bits(w[18 + i])),
            range: f32::from_bits(w[22]),
            falloff: f32::from_bits(w[23]),
            attenuation: std::array::from_fn(|i| f32::from_bits(w[24 + i])),
            theta: f32::from_bits(w[27]),
            phi: f32::from_bits(w[28]),
        }
    }
    pub fn valid(&self) -> bool {
        let scalar = [self.range, self.falloff, self.theta, self.phi];
        if !self
            .diffuse
            .iter()
            .chain(&self.specular)
            .chain(&self.ambient)
            .chain(&self.position)
            .chain(&self.direction)
            .chain(&self.attenuation)
            .chain(&scalar)
            .all(|v| v.is_finite())
            || self.world > 1
        {
            return false;
        }
        match self.kind {
            POINT | SPOT1 | SPOT2 => {
                let positional = self.range >= 0.
                    && self.attenuation.iter().all(|v| *v >= 0.)
                    && self.attenuation.iter().any(|v| *v != 0.);
                let direction = self.direction[..3].iter().any(|v| *v != 0.);
                positional
                    && match self.kind {
                        POINT => true,
                        SPOT1 => {
                            direction
                                && (0. ..=128.).contains(&self.falloff)
                                && ((0. ..=90.).contains(&self.phi) || self.phi == 180.)
                        }
                        _ => {
                            direction
                                && self.theta >= 0.
                                && self.theta <= self.phi
                                && self.phi <= std::f32::consts::PI
                        }
                    }
            }
            DIRECTIONAL => self.direction[..3].iter().any(|v| *v != 0.),
            _ => false,
        }
    }
}

pub fn prepare(state: &Lighting, transforms: &[[u32; 16]; 3]) -> Option<Prepared> {
    if state.active & !state.defined != 0 {
        return None;
    }
    let world = transforms[0].map(f32::from_bits);
    let view = transforms[1].map(f32::from_bits);
    if world[3] != 0.
        || world[7] != 0.
        || world[11] != 0.
        || world[15] != 1.
        || view[3] != 0.
        || view[7] != 0.
        || view[11] != 0.
        || view[15] != 1.
    {
        return None;
    }
    let mut draw = Prepared {
        lights: state.lights,
        ..Prepared::default()
    };
    let m = &mut draw.world_view;
    for r in 0..4 {
        for c in 0..4 {
            for k in 0..4 {
                m[r * 4 + c] =
                    f64::from(world[r * 4 + k]).mul_add(f64::from(view[k * 4 + c]), m[r * 4 + c]);
            }
        }
    }
    // Preserve Apple Clang's contracted operations in the native reference.
    // Cofactors / determinant: inverse transpose for row-vector normals.
    let n = &mut draw.normal;
    n[0] = m[5].mul_add(m[10], -(m[6] * m[9]));
    n[1] = m[6].mul_add(m[8], -(m[4] * m[10]));
    n[2] = m[4].mul_add(m[9], -(m[5] * m[8]));
    n[3] = m[2].mul_add(m[9], -(m[1] * m[10]));
    n[4] = m[0].mul_add(m[10], -(m[2] * m[8]));
    n[5] = m[1].mul_add(m[8], -(m[0] * m[9]));
    n[6] = m[1].mul_add(m[6], -(m[2] * m[5]));
    n[7] = m[2].mul_add(m[4], -(m[0] * m[6]));
    n[8] = m[0].mul_add(m[5], -(m[1] * m[4]));
    let determinant = m[2].mul_add(n[2], m[0].mul_add(n[0], m[1] * n[1]));
    if !determinant.is_finite() || determinant == 0. {
        return None;
    }
    for value in n {
        *value /= determinant;
        if !value.is_finite() {
            return None;
        }
    }
    for (i, light) in draw.lights.iter_mut().enumerate() {
        if state.active & (1 << i) == 0 {
            continue;
        }
        for (position, vector) in [(true, &mut light.position), (false, &mut light.direction)] {
            if (position && light.kind == DIRECTIONAL) || (!position && light.kind == POINT) {
                continue;
            }
            if light.world != 0 {
                let mut next = [0.; 3];
                for c in 0..3 {
                    let mut value = if position {
                        f64::from(view[12 + c])
                    } else {
                        0.
                    };
                    for k in 0..3 {
                        value = f64::from(vector[k]).mul_add(f64::from(view[k * 4 + c]), value);
                    }
                    if !value.is_finite() || value.abs() > f64::from(f32::MAX) {
                        return None;
                    }
                    next[c] = value as f32;
                }
                vector[..3].copy_from_slice(&next);
            }
            if !position {
                let length = f64::from(vector[0])
                    .hypot(f64::from(vector[1]))
                    .hypot(f64::from(vector[2]));
                if length == 0. {
                    return None;
                }
                for value in &mut vector[..3] {
                    *value = (-f64::from(*value) / length) as f32;
                }
            }
        }
    }
    Some(draw)
}

pub(crate) fn normal(draw: &Prepared, normal: &[f32; 4], normalize: bool) -> Option<[f64; 3]> {
    let mut n = [0.; 3];
    for (c, value) in n.iter_mut().enumerate() {
        for (k, input) in normal[..3].iter().enumerate() {
            *value = f64::from(*input).mul_add(draw.normal[k * 3 + c], *value);
        }
        if !value.is_finite() {
            return None;
        }
    }
    if normalize {
        let length = n[0].hypot(n[1]).hypot(n[2]);
        if !length.is_finite() {
            return None;
        }
        if length != 0. {
            for value in &mut n {
                *value /= length;
            }
        }
    }
    Some(n)
}

pub fn vertex(
    state: &Lighting,
    draw: &Prepared,
    material: &[u32; 17],
    position: &[f32; 4],
    normal: &[f32; 4],
    vertex_colors: [Option<&[f32; 4]>; 2],
    specular_viewer: Option<bool>,
) -> Option<[[f32; 4]; 2]> {
    let specular_enabled = specular_viewer.is_some();
    let material = material.map(f32::from_bits);
    let colors: [&[f32]; 4] = std::array::from_fn(|i| {
        if state.vertex_color
            && (1..=2).contains(&state.source[i])
            && let Some(color) = vertex_colors[state.source[i] as usize - 1]
        {
            return &color[..];
        }
        &material[i * 4..i * 4 + 4]
    });
    let mut p = [0.; 3];
    let n = self::normal(draw, normal, state.normalize)?;
    let mut color = [0.; 3];
    let mut specular = [0.; 3];
    if specular_enabled && material[16] < 0. {
        return None;
    }
    for c in 0..3 {
        p[c] = draw.world_view[12 + c];
        for (k, input) in position[..3].iter().enumerate() {
            p[c] = f64::from(*input).mul_add(draw.world_view[k * 4 + c], p[c]);
        }
        if !p[c].is_finite() {
            return None;
        }
        // The original ambient multiply rounds in binary32 before division.
        color[c] = f64::from(colors[3][c])
            + f64::from(colors[1][c] * ((state.ambient >> (16 - c * 8)) & 255) as f32) / 255.;
    }
    let mut viewer = [0., 0., 1.];
    if specular_viewer == Some(true) {
        let distance = p[0].hypot(p[1]).hypot(p[2]);
        for c in 0..3 {
            viewer[c] = if distance == 0. { 0. } else { -p[c] / distance };
        }
    }
    for (i, light) in draw.lights.iter().enumerate() {
        if state.active & (1 << i) == 0 {
            continue;
        }
        let mut direction = std::array::from_fn::<_, 3, _>(|c| {
            if light.kind != DIRECTIONAL {
                f64::from(light.position[c]) - p[c]
            } else {
                f64::from(light.direction[c])
            }
        });
        let mut attenuation = 1.;
        if light.kind != DIRECTIONAL {
            let distance = direction[0].hypot(direction[1]).hypot(direction[2]);
            if distance > f64::from(light.range) {
                continue;
            }
            let denominator = distance.mul_add(
                distance.mul_add(
                    f64::from(light.attenuation[2]),
                    f64::from(light.attenuation[1]),
                ),
                f64::from(light.attenuation[0]),
            );
            if denominator <= 0. || !denominator.is_finite() {
                return None;
            }
            attenuation = 1. / denominator;
            for value in &mut direction {
                *value = if distance != 0. {
                    *value / distance
                } else {
                    0.
                };
            }
            if matches!(light.kind, SPOT1 | SPOT2) {
                let cosine = (0..3)
                    .fold(0., |dot, c| {
                        f64::from(light.direction[c]).mul_add(direction[c], dot)
                    })
                    .clamp(-1., 1.);
                // SPOT1 has one cone in degrees; SPOT2 has two in radians.
                let spot = if light.kind == SPOT1 {
                    if light.phi == 180. {
                        1.
                    } else if cosine < f64::from(light.phi).to_radians().cos() {
                        0.
                    } else {
                        cosine.max(0.).powf(f64::from(light.falloff))
                    }
                } else {
                    let inner = (f64::from(light.theta) / 2.).cos();
                    let outer = (f64::from(light.phi) / 2.).cos();
                    if cosine > inner {
                        1.
                    } else if cosine <= outer {
                        0.
                    } else {
                        ((cosine - outer) / (inner - outer)).powf(f64::from(light.falloff))
                    }
                };
                attenuation *= spot;
            }
        }
        let mut diffuse = 0.;
        for c in 0..3 {
            diffuse = n[c].mul_add(direction[c], diffuse);
        }
        if !diffuse.is_finite() {
            return None;
        }
        diffuse = diffuse.max(0.);
        let mut highlight = 0.;
        if specular_enabled && diffuse > 0. {
            let half = std::array::from_fn::<_, 3, _>(|c| viewer[c] + direction[c]);
            let length = half[0].hypot(half[1]).hypot(half[2]);
            if length != 0. {
                let cosine = (0..3).fold(0., |dot, c| n[c].mul_add(half[c] / length, dot));
                highlight = cosine.clamp(0., 1.).powf(f64::from(material[16]));
            }
        }
        for c in 0..3 {
            color[c] = attenuation.mul_add(
                f64::from(colors[0][c] * light.diffuse[c])
                    .mul_add(diffuse, f64::from(colors[1][c] * light.ambient[c])),
                color[c],
            );
            specular[c] = f64::from(colors[2][c] * light.specular[c])
                .mul_add(attenuation * highlight, specular[c]);
        }
    }
    if !color.iter().chain(&specular).all(|v| v.is_finite()) {
        return None;
    }
    // Like C fmax/fmin, this maps a NaN alpha to zero rather than propagating it.
    let alpha = if colors[0][3] > 0. {
        colors[0][3].min(1.)
    } else {
        0.
    };
    let diffuse = [
        // C fmax maps negative zero to positive zero; Rust clamp preserves it.
        if color[0] <= 0. {
            0.
        } else {
            color[0].min(1.) as f32
        },
        if color[1] <= 0. {
            0.
        } else {
            color[1].min(1.) as f32
        },
        if color[2] <= 0. {
            0.
        } else {
            color[2].min(1.) as f32
        },
        alpha,
    ];
    Some([
        diffuse,
        [
            specular[0].clamp(0., 1.) as f32,
            specular[1].clamp(0., 1.) as f32,
            specular[2].clamp(0., 1.) as f32,
            0.,
        ],
    ])
}
