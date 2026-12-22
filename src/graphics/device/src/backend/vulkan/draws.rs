//! Legacy draws: records of packed attributes through a vertex and a pixel
//! program, into up to four color targets and a depth-stencil target.
use super::{
    INVALID, Vulkan,
    commands::Shared,
    context::Features,
    error, formats,
    images::Image,
    pipelines::{Color, Inputs, Key},
    recording::{Pass, Recording, Shape, runs},
    shaders::Compiled,
    unsupported,
};
use crate::backend::*;
use ash::vk;
use std::{collections::HashMap, mem::MaybeUninit, slice};
use thufur_shader::spirv;
use thufur_svga::{guest::LineState, mips::TextureKind};
use zerocopy::{FromZeros, IntoBytes};

/// THUFUR_BLEND_* indices.
const BLEND_ENABLE: usize = 0;
pub(super) const BLEND_COLOR: usize = 4;
const BLEND_LOGIC: usize = 10;

/// ThufurFillMode.
const FILL_SOLID: u32 = 0;
const FILL_LINE: u32 = 1;
const FILL_POINT: u32 = 2;

/// The vertex units' first sampler among a draw's.
const VERTEX_UNITS: usize = THUFUR_VERTEX_SAMPLER as usize;

/// The default of a vertex input no attribute feeds.
const DEFAULT_INPUT: [f32; 4] = [0., 0., 0., 1.];

/// Validates a draw's state and plans its sampling and depth range, as
/// `thufur_draw_prepare` does for the Metal backend.
fn plan(d: &ThufurDraw) -> Option<draw::Plan> {
    let r = &d.raster;
    if r.sample_state_set > 1 || r.multisample_antialias > 1 {
        return None;
    }
    let request = draw::Request {
        count: d.vertex_count,
        attribute_count: d.attribute_count,
        constant_count: [d.vertex_constant_count, d.pixel_constant_count],
        constants_present: [
            u32::from(!d.vertex_constants.is_null()),
            u32::from(!d.pixel_constants.is_null()),
        ],
        dither: d.dither,
        scissor: r.scissor_enabled,
        cull: r.cull_face,
        winding: r.front_winding,
        depth_range_set: r.depth_range_set,
        output_srgb: r.output_srgb,
        booleans: [r.vertex_booleans, r.pixel_booleans],
        flat: r.flat,
        last_pixel: r.last_pixel,
        fill_mode: r.fill_mode,
        attributes: d.attributes,
        slots: d.slots.as_ptr(),
        blend: d.blend.as_ptr().cast(),
        alpha: d.alpha_test.as_ptr().cast(),
        // The depth-stencil state's first 18 words, through the bias.
        depth: (&raw const d.depth_stencil).cast(),
        samplers: (&raw const d.samplers).cast(),
        points: if r.points.is_null() {
            r.polygon_points
        } else {
            r.points
        },
        markers: r.primitive_types,
        coordinates: r.point_coordinates.cast_const(),
        depth_range: &r.depth_range,
        fog: &r.fog,
        fog_formula: &r.fog_formula,
        clip_planes: &r.clip_planes,
        fixed_vertex: r.fixed_vertex,
        clip_disabled: r.clip_disabled,
        alpha_to_coverage: r.alpha_to_coverage,
        gpu_inputs: 0,
    };
    let mut plan = MaybeUninit::uninit();
    // SAFETY: The request borrows the draw's arrays, which the device keeps
    // live and sized as the draw says for the call.
    unsafe { draw::thufur_draw_plan(&request, plan.as_mut_ptr()) }
        // SAFETY: An accepted request wrote the plan.
        .then(|| unsafe { plan.assume_init() })
}

/// What a legacy draw asks for that this backend does not do yet.
fn unsupported_state(d: &ThufurDraw, features: &Features) -> Option<&'static str> {
    let r = &d.raster;
    let b = &d.blend;
    let dual = |factor: u32| (14..=17).contains(&factor);
    let (records, line) = drawn_lines(d);
    Some(
        if r.fill_mode.contains(&FILL_POINT) || !r.polygon_points.is_null() {
            "point fill"
        } else if r.fill_mode.contains(&FILL_LINE) && !features.wireframe {
            "wireframe without line fill"
        } else if line.pattern != 0 && line.pattern >> 16 != 65535 {
            "stippled lines"
        } else if line.antialias != 0 && !features.smooth_lines {
            "antialiased lines"
        } else if line.antialias != 0 && r.alpha_to_coverage != 0 {
            "antialiased lines with alpha to coverage"
        } else if line.antialias == 0
            && records
            && r.last_pixel != 0
            && f32::from_bits(line_width(line.width, features.line_width)).round() > 1.
        {
            "wide lines with their last pixel"
        } else if r.clip_disabled == 0
            && !features.clip_distance
            && r.clip_planes.iter().flatten().any(|&v| v != 0.)
        {
            "user clip planes without clip distances"
        } else if !r.wrap.is_null()
        // SAFETY: A set wrap points to the context's 16 words.
        && unsafe { slice::from_raw_parts(r.wrap, 16) }.iter().any(|&w| w != 0)
        {
            "texture coordinate wrapping"
        } else if b[BLEND_LOGIC] != 0 {
            "logic operations"
        } else if b[BLEND_ENABLE] != 0 && [b[1], b[2], b[6], b[7]].into_iter().any(dual) {
            "dual-source blending"
        } else if r.alpha_to_coverage > 1 {
            "alpha-to-coverage dithering"
        } else if !r.viewport.is_null() || r.forced_samples != 0 {
            "DX viewports and forced samples"
        } else if r.depth_bias != 0. || r.depth_bias_slope != 0. || r.depth_bias_clamp != 0. {
            "DX depth bias"
        } else {
            return None;
        },
    )
}

/// Whether a legacy draw has line records, and the state of the lines it
/// draws, records or wireframe, the default if none.
fn drawn_lines(d: &ThufurDraw) -> (bool, LineState) {
    let records = markers(d).is_some_and(|m| {
        m.iter().any(|&k| {
            matches!(
                u32::from(k),
                THUFUR_PRIMITIVE_LINE | THUFUR_PRIMITIVE_LINE_CONTINUE
            )
        })
    });
    let lines = records || d.raster.fill_mode.contains(&FILL_LINE);
    // SAFETY: A set line state points to the context's.
    let line = unsafe { d.raster.lines.as_ref() }
        .copied()
        .filter(|_| lines)
        .unwrap_or_default();
    (records, line)
}

/// The width lines of the guest's `width` draw at, within the device's
/// range, as the bits of an `f32`.
pub(super) fn line_width(width: u32, widest: f32) -> u32 {
    // 64 is the device's own MAX_LINE_WIDTH.
    f32::from_bits(width)
        .clamp(1., widest.clamp(1., 64.))
        .to_bits()
}

/// The primitive kind of each record of three vertices, if they differ.
fn markers(d: &ThufurDraw) -> Option<&[u8]> {
    let markers = d.raster.primitive_types;
    // SAFETY: Set markers hold one byte a record for the call.
    (!markers.is_null())
        .then(|| unsafe { slice::from_raw_parts(markers, (d.vertex_count / 3) as usize) })
}

/// The fixed-function vectors of the vertex block: the clip planes, then
/// the point state of a draw whose points expand after the program.
fn vertex_fixed(r: &ThufurRasterState) -> [[f32; 4]; 8] {
    let mut fixed = [[0.; 4]; 8];
    if r.clip_disabled == 0 {
        fixed[spirv::FIXED_PLANES..][..6].copy_from_slice(&r.clip_planes);
    }
    // SAFETY: A set point state points to the context's.
    let point = unsafe { r.points.as_ref() }.copied().unwrap_or_default();
    let value = |i: usize| f32::from_bits(point.values[i]);
    let maximum = value(4).min(64.);
    fixed[spirv::FIXED_POINT] = [
        value(2),
        value(3).min(maximum),
        maximum,
        f32::from(u8::from(r.clip_disabled == 0)),
    ];
    fixed
}

/// The fixed-function vectors of the pixel block: the fog.
fn pixel_fixed(r: &ThufurRasterState) -> [[f32; 4]; 8] {
    let mut fixed = [[0.; 4]; 8];
    let fog = &r.fog_formula;
    fixed[spirv::FIXED_FOG_COLOR] = r.fog;
    fixed[spirv::FIXED_FOG] = [fog.mode as f32, fog.start, fog.end, fog.density];
    fixed[spirv::FIXED_FOG_MATRIX..][..4].copy_from_slice(&fog.matrix);
    fixed
}

/// Two bits a sampler of the kind of image bound to it, and the units
/// bound, for `Vulkan::program`.
fn bound_kinds(images: &HashMap<u32, Image>, textures: &[u32]) -> Result<(u32, u32), i32> {
    let (mut kinds, mut mask) = (0, 0);
    for (s, &slot) in textures.iter().enumerate() {
        if slot == u32::MAX {
            continue;
        }
        let kind = match images.get(&slot).ok_or(INVALID)?.kind {
            TextureKind::Cube => 1,
            TextureKind::Volume => 2,
            _ => 0,
        };
        (kinds, mask) = (kinds | kind << (2 * s), mask | 1 << s);
    }
    Ok((kinds, mask))
}

/// Whether a unit sampling `image` compares depth.
fn compares(image: &Image) -> bool {
    image.aspect != vk::ImageAspectFlags::COLOR && image.compare == 1
}

/// The samplers of a program drawn from the units at `first` that compare.
fn compared(images: &HashMap<u32, Image>, d: &ThufurDraw, first: usize, p: &Compiled) -> u16 {
    p.program
        .samplers
        .iter()
        .filter(|&&s| {
            images
                .get(&d.textures[first + usize::from(s)])
                .is_some_and(compares)
        })
        .fold(0, |mask, &s| mask | 1 << s)
}

fn legacy_registers(integers: *const u32, fixed: &[[f32; 4]; 8]) -> [u32; 96] {
    let mut words = [0; 96];
    if !integers.is_null() {
        // SAFETY: A stage's integer registers are 16 of four words.
        words[..64].copy_from_slice(unsafe { slice::from_raw_parts(integers, 64) });
    }
    for (word, value) in words[64..].iter_mut().zip(fixed.as_flattened()) {
        *word = value.to_bits();
    }
    words
}

/// A stage's uniform block, laid out as `spirv::BLOCK_*` says.
pub(super) fn block(
    clip: [f32; 4],
    control: [u32; 4],
    registers: &[u32],
    constants: &[spirv::Constant],
    values: *const f32,
    count: u32,
    classes: &[[u32; 2]],
) -> Vec<u32> {
    let header = (spirv::BLOCK_INTEGERS / 4 + registers.len()).max(spirv::BLOCK_CONSTANTS / 4);
    let mut words = Vec::with_capacity(header + 4 * (constants.len().max(1) + classes.len()));
    words.extend(clip.map(f32::to_bits));
    words.extend(control);
    words.extend_from_slice(registers);
    words.resize(header, 0);
    let registers = if values.is_null() {
        &[][..]
    } else {
        // SAFETY: The draw lends `count` registers of four floats.
        unsafe { slice::from_raw_parts(values.cast::<[f32; 4]>(), count as usize) }
    };
    for constant in constants {
        let value = match *constant {
            spirv::Constant::Register(r) => {
                registers.get(usize::from(r)).copied().unwrap_or_default()
            }
            spirv::Constant::Literal(value) => value,
        };
        words.extend(value.map(f32::to_bits));
    }
    if constants.is_empty() {
        words.extend([0; 4]);
    }
    for &[table, offsets] in classes {
        words.extend([table, offsets, 0, 0]);
    }
    words
}

/// The pixels a draw may cover: its viewport within the attachments'
/// `width` and `height`, then within the scissor; none if empty.
pub(super) fn bounds(r: &ThufurRasterState, width: u32, height: u32) -> Option<vk::Rect2D> {
    let end = |start: u32, size: u32| u64::from(start) + u64::from(size);
    let (mut x1, mut y1) = (
        end(r.x, r.width).min(u64::from(width)) as u32,
        end(r.y, r.height).min(u64::from(height)) as u32,
    );
    let (mut x0, mut y0) = (r.x.min(width), r.y.min(height));
    if r.scissor_enabled != 0 {
        let s = r.scissor;
        x1 = x1.min(end(s[0], s[2]).min(u64::from(u32::MAX)) as u32);
        y1 = y1.min(end(s[1], s[3]).min(u64::from(u32::MAX)) as u32);
        (x0, y0) = (x0.max(s[0]).min(x1), y0.max(s[1]).min(y1));
    }
    (r.width != 0 && r.height != 0 && x0 < x1 && y0 < y1).then(|| vk::Rect2D {
        offset: vk::Offset2D {
            x: x0 as i32,
            y: y0 as i32,
        },
        extent: vk::Extent2D {
            width: x1 - x0,
            height: y1 - y0,
        },
    })
}

/// A draw's attachments, the extent and layers all cover and their sample
/// count.
pub(super) struct Targets<'a> {
    pub colors: Vec<Option<Attachment<'a>>>,
    pub depth: Option<Attachment<'a>>,
    pub area: vk::Extent2D,
    pub layers: u32,
    pub samples: vk::SampleCountFlags,
}

impl Targets<'_> {
    /// The rendering of `area` a draw may share.
    pub fn shared(&self, area: vk::Extent2D) -> Shared {
        let target = |a: &Attachment| (a.image.image, a.format, [a.level, a.face, a.layers]);
        Shared {
            colors: self.colors.iter().map(|c| c.as_ref().map(target)).collect(),
            depth: self.depth.as_ref().map(target),
            area,
            layers: self.layers,
            addressed: false,
        }
    }

    /// Whether an attachment's memory may be another resource's too.
    pub fn aliased(&self) -> bool {
        let mut attachments = self.colors.iter().chain([&self.depth]).flatten();
        attachments.any(|a| a.image.sparse.is_some())
    }
}

/// An attachment's view of `layers` faces, layers or volume slices of one
/// level, from `face`.
pub(super) struct Attachment<'a> {
    pub image: &'a Image,
    pub format: vk::Format,
    face: u32,
    layers: u32,
    level: u32,
    /// The channels the target keeps, its blend state and one past its
    /// D3D logic operation, or zero without one.
    pub write_mask: u32,
    pub blend: [u32; 9],
    pub logic: u32,
}

/// A pass's pipeline variant: its topology and the polygon mode of its
/// triangles.
type Variant = (vk::PrimitiveTopology, vk::PolygonMode);

impl Vulkan {
    pub(super) fn attachment_view(&self, a: &Attachment) -> Result<vk::ImageView, i32> {
        // A volume's level is a 2D array of its slices.
        let layers = if a.image.kind == TextureKind::Volume {
            a.image.level_extent(a.level).depth
        } else {
            a.image.layers
        };
        if a.level >= a.image.levels || a.face.checked_add(a.layers).is_none_or(|end| end > layers)
        {
            return Err(INVALID);
        }
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(a.image.attachment());
        let view_type = if a.layers > 1 {
            vk::ImageViewType::TYPE_2D_ARRAY
        } else {
            vk::ImageViewType::TYPE_2D
        };
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(a.image.image)
            .view_type(view_type)
            .format(a.format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: a.image.aspect,
                base_mip_level: a.level,
                level_count: 1,
                base_array_layer: a.face,
                layer_count: a.layers,
            });
        // SAFETY: The image is live and the range lies inside it.
        let view = unsafe { self.device().create_image_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    pub(super) fn renders(&self, format: vk::Format, feature: vk::FormatFeatureFlags) -> bool {
        // SAFETY: `physical` is the instance's device.
        unsafe {
            self.context
                .instance
                .get_physical_device_format_properties(self.context.physical, format)
        }
        .optimal_tiling_features
        .contains(feature)
    }

    /// What a program's sampler `s`, drawn from `unit`, samples.
    fn unit_binding(
        &self,
        images: &HashMap<u32, Image>,
        d: &ThufurDraw,
        plan: &draw::Plan,
        unit: usize,
        program: &Compiled,
        s: u8,
    ) -> Result<vk::DescriptorImageInfo, i32> {
        let state = &plan.samplers[unit];
        let (view, levels, cube, compare) = match d.textures[unit] {
            u32::MAX => {
                let kind = match program.program.sampler_types[usize::from(s)] {
                    3 => TextureKind::Cube,
                    4 => TextureKind::Volume,
                    _ => TextureKind::Flat,
                };
                (self.placeholder(kind)?, 1, kind == TextureKind::Cube, false)
            }
            slot => {
                let image = images.get(&slot).ok_or(INVALID)?;
                let levels = if state.view.levels == 0 {
                    image.levels
                } else {
                    state.view.levels
                };
                let view = self.texture_view(image, state)?;
                let compare = compares(image);
                (view, levels, image.kind == TextureKind::Cube, compare)
            }
        };
        Ok(vk::DescriptorImageInfo {
            // D3D9 shadow maps pass where the reference is at most the texel.
            sampler: self.sampler(
                state,
                levels,
                cube,
                compare.then_some(vk::CompareOp::LESS_OR_EQUAL),
            )?,
            image_view: view,
            image_layout: vk::ImageLayout::GENERAL,
        })
    }

    /// A color target's attachment: its format with sRGB writes if asked,
    /// and the channels its format keeps.
    fn color_attachment<'a>(
        &self,
        images: &'a HashMap<u32, Image>,
        rows: &'a HashMap<usize, Image>,
        view: &ThufurColorTarget,
    ) -> Result<Attachment<'a>, i32> {
        // A buffer target's face and level are its first element and count,
        // which its row starts at and spans.
        let (image, face, level) = if view.buffer.is_null() {
            (images.get(&view.surface), view.face, view.level)
        } else {
            (rows.get(&(view.buffer as usize)), 0, 0)
        };
        let image = image
            .and_then(|i| i.plane(view.view_format))
            .ok_or(INVALID)?;
        if image.aspect != vk::ImageAspectFlags::COLOR {
            return Err(INVALID);
        }
        let svga = match view.view_format {
            0 => image.svga,
            typed => typed,
        };
        let stored = match view.view_format {
            0 => image.format,
            typed => formats::color(typed),
        };
        let format = if view.srgb != 0 {
            formats::srgb(stored)
                .ok_or_else(|| unsupported("sRGB output to this format", INVALID))?
        } else {
            stored
        };
        if !self.renders(format, vk::FormatFeatureFlags::COLOR_ATTACHMENT) {
            return Err(INVALID);
        }
        let mut blend = [0; 9];
        if view.blend[BLEND_ENABLE] != 0 {
            if !self.renders(format, vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND) {
                return Err(unsupported("blending into this format", INVALID));
            }
            blend.copy_from_slice(&view.blend[..9]);
            blend[BLEND_COLOR] = 0;
        }
        Ok(Attachment {
            image,
            format,
            face,
            layers: view.layers.max(1),
            level,
            write_mask: thufur_svga::targets::write_mask(svga, view.write_mask),
            blend,
            logic: view.blend[BLEND_LOGIC],
        })
    }

    /// A draw's color and depth attachments, at most `limit` colors; an
    /// empty area without any.
    pub(super) fn attachments<'a>(
        &self,
        images: &'a HashMap<u32, Image>,
        rows: &'a HashMap<usize, Image>,
        d: &ThufurDraw,
        limit: u32,
    ) -> Result<Targets<'a>, i32> {
        let r = &d.raster;
        let colors = if r.colors.is_null() {
            let view = ThufurColorTarget {
                surface: d.target,
                face: d.target_face,
                level: d.target_level,
                write_mask: d.blend[THUFUR_BLEND_WRITE_MASK as usize],
                srgb: r.output_srgb,
                blend: d.blend,
                ..ThufurColorTarget::new_zeroed()
            };
            vec![
                (d.target != u32::MAX)
                    .then(|| self.color_attachment(images, rows, &view))
                    .transpose()?,
            ]
        } else {
            // SAFETY: Set color targets are the draw's eight.
            let views = unsafe { &*r.colors.cast::<[ThufurColorTarget; 8]>() };
            let first = &views[0];
            if !thufur_svga::targets::valid(views)
                || (first.surface, first.face, first.level)
                    != (d.target, d.target_face, d.target_level)
            {
                return Err(INVALID);
            }
            let last = views.iter().rposition(|v| v.surface != u32::MAX);
            let mut colors = Vec::new();
            for view in &views[..last.map_or(0, |i| i + 1)] {
                colors.push(
                    (view.surface != u32::MAX)
                        .then(|| self.color_attachment(images, rows, view))
                        .transpose()?,
                );
            }
            colors
        };
        if colors.len() > limit as usize {
            return Err(INVALID);
        }
        let depth = match d.depth_attachment {
            u32::MAX => None,
            slot => {
                let image = images.get(&slot).ok_or(INVALID)?;
                if !image.aspect.contains(vk::ImageAspectFlags::DEPTH) {
                    return Err(INVALID);
                }
                Some(Attachment {
                    image,
                    format: image.format,
                    face: r.depth_face,
                    layers: r.depth_layers.max(1),
                    level: r.depth_level,
                    write_mask: 0,
                    blend: [0; 9],
                    logic: 0,
                })
            }
        };
        // A depth buffer smaller than the color targets limits drawing to
        // the area all cover.
        let mut bound = colors.iter().flatten().chain(&depth);
        let Some(first) = bound.next() else {
            return Ok(Targets {
                colors,
                depth,
                area: vk::Extent2D::default(),
                layers: 1,
                samples: vk::SampleCountFlags::TYPE_1,
            });
        };
        let extent = first.image.level_extent(first.level);
        let (mut width, mut height, samples) = (extent.width, extent.height, first.image.samples);
        let mut layers = first.layers;
        for a in bound {
            if a.image.samples != samples {
                return Err(INVALID);
            }
            let extent = a.image.level_extent(a.level);
            (width, height) = (width.min(extent.width), height.min(extent.height));
            layers = layers.min(a.layers);
        }
        Ok(Targets {
            colors,
            depth,
            area: vk::Extent2D { width, height },
            layers,
            samples,
        })
    }

    pub(super) fn legacy(&self, d: &ThufurDraw) -> Result<(), i32> {
        self.reserve_queries();
        let plan = plan(d).ok_or(INVALID)?;
        let features = &self.context.features;
        if let Some(what) = unsupported_state(d, features) {
            return Err(unsupported(what, INVALID));
        }
        let r = &d.raster;
        let images = self.images.borrow();
        let (kinds, mask) = bound_kinds(&images, &d.textures[VERTEX_UNITS..])?;
        let vertex = self.program(0, d.vertex_shader, kinds, mask)?;
        let (kinds, mask) = bound_kinds(&images, &d.textures[..VERTEX_UNITS])?;
        let pixel = self.program(1, d.pixel_shader, kinds, mask)?;
        let rows = self.rows.borrow();
        let targets = self.attachments(&images, &rows, d, THUFUR_LEGACY_COLOR_TARGETS)?;
        // One layer, whatever the attachments have.
        let shared = Shared {
            layers: 1,
            ..targets.shared(targets.area)
        };
        let feeds = (d.textures.iter())
            .filter_map(|slot| images.get(slot))
            .any(|image| shared.holds(image));
        let shared = (!feeds && !targets.aliased()).then_some(shared);
        let Targets {
            colors,
            depth,
            area,
            samples,
            ..
        } = targets;
        let vk::Extent2D { width, height } = area;
        if width == 0 {
            return Err(unsupported("draws without attachments", INVALID));
        }
        if samples != vk::SampleCountFlags::TYPE_1 && r.multisample_antialias == 0 {
            return Err(unsupported(
                "multisampled targets without antialiasing",
                INVALID,
            ));
        }
        let ds = &d.depth_stencil;
        let (_, line) = drawn_lines(d);
        let stenciled = depth
            .as_ref()
            .is_some_and(|z| z.image.aspect.contains(vk::ImageAspectFlags::STENCIL));
        let stencil = ds.stencil_enable != 0 || ds.two_sided != 0;
        if stencil && !stenciled && depth.is_some() {
            return Err(unsupported("stencil tests on depth-only formats", INVALID));
        }
        let stencil = stencil && stenciled;
        let depth_test = ds.depth_enable != 0 && depth.is_some();
        if r.clip_disabled != 0 && !features.depth_clamp {
            return Err(unsupported(
                "disabled clipping without depth clamp",
                INVALID,
            ));
        }
        let limits = &self.context.limits;
        if r.width > limits.max_viewport_dimensions[0]
            || r.height > limits.max_viewport_dimensions[1]
        {
            return Err(unsupported("viewports past the device's limits", INVALID));
        }

        let inputs = spirv::attributes(&vertex.program).ok_or(INVALID)?;
        let attributes = &d.slots[..d.attribute_count as usize];
        let inputs = inputs
            .into_iter()
            .map(|(slot, location)| {
                let at = attributes.iter().position(|&s| s == slot);
                (location, at.map(|i| i as u32 * 16))
            })
            .collect();
        let outputs: Vec<Option<Color>> = colors
            .iter()
            .enumerate()
            .map(|(k, color)| {
                color.as_ref().map(|c| Color {
                    format: c.format,
                    blend: c.blend,
                    write_mask: if pixel.program.color_mask & 1 << k != 0 {
                        c.write_mask
                    } else {
                        0
                    },
                })
            })
            .collect();
        let mut written = outputs.iter().flatten();
        if !features.independent_blend
            && written.next().is_some_and(|first| {
                written.any(|c| (c.blend, c.write_mask) != (first.blend, first.write_mask))
            })
        {
            return Err(unsupported("independent blending", INVALID));
        }
        let key = Key {
            vertex: (vertex.id, vertex.types),
            pixel: Some((pixel.id, pixel.types)),
            between: [None; 3],
            points: 0,
            flat: r.flat != 0,
            inputs: Inputs::Packed {
                attributes: inputs,
                stride: d.attribute_count * 16,
            },
            colors: outputs,
            depth: depth.as_ref().map_or(vk::Format::UNDEFINED, |z| z.format),
            stencil: stenciled,
            samples,
            alpha_to_coverage: r.alpha_to_coverage != 0,
            sample_mask: if r.sample_state_set != 0 {
                r.sample_mask
            } else {
                u32::MAX
            },
            depth_clamp: r.clip_disabled != 0,
            compared: [
                compared(&images, d, VERTEX_UNITS, &vertex),
                compared(&images, d, 0, &pixel),
            ],
            computed: 0,
            topology: vk::PrimitiveTopology::TRIANGLE_LIST,
            polygon: vk::PolygonMode::FILL,
            line_width: line_width(line.width, features.line_width),
            smooth: line.antialias != 0,
            logic: None,
            captured: None,
            forced: 0,
        };

        let Some(scissor) = bounds(r, width, height) else {
            return Ok(());
        };

        // An uncolored fragment of a conditional color is discarded, unless
        // its depth, stencil or samples count: then each primitive draws
        // its colored fragments, then its uncolored ones without color.
        let selected = self.queries.borrow().selected.is_some();
        let conditional = pixel.program.conditional_color;
        let split = conditional && (depth_test && ds.depth_write != 0 || stencil || selected);
        let mut variants: Vec<(Variant, (vk::Pipeline, Option<vk::Pipeline>))> = Vec::new();
        let mut pipelines = |variant: Variant| -> Result<_, i32> {
            if let Some((_, made)) = variants.iter().find(|(v, _)| *v == variant) {
                return Ok(*made);
            }
            let (topology, polygon) = variant;
            let key = Key {
                topology,
                polygon,
                ..key.clone()
            };
            let main = self.pipeline(&key, &vertex, Some(&pixel), [None; 3])?;
            let uncolored = if split {
                let colors = key
                    .colors
                    .iter()
                    .map(|c| {
                        c.map(|c| Color {
                            blend: [0; 9],
                            write_mask: 0,
                            ..c
                        })
                    })
                    .collect();
                let key = Key { colors, ..key };
                Some(self.pipeline(&key, &vertex, Some(&pixel), [None; 3])?)
            } else {
                None
            };
            variants.push((variant, (main, uncolored)));
            Ok((main, uncolored))
        };

        // SAFETY: A set point state points to the context's.
        let points = unsafe { r.points.as_ref() };
        let point_flags = points.map_or(0, |p| {
            spirv::RUN_POINTS
                | if p.values[0] != 0 {
                    spirv::RUN_SPRITES
                } else {
                    0
                }
        });
        let fill = |mode: u32| {
            if mode == FILL_LINE {
                vk::PolygonMode::LINE
            } else {
                vk::PolygonMode::FILL
            }
        };
        let cull = match r.cull_face {
            2 => vk::CullModeFlags::FRONT,
            3 => vk::CullModeFlags::BACK,
            _ => vk::CullModeFlags::NONE,
        };
        let mut passes = Vec::new();
        for run in runs(markers(d), d.vertex_count / 3)? {
            let pass = |pipelines, cull, triangles, push: [u32; 2], step| Pass {
                pipelines,
                cull,
                triangles,
                push,
                first: run.first,
                count: run.count,
                step,
            };
            match run.shape {
                Shape::Triangles if r.cull_face == 4 => {}
                Shape::Triangles if r.fill_mode[0] == r.fill_mode[1] => {
                    let made =
                        pipelines((vk::PrimitiveTopology::TRIANGLE_LIST, fill(r.fill_mode[0])))?;
                    passes.push(pass(made, cull, true, [0, 0], 3));
                }
                Shape::Triangles => {
                    // Each face takes its own fill mode.
                    for (face, culled, kept) in [
                        (0, 2, vk::CullModeFlags::BACK),
                        (1, 3, vk::CullModeFlags::FRONT),
                    ] {
                        if r.cull_face != culled {
                            let made = pipelines((
                                vk::PrimitiveTopology::TRIANGLE_LIST,
                                fill(r.fill_mode[face]),
                            ))?;
                            passes.push(pass(made, kept, true, [0, 0], 3));
                        }
                    }
                }
                Shape::Points => {
                    let made = pipelines((vk::PrimitiveTopology::TRIANGLE_LIST, fill(FILL_SOLID)))?;
                    let push = [run.first, point_flags | spirv::RUN_UNBIASED];
                    passes.push(pass(made, vk::CullModeFlags::NONE, false, push, 3));
                }
                Shape::Line { ends } => {
                    let made = pipelines((vk::PrimitiveTopology::LINE_LIST, fill(FILL_SOLID)))?;
                    let push = [0, spirv::RUN_UNBIASED];
                    passes.push(pass(made, vk::CullModeFlags::NONE, false, push, 2));
                    // Within a strip the next line starts where this ends.
                    if plan.endpoints != 0 && ends && line.antialias == 0 {
                        let made =
                            pipelines((vk::PrimitiveTopology::POINT_LIST, fill(FILL_SOLID)))?;
                        let push = [0, spirv::RUN_LAST_PIXEL | spirv::RUN_UNBIASED];
                        passes.push(Pass {
                            first: run.first + 1,
                            count: 1,
                            ..pass(made, vk::CullModeFlags::NONE, false, push, 1)
                        });
                    }
                }
            }
        }
        if passes.is_empty() || !self.admit(false)? {
            return Ok(());
        }

        let mut bindings = Vec::new();
        for (program, first, base) in [
            (&vertex, VERTEX_UNITS, spirv::VERTEX_SAMPLERS),
            (&pixel, 0, spirv::PIXEL_SAMPLERS),
        ] {
            for &s in &program.program.samplers {
                let unit = first + usize::from(s);
                let info = self.unit_binding(&images, d, &plan, unit, program, s)?;
                bindings.push((base + u32::from(s), info));
            }
        }
        let colors = colors
            .iter()
            .map(|c| c.as_ref().map(|c| self.attachment_view(c)).transpose())
            .collect::<Result<_, _>>()?;
        let depth_view = depth
            .as_ref()
            .map(|z| self.attachment_view(z))
            .transpose()?;

        let bias = f32::from_bits(ds.depth_bias[1]);
        let vertex_block = block(
            [1. / r.width as f32, -1. / r.height as f32, 1., bias],
            [
                r.vertex_booleans,
                0,
                0,
                if r.fixed_vertex != 0 {
                    0
                } else {
                    spirv::VERTEX_CLAMP
                },
            ],
            &legacy_registers(r.vertex_integers, &vertex_fixed(r)),
            &vertex.constants,
            d.vertex_constants,
            d.vertex_constant_count,
            &[],
        );
        let clamp = if key.colors[0].is_some_and(|c| formats::normalized(c.format)) {
            spirv::PIXEL_CLAMP
        } else {
            0
        };
        let alpha = &d.alpha_test;
        let registers = legacy_registers(r.pixel_integers, &pixel_fixed(r));
        let pixel_block = |discard| {
            block(
                [0.; 4],
                [
                    r.pixel_booleans,
                    if alpha[0] != 0 { alpha[1] } else { 8 },
                    alpha[2],
                    clamp | discard,
                ],
                &registers,
                &pixel.constants,
                d.pixel_constants,
                d.pixel_constant_count,
                &[],
            )
        };
        let colored = pixel_block(if conditional {
            spirv::PIXEL_DISCARD_UNCOLORED
        } else {
            0
        });
        let rest = pixel_block(spirv::PIXEL_DISCARD_COLORED);
        let floats = d.vertex_count as usize * d.attribute_count as usize * 4;
        // SAFETY: The draw lends its vertices' packed attributes.
        let vertices = unsafe { slice::from_raw_parts(d.attributes, floats) };

        let counted = self.next_queries(Some(&key));
        let recorded = self.record_legacy(Recording {
            d,
            plan: &plan,
            pieces: [
                vertices.as_bytes(),
                DEFAULT_INPUT.as_bytes(),
                vertex_block.as_bytes(),
                colored.as_bytes(),
                rest.as_bytes(),
            ],
            bindings: &bindings,
            passes: &passes,
            split,
            colors,
            depth: depth_view.map(|view| (view, stencil, stenciled)),
            depth_test,
            area,
            scissor,
            counted,
            shared,
        });
        if recorded.is_err() {
            self.drop_queries(counted);
        }
        recorded
    }
}
