//! Traditional and DX draws: the command validated against the context,
//! its vertices expanded or fetched, its shaders and samplers made ready and
//! the draw submitted.
use super::{submit::Submission, vertices::Expansion};
use crate::base::*;
use std::ptr;
use thufur_driver_protocol::allocation::resource::nv12_plane;
use thufur_shader::legacy;
use thufur_svga::{draw, format, lighting, state};

/// Output gamma that marks sRGB output.
const SRGB_GAMMA: u32 = 0x400c_cccd;

/// What a draw writes: its color views, the first of them in use with its
/// surface, and whether the views go to the backend as a group.
#[derive(Clone, Copy)]
struct Targets<'a> {
    colors: &'a [ThufurColorTarget; 8],
    primary: Option<ThufurColorTarget>,
    target: Option<Surface>,
    mrt: bool,
}

impl State {
    /// The major shader model of a context's bound stage, or zero.
    fn shader_major(&self, c: &Context, stage: u32) -> u32 {
        let bound = c.bound[stage as usize];
        let tokens = (bound != 0)
            .then(|| self.shader_tokens(stage, u32::from(bound) - 1))
            .flatten();
        let Some(version) = tokens
            .and_then(|tokens| tokens.first_chunk::<4>())
            .map(|word| u32::from_le_bytes(*word))
        else {
            return 0;
        };
        if version >> 16 <= 1 {
            (version >> 4) & 15
        } else {
            (version >> 8) & 255
        }
    }

    /// What a draw command may know of a surface in `slot`.
    fn draw_surface(&mut self, slot: u32) -> draw::Surface {
        if !self.surface_resident(slot) {
            return draw::Surface {
                slot: u32::MAX,
                ..draw::Surface::default()
            };
        }
        let surface = *self.surface(slot);
        draw::Surface {
            slot,
            width: surface.width,
            levels: surface.mip_layout.levels,
            buffer: self.buffer(slot).is_some(),
            sampled: self.sample_surface(slot),
            mip_sampled: surface.render_mips
                || self.mips(slot).is_some() && !format::video(surface.format),
        }
    }

    /// The context state a draw command is validated against.
    fn draw_state(
        &mut self,
        c: &Context,
        target: Option<Surface>,
        level: u32,
    ) -> draw::CommandState {
        let dx = c.kind == ContextKind::Dx;
        let legacy_pixel = c.bound[1] != 0
            && u32::from(self.shader.pixel_profiles[c.bound[1] as usize - 1])
                & THUFUR_PIXEL_LEGACY_FOG
                != 0;
        let size = |extent: u32| (extent >> level).max(1);
        let mut state = draw::CommandState {
            raster_set: c.raster_set,
            dx_inputs: dx,
            patches: self.extension_enabled(),
            null_pixel: dx && c.bound[1] == 0 && c.fixed_slots[0][1] != 0,
            bound: [c.bound[0].into(), c.bound[1].into()],
            vertex_major: self.shader_major(c, 0),
            legacy_pixel,
            legacy_defaults: c.legacy_defaults,
            viewport_set: c.viewport_set,
            target: target.map_or([0, 0], |target| [size(target.width), size(target.height)]),
            depth_targets: c.depth_target != 0 || c.stencil_target != 0,
            fixed: c.fixed_state(),
            lighting: c.lighting.enabled,
            point_sprite: c.points.values[0] != 0,
            polygon_points: c.fill_mode.contains(&1),
            material_set: c.material_set,
            transform_set: c.transform_set,
            vertex_blend: c.vertex_blend,
            indexed_blend: c.indexed_blend,
            alpha_set: c.alpha_test_set,
            scissor_enabled: c.scissor_enabled,
            scissor_set: c.scissor_set,
            blend_set: c.blend_set,
            stage_set: c.fixed_stage_set,
            matrix_set: c.texture_matrix_set,
            viewport: c.viewport,
            depth_range: c.depth_range,
            alpha: c.alpha_test,
            blend: c.blend,
            coordinate_generation: c.coordinate_generation,
            mag_filter: c.filters[1],
            texture: c.texture,
            texture_set: c.texture_set,
            ..draw::CommandState::zeroed()
        };
        let mut sampled = 0;
        for (stage, &bound) in c.bound.iter().enumerate() {
            if bound != 0 {
                let textures = self.shader.textures[stage][bound as usize - 1];
                sampled |= textures << if stage == 1 { 0 } else { THUFUR_VERTEX_SAMPLER };
            }
        }
        let shaders = c.bound != [0, 0];
        for unit in 0..THUFUR_SAMPLERS as usize {
            if shaders && sampled & 1 << unit == 0 {
                state.texture[unit] = 0;
            }
            state.samplers[unit] = c.sampler(unit as u32);
            state.surfaces[unit] = self.draw_surface(state.texture[unit].wrapping_sub(1));
        }
        state
    }

    /// Validates and submits a draw on a context, writing to `sid`; `first`
    /// is the first instance, and `fetch` lets the GPU read the vertices.
    pub fn draw_execute(
        &mut self,
        c: &mut Context,
        w: &mut [u32],
        sid: u32,
        first: u32,
        fetch: Option<&ThufurVertexFetch>,
    ) -> R {
        let started = tracing_vmware_3d_draw_timing().then(|| self.now());
        let cid = w[0];
        let (colors, primary) = self.color_views(c)?;
        let primary = primary.map(|index| colors[index as usize]);
        let target = primary.map(|view| *self.surface(view.surface));
        // A single typed alias or layered view still needs its
        // interpretation.
        let typed = primary.zip(target).is_some_and(|(view, target)| {
            view.view_format != 0 && view.view_format != target.format || view.layers > 1
        });
        let targets = Targets {
            colors: &colors,
            primary,
            target,
            mrt: c.color_targets.iter().any(|&target| target != 0) || typed,
        };
        let (count, ranges, status) = if self.draw_pending {
            (self.draw_pending, self.command_waiting) = (false, false);
            (self.draw_count, self.draw_ranges, self.draw_result)
        } else {
            match self.draw_new(c, w, first, fetch, &targets, started)? {
                Some(drawn) => drawn,
                None => return Ok(()),
            }
        };
        if !self.pipeline_preparing.is_null() {
            return if status != Status::Done {
                Err(c"pipeline preparation failed")
            } else {
                Ok(())
            };
        }
        if status == Status::Done && self.batch_active {
            self.batch_draws += 1;
        }
        let guest = self.surface_guest(sid).unwrap_or(u32::MAX);
        trace_vmware_3d_draw(cid, guest, count, ranges, status.code());
        if status != Status::Done {
            if status == Status::Failed(-4) && c.kind == ContextKind::Dx {
                c.query_failed = true;
            }
            return Err(c"backend draw failed");
        }
        for view in colors
            .iter()
            .filter(|view| view.surface != u32::MAX && view.level == 0)
        {
            let surface = self.surface_mut(view.surface);
            if surface.autogen_filter != 0 {
                surface.autogen_dirty = true;
            }
        }
        self.surface_stats(c"draw-after", sid);
        Ok(())
    }

    /// A draw not yet submitted: its vertex count, ranges and status, or
    /// `None` while a worker defines its shaders or builds its pipelines.
    /// `started` is when a timed draw began.
    fn draw_new(
        &mut self,
        c: &mut Context,
        w: &mut [u32],
        first: u32,
        fetch: Option<&ThufurVertexFetch>,
        targets: &Targets,
        started: Option<i64>,
    ) -> R<Option<(u32, u32, Status)>> {
        let Targets {
            colors,
            primary,
            target,
            mrt,
        } = *targets;
        let (profile, started) = (started.is_some(), started.unwrap_or(0));
        let cid = w[0];
        let level = primary
            .filter(|view| view.buffer.is_null())
            .map_or(0, |view| view.level);
        let mut state = self.draw_state(c, target, level);
        if let Some(view) = primary.filter(|view| !view.buffer.is_null()) {
            state.target = [view.level, 1];
        }
        if let Some((view, _)) = primary
            .zip(target)
            .filter(|(_, target)| target.format == SVGA3D_NV12)
        {
            let plane = nv12_plane(view.view_format).unwrap_or(0);
            state.target = state.target.map(|extent| extent >> plane);
        }
        if w.len() > 3 + draw::ATTRIBUTES * 10 + draw::RANGES * 7 {
            return Err(c"invalid raster command length");
        }
        let plan = draw::command(w, first, &state, |id| {
            let slot = self.surface_slot(id).unwrap_or(u32::MAX);
            self.draw_surface(slot)
        })?;
        let w = &w[..plan.words as usize];
        let (decls, ranges, count) = (plan.decls as usize, plan.ranges as usize, plan.count);
        let (fixed, transformed, lit) = (plan.fixed, plan.transformed, plan.lit);
        let (sampled, second, points, positiont) =
            (plan.sampled, plan.second, plan.points, plan.positiont);
        let fog_kind = usize::from(fixed && c.fog.enabled != 0);
        let depth_view = c.depth_stencil.depth_enable != 0;
        let stencil_view = c.depth_stencil.stencil_enable != 0 || c.depth_stencil.two_sided != 0;
        let (depth_face, depth_level) = if depth_view {
            (c.depth_face, c.depth_level)
        } else if stencil_view {
            (c.stencil_face, c.stencil_level)
        } else {
            (0, 0)
        };
        let mut raster = ThufurRasterState {
            fixed_vertex: fixed.into(),
            clip_disabled: c.clip_disabled,
            depth_face,
            depth_level,
            depth_layers: if c.dx_output { c.depth_layers } else { 0 },
            colors: if mrt { colors.as_ptr() } else { ptr::null() },
            scissor_enabled: c.scissor_enabled.into(),
            scissor: c.scissor,
            cull_face: c.cull_face,
            front_winding: c.front_winding,
            ..ThufurRasterState::zeroed()
        };
        let mask = if c.clip_disabled != 0 { 0 } else { c.clip_mask };
        let transforms = [c.transforms[1], c.transforms[2]];
        raster.clip_planes = state::clip_planes(
            &c.clip_planes,
            mask,
            &transforms,
            (fixed && transformed).into(),
        )
        .ok_or(c"clip planes need finite coefficients and invertible transforms")?;
        if !fixed {
            raster.wrap = c.coordinate_wrap.as_ptr();
        }
        (raster.vertex_booleans, raster.pixel_booleans) =
            (c.boolean_constants[0].into(), c.boolean_constants[1].into());
        (raster.vertex_integers, raster.pixel_integers) = (
            c.integer_constants[0].as_ptr(),
            c.integer_constants[1].as_ptr(),
        );
        let guest = |s: &Self, slot: u32| s.surface_guest(slot).unwrap_or(u32::MAX);
        trace_vmware_3d_draw_requirements(
            cid,
            c.raster_set,
            plan.required,
            c.bound[0].into(),
            c.bound[1].into(),
        );
        let [x, y, width, height] = c.viewport;
        trace_vmware_3d_draw_viewport(cid, x, y, width, height, state.target[0], state.target[1]);
        let declarations: &[[u32; 9]] = w[3..3 + decls * 9].as_chunks().0;
        let range_words: &[[u32; 7]] = w[3 + decls * 9..3 + decls * 9 + ranges * 7].as_chunks().0;
        for d in declarations {
            trace_vmware_3d_draw_decl(cid, d[0], d[1], d[2], d[3], guest(self, d[4]), d[5], d[6]);
        }
        for r in range_words {
            trace_vmware_3d_draw_range(cid, r[0], r[1], guest(self, r[2]), r[3], r[4], r[5], r[6]);
        }
        for (unit, sampler) in state.samplers.iter().enumerate() {
            let mip = sampler.effective().mip;
            if mip != 0 && plan.texture_mask & 1 << unit != 0 {
                trace_vmware_3d_mip_sample(cid, guest(self, c.texture[unit].wrapping_sub(1)), mip);
            }
        }
        if c.fog.enabled != 0 && (fixed || plan.shader_fog || plan.positiont_fog) {
            let flags = if fixed && !transformed {
                2
            } else {
                u32::from(!fixed && !positiont)
            };
            raster.fog_formula = c.fog.plan(&c.transforms[2], flags)?;
            for (i, channel) in raster.fog[..3].iter_mut().enumerate() {
                *channel = ((c.fog.color >> (16 - i * 8)) & 255) as f32 / 255.0;
            }
            raster.fog[3] = 1.0;
        }
        let mut prepared = lighting::Prepared::default();
        if lit || plan.generated_normal {
            let mut lights = c.lighting;
            if !lit {
                lights.active = 0;
            }
            let mut matrices = [c.transforms[0], c.transforms[1], c.transforms[2]];
            if (1..=3).contains(&c.vertex_blend)
                || c.vertex_blend == THUFUR_VERTEX_BLEND_ZERO_WEIGHTS && c.indexed_blend != 0
            {
                // Blending may not use WORLD0: prepare lights independently.
                matrices[0] = std::array::from_fn(|j| if j % 5 == 0 { 0x3f80_0000 } else { 0 });
            }
            prepared = lighting::prepare(&lights, &matrices).ok_or(if lit {
                c"lighting needs defined lights and invertible affine transforms"
            } else {
                c"generated normals need invertible affine transforms"
            })?;
        }
        let mut primitive_types = Vec::new();
        let mut point_coordinates = Vec::new();
        if fetch.is_none() && (points || plan.lines) {
            primitive_types
                .try_reserve_exact(count as usize / 3)
                .map_err(|_| c"primitive staging allocation failed")?;
            for r in range_words {
                let size = (r[1] * if r[0] == 2 { 2 } else { 1 } * plan.instances) as usize;
                let kind = match r[0] {
                    2 => THUFUR_PRIMITIVE_POINT,
                    3 | 4 => THUFUR_PRIMITIVE_LINE,
                    _ => THUFUR_PRIMITIVE_TRIANGLE,
                } as u8;
                let start = primitive_types.len();
                primitive_types.resize(start + size, kind);
                if r[0] == 4 {
                    for (n, primitive) in primitive_types[start..].iter_mut().enumerate() {
                        let continued = !(n as u32).is_multiple_of(r[1]);
                        *primitive = if continued {
                            THUFUR_PRIMITIVE_LINE_CONTINUE
                        } else {
                            THUFUR_PRIMITIVE_LINE
                        } as u8;
                    }
                }
            }
            raster.primitive_types = primitive_types.as_ptr();
            if points && !fixed {
                raster.points = &c.points;
            }
            if points && c.points.values[0] != 0 {
                point_coordinates
                    .try_reserve_exact(count as usize / 3)
                    .map_err(|_| c"point coordinate staging allocation failed")?;
                point_coordinates.resize(count as usize / 3, [0.0; 4]);
                raster.point_coordinates = point_coordinates.as_mut_ptr();
            }
        }
        let validated = if profile { self.now() } else { 0 };
        let inputs = plan.input_count;
        // Native input metadata replaces the CPU-expanded attributes.
        let mut attributes = Vec::new();
        let mut reused = 0;
        if fetch.is_none() {
            let vectors = count as usize * inputs as usize;
            attributes
                .try_reserve_exact(vectors)
                .map_err(|_| c"vertex staging allocation failed")?;
            attributes.resize(vectors, [0.0f32; 4]);
            let expansion = Expansion {
                decls,
                ranges,
                count,
                inputs,
                first,
                fixed,
                sampled,
                transformed,
                lit,
                positiont_color: false,
                divisors: plan.divisors,
                generated_normal: plan.generated_normal,
                sampled_mask: plan.texture_mask,
                attributes: &mut attributes,
                points: &mut point_coordinates,
            };
            reused = self.draw_vertices(c, w, expansion, &prepared)?;
        }
        let expanded = if profile { self.now() } else { 0 };
        trace_vmware_3d_vertex_reuse(cid, count, reused);
        if fixed && tracing_vmware_3d_fixed_input() {
            let (mut inside, mut color, mut alpha) = (0, 0, 0);
            for vertex in attributes.chunks(inputs as usize) {
                let (p, a) = (vertex[0], vertex[2]);
                let within = p[3] > 0.0
                    && (0.0..=p[3]).contains(&p[2])
                    && p[0].abs() <= p[3]
                    && p[1].abs() <= p[3];
                inside += u32::from(within);
                color += u32::from(a[..3].iter().any(|&channel| channel != 0.0));
                alpha += u32::from(a[3] != 0.0);
            }
            trace_vmware_3d_fixed_input(cid, count, inside, color, alpha);
        }
        if fixed && !self.fixed_shaders(c, false, transformed, state.polygon_points) {
            if self.command_waiting {
                return Ok(None);
            }
            return Err(c"fixed shader allocation or compilation failed");
        }
        // POSITIONT bypasses even a bound guest vertex shader.
        if positiont && !self.fixed_shaders(c, true, true, plan.used & 1 << 16 != 0) {
            if self.command_waiting {
                return Ok(None);
            }
            return Err(c"POSITIONT vertex shader allocation or compilation failed");
        }
        self.sampling_ready(c, colors, plan.texture_mask)?;
        // Fixed function and SM1 pixel programs read constants the device
        // derives; other programs read the context's own.
        let mut lowered = None;
        let pixel_constants = if fixed || self.shader_major(c, 1) == 1 {
            let lowered = lowered.insert(c.constants[1].map(|r| r.map(f32::from_bits)));
            if fixed {
                c.fixed_constants(lowered.first_chunk_mut::<58>().unwrap());
            } else {
                legacy::constants(c.bump.first_chunk::<16>().unwrap(), lowered);
            }
            lowered.as_ptr().cast()
        } else {
            c.constants[1].as_ptr().cast()
        };
        let variant = usize::from(!sampled) + 2 * fog_kind + 6 * usize::from(second);
        let vertex_shader = if positiont {
            c.positiont_slots[0]
        } else if fixed {
            c.fixed_slots[variant][0]
        } else {
            c.bound[0]
        };
        let pixel_shader = if fixed {
            c.fixed_slots[variant][1]
        } else if c.bound[1] != 0 {
            c.bound[1]
        } else {
            c.fixed_slots[0][1]
        };
        (raster.x, raster.y, raster.width, raster.height) = (x, y, width, height);
        // POSITIONT already carries window depth, including the guest range.
        raster.depth_range_set = (!transformed).into();
        raster.output_srgb = (c.output_gamma == SRGB_GAMMA).into();
        raster.sample_state_set = 1;
        (raster.sample_mask, raster.multisample_antialias) =
            (c.sample_mask, c.multisample_antialias);
        (raster.alpha_to_coverage, raster.primitive_period) =
            (c.alpha_to_coverage, c.primitive_period);
        if c.dx_output {
            raster.viewport = c.dx_viewport.as_ptr();
            raster.viewport_count = c.dx_viewport_count;
            (raster.viewports, raster.scissors) = (c.dx_viewports, c.dx_scissors);
            raster.blend_color = c.blend_color.as_ptr();
            (
                raster.depth_bias,
                raster.depth_bias_slope,
                raster.depth_bias_clamp,
            ) = (c.depth_bias, c.depth_bias_slope, c.depth_bias_clamp);
        }
        raster.flat = (c.shade_mode == 1).into();
        raster.last_pixel = c.last_pixel;
        raster.lines = &c.lines;
        raster.fill_mode = c.fill_mode.map(|mode| 3 - mode);
        if c.fill_mode.contains(&1) {
            raster.polygon_points = &c.points;
        }
        raster.depth_range = c.depth_range.map(f32::from_bits);
        let sid = primary.map_or(u32::MAX, |view| view.surface);
        self.surface_stats(c"draw-before", sid);
        let source = if plan.texture_mask & 1 != 0 {
            c.texture[0].wrapping_sub(1)
        } else {
            u32::MAX
        };
        self.surface_stats(c"draw-source", source);
        if profile {
            let now = self.now();
            trace_vmware_3d_draw_timing(
                cid,
                count,
                reused,
                validated - started,
                expanded - validated,
                now - expanded,
            );
        }
        let submission = Submission {
            draw: ThufurDraw {
                target: c.target.wrapping_sub(1),
                target_face: c.target_face,
                target_level: c.target_level,
                vertex_shader: u32::from(vertex_shader).wrapping_sub(1),
                pixel_shader: u32::from(pixel_shader).wrapping_sub(1),
                vertex_constants: c.constants[0].as_ptr().cast(),
                pixel_constants,
                vertex_constant_count: VMSVGA3D_SHADER_CONSTANTS,
                pixel_constant_count: VMSVGA3D_SHADER_CONSTANTS,
                vertex_count: count,
                attribute_count: inputs,
                attributes: attributes.as_ptr().cast(),
                raster,
                ..ThufurDraw::zeroed()
            },
            fixed,
            textures: plan.texture_mask,
            transformed,
            fetch,
        };
        let Some(status) = self.draw_submit(c, w, submission)? else {
            self.command_waiting = true;
            return Ok(None);
        };
        if self.pipeline_preparing.is_null() && !status.failed() {
            self.draws_written(c, colors);
        }
        if status == Status::Pending {
            (self.draw_count, self.draw_ranges) = (count, ranges as u32);
            return Ok(None);
        }
        Ok(Some((count, ranges as u32, status)))
    }

    /// Checks a draw's sampled textures against what it writes and makes
    /// their sampling storage current.
    fn sampling_ready(&mut self, c: &Context, colors: &[ThufurColorTarget; 8], textures: u32) -> R {
        for unit in (0..THUFUR_SAMPLERS as usize).filter(|&unit| textures & 1 << unit != 0) {
            let texture = c.texture[unit];
            if texture == 0 {
                continue;
            }
            let slot = texture - 1;
            for view in colors.iter().filter(|view| view.surface == slot) {
                let surface = self.surface(slot);
                let volume = surface.depth > 1 || surface.flags & 1 << 15 != 0;
                if c.sampler_views[unit].overlaps(view.face, view.level, view.layers, volume) {
                    return Err(c"texture sampling aliases color target");
                }
            }
            let depth = &c.depth_stencil;
            let format = self.surface(slot).format;
            if texture == c.depth_target
                && depth.depth_enable != 0
                && depth.depth_write != 0
                && (format::depth16(format) || format::packed_depth(format))
            {
                return Err(c"texture sampling aliases writable depth");
            }
            let view = c.texture_views[unit] != 0 || matches!(c.sampler_formats[unit], 63 | 82);
            if !view && !self.byte_texture_sync(slot, c.dx_output) {
                return Err(c"texture sampling synchronization failed");
            }
        }
        Ok(())
    }

    /// Marks what a submitted draw writes.
    fn draws_written(&mut self, c: &Context, colors: &[ThufurColorTarget; 8]) {
        for view in colors.iter().filter(|view| view.surface != u32::MAX) {
            if !view.buffer.is_null() {
                (self.stream_pending, self.stream_written) = (true, true);
                self.surface_mut(view.surface).stream_user = self.stream_generation + 1;
                self.content_written(view.surface);
            }
            self.command_surface_write(view.surface);
        }
        let depth = &c.depth_stencil;
        let depth_slot = c.depth_target.wrapping_sub(1);
        if depth_slot < self.surface_capacity() && depth.depth_enable != 0 && depth.depth_write != 0
        {
            self.command_surface_write(depth_slot);
        }
        let stencil_slot = c.stencil_target.wrapping_sub(1);
        let stencil = depth.stencil_enable != 0 || depth.two_sided != 0;
        if stencil_slot < self.surface_capacity() && stencil && depth.write_mask != 0 {
            self.command_surface_write(stencil_slot);
        }
    }
}
