//! DX draws: a vertex shader, optional hull and domain shaders, an optional
//! geometry shader and an optional pixel shader fetching their vertices and
//! indices from native buffers, with each stage's views and samplers in a
//! set of its own.
use super::{
    INVALID, Vulkan,
    bindings::{Bound, Stage},
    capture,
    commands::Shared,
    draws::{self, block, bounds},
    error, formats,
    indirect::Planned,
    pipelines::{
        BETWEEN, Between, Color, Fetch, Inputs, Key, dual_source, lined, logic_op, rooted,
    },
    recording::{attachment, compare, faces, stencil},
    rows,
    shaders::Compiled,
    sm5::Tessellation,
    unsupported,
};
use crate::backend::*;
use ash::vk;
use std::{ffi::c_void, slice};
use thufur_shader::{
    program::Semantic,
    spirv::{self, dx},
};
use thufur_svga::guest::LineState;
use zerocopy::IntoBytes;

/// What an input no element feeds reads.
const ZERO_INPUT: [u32; 4] = [0; 4];

/// A vertex input's fetch, and the buffer and offset feeding it unless it
/// reads `ZERO_INPUT`.
type Input = (Fetch, Option<(vk::Buffer, u64)>);

/// The topology of an SVGA3D primitive type, if Vulkan draws it alone.
fn topology(kind: u32) -> Option<vk::PrimitiveTopology> {
    use vk::PrimitiveTopology as T;
    Some(match kind {
        1 => T::TRIANGLE_LIST,
        2 => T::POINT_LIST,
        3 => T::LINE_LIST,
        4 => T::LINE_STRIP,
        5 => T::TRIANGLE_STRIP,
        6 => T::TRIANGLE_FAN,
        7 => T::LINE_LIST_WITH_ADJACENCY,
        8 => T::LINE_STRIP_WITH_ADJACENCY,
        9 => T::TRIANGLE_LIST_WITH_ADJACENCY,
        10 => T::TRIANGLE_STRIP_WITH_ADJACENCY,
        _ => return None,
    })
}

/// Viewport `index` of a DX draw and its scissor in `area`: the pixels
/// whose centers the viewport covers, inside the index's scissor rectangle
/// when scissors are on. An empty viewport keeps a size Vulkan takes and
/// scissors everything.
fn viewport_of(
    r: &ThufurRasterState,
    index: usize,
    area: vk::Extent2D,
) -> (vk::Viewport, vk::Rect2D) {
    let [x, y, width, height, near, far] = r.viewports[index];
    let covered = |origin: f32, extent: f32, limit: u32| {
        let first = ((origin - 0.5).ceil().max(0.) as u32).min(limit);
        let end = ((origin + extent - 0.5).ceil().max(0.) as u32).clamp(first, limit);
        (first, end)
    };
    let ((mut x0, mut x1), (mut y0, mut y1)) = (
        covered(x, width, area.width),
        covered(y, height, area.height),
    );
    if r.scissor_enabled != 0 {
        let [left, top, right, bottom] = r.scissors[index].map(|v| v.max(0) as u32);
        (x0, x1) = (x0.max(left).min(x1), x1.min(right).max(x0));
        (y0, y1) = (y0.max(top).min(y1), y1.min(bottom).max(y0));
    }
    let empty = width <= 0. || height <= 0.;
    if empty {
        (x1, y1) = (x0, y0);
    }
    let viewport = vk::Viewport {
        x,
        y: y + height,
        width,
        height: -height,
        min_depth: near,
        max_depth: far,
    };
    let viewport = if empty {
        vk::Viewport {
            width: 1.,
            height: 1.,
            ..viewport
        }
    } else {
        viewport
    };
    let scissor = vk::Rect2D {
        offset: vk::Offset2D {
            x: x0 as i32,
            y: y0 as i32,
        },
        extent: vk::Extent2D {
            width: x1 - x0,
            height: y1 - y0,
        },
    };
    (viewport, scissor)
}

/// What a draw under a forced sample count with color targets uses that
/// the generated geometry shader cannot take.
struct ForcedDraw {
    /// A geometry shader of its own.
    geometry: bool,
    captured: bool,
    /// Layer or viewport indices, or more than one viewport.
    indexed: bool,
    triangles: bool,
    /// Wireframe fill.
    lines: bool,
}

impl Vulkan {
    /// Whether target-independent rasterization takes draw `d`.
    fn forceable(&self, d: &ForcedDraw) -> Result<(), i32> {
        let features = &self.context.features;
        let why = if !features.geometry || !features.int64 {
            "forced sample counts"
        } else if d.geometry {
            "forced sample counts with geometry shaders"
        } else if d.captured {
            "forced sample counts with stream output"
        } else if d.indexed {
            "forced sample counts with layer or viewport indices"
        } else if !d.triangles || d.lines {
            "forced sample counts on lines or points"
        } else {
            return Ok(());
        };
        Err(unsupported(why, INVALID))
    }

    /// With no attachments the viewport can start beyond the device's
    /// framebuffer limits. Move it by whole pixel quads to preserve derivatives.
    fn unattached(
        &self,
        r: &ThufurRasterState,
        viewports: usize,
    ) -> Result<(vk::Extent2D, vk::SampleCountFlags, [u32; 2]), i32> {
        let limits = &self.context.limits;
        let span = |axis: usize, limit: u32| {
            let (mut first, mut end) = (0, 1);
            for i in 0..viewports {
                let v = r.viewports[i];
                let start = v[axis].max(0.) as u32;
                first = if i == 0 { start } else { first.min(start) };
                end = end.max((v[axis] + v[axis + 2]).ceil() as u32);
            }
            let offset = if end > limit { first & !1 } else { 0 };
            if end - offset > limit {
                return Err(unsupported(
                    "UAV viewport span past the framebuffer limits",
                    INVALID,
                ));
            }
            Ok((end, offset))
        };
        let (width, x) = span(0, limits.max_framebuffer_width)?;
        let (height, y) = span(1, limits.max_framebuffer_height)?;
        let mut samples = vk::SampleCountFlags::from_raw(r.forced_samples.max(1));
        if !limits
            .framebuffer_no_attachments_sample_counts
            .contains(samples)
        {
            // Compute coverage in the same shader as a single-sample target.
            samples = vk::SampleCountFlags::TYPE_1;
        }
        Ok((vk::Extent2D { width, height }, samples, [x, y]))
    }

    /// A DX stage's program in `slot`, if the slot holds one.
    fn dx_program(&self, stage: u32, slot: u32) -> Result<Option<std::rc::Rc<Compiled>>, i32> {
        if slot == u32::MAX {
            return Ok(None);
        }
        let program = self.program(stage, slot, 0, 0)?;
        Ok(program.program.dx.is_some().then_some(program))
    }

    /// Each vertex shader input's element: its buffer, offset and fetch.
    fn fetched(
        &self,
        g: &ThufurGeometryDraw,
        vertex: &Compiled,
        base: Option<u32>,
    ) -> Result<Vec<Input>, i32> {
        let d = &g.draw;
        let slots = &d.slots[..d.attribute_count as usize];
        let mut inputs = Vec::new();
        for declared in vertex.program.inputs.values().flatten() {
            if declared.semantic.system() {
                continue;
            }
            let location = u32::from(declared.register);
            let element = declared
                .semantic
                .slot()
                .and_then(|slot| slots.iter().position(|&s| s == slot))
                .filter(|&j| !g.vertex_buffers[j].is_null());
            let Some(j) = element else {
                let fetch = Fetch {
                    location,
                    format: vk::Format::R32G32B32A32_SFLOAT,
                    opaque: false,
                    stride: 0,
                    rate: 0,
                };
                inputs.push((fetch, None));
                continue;
            };
            let format = formats::vertex(g.vertex_formats[j]);
            // SAFETY: `physical` is the instance's device.
            let features = unsafe {
                self.context
                    .instance
                    .get_physical_device_format_properties(self.context.physical, format)
            }
            .buffer_features;
            if !features.contains(vk::FormatFeatureFlags::VERTEX_BUFFER) {
                return Err(unsupported("this vertex format", INVALID));
            }
            let mut rate = g.vertex_rates[j];
            let mut stride = g.vertex_strides[j];
            let mut offset = g.vertex_offsets[j];
            if let Some(base) = base
                && rate != 0
            {
                offset = offset.wrapping_add(base.wrapping_mul(stride));
                if rate == u32::MAX {
                    (rate, stride) = (1, 0);
                }
            }
            let has = &self.context.features;
            // A direct draw starts at instance zero, the device having
            // moved per-instance elements to its first.
            let stepped = match rate {
                0 | 1 => true,
                u32::MAX => has.unstepped,
                _ => rate <= has.step_rates,
            };
            if !stepped {
                return Err(unsupported("instance step rates", INVALID));
            }
            let (buffer, size) = self.native_buffer(g.vertex_buffers[j]).ok_or(INVALID)?;
            let offset = u64::from(offset);
            let fetch = Fetch {
                location,
                format,
                opaque: g.vertex_formats[j] == THUFUR_VERTEX_TYPED | SVGA3D_X8R8G8B8,
                stride,
                rate,
            };
            // Robust access reads zeros past the end, as D3D does.
            let source = (offset < size).then_some((buffer, offset));
            let fetch = match source {
                Some(_) => fetch,
                None => Fetch {
                    format: vk::Format::R32G32B32A32_SFLOAT,
                    opaque: false,
                    stride: 0,
                    rate: 0,
                    ..fetch
                },
            };
            inputs.push((fetch, source));
        }
        Ok(inputs)
    }

    pub(super) fn geometry(&self, g: &ThufurGeometryDraw) -> Result<(), i32> {
        let preparing = self.preparing.get();
        self.reserve_queries();
        // SAFETY: A DX draw lends its fetch for the call.
        let fetch = unsafe { g.fetch.as_ref() }.ok_or(INVALID)?;
        let mut count = fetch.count;
        let automatic = if g.auto_buffer.is_null() || preparing {
            None
        } else if g.auto_stride == 0 || fetch.index_width != 0 || !fetch.indirect.is_null() {
            return Err(INVALID);
        } else if g.auto_stride.is_multiple_of(4)
            && g.auto_stride <= self.context.features.draw_byte_stride
            && let Some(xfb) = &self.context.transform_feedback
        {
            Some((xfb.fp(), self.counter(g.auto_buffer)?))
        } else {
            // D3D also permits byte strides the indirect command cannot take.
            let bytes = Stream::fill(self, g.auto_buffer).ok_or(INVALID)?;
            let vertices = bytes.saturating_sub(g.auto_offset.into()) / u64::from(g.auto_stride);
            count = vertices.min(u64::from(count)) as u32;
            None
        };
        // SAFETY: A patch draw's tessellation handles are what this backend
        // made, which the device holds through the draw.
        let tessellation = g
            .tessellation
            .map(|t| unsafe { t.cast::<Tessellation>().as_ref() });
        let (topology, points) = match (topology(g.topology), tessellation) {
            (Some(topology), [None, None]) => (topology, 0),
            (None, [Some(_), Some(_)]) if (11..=42).contains(&g.topology) => {
                let points = g.topology - 10;
                if points > self.context.limits.max_tessellation_patch_size {
                    return Err(unsupported("patches past the device's limits", INVALID));
                }
                (vk::PrimitiveTopology::PATCH_LIST, points)
            }
            _ => return Err(INVALID),
        };
        let d = &g.draw;
        let r = &d.raster;
        let features = &self.context.features;
        if r.clip_disabled != 0 && !features.depth_clamp {
            return Err(unsupported("disabled depth clipping", INVALID));
        }
        if r.depth_bias_clamp != 0. && !features.depth_bias_clamp {
            return Err(unsupported("depth bias clamps", INVALID));
        }
        let vertex = self.dx_program(0, d.vertex_shader)?.ok_or(INVALID)?;
        let geometry = self.dx_program(2, g.shader)?;
        let [hull, domain] = tessellation.map(|stage| stage.map(|t| &*t.program));
        let between: Between<&Compiled> = [geometry.as_deref(), hull, domain];
        let last = geometry.as_deref().or(domain).unwrap_or(&vertex);
        let raster = match g.raster_stream {
            raster @ 0..4 if g.capture != 0 => raster,
            _ => 0,
        };
        let rasterized = match geometry
            .as_ref()
            .map(|g| (&g.program, g.program.dx.as_ref()))
        {
            Some((program, Some(dx))) => {
                dx.rasterized(program.major, raster).map_err(|_| INVALID)?
            }
            _ => last.program.outputs.clone(),
        };
        let writes = |kind| {
            let semantic = Semantic::Usage(14, kind);
            rasterized
                .values()
                .flatten()
                .any(|d| d.semantic == semantic)
        };
        // Like Metal's, the backend takes viewport indices only from
        // geometry shaders.
        let viewports = if !writes(10) {
            1
        } else if geometry.is_none() {
            return Err(unsupported(
                "viewport indices outside geometry shaders",
                INVALID,
            ));
        } else if !features.viewports {
            return Err(unsupported("viewport indices", INVALID));
        } else {
            r.viewport_count.clamp(1, 16) as usize
        };
        if writes(9) && geometry.is_none() && !features.output_layer {
            return Err(unsupported("layer indices from vertex shaders", INVALID));
        }
        if let Some(shader) = geometry.as_ref().and_then(|g| g.program.dx.as_ref()) {
            let limits = &self.context.limits;
            let (vertices, instances) = shader.geometry_output();
            if vertices > limits.max_geometry_output_vertices
                || instances > limits.max_geometry_shader_invocations
            {
                return Err(unsupported(
                    "geometry shaders past the device's limits",
                    INVALID,
                ));
            }
            if shader.geometry_streams() != 1 && !features.streams {
                return Err(unsupported("multiple output streams", INVALID));
            }
        }
        let pixel = self.dx_program(1, d.pixel_shader)?;
        let rows = self.ready_rows(d)?;
        let (images, held) = (self.images.borrow(), self.rows.borrow());
        if r.viewport.is_null() || r.blend_color.is_null() {
            return Err(INVALID);
        }
        let targets = self.attachments(&images, &held, d, Targets::maximum(self))?;
        let whole = targets.shared(targets.area);
        let aliased = targets.aliased();
        let draws::Targets {
            colors,
            depth,
            area,
            layers: target_layers,
            samples,
        } = targets;
        let ds = &d.depth_stencil;
        let stenciled = depth
            .as_ref()
            .is_some_and(|z| z.image.aspect.contains(vk::ImageAspectFlags::STENCIL));
        let stencil_test = ds.stencil_enable != 0 && stenciled;
        let depth_test = ds.depth_enable != 0 && depth.is_some();
        let captured = capture::captured(g, features)?;
        let discard = g.rasterize == 0;
        if discard && captured.is_none() {
            return Err(INVALID);
        }
        let forced = r.forced_samples;
        let (mut area, samples, [dx, dy]) = match area {
            // Captures without rasterization take no attachments.
            vk::Extent2D { width: 0, .. } if discard => (
                vk::Extent2D {
                    width: 1,
                    height: 1,
                },
                samples,
                [0; 2],
            ),
            vk::Extent2D { width: 0, .. } => self.unattached(r, viewports)?,
            area => (area, samples, [0; 2]),
        };
        let mut scissors = match bounds(r, area.width, area.height) {
            _ if viewports > 1 || dx != 0 || dy != 0 => {
                (0..viewports).map(|v| viewport_of(r, v, area).1).collect()
            }
            Some(scissor) => vec![scissor],
            // Stream output happens before the viewport and scissor tests,
            // and a preparation serves draws under other viewports.
            None if captured.is_some() || preparing => vec![vk::Rect2D::default()],
            None => return Ok(()),
        };
        if scissors
            .iter()
            .all(|s| s.extent.width == 0 || s.extent.height == 0)
            && captured.is_none()
            && !preparing
        {
            return Ok(());
        }

        // SAFETY: An indirect draw's handle is what this backend planned,
        // which the device holds through the draw.
        let indirect = unsafe { fetch.indirect.cast::<Planned>().as_ref() };
        let explicit = indirect
            .filter(|_| {
                g.vertex_rates[..d.attribute_count as usize]
                    .iter()
                    .any(|&rate| match rate {
                        0 | 1 => false,
                        u32::MAX => !features.unstepped,
                        _ => !features.stepped_indirect,
                    })
            })
            .map(|plan| self.draw_arguments(plan))
            .transpose()?;
        let inputs = self.fetched(g, &vertex, explicit.map(|args| args[4]))?;
        let indexed = match indirect {
            Some(planned) => planned.indices.is_some(),
            None => fetch.index_width != 0,
        };
        let restart = indexed && fetch.cut && matches!(g.topology, 4 | 5 | 8 | 10);
        let outputs: Vec<Option<Color>> = colors
            .iter()
            .enumerate()
            .map(|(k, color)| {
                color.as_ref().map(|c| Color {
                    format: c.format,
                    blend: c.blend,
                    write_mask: match &pixel {
                        Some(p) if p.program.color_mask & 1 << k != 0 => c.write_mask,
                        _ => 0,
                    },
                })
            })
            .collect();
        let mut logics = colors.iter().flatten().map(|c| c.logic);
        let logic = logics.next().unwrap_or(0);
        if logics.any(|other| other != logic) {
            return Err(unsupported("independent logic operations", INVALID));
        }
        let logic = match logic {
            0 => None,
            _ if !features.logic => return Err(unsupported("logic operations", INVALID)),
            value => Some(logic_op(value).ok_or(INVALID)?),
        };
        if let Some(first) = outputs.first().copied().flatten()
            && dual_source(&first.blend)
        {
            if !features.dual_source {
                return Err(unsupported("dual-source blending", INVALID));
            }
            // The second color takes the place of the second target.
            let single = colors.iter().skip(1).all(Option::is_none);
            let float = formats::numeric(first.format) == spirv::dx::Numeric::Float;
            if !single || !float || pixel.as_ref().is_none_or(|p| p.program.color_mask != 3) {
                return Err(INVALID);
            }
        }
        let mut written = outputs.iter().flatten();
        if !features.independent_blend
            && written.next().is_some_and(|first| {
                written.any(|c| (c.blend, c.write_mask) != (first.blend, first.write_mask))
            })
        {
            return Err(unsupported("independent blending", INVALID));
        }
        let computed = pixel
            .as_ref()
            .map_or(0, |p| self.computed(p, g.bindings[1]));
        let targeted = colors.iter().any(Option::is_some);
        let forced = if forced > 1 && samples == vk::SampleCountFlags::TYPE_1 && pixel.is_some() {
            // The generated geometry shader sees the tessellator's
            // triangles, not the input patches.
            let triangles = match hull {
                Some(hull) => hull
                    .program
                    .dx
                    .as_ref()
                    .ok_or(INVALID)?
                    .tessellates_triangles(),
                None => matches!(
                    topology,
                    vk::PrimitiveTopology::TRIANGLE_LIST
                        | vk::PrimitiveTopology::TRIANGLE_STRIP
                        | vk::PrimitiveTopology::TRIANGLE_FAN
                ),
            };
            self.forceable(&ForcedDraw {
                geometry: geometry.is_some(),
                captured: captured.is_some(),
                indexed: viewports > 1 || writes(9) || writes(10),
                triangles,
                lines: r.fill_mode[0] == 1,
            })?;
            forced
        } else {
            0
        };
        let polygon = if r.fill_mode[0] == 1 {
            vk::PolygonMode::LINE
        } else {
            vk::PolygonMode::FILL
        };
        let line = if lined(topology, polygon) {
            // SAFETY: A set line state points to the context's.
            unsafe { r.lines.as_ref() }.copied().unwrap_or_default()
        } else {
            LineState::default()
        };
        // D3D antialiases lines only without multisampling.
        let smooth = line.antialias != 0 && r.multisample_antialias == 0;
        if smooth && !features.smooth_lines {
            return Err(unsupported("antialiased lines", INVALID));
        }
        if smooth && r.alpha_to_coverage != 0 {
            return Err(unsupported(
                "antialiased lines with alpha to coverage",
                INVALID,
            ));
        }
        let mut key = Key {
            vertex: (vertex.id, 0),
            pixel: pixel.as_ref().map(|p| (p.id, 0)),
            between: between.map(|s| s.map(|s| s.id)),
            points,
            flat: false,
            inputs: Inputs::Fetched(inputs.iter().map(|(f, _)| *f).collect()),
            colors: outputs,
            depth: depth.as_ref().map_or(vk::Format::UNDEFINED, |z| z.format),
            stencil: stenciled,
            samples,
            alpha_to_coverage: r.alpha_to_coverage != 0,
            // UAV-only rasterization ignores the output sample mask.
            sample_mask: if !targeted && depth.is_none() {
                u32::MAX
            } else {
                r.sample_mask
            },
            depth_clamp: r.clip_disabled != 0,
            compared: [0; 2],
            computed,
            topology,
            polygon,
            line_width: draws::line_width(line.width, features.line_width),
            smooth,
            logic,
            captured,
            forced,
        };
        if key.polygon == vk::PolygonMode::LINE && !features.wireframe {
            return Err(unsupported("wireframe without line fill", INVALID));
        }
        let kept = key.captured.is_some();
        let pipeline = |key: &Key| self.pipeline(key, &vertex, pixel.as_deref(), between);
        let mut passes = [None; 4];
        let limit = self.context.limits.max_geometry_output_components as usize;
        // Whether a program may write memory beside the attachments.
        let stores = |program: &Compiled| {
            (program.resources.iter()).any(|r| r.access != dx::Access::View)
                || program
                    .storage
                    .iter()
                    .any(|b| (THUFUR_DX_RESOURCES..THUFUR_STORAGE_CONSTANT_BASE).contains(&b.index))
        };
        if let Some(all) = key
            .captured
            .take_if(|c| discard && geometry.is_some() && c.components.len() > limit)
        {
            // Vulkan shares output locations across streams. Replay a
            // capture per stream only when nothing else can observe it.
            for stage in between.into_iter().flatten().chain([&*vertex]) {
                if stores(stage) {
                    return Err(unsupported("split stream output with UAVs", INVALID));
                }
            }
            for (pass, part) in passes.iter_mut().zip(all.by_stream()) {
                let streams = part.streams;
                key.captured = Some(part);
                *pass = Some((pipeline(&key)?, streams));
            }
            key.captured = Some(all);
        } else {
            passes[0] = Some((
                pipeline(&key)?,
                key.captured.as_ref().map(|c| c.streams).unwrap_or_default(),
            ));
        }
        if !self.admit(kept)? {
            return Ok(());
        }
        let layout = self.dx_layout(&vertex, pixel.as_deref(), between)?.handle;
        let programs = || {
            let between = between.into_iter().flatten();
            between.chain([&*vertex]).chain(pixel.as_deref())
        };
        // The layout takes a root block only for programs that read it.
        // SAFETY: The device lends a draw's root block through the call.
        let root = unsafe { g.root.as_ref() }
            .filter(|_| programs().any(rooted))
            .map(|block| self.root_copy(block))
            .transpose()?;
        let root_stages = self.root_stages();

        let (vertex_set, vertex_bound) = self.stage_set(
            &vertex,
            vk::ShaderStageFlags::VERTEX,
            g.bindings[0],
            g.storage[0],
            0,
        )?;
        let pixel_set = pixel
            .as_ref()
            .map(|p| {
                self.stage_set(
                    p,
                    vk::ShaderStageFlags::FRAGMENT,
                    g.bindings[1],
                    g.storage[1],
                    computed,
                )
            })
            .transpose()?;
        let geometry_set = geometry
            .as_ref()
            .map(|p| self.stage_set(p, BETWEEN[0], g.bindings[2], g.storage[2], 0))
            .transpose()?;
        let mut patch_sets = [None, None];
        for (set, (t, stage)) in patch_sets
            .iter_mut()
            .zip(tessellation.iter().zip(&BETWEEN[1..]))
        {
            if let Some(t) = t {
                *set = Some(self.bound_set(&t.program, *stage, Some(&t.bound), &t.memory, 0)?);
            }
        }
        let mut control = [0; 4];
        control[spirv::DX_LAYERS as usize] = target_layers;
        control[spirv::DX_SAMPLES as usize] = samples.as_raw().max(forced);
        control[spirv::DX_CENTERED as usize] =
            u32::from(r.multisample_antialias == 0 && r.forced_samples == 0);
        control[spirv::DX_VERTEX_BASE as usize] = if indexed {
            fetch.base_vertex as u32
        } else {
            fetch.first
        };
        let stage_block =
            |program: &Compiled, bound: &Bound, values, count, classes: &[[u32; 2]]| {
                block(
                    [dx as f32, dy as f32, 0., 0.],
                    control,
                    bound,
                    &program.constants,
                    values,
                    count,
                    classes,
                )
            };
        let vertex_block = stage_block(
            &vertex,
            &vertex_bound,
            d.vertex_constants,
            d.vertex_constant_count,
            vertex.classes(&g.classes[0])?,
        );
        let unused = || vec![0; spirv::BLOCK_CONSTANTS / 4 + 4];
        let pixel_block = match (&pixel, &pixel_set) {
            (Some(p), Some((_, bound))) => stage_block(
                p,
                bound,
                d.pixel_constants,
                d.pixel_constant_count,
                p.classes(&g.classes[1])?,
            ),
            _ => unused(),
        };
        let geometry_block = match (&geometry, &geometry_set) {
            (Some(p), Some((_, bound))) => stage_block(
                p,
                bound,
                g.constants.as_ptr().cast(),
                g.constants.len() as u32,
                p.classes(&g.classes[2])?,
            ),
            _ => unused(),
        };
        let patch_blocks = [0, 1].map(|k| match (tessellation[k], &patch_sets[k]) {
            (Some(t), Some((_, bound))) => stage_block(
                &t.program,
                bound,
                t.constants.as_ptr(),
                (t.constants.len() / 4) as u32,
                &t.classes,
            ),
            _ => unused(),
        });
        let index = if let Some(planned) = indirect {
            planned.indices
        } else if indexed {
            let (buffer, size) = self
                .native_buffer(fetch.index_buffer)
                .ok_or_else(|| unsupported("draws from an unbound index buffer", INVALID))?;
            let offset = u64::from(fetch.index_offset);
            if offset % u64::from(fetch.index_width) != 0 || offset >= size {
                return Err(unsupported("unaligned index buffer offsets", INVALID));
            }
            let kind = if fetch.index_width == 2 {
                vk::IndexType::UINT16
            } else {
                vk::IndexType::UINT32
            };
            Some((buffer, offset, kind))
        } else {
            None
        };
        let colors = colors
            .iter()
            .map(|c| c.as_ref().map(|c| self.attachment_view(c)).transpose())
            .collect::<Result<Vec<_>, _>>()?;
        let depth_view = depth
            .as_ref()
            .map(|z| self.attachment_view(z))
            .transpose()?;
        let alone = key.captured.is_some() || !rows.is_empty() || {
            // SAFETY: As in `stage_set`.
            let bound = (g.bindings.iter()).filter_map(|b| unsafe { b.cast::<Stage>().as_ref() });
            let patches = tessellation.iter().flatten().map(|t| &t.bound);
            // The guest itself orders what programs reach through addresses.
            aliased && root.is_none()
                || programs().any(|program| !rooted(program) && stores(program))
                || bound
                    .chain(patches)
                    .any(|stage| stage.reads(&images, &whole))
        };
        drop(images);

        let device = self.device();
        let align = (self.context.limits.min_uniform_buffer_offset_alignment as usize).max(16);
        let pieces = [
            vertex_block.as_bytes(),
            pixel_block.as_bytes(),
            ZERO_INPUT.as_bytes(),
            geometry_block.as_bytes(),
            patch_blocks[0].as_bytes(),
            patch_blocks[1].as_bytes(),
        ];
        let (stream, offsets) = self
            .commands
            .borrow_mut()
            .upload(&self.context, &pieces, align)
            .map_err(error)?;
        let shared = self
            .commands
            .borrow_mut()
            .descriptors(device, self.pipelines.borrow().set_layout)
            .map_err(error)?;
        let blocks = [0, 1, 3, 4, 5].map(|piece| vk::DescriptorBufferInfo {
            buffer: stream,
            offset: offsets[piece],
            range: pieces[piece].len() as u64,
        });
        let used = [true, true, geometry.is_some(), points != 0, points != 0];
        let writes: Vec<_> = [
            spirv::VERTEX_BLOCK,
            spirv::PIXEL_BLOCK,
            spirv::GEOMETRY_BLOCK,
            spirv::HULL_BLOCK,
            spirv::DOMAIN_BLOCK,
        ]
        .into_iter()
        .zip(&blocks)
        .zip(used)
        .filter_map(|(write, used)| used.then_some(write))
        .map(|(binding, info)| {
            vk::WriteDescriptorSet::default()
                .dst_set(shared)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .buffer_info(slice::from_ref(info))
        })
        .collect();
        // SAFETY: The set is unused and every write's infos are live.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
        let mut sets = vec![shared, vertex_set];
        sets.extend(pixel_set.map(|(set, _)| set));
        let [hull_set, domain_set] = patch_sets;
        let between_sets: Vec<_> = [geometry_set, hull_set, domain_set]
            .into_iter()
            .zip(dx::SETS[2..].iter())
            .filter_map(|(set, &index)| Some((index, set?.0)))
            .collect();
        let (buffers, buffer_offsets): (Vec<_>, Vec<_>) = inputs
            .iter()
            .map(|(_, source)| source.unwrap_or((stream, offsets[2])))
            .unzip();

        let colors: Vec<_> = colors
            .iter()
            .map(|view| view.map_or_else(vk::RenderingAttachmentInfo::default, attachment))
            .collect();
        let depth = depth_view.map(attachment);
        let full = area;
        area.width -= dx;
        area.height -= dy;
        for scissor in &mut scissors {
            scissor.offset.x = (scissor.offset.x - dx as i32).max(0);
            scissor.offset.y = (scissor.offset.y - dy as i32).max(0);
        }
        let mut rendering = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: area,
            })
            .layer_count(target_layers)
            .color_attachments(&colors);
        if let Some(depth) = &depth {
            rendering = rendering.depth_attachment(depth);
            if stenciled {
                rendering = rendering.stencil_attachment(depth);
            }
        }
        // SAFETY: A DX draw's viewport is its four floats.
        let [x, y, mut width, mut height] = unsafe { *r.viewport.cast::<[f32; 4]>() };
        if width <= 0. || height <= 0. {
            (width, height) = (1., 1.);
        }
        let mut viewports: Vec<_> = match viewports {
            1 => vec![vk::Viewport {
                x,
                y: y + height,
                width,
                height: -height,
                min_depth: r.depth_range[0],
                max_depth: r.depth_range[1],
            }],
            count => (0..count).map(|v| viewport_of(r, v, full).0).collect(),
        };
        for viewport in &mut viewports {
            viewport.x -= dx as f32;
            viewport.y -= dy as f32;
        }
        // SAFETY: A DX draw's blend color is its four floats.
        let constants = unsafe { *r.blend_color.cast::<[f32; 4]>() };
        let cull = match r.cull_face {
            2 => vk::CullModeFlags::FRONT,
            3 => vk::CullModeFlags::BACK,
            _ => vk::CullModeFlags::NONE,
        };
        let winding = if r.front_winding == 2 {
            vk::FrontFace::COUNTER_CLOCKWISE
        } else {
            vk::FrontFace::CLOCKWISE
        };
        let biased = r.depth_bias != 0. || r.depth_bias_slope != 0.;
        let (front, back) = faces(ds);
        let targets = key
            .captured
            .as_ref()
            .map(|captured| self.capture_targets(g, captured))
            .transpose()?;
        let counted = self.next_queries(Some(&key));
        let shared = (!alone).then_some(Shared {
            area,
            addressed: root.is_some(),
            ..whole
        });
        let draw = |device: &ash::Device, commands| {
            // SAFETY: The buffer is inside the rendering; the pipeline, sets
            // and buffers it uses live until it ran.
            unsafe {
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &sets,
                    &[],
                );
                for &(index, set) in &between_sets {
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        layout,
                        index,
                        &[set],
                        &[],
                    );
                }
                if !buffers.is_empty() {
                    device.cmd_bind_vertex_buffers(commands, 0, &buffers, &buffer_offsets);
                }
                if let Some((buffer, offset, kind)) = index {
                    device.cmd_bind_index_buffer(commands, buffer, offset, kind);
                }
                device.cmd_set_viewport_with_count(commands, &viewports);
                device.cmd_set_scissor_with_count(commands, &scissors);
                device.cmd_set_cull_mode(commands, cull);
                device.cmd_set_front_face(commands, winding);
                device.cmd_set_depth_test_enable(commands, depth_test);
                device.cmd_set_depth_write_enable(commands, depth_test && ds.depth_write != 0);
                device.cmd_set_depth_compare_op(commands, compare(ds.depth_func));
                device.cmd_set_stencil_test_enable(commands, stencil_test);
                stencil(device, commands, vk::StencilFaceFlags::FRONT, front);
                stencil(device, commands, vk::StencilFaceFlags::BACK, back);
                device.cmd_set_depth_bias_enable(commands, biased);
                device.cmd_set_rasterizer_discard_enable(commands, discard);
                device.cmd_set_depth_bias(
                    commands,
                    r.depth_bias,
                    r.depth_bias_clamp,
                    r.depth_bias_slope,
                );
                device.cmd_set_blend_constants(commands, &constants);
                device.cmd_set_primitive_restart_enable(commands, restart);
                device.cmd_push_constants(
                    commands,
                    layout,
                    vk::ShaderStageFlags::VERTEX,
                    0,
                    &[0; spirv::PUSH_BYTES as usize],
                );
                if let Some((address, heap)) = root {
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        layout,
                        dx::HEAP_SETS[0],
                        &heap,
                        &[],
                    );
                    device.cmd_push_constants(
                        commands,
                        layout,
                        root_stages,
                        dx::ROOT_ADDRESS,
                        &address.to_le_bytes(),
                    );
                }
                if key.forced > 1 {
                    let v = viewports[0];
                    let bytes = [v.x, v.y, v.width, v.height].map(f32::to_le_bytes);
                    // A D3D12 layout's vertex range covers the viewport's.
                    let stages = if root.is_some() {
                        vk::ShaderStageFlags::GEOMETRY | vk::ShaderStageFlags::VERTEX
                    } else {
                        vk::ShaderStageFlags::GEOMETRY
                    };
                    device.cmd_push_constants(
                        commands,
                        layout,
                        stages,
                        spirv::dx::FORCED_VIEWPORT,
                        bytes.as_flattened(),
                    );
                }
                for (i, (pipeline, streams)) in passes.into_iter().flatten().enumerate() {
                    device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    if i == 0 {
                        counted.begin(device, commands);
                    }
                    if let Some(targets) = &targets {
                        self.capture_begin(commands, targets, streams);
                    }
                    if let Some([count, instances, first, base, _]) = explicit {
                        if indexed {
                            device.cmd_draw_indexed(
                                commands,
                                count,
                                instances,
                                first,
                                base as i32,
                                0,
                            );
                        } else {
                            device.cmd_draw(commands, count, instances, first, 0);
                        }
                    } else if let Some(Planned {
                        arguments: (buffer, offset),
                        ..
                    }) = indirect
                    {
                        if indexed {
                            device.cmd_draw_indexed_indirect(commands, *buffer, *offset, 1, 0);
                        } else {
                            device.cmd_draw_indirect(commands, *buffer, *offset, 1, 0);
                        }
                    } else if let Some((xfb, (counter, offset))) = automatic {
                        (xfb.cmd_draw_indirect_byte_count_ext)(
                            commands,
                            1,
                            0,
                            counter,
                            offset,
                            g.auto_offset,
                            g.auto_stride,
                        );
                    } else if indexed {
                        device.cmd_draw_indexed(
                            commands,
                            fetch.count,
                            fetch.instances,
                            0,
                            fetch.base_vertex,
                            0,
                        );
                    } else {
                        device.cmd_draw(commands, count, fetch.instances, fetch.first, 0);
                    }
                    if let Some(targets) = &targets {
                        self.capture_end(commands, targets, streams);
                    }
                    if i == 0 {
                        counted.end(device, commands);
                    }
                }
            }
        };
        match shared {
            Some(shared) => self.render(shared, &rendering, draw),
            None => self.record(|device, commands| {
                // SAFETY: The buffer is recording outside a rendering, and
                // the views and rows live until it ran.
                unsafe {
                    rows::copy_rows(device, commands, &rows, false);
                    device.cmd_begin_rendering(commands, &rendering);
                    draw(device, commands);
                    device.cmd_end_rendering(commands);
                    rows::copy_rows(device, commands, &rows, true);
                }
            }),
        }
        Ok(())
    }
}

impl AsyncGeometry for Vulkan {
    fn draw(&self, draw: &ThufurGeometryDraw, _wake: Wake, _data: *mut c_void) -> Option<Status> {
        self.draws(|| self.geometry(draw))
    }
}
