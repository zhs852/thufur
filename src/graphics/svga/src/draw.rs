use crate::{fog, guest::PointState};
use zerocopy::FromZeros;
mod command;
pub(crate) mod fragment;
pub use crate::ffi::draw::thufur_draw_plan;
pub use command::{CommandPlan, CommandState, Surface, command};

pub(crate) const PIXEL_SAMPLERS: usize = 16;
pub use thufur_shader::reflection::ATTRIBUTES;
pub(crate) const VERTEX_SAMPLER: usize = PIXEL_SAMPLERS;
pub(crate) const SAMPLERS: usize = VERTEX_SAMPLER + 4;
pub(crate) const PRIMITIVES: u32 = 65535;
pub const VERTICES: u32 = PRIMITIVES * 6;
/// VMware SVGA3D_MAX_DRAW_PRIMITIVE_RANGES.
pub const RANGES: usize = 32;

/// A one-bit stencil has only four possible comparison truth tables. Use
/// reference one so REPLACE can also implement saturating increment.
pub(crate) fn depth15_state(s: &mut [u32; 18]) {
    let reference = s[5] & 1;
    let mask = s[6] & 1;
    for index in [4, 12] {
        let compare = |value| match s[index] {
            1 => false,
            2 => reference & mask < value & mask,
            3 => reference & mask == value & mask,
            4 => reference & mask <= value & mask,
            5 => reference & mask > value & mask,
            6 => reference & mask != value & mask,
            7 => reference & mask >= value & mask,
            _ => true,
        };
        s[index] = match (compare(0), compare(1)) {
            (false, false) => 1,
            (false, true) => 3,
            (true, false) => 5,
            (true, true) => 8,
        };
    }
    for index in [8, 9, 10, 13, 14, 15] {
        s[index] = match s[index] {
            3 if reference == 0 => 2,
            4 => 3,
            5 => 2,
            7 | 8 => 6,
            op => op,
        };
    }
    s[5] = 1;
    s[6] = 1;
    s[7] &= 1;
}
#[repr(C)]
#[derive(Clone, Copy, Default, FromZeros)]
pub struct TextureView {
    pub first_level: u32,
    pub levels: u32,
    pub first_layer: u32,
    pub layers: u32,
}

impl TextureView {
    /// Whether the view covers `layers` layers from `face` of mip `level`,
    /// as a draw writes them. An unset traditional view covers the whole
    /// resource; a volume view covers every slice of its mips.
    pub fn overlaps(self, face: u32, level: u32, layers: u32, volume: bool) -> bool {
        self.levels == 0
            || level >= self.first_level
                && level - self.first_level < self.levels
                && (volume
                    || u64::from(face) < u64::from(self.first_layer) + u64::from(self.layers)
                        && u64::from(self.first_layer) < u64::from(face) + u64::from(layers.max(1)))
    }
}

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct Sampler {
    pub u: u32,
    pub v: u32,
    pub mip: u32,
    pub min: u32,
    pub mag: u32,
    pub lod_bias: f32,
    pub mip_base: u32,
    pub anisotropy: u32,
    pub border: u32,
    pub gamma: f32,
    pub w: u32,
    pub view: TextureView,
    pub compare: u32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub buffer_elements: u32,
    pub view_format: u32,
}
impl Default for Sampler {
    fn default() -> Self {
        Self {
            u: 3,
            v: 3,
            mip: 0,
            min: 1,
            mag: 1,
            lod_bias: 0.,
            mip_base: 0,
            anisotropy: 1,
            border: 0,
            gamma: 1.,
            w: 3,
            view: TextureView::default(),
            compare: 0,
            min_lod: -f32::MAX,
            max_lod: f32::MAX,
            buffer_elements: 0,
            view_format: 0,
        }
    }
}
impl Sampler {
    pub(crate) fn valid(&self) -> bool {
        (1..=6).contains(&self.u)
            && (1..=6).contains(&self.v)
            && (1..=6).contains(&self.w)
            && self.mip <= 2
            && self.min <= 3
            && (1..=3).contains(&self.mag)
            && self.lod_bias.is_finite()
            && self.min_lod.is_finite()
            && self.max_lod.is_finite()
            && self.buffer_elements <= thufur_driver_protocol::allocation::resource::BUFFER_ELEMENTS
            && (self.view_format == 0
                || matches!(self.view_format, 63 | 82)
                || thufur_driver_protocol::allocation::resource::color_family(self.view_format)
                    .is_some())
            && self.anisotropy <= 16
            && gamma_valid(self.gamma)
            && (self.compare == 0 || self.compare & !16 <= 8 && self.compare & 15 != 0)
            && (self.view.levels == 0
                && self.view.first_level == 0
                && self.view.first_layer == 0
                && self.view.layers == 0
                || (1..=crate::mips::LEVELS as u32).contains(&self.view.levels)
                    && self.view.first_level < crate::mips::LEVELS as u32
                    && self.view.levels <= crate::mips::LEVELS as u32 - self.view.first_level
                    && (1..=crate::mips::ARRAY_LAYERS).contains(&self.view.layers)
                    && self.view.first_layer < crate::mips::ARRAY_LAYERS
                    && self.view.layers <= crate::mips::ARRAY_LAYERS - self.view.first_layer)
    }
    /// The state as a draw applies it: MIN NONE selects MAG for every
    /// footprint and disables mip sampling, and only an anisotropic MIN keeps
    /// its anisotropy.
    pub fn effective(mut self) -> Self {
        if self.min == 0 {
            self.min = if self.mag == 3 { 2 } else { self.mag };
            self.mip = 0;
            self.mip_base = 0;
        }
        // An anisotropic MIN takes at least one sample, as a set state of
        // zero, inert before then, would ask for none.
        self.anisotropy = if self.min == 3 {
            self.anisotropy.max(1)
        } else {
            1
        };
        self
    }
}
pub fn gamma_valid(gamma: f32) -> bool {
    gamma.is_finite() && (gamma <= 0. || gamma == 1. || gamma == 2.2)
}
pub(crate) fn blend_valid(index: usize, value: u32) -> bool {
    match index {
        0 | 5 => value <= 1,
        1 | 6 => (1..=19).contains(&value),
        2 | 7 => matches!(value, 1..=10 | 12..=19),
        3 | 8 => (1..=5).contains(&value),
        4 => true,
        9 => value <= 15,
        10 => value <= 16,
        _ => false,
    }
}
pub(crate) fn alpha_valid(index: usize, value: u32) -> bool {
    match index {
        0 => value <= 1,
        1 => (1..=8).contains(&value),
        2 => value <= 0x3f800000 || value == 0x80000000,
        _ => false,
    }
}
#[repr(C)]
pub struct Request {
    pub count: u32,
    pub attribute_count: u32,
    pub constant_count: [u32; 2],
    pub constants_present: [u32; 2],
    pub dither: u32,
    pub scissor: u32,
    pub cull: u32,
    pub winding: u32,
    pub depth_range_set: u32,
    pub output_srgb: u32,
    pub booleans: [u32; 2],
    pub flat: u32,
    pub last_pixel: u32,
    pub fill_mode: [u32; 2],
    pub attributes: *const f32,
    pub slots: *const u32,
    pub blend: *const [u32; crate::state::BLEND_STATES],
    pub alpha: *const [u32; 3],
    pub depth: *const [u32; 18],
    pub samplers: *const [Sampler; SAMPLERS],
    pub points: *const PointState,
    pub markers: *const u8,
    pub coordinates: *const [f32; 4],
    pub depth_range: *const [f32; 2],
    pub fog: *const [f32; 4],
    pub fog_formula: *const fog::Draw,
    pub clip_planes: *const [[f32; 4]; 6],
    pub fixed_vertex: u32,
    pub clip_disabled: u32,
    pub alpha_to_coverage: u32,
    pub gpu_inputs: u32,
}
impl Request {
    pub(crate) fn shape_valid(&self) -> bool {
        (1..=VERTICES).contains(&self.count)
            && self.count.is_multiple_of(3)
            && self.gpu_inputs <= 1
            && (self.gpu_inputs != 0 || !self.attributes.is_null())
            && (1..=ATTRIBUTES as u32).contains(&self.attribute_count)
            && self
                .constant_count
                .iter()
                .zip(self.constants_present)
                .all(|(&count, present)| count <= 256 && (count == 0 || present != 0))
    }
}
pub(crate) struct Input<'a> {
    pub request: &'a Request,
    pub slots: &'a [u32],
    pub blend: &'a [u32; crate::state::BLEND_STATES],
    pub alpha: &'a [u32; 3],
    pub depth: &'a [u32; 18],
    pub samplers: &'a [Sampler; SAMPLERS],
    pub points: Option<&'a PointState>,
    pub markers: Option<&'a [u8]>,
    pub coordinates: Option<&'a [[f32; 4]]>,
    pub depth_range: &'a [f32; 2],
    pub fog: &'a [f32; 4],
    pub fog_formula: &'a fog::Draw,
    pub clip_planes: &'a [[f32; 4]; 6],
}
#[repr(C)]
pub struct Plan {
    pub samplers: [Sampler; SAMPLERS],
    pub near: f64,
    pub far: f64,
    pub endpoints: u32,
}
pub(crate) fn plan(input: Input<'_>) -> Option<Plan> {
    let r = input.request;
    let (alpha, depth, fog) = (input.alpha, input.depth, input.fog);
    if r.dither > 1
        || r.scissor > 1
        || !(1..=4).contains(&r.cull)
        || !(1..=2).contains(&r.winding)
        || r.depth_range_set > 1
        || r.output_srgb > 1
        || r.booleans.iter().any(|&v| v > u16::MAX as u32)
        || r.fixed_vertex > 1
        || r.clip_disabled > 1
        || r.alpha_to_coverage > 3
        || r.flat > 1
        || r.last_pixel > 1
        || r.fill_mode.iter().any(|&v| v > 2)
        || input
            .slots
            .iter()
            .enumerate()
            .any(|(i, &slot)| slot > 225 || input.slots[..i].contains(&slot))
        || input
            .blend
            .iter()
            .enumerate()
            .any(|(i, &v)| !blend_valid(i, v))
        || alpha
            .iter()
            .enumerate()
            .any(|(i, &v)| !(alpha_valid(i, v) || i == 1 && alpha[0] == 0 && v == 0))
        || input
            .points
            .is_some_and(|p| (input.markers.is_none() && !r.fill_mode.contains(&2)) || !p.valid())
        || input.markers.is_some_and(|s| s.iter().any(|&v| v > 3))
        || !input.fog_formula.valid()
        || input.clip_planes.iter().flatten().any(|v| !v.is_finite())
        || fog
            .iter()
            .any(|&v| !v.is_finite() || !(0. ..=1.).contains(&v))
        || (fog[3] != 0. && fog[3] != 1.)
    {
        return None;
    }
    if let Some(coordinates) = input.coordinates {
        let markers = input.markers?;
        if coordinates.iter().zip(markers).any(|(p, &marker)| {
            p.iter().any(|v| !v.is_finite())
                || (p[3] != 0. && p[3] != 1.)
                || (p[3] != 0. && (marker != 1 || p[2] <= 0.))
        }) {
            return None;
        }
    }
    if depth[0] > 1
        || depth[1] > 1
        || depth[3] > 1
        || depth[11] > 1
        || depth[5..8].iter().any(|&v| v > 255)
        || [2, 4, 8, 9, 10]
            .iter()
            .any(|&i| !(1..=8).contains(&depth[i]))
        || depth[11] != 0 && depth[12..16].iter().any(|v| !(1..=8).contains(v))
        || depth[16..].iter().any(|&v| !f32::from_bits(v).is_finite())
    {
        return None;
    }
    let mut samplers = *input.samplers;
    for (unit, state) in samplers.iter_mut().enumerate() {
        if !state.valid() || unit >= VERTEX_SAMPLER && (state.min == 3 || state.mag == 3) {
            return None;
        }
        *state = state.effective();
    }
    let [near, far] = if r.depth_range_set != 0 {
        if !input.depth_range.iter().all(|v| v.is_finite()) {
            return None;
        }
        input.depth_range.map(|v| f64::from(v).clamp(0., 1.))
    } else {
        [0., 1.]
    };
    Some(Plan {
        samplers,
        near,
        far,
        endpoints: u32::from(
            r.last_pixel != 0 && input.markers.is_some_and(|s| s.iter().any(|&v| v >= 2)),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::Sampler;

    #[test]
    fn zero_anisotropy_draws_with_one_sample() {
        let state = Sampler {
            min: 3,
            anisotropy: 0,
            ..Sampler::default()
        };
        assert!(state.valid());
        assert_eq!(state.effective().anisotropy, 1);
    }
}
