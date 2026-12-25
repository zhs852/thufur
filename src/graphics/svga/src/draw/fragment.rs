//! The parameters a draw's fragment program reads, packed from its state.
use super::{PIXEL_SAMPLERS, Sampler};
use crate::{
    fog, format, pixels,
    state::BLEND_STATES,
    targets::{COLOR_TARGETS, ColorTarget},
};
use zerocopy::FromZeros;

const BLEND_ENABLE: usize = 0;
const BLEND_SRC: usize = 1;
const BLEND_COLOR: usize = 4;
const BLEND_SEPARATE: usize = 5;
const BLEND_SRC_ALPHA: usize = 6;
const BLEND_LOGIC: usize = 10;
/// The green scale R5G6B5 dithers by.
const GREEN6: f32 = 63.;

/// The shader library's `MetalFragmentParams`.
#[derive(FromZeros)]
#[repr(C)]
pub struct Params {
    pub values: [f32; 16],
    pub blend: [u32; 8],
    pub color: [f32; 4],
    pub lod_bias: [f32; 16],
    pub sampler_state: [[u32; 4]; 16],
    pub address_w: [u32; 16],
    pub border_color: [[f32; 4]; 16],
    pub fog_color: [f32; 4],
    pub fog_params: [f32; 4],
    pub fog_matrix: [[f32; 4]; 4],
    pub depth_bias: [f32; 4],
    pub line: [f32; 4],
    pub line_state: [f32; 4],
    pub line_segment: [f32; 4],
    pub bound: [u32; 4],
    pub shadow: [u32; 16],
    pub lod_clamp: [[f32; 2]; 16],
    pub buffer_elements: [u32; 16],
    pub targets: [[f32; 4]; COLOR_TARGETS],
    pub multisample: [u32; 2],
    pub sample_depth: [f32; 2],
    pub depth_clamp: [f32; 4],
    pub coverage: [u32; 4],
    pub primitive: [u32; 4],
    pub spill_offsets: [[u32; 4]; 2],
    pub spill_layout: [u32; 4],
    pub target_blend: [[u32; 4]; COLOR_TARGETS],
    pub target_alpha_blend: [[u32; 4]; COLOR_TARGETS],
    pub logic: [u32; COLOR_TARGETS],
}

/// What a draw samples through a pixel sampler.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Image {
    pub format: u32,
    pub levels: u32,
    pub depth_compare: u32,
    pub bound: bool,
}
impl Image {
    fn encoded_depth(&self) -> bool {
        self.depth_compare == 2
    }
}

/// A draw's state as its fragment parameters take it; see `draw.h`.
#[repr(C)]
pub(crate) struct Input {
    pub samplers: *const [Sampler; PIXEL_SAMPLERS],
    pub blend: *const [u32; BLEND_STATES],
    pub alpha_test: *const [u32; 3],
    pub fog: *const [f32; 4],
    pub fog_formula: *const fog::Draw,
    pub blend_color: *const [f32; 4],
    pub scissor: *const [u32; 4],
    pub colors: *const [ColorTarget; COLOR_TARGETS],
    pub images: [Image; PIXEL_SAMPLERS],
    pub views: [u32; COLOR_TARGETS],
    pub near: f64,
    pub far: f64,
    pub depth_bias: [f32; 2],
    pub bias_clamp: f32,
    pub target_format: u32,
    pub target_width: u32,
    pub target_height: u32,
    pub samples: u32,
    pub sample_mask: u32,
    pub alpha_to_coverage: u32,
    pub primitive_period: u32,
    pub dither_scale: u32,
    pub normal_mask: u32,
    pub biased: bool,
    pub clip_disabled: bool,
    pub uav_only: bool,
    pub sample_state_set: bool,
    pub antialias: bool,
    pub primitive_output: bool,
    pub fetch: bool,
    pub capture: bool,
    pub output_srgb: bool,
    pub manual_srgb: bool,
    pub dither: bool,
    pub uncolored_discard: bool,
    pub split_samples: bool,
}

pub(crate) struct Fragment<'a> {
    pub input: &'a Input,
    pub samplers: &'a [Sampler; PIXEL_SAMPLERS],
    pub blend: &'a [u32; BLEND_STATES],
    pub alpha_test: &'a [u32; 3],
    pub fog: &'a [f32; 4],
    pub fog_formula: &'a fog::Draw,
    pub blend_color: Option<&'a [f32; 4]>,
    pub scissor: Option<&'a [u32; 4]>,
    pub colors: Option<&'a [ColorTarget; COLOR_TARGETS]>,
}

/// The RGB and alpha source, destination and equation of a blend state.
fn factors(blend: &[u32; BLEND_STATES]) -> ([u32; 3], [u32; 3]) {
    let alpha = if blend[BLEND_SEPARATE] != 0 {
        BLEND_SRC_ALPHA
    } else {
        BLEND_SRC
    };
    (
        std::array::from_fn(|i| blend[BLEND_SRC + i]),
        std::array::from_fn(|i| blend[alpha + i]),
    )
}

/// Whether a target of `format` holds normalized color the shader scales.
fn scaled(format: u32) -> u32 {
    if pixels::render_scale(format) != 0 {
        2
    } else {
        0
    }
}

impl Params {
    /// Packs what a draw's state sets, leaving the rest as it was.
    pub(crate) fn pack(&mut self, draw: &Fragment) {
        let input = draw.input;
        self.pack_raster(draw);
        self.pack_blend(draw);
        for (i, (sampler, image)) in draw.samplers.iter().zip(&input.images).enumerate() {
            self.bound[0] |= u32::from(image.bound) << i;
            self.bound[1] |= u32::from(pixels::texel_channels(image.format) & 8 == 0) << i;
            self.lod_bias[i] = sampler.lod_bias;
            self.lod_clamp[i] = [sampler.min_lod, sampler.max_lod];
            self.buffer_elements[i] = sampler.buffer_elements;
            let base = if sampler.mip != 0 && image.levels != 0 {
                sampler.mip_base.min(image.levels - 1)
            } else {
                0
            };
            self.sampler_state[i] = [base, sampler.mag, sampler.u, sampler.v];
            self.address_w[i] = sampler.w;
            // DX comparison samplers carry their function and clamp at bit
            // 20; legacy depth comparison keeps LESS_EQUAL.
            let filter = sampler.min | sampler.anisotropy << 8 | sampler.mip << 17;
            self.shadow[i] = if sampler.compare != 0 {
                filter | sampler.compare << 20 | pixels::comparison_precision(image.format) << 25
            } else if image.depth_compare != 0 {
                filter | u32::from(image.encoded_depth()) << 16
            } else {
                0
            };
            self.border_color[i] = pixels::clear_color(sampler.border, false);
            if image.encoded_depth() {
                let depth = &mut self.border_color[i][0];
                *depth = pixels::depth::encode(pixels::depth::quantize(*depth, true));
            }
        }
    }

    fn pack_raster(&mut self, draw: &Fragment) {
        let input = draw.input;
        if input.clip_disabled {
            self.depth_clamp[..2].copy_from_slice(&[input.near as f32, input.far as f32]);
        } else {
            self.depth_clamp[..2].copy_from_slice(&[0., 1.]);
        }
        if input.biased {
            self.depth_bias[..2].copy_from_slice(&input.depth_bias);
            self.depth_bias[2] = 1.;
            self.depth_clamp[2] = input.bias_clamp;
        }
        let fog = draw.fog_formula;
        self.fog_color = *draw.fog;
        self.fog_params = [fog.mode as f32, fog.start, fog.end, fog.density];
        self.fog_matrix = fog.matrix;
        if let Some(&[x, y, width, height]) = draw.scissor {
            let (x, y) = (x.min(input.target_width), y.min(input.target_height));
            let right = x + width.min(input.target_width - x);
            let bottom = y + height.min(input.target_height - y);
            self.values[..5].copy_from_slice(&[x, y, right, bottom, 1].map(|value| value as f32));
        }
        let [enable, function, reference] = *draw.alpha_test;
        self.values[5] = enable as f32;
        self.values[6] = function as f32;
        self.values[7] = f32::from_bits(reference);
        let masked = !input.uav_only && input.samples > 1 && input.sample_state_set;
        self.multisample = [
            if masked { input.sample_mask } else { u32::MAX },
            input.antialias.into(),
        ];
        self.coverage[0] = input.samples;
        self.coverage[1] = matches!(input.alpha_to_coverage, 1 | 3).into();
        self.coverage[2] = (input.alpha_to_coverage == 3).into();
        self.coverage[3] = input.split_samples.into();
        self.primitive[2] = input.primitive_period;
        self.primitive[3] = if input.primitive_output {
            1
        } else if input.fetch {
            2
        } else {
            0
        };
        self.sample_depth = [(input.far - input.near) as f32, input.near as f32];
        self.values[9] = input.dither_scale as f32;
        self.values[10] = if input.target_format == format::R5G6B5 {
            GREEN6
        } else {
            input.dither_scale as f32
        };
        self.values[11] = input.normal_mask as f32;
    }

    fn pack_blend(&mut self, draw: &Fragment) {
        let (input, blend) = (draw.input, draw.blend);
        let srgb = if input.capture {
            input.output_srgb
        } else {
            input.manual_srgb
        };
        self.blend[3] = u32::from(srgb) | scaled(input.target_format);
        self.targets[0][3] = blend[BLEND_ENABLE] as f32;
        if let Some(colors) = draw.colors {
            self.blend[3] = scaled(input.views[0]);
            for (i, (color, &view)) in colors.iter().zip(&input.views).enumerate() {
                // An absent view has format zero; A8 has no RGB to encode or dither.
                let rgb = view != 0 && view != format::ALPHA8;
                let scale = pixels::render_scale(view) as f32;
                self.targets[i] = [
                    u8::from(rgb && color.srgb != 0).into(),
                    if scale == 0. {
                        -1.
                    } else if input.dither && rgb {
                        scale
                    } else {
                        0.
                    },
                    if view == format::R5G6B5 {
                        GREEN6
                    } else {
                        scale
                    },
                    color.blend[BLEND_ENABLE] as f32,
                ];
                self.logic[i] = color.blend[BLEND_LOGIC];
                let (rgb, alpha) = factors(&color.blend);
                self.target_blend[i][..3].copy_from_slice(&rgb);
                self.target_alpha_blend[i][..3].copy_from_slice(&alpha);
            }
        } else {
            self.logic[0] = blend[BLEND_LOGIC];
        }
        self.blend[7] = input.uncolored_discard.into();
        let (rgb, alpha) = factors(blend);
        self.blend[..3].copy_from_slice(&rgb);
        self.blend[4..7].copy_from_slice(&alpha);
        self.color = draw
            .blend_color
            .copied()
            .unwrap_or_else(|| pixels::clear_color(blend[BLEND_COLOR], false));
    }
}
