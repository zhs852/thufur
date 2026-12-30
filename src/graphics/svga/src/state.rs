use crate::{draw, fog, guest, vertex};
mod clear;
mod raster;
pub use clear::{ClearPlan, clear};
mod texture;
pub use raster::clip_planes;
pub use raster::{Raster, raster};
use std::ffi::CStr;

pub const BLEND_STATES: usize = 11;
pub use texture::{Binding, Texture, defaults as texture_defaults, texture};
pub struct Error {
    pub reason: &'static CStr,
    pub id: u32,
    pub value: u32,
    pub trace: u32,
    pub stage: u32,
}
impl Error {
    fn new(reason: &'static CStr, id: u32, value: u32, trace: u32) -> Self {
        Self {
            reason,
            id,
            value,
            trace,
            stage: 0,
        }
    }
}
#[repr(C)]
pub struct Render {
    pub mask: u64,
    pub depth: [u32; 18],
    pub points: guest::PointState,
    pub lines: guest::LineState,
    pub fog: fog::State,
    pub dither: u32,
    pub output_gamma: u32,
    pub specular: u32,
    pub local_viewer: u32,
    pub texture_factor: u32,
    pub cull: u32,
    pub winding: u32,
    pub shade: u32,
    pub last_pixel: u32,
    pub fill: [u32; 2],
    pub scissor: u32,
    pub alpha: [u32; 3],
    pub alpha_set: u32,
    pub blend: [u32; crate::state::BLEND_STATES],
    pub blend_set: u32,
    pub wrap: [u32; 16],
    pub lighting: u32,
    pub normalize: u32,
    pub vertex_color: u32,
    pub ambient: u32,
    pub sources: [u32; 4],
    pub legacy_defaults: u32,
    pub sample_mask: u32,
    pub color_mask: [u32; 3],
    pub clip_mask: u32,
    pub vertex_blend: u32,
    pub indexed_blend: u32,
    pub multisample_antialias: u32,
    pub clip_disabled: u32,
    pub alpha_to_coverage: u32,
    pub tween_factor: u32,
}
pub fn alpha_index(id: u32) -> Option<usize> {
    [3, 37, 42].iter().position(|&v| v == id)
}
pub fn blend_index(id: u32) -> Option<usize> {
    [5, 32, 33, 34, 56, 93, 94, 95, 96, 47]
        .iter()
        .position(|&v| v == id)
}
fn depth_index(id: u32) -> Option<usize> {
    [
        1, 2, 36, 8, 38, 13, 14, 15, 39, 40, 41, 57, 58, 59, 60, 61, 63, 64,
    ]
    .iter()
    .position(|&v| v == id)
}
pub fn blend_ready(blend: &[u32; crate::state::BLEND_STATES], set: u32) -> bool {
    if blend[0] == 0 {
        return true;
    }
    let mut required = (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5);
    if blend[5] != 0 {
        required |= (1 << 6) | (1 << 7) | (1 << 8);
    }
    let constant = |factor| matches!(factor, 12 | 13 | 18 | 19);
    if constant(blend[1])
        || constant(blend[2])
        || (blend[5] != 0 && (constant(blend[6]) || constant(blend[7])))
    {
        required |= 1 << 4;
    }
    set & required == required
}
/// Whether a state the rules do not model holds its D3D default, which a
/// driver that sends every state does: ZBIAS and ZVISIBLE.
fn legacy_render_default(id: u32, value: u32) -> bool {
    match id {
        45 => value == 0,
        66 => value <= 1,
        _ => false,
    }
}
/// Whether `value` is the INVALID member, 0, of the SVGA enumeration state
/// `id` takes: the fill mode, shade mode, blend factors and equations, faces,
/// winding, comparisons and stencil operations. VMware's Windows drivers send
/// it for a state they leave as it is.
fn invalid_enumerant(id: u32, value: u32) -> bool {
    match id {
        29 => value & 0xffff == 0,
        30 | 32..=41 | 43 | 58..=61 | 94..=96 => value == 0,
        _ => false,
    }
}
pub fn render(s: &mut Render, words: &[u32]) -> Result<(), Error> {
    if words.len() < 3 || !(words.len() - 1).is_multiple_of(2) {
        return Err(Error::new(c"invalid raster command length", 0, 0, 0));
    }
    for pair in words[1..].as_chunks::<2>().0 {
        let (id, value) = (pair[0], pair[1]);
        let fail = |reason, trace| Error::new(reason, id, value, trace);
        if invalid_enumerant(id, value) {
            continue;
        }
        if id == 68 {
            if value > 1 {
                return Err(fail(c"invalid clipping state", 1));
            }
            s.clip_disabled = 1 - value;
            continue;
        }
        if id == 29 {
            let mode = value & 65535;
            let face = value >> 16;
            if !matches!(mode, 1..=3) || !matches!(face, 0 | 2..=4) {
                return Err(fail(c"unsupported fill mode or face", 1));
            }
            for (i, fill) in s.fill.iter_mut().enumerate() {
                if face == 0 || face == 4 || face == i as u32 + 2 {
                    *fill = mode;
                }
            }
            s.mask |= 1 << id;
            continue;
        }
        if id == 67 {
            if value > 1 {
                return Err(fail(c"invalid last pixel state", 0));
            }
            s.last_pixel = value;
            continue;
        }
        if id == 87 {
            if value > 1 {
                return Err(fail(c"invalid indexed vertex blend state", 1));
            }
            s.indexed_blend = value;
            continue;
        }
        if id == 62 {
            if !vertex::blend_valid(value) {
                return Err(fail(c"invalid vertex blend state", 1));
            }
            s.vertex_blend = value;
            continue;
        }
        if id == 88 {
            if !f32::from_bits(value).is_finite() {
                return Err(fail(c"invalid vertex tween factor", 1));
            }
            s.tween_factor = value;
            continue;
        }
        if matches!(id, 31 | 89 | 98) {
            let mut lines = s.lines;
            if id == 31 {
                lines.pattern = value;
            } else if id == 89 {
                lines.antialias = value;
            } else {
                lines.width = value;
            }
            if !lines.valid() {
                return Err(fail(c"invalid line width or pattern", 1));
            }
            s.lines = lines;
            continue;
        }
        if let Some(index) = guest::point_state_index(id) {
            if !guest::point_state_value_valid(id, value) {
                return Err(fail(c"invalid point render state", 0));
            }
            s.points.values[index] = value;
            s.mask |= 1 << id;
            continue;
        }
        if id == 27 {
            if value > 63 {
                return Err(fail(c"invalid clip plane mask", 1));
            }
            s.clip_mask = value;
            s.mask |= 1 << id;
            continue;
        }
        if id == 85 {
            if value > 1 {
                return Err(fail(c"invalid multisample antialias state", 1));
            }
            s.multisample_antialias = value;
            continue;
        }
        if id == 97 {
            if value > 2 {
                return Err(fail(c"unsupported transparency antialias mode", 1));
            }
            s.alpha_to_coverage = value;
            continue;
        }
        // The sample mask applies only to multisampling.
        if id == 86 {
            s.sample_mask = value;
            continue;
        }
        if (90..=92).contains(&id) {
            if value > 15 {
                return Err(fail(c"invalid color write mask", 0));
            }
            s.color_mask[(id - 90) as usize] = value;
            continue;
        }
        if id == 65 {
            if !draw::gamma_valid(f32::from_bits(value)) {
                return Err(fail(c"unsupported output gamma", 0));
            }
            s.output_gamma = value;
            continue;
        }
        if (69..=84).contains(&id) {
            if value > 15 {
                return Err(fail(c"invalid texture wrapping mask", 0));
            }
            s.wrap[(id - 69) as usize] = value;
            continue;
        }
        if matches!(id, 6 | 16..=18 | 25 | 28 | 46) {
            if !fog::value_valid(id, value) {
                return Err(fail(c"unsupported or nonfinite fog state", 1));
            }
            match id {
                6 => s.fog.enabled = value,
                16 => s.fog.start = f32::from_bits(value),
                17 => s.fog.end = f32::from_bits(value),
                18 => s.fog.density = f32::from_bits(value),
                25 => s.fog.color = value,
                28 => s.fog.mode = value,
                46 => s.fog.range = value,
                _ => unreachable!(),
            }
        } else if id == 53 {
            s.texture_factor = value;
        } else if id == 4 && value <= 1 {
            s.dither = value;
        } else if matches!(id, 7 | 9 | 10 | 26 | 48..=52 | 54) {
            let maximum = if id == 26 {
                u32::MAX
            } else if (49..=52).contains(&id) {
                2
            } else {
                1
            };
            if value > maximum {
                return Err(fail(c"invalid lighting render state", 0));
            }
            match id {
                7 => s.specular = value,
                9 => s.lighting = value,
                10 => s.normalize = value,
                26 => s.ambient = value,
                48 => s.vertex_color = value,
                49 => s.sources[0] = value,
                50 => s.sources[2] = value,
                51 => s.sources[1] = value,
                52 => s.sources[3] = value,
                54 => s.local_viewer = value,
                _ => unreachable!(),
            }
        } else if matches!(id, 35 | 43) {
            if !(1..=if id == 35 { 4 } else { 2 }).contains(&value) {
                return Err(fail(c"invalid mesh face state", 0));
            }
            if id == 35 {
                s.cull = value;
            } else {
                s.winding = value;
            }
        } else if let Some(index) = depth_index(id) {
            let valid = match id {
                1 | 2 | 8 | 57 => value <= 1,
                13 => value <= 255,
                14 | 15 => true,
                63 | 64 => f32::from_bits(value).is_finite(),
                _ => (1..=8).contains(&value),
            };
            if !valid {
                return Err(fail(c"invalid depth/stencil state", 1));
            }
            s.depth[index] = if matches!(id, 14 | 15) {
                value & 255
            } else {
                value
            };
        } else if id == 30 && matches!(value, 1 | 2) {
            s.shade = value;
        } else if let Some(index) = alpha_index(id) {
            if !draw::alpha_valid(index, value) {
                return Err(fail(c"invalid alpha test state", 0));
            }
            s.alpha[index] = value;
            s.alpha_set |= 1 << index;
            if id != 3 {
                continue;
            }
        } else if id == 55 {
            if value > 1 {
                return Err(fail(c"invalid scissor enable", 0));
            }
            s.scissor = value;
        } else if let Some(index) = blend_index(id) {
            if !draw::blend_valid(index, value) {
                return Err(fail(c"unsupported blend state", 0));
            }
            s.blend[index] = value;
            s.blend_set |= 1 << index;
            if id != 5 && id != 47 {
                continue;
            }
        } else if legacy_render_default(id, value) {
            s.legacy_defaults = 1;
        } else if !(id == 44 && value == 1) {
            // Of the states left, only a left-handed COORDINATETYPE is taken.
            return Err(fail(c"unsupported render state", 1));
        }
        if id < 64 {
            s.mask |= 1 << id;
        }
    }
    if !s.points.valid() {
        return Err(Error::new(c"point size minimum exceeds maximum", 0, 0, 0));
    }
    Ok(())
}
