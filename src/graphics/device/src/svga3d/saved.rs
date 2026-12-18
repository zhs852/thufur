//! The graphics state a save carries: the cursor, contexts,
//! surfaces with their pixels, shader tokens and GMRs. Native handles and
//! performance caches stay behind.
use crate::{CursorImage, base::*, guest::residency::cache_id, svga3d::surfaces::zeroed_storage};
use thufur_svga::{
    draw, format,
    mips::{self, Kind, tile},
    pixels, slots,
};
use thufur_svga::{lighting, memory, transfer};

impl Field for ThufurDepthStencilState {
    fn transfer(&mut self, f: &mut Stream) {
        let words = [
            &mut self.depth_enable,
            &mut self.depth_write,
            &mut self.depth_func,
            &mut self.stencil_enable,
            &mut self.stencil_func,
            &mut self.reference,
            &mut self.read_mask,
            &mut self.write_mask,
            &mut self.fail,
            &mut self.depth_fail,
            &mut self.pass,
            &mut self.two_sided,
            &mut self.back_func,
            &mut self.back_fail,
            &mut self.back_depth_fail,
            &mut self.back_pass,
            &mut self.back_reference,
            &mut self.back_read_mask,
            &mut self.back_write_mask,
        ];
        for word in words {
            f.field(word);
        }
        f.field(&mut self.depth_bias);
    }
}

impl Field for lighting::Light {
    fn transfer(&mut self, f: &mut Stream) {
        f.field(&mut self.kind);
        f.field(&mut self.world);
        for vector in [
            &mut self.diffuse,
            &mut self.specular,
            &mut self.ambient,
            &mut self.position,
            &mut self.direction,
        ] {
            f.field(vector);
        }
        f.field(&mut self.range);
        f.field(&mut self.falloff);
        f.field(&mut self.attenuation);
        f.field(&mut self.theta);
        f.field(&mut self.phi);
    }
}

impl Field for lighting::Lighting {
    fn transfer(&mut self, f: &mut Stream) {
        f.field(&mut self.enabled);
        f.field(&mut self.normalize);
        f.field(&mut self.vertex_color);
        f.field(&mut self.ambient);
        f.field(&mut self.source);
        f.field(&mut self.defined);
        f.field(&mut self.active);
        f.field(&mut self.lights);
    }
}

impl Field for ContextKind {
    fn transfer(&mut self, f: &mut Stream) {
        let mut kind = *self as u32;
        f.field(&mut kind);
        match kind {
            0 => *self = Self::Legacy,
            1 => *self = Self::Dx,
            _ => f.invalid(),
        }
    }
}

/// A context's saved state, every field of its legacy and DX pipeline.
fn context_state(f: &mut Stream, c: &mut Context) -> Io {
    f.field(&mut c.guest_id);
    f.field(&mut c.kind);
    f.field(&mut c.defined);
    f.field(&mut c.target);
    f.field(&mut c.target_face);
    f.field(&mut c.target_level);
    f.field(&mut c.sample_mask);
    f.field(&mut c.color_mask[..3]);
    f.field(&mut c.bump);
    f.field(&mut c.sampler_address_w);
    for word in [
        &mut c.depth_target,
        &mut c.depth_face,
        &mut c.depth_level,
        &mut c.stencil_face,
        &mut c.stencil_level,
    ] {
        f.field(word);
    }
    f.field(&mut c.viewport);
    f.field(&mut c.query_active);
    f.field(&mut c.query_failed);
    f.field(&mut c.query_samples);
    f.field(&mut c.stencil_target);
    f.field(&mut c.depth_stencil);
    f.field(&mut c.cull_face);
    f.field(&mut c.front_winding);
    f.field(&mut c.dither);
    f.field(&mut c.texture);
    f.field(&mut c.texture_set);
    f.field(&mut c.raster_set);
    f.field(&mut c.shade_mode);
    f.field(&mut c.last_pixel);
    f.field(&mut c.lines.width);
    f.field(&mut c.lines.pattern);
    f.field(&mut c.fill_mode);
    f.field(&mut c.blend);
    f.field(&mut c.blend_set);
    f.field(&mut c.scissor);
    f.field(&mut c.clip_planes);
    f.field(&mut c.clip_mask);
    f.field(&mut c.scissor_enabled);
    f.field(&mut c.scissor_set);
    f.field(&mut c.alpha_test);
    f.field(&mut c.alpha_test_set);
    f.field(&mut c.raster_error);
    f.field(&mut c.material);
    f.field(&mut c.back_material);
    f.field(&mut c.transforms);
    f.field(&mut c.transform_set);
    f.field(&mut c.vertex_blend);
    f.field(&mut c.indexed_blend);
    f.field(&mut c.lighting);
    f.field(&mut c.fixed_stage_set);
    f.field(&mut c.filters);
    f.field(&mut c.address);
    f.field(&mut c.mip_filter);
    f.field(&mut c.combiner);
    f.field(&mut c.texture_factor);
    f.field(&mut c.second_sampler);
    f.field(&mut c.texture_matrix);
    f.field(&mut c.texture_transform);
    f.field(&mut c.texture_matrix_set);
    f.field(&mut c.fixed_slots);
    let fog = &mut c.fog;
    for word in [&mut fog.enabled, &mut fog.mode, &mut fog.color] {
        f.field(word);
    }
    for value in [&mut fog.start, &mut fog.end, &mut fog.density] {
        f.field(value);
    }
    f.field(&mut c.positiont_slots);
    f.field(&mut c.legacy_defaults);
    f.field(&mut c.material_set);
    f.field(&mut c.bound);
    f.field(&mut c.constants);
    f.field(&mut c.state_errors);
    f.field(&mut c.vertex_counts);
    f.field(&mut c.vertex_errors);
    f.field(&mut c.vertex_decls);
    f.field(&mut c.vertex_streams);
    f.field(&mut c.vertex_divisors);
    f.field(&mut c.combiner_arg0);
    f.field(&mut c.combiner_constant);
    f.field(&mut c.depth_range);
    f.field(&mut c.viewport_set);
    f.field(&mut c.specular);
    f.field(&mut c.local_viewer);
    f.field(&mut c.coordinate_index);
    f.field(&mut c.coordinate_generation);
    f.field(&mut c.coordinate_wrap);
    f.field(&mut c.extra_sampler);
    for sampler in [
        &mut c.sampler_lod_bias,
        &mut c.sampler_mip_base,
        &mut c.sampler_anisotropy,
        &mut c.sampler_border,
        &mut c.sampler_gamma,
    ] {
        f.field(sampler);
    }
    f.field(&mut c.output_gamma);
    f.field(&mut c.integer_constants);
    f.field(&mut c.boolean_constants);
    f.field(&mut c.points.values);
    f.field(&mut c.fog.range);
    f.field(&mut c.color_targets[..3]);
    f.field(&mut c.color_faces[..3]);
    f.field(&mut c.color_levels[..3]);
    for word in [
        &mut c.multisample_antialias,
        &mut c.lines.antialias,
        &mut c.clip_disabled,
        &mut c.alpha_to_coverage,
        &mut c.tween_factor,
    ] {
        f.field(word);
    }
    f.status()
}

#[derive(Default)]
struct SurfaceState {
    guest_id: u32,
    flags: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    buffer_bytes: u32,
    mip_bytes: u32,
    render_mips: u32,
    autogen_filter: u32,
    samples: u32,
    autogen_dirty: bool,
    realization_missing: bool,
    placed: bool,
    stream_initialized: bool,
    cache: bool,
    native_buffer: bool,
    initial: bool,
    atomic_views: bool,
    stream_filled: u64,
    layout: mips::Layout,
}

impl Field for SurfaceState {
    fn transfer(&mut self, f: &mut Stream) {
        let words = [
            &mut self.guest_id,
            &mut self.flags,
            &mut self.format,
            &mut self.width,
            &mut self.height,
            &mut self.depth,
            &mut self.buffer_bytes,
            &mut self.mip_bytes,
            &mut self.render_mips,
            &mut self.autogen_filter,
        ];
        for word in words {
            f.field(word);
        }
        f.field(&mut self.autogen_dirty);
        let layout = &mut self.layout;
        f.field(&mut layout.levels);
        f.field(&mut layout.bytes);
        f.field(&mut layout.faces);
        f.field(&mut layout.depth);
        f.field(&mut layout.width);
        f.field(&mut layout.height);
        f.field(&mut layout.offset);
        f.field(&mut self.samples);
        f.field(&mut self.realization_missing);
        f.field(&mut self.placed);
        f.field(&mut self.stream_initialized);
        f.field(&mut self.stream_filled);
        f.field(&mut self.cache);
        f.field(&mut self.native_buffer);
        f.field(&mut self.initial);
        f.field(&mut self.atomic_views);
    }
}

impl SurfaceState {
    /// What a save keeps of a surface; `shared` when a native buffer holds
    /// its bytes.
    fn of(surface: &Surface, shared: bool) -> Self {
        // A placed surface comes back from the segment at its first use.
        let missing = surface.realization_missing || surface.placed;
        // A settled compressed image renders only until it is settled again.
        let render_mips = surface.render_mips
            && !(surface.placed && pixels::compressed::unit(surface.format).is_some());
        Self {
            guest_id: surface.guest_id,
            flags: surface.flags,
            format: surface.format,
            width: surface.width,
            height: surface.height,
            depth: surface.depth,
            buffer_bytes: if surface.format == SVGA3D_BUFFER {
                surface.width
            } else {
                0
            },
            mip_bytes: if !render_mips && surface.samples <= 1 {
                surface.mip_layout.bytes
            } else {
                0
            },
            render_mips: render_mips.into(),
            autogen_filter: surface.autogen_filter,
            autogen_dirty: surface.autogen_dirty,
            samples: surface.samples,
            layout: surface.mip_layout,
            realization_missing: missing,
            placed: surface.placed,
            initial: surface.initial,
            atomic_views: surface.atomic_views,
            cache: surface.cache,
            native_buffer: surface.cache && !missing && shared,
            stream_initialized: missing && surface.stream_initialized,
            stream_filled: if missing { surface.stream_filled } else { 0 },
        }
    }

    /// The levels its backend image saves, of every face.
    fn images(&self) -> impl Iterator<Item = (u32, u32, u32, u32)> + use<> {
        let levels = if self.render_mips != 0 {
            self.layout.levels
        } else {
            1
        };
        let (width, height) = (self.width, self.height);
        (0..self.layout.faces.max(1)).flat_map(move |face| {
            (0..levels).map(move |level| {
                (
                    face,
                    level,
                    (width >> level).max(1),
                    (height >> level).max(1),
                )
            })
        })
    }
}

impl State {
    /// Whether the backend holds a surface's image.
    fn backend_surface(&self, slot: u32) -> bool {
        let surface = self.surface(slot);
        !surface.realization_missing
            && !surface.placed
            && !self.buffer(slot).is_some()
            && self.mips(slot).is_none()
    }

    /// Moves a level's pixels between the stream and the backend.
    fn level_pixels(
        &mut self,
        f: &mut Stream,
        slot: u32,
        face: u32,
        level: u32,
        size: [u32; 2],
        loading: bool,
    ) -> Io {
        let surface = *self.surface(slot);
        let [width, height] = size;
        if surface.samples > 1 {
            return self.multisample_pixels(f, slot, face, size, loading);
        }
        if surface.cache || surface.format == SVGA3D_NV12 && surface.render_mips {
            return self.cache_pixels(f, slot, face, level, size, loading);
        }
        let depth_unit = pixels::depth::planes::unit(surface.format);
        let native = surface.render_mips;
        let unit = if native && depth_unit != 0 {
            depth_unit
        } else {
            pixels::texel_unit(surface.format)
        };
        let per_texel = if native {
            (surface.depth >> level).max(1) as usize * if unit != 0 { unit as usize } else { 4 }
        } else {
            4
        };
        let bytes = width as usize * height as usize * per_texel;
        let mut data = crate::svga3d::transfers::zeroed_bytes(bytes as u64).ok_or(-libc::ENOMEM)?;
        // Backend depth words travel big-endian.
        let words =
            !native && (format::depth16(surface.format) || format::packed_depth(surface.format));
        let swap = |data: &mut [u8], to_wire: bool| {
            for word in data.as_chunks_mut::<4>().0 {
                *word = if to_wire {
                    u32::from_ne_bytes(*word).to_be_bytes()
                } else {
                    u32::from_be_bytes(*word).to_ne_bytes()
                };
            }
        };
        if loading {
            f.read(&mut data);
            f.status()?;
            if words {
                swap(&mut data, false);
            }
            let result = if native {
                self.mip_storage().upload(slot, face, level, &data)
            } else {
                self.state().write(slot, level, &data)
            };
            return status(result);
        }
        let result = if native {
            self.mipmaps().read(slot, face, level, &mut data)
        } else {
            self.state().read(slot, level, &mut data)
        };
        status(result)?;
        if words {
            swap(&mut data, true);
        }
        f.write(&data);
        Ok(())
    }

    /// Multisample images travel in bounded runs of rows.
    fn multisample_pixels(
        &mut self,
        f: &mut Stream,
        slot: u32,
        face: u32,
        [width, height]: [u32; 2],
        loading: bool,
    ) -> Io {
        let surface = *self.surface(slot);
        let unit = match pixels::depth::planes::unit(surface.format) {
            0 => pixels::render_unit(surface.format),
            unit => unit,
        };
        let row_bytes = width as usize * surface.samples as usize * unit as usize;
        let workspace = self.image_workspace().bytes();
        if row_bytes == 0 || row_bytes > workspace {
            return Err(-libc::EINVAL);
        }
        let mut row = 0;
        while row < height {
            let rows = (height - row).min((workspace / row_bytes) as u32);
            let mut data = self.workspace().ok_or(-libc::ENOMEM)?;
            let data = &mut data[..row_bytes * rows as usize];
            if loading {
                f.read(data);
                f.status()?;
            }
            status(
                self.multisample()
                    .transfer(slot, face, row, rows, data, loading),
            )?;
            if !loading {
                f.write(data);
            }
            row += rows;
        }
        Ok(())
    }

    /// Cached and planar images travel as bounded raw tiles.
    fn cache_pixels(
        &mut self,
        f: &mut Stream,
        slot: u32,
        face: u32,
        level: u32,
        [width, height]: [u32; 2],
        loading: bool,
    ) -> Io {
        let surface = *self.surface(slot);
        let nv12 = surface.format == SVGA3D_NV12 && surface.render_mips;
        let unit = match pixels::depth::planes::unit(pixels::depth::planes::storage_format(
            surface.format,
        )) {
            0 => match pixels::texel_unit(surface.format) {
                0 => 4,
                unit => unit,
            },
            unit => unit,
        };
        let depth = if surface.render_mips {
            (surface.depth >> level).max(1)
        } else {
            1
        };
        for plane in 0..if nv12 { 2 } else { 1 } {
            let (w, h) = if nv12 {
                (width >> plane, height >> plane)
            } else {
                (width, height)
            };
            let plane_unit = if nv12 { 1 << plane } else { unit };
            for index in 0.. {
                let tile = tile::transfer_tile([w, h, depth], plane_unit, 1, index)
                    .ok_or(-libc::EINVAL)?;
                let [x, y, z, columns, rows, layers] = tile.region;
                let bytes =
                    columns as usize * rows as usize * layers as usize * plane_unit as usize;
                let mut data = self.workspace().ok_or(-libc::ENOMEM)?;
                if bytes > data.len() {
                    return Err(-libc::ENOMEM);
                }
                let mut plan = transfer::Plan {
                    surface_stride: w * plane_unit,
                    total: bytes as u64,
                    ..transfer::Plan::zeroed()
                };
                let base = if nv12 && plane != 0 {
                    u64::from(width) * u64::from(height)
                } else {
                    0
                };
                plan.rects[0] = transfer::Rect {
                    surface_offset: base
                        + ((u64::from(z) * u64::from(h) + u64::from(y)) * u64::from(w)
                            + u64::from(x))
                            * u64::from(plane_unit),
                    row_bytes: columns * plane_unit,
                    rows,
                    depth: layers,
                    ..Default::default()
                };
                let data = &mut data[..bytes];
                if loading {
                    f.read(data);
                    f.status().map_err(|_| -libc::EIO)?;
                }
                if !self
                    .image_regions()
                    .transfer_regions(slot, face, level, &plan, 1, data, loading)
                {
                    return Err(-libc::EIO);
                }
                if !loading {
                    f.write(data);
                }
                if index + 1 == tile.tiles {
                    break;
                }
            }
        }
        Ok(())
    }

    fn graphics_state_save(&mut self, f: &mut Stream) -> Io {
        if !self.stream_sync() {
            return Err(-libc::EIO);
        }
        match self.cursor.shape.as_ref() {
            Some(cursor) => {
                for word in [cursor.width, cursor.height, cursor.hot_x, cursor.hot_y] {
                    f.put(word.into(), 4);
                }
                let pixels: Vec<u8> = cursor
                    .pixels()
                    .iter()
                    .flat_map(|pixel| pixel.to_ne_bytes())
                    .collect();
                f.write(&pixels);
            }
            None => f.put(0, 4),
        }
        let mut contexts = 0;
        for slot in 0..VMSVGA3D_CONTEXT_SLOTS {
            let c = self.context(slot);
            if !c.defined {
                continue;
            }
            if (c.query_active || c.query_statistics) && !self.query_sync(slot) {
                return Err(-libc::EIO);
            }
            contexts = slot + 1;
        }
        // Slots past the last defined context load as undefined.
        f.put(contexts.into(), 4);
        for slot in 0..contexts {
            context_state(f, self.context_mut(slot))?;
            f.field(&mut self.shader.ids[slot as usize]);
        }
        f.put(self.surface_capacity().into(), 4);
        for slot in 0..self.surface_capacity() {
            let surface = *self.surface(slot);
            // D3D12's own surfaces are definitions its state rebuilds.
            let kept = surface.defined && surface.guest_id < crate::extension::d3d12::PLACED_IDS;
            f.put(kept.into(), 1);
            if !kept {
                continue;
            }
            let shared = self.buffer(slot).handle().is_some();
            let mut state = SurfaceState::of(&surface, shared);
            f.field(&mut state);
            f.status()?;
            if state.buffer_bytes != 0 && !state.realization_missing {
                f.write(self.buffer_bytes(slot).unwrap_or_default());
            }
            if state.mip_bytes != 0 && !state.realization_missing {
                f.write(self.mips(slot).unwrap_or_default());
            }
            if self.backend_surface(slot) {
                for (face, level, width, height) in state.images() {
                    self.level_pixels(f, slot, face, level, [width, height], false)?;
                }
            }
        }
        for stage in 0..2 {
            let held: Vec<(u32, Vec<u8>)> = (0..VMSVGA3D_SHADER_SLOTS)
                .filter_map(|slot| {
                    self.shader_tokens(stage, slot)
                        .map(|tokens| (slot, tokens.to_vec()))
                })
                .collect();
            f.put(held.len() as u64, 4);
            for (slot, tokens) in held {
                f.put(slot.into(), 4);
                f.put(tokens.len() as u64, 4);
                f.write(&tokens);
            }
        }
        for gmr in &self.gmrs {
            let ranges = gmr.ranges();
            f.put(ranges.len() as u64, 4);
            for range in ranges {
                f.put(range.address, 8);
                f.put(range.length, 8);
            }
        }
        f.status()
    }

    /// Saves the graphics state, with every cached realization resident.
    pub fn graphics_save(&mut self, f: &mut Stream) -> Io {
        if !self.residency_scope(true) {
            return Err(-libc::EIO);
        }
        for slot in 0..self.surface_capacity() {
            let surface = self.surface(slot);
            if surface.cache && !surface.placed && !surface.realization_missing {
                self.residency().touch(cache_id(slot, surface.format));
            }
        }
        let result = self.graphics_state_save(f);
        if !self.residency_scope(false) {
            return Err(-libc::EIO);
        }
        result?;
        self.gb_state(f)
    }

    /// Whether a loaded surface definition is one this device could make.
    fn surface_valid(&mut self, state: &SurfaceState, slot: u32) -> bool {
        let flags = mips::surface_flags(state.format, state.flags);
        let native_depth =
            state.samples > 1 || state.render_mips != 0 && self.depth_mips_supported(state.format);
        let cast = thufur_driver_protocol::allocation::resource::uav_cast_storage(state.format);
        let invalid = matches!(state.format, 61 | 76 | 80) && !native_depth
            || flags.is_none()
            || state.guest_id == u32::MAX
            || state.width == 0
            || state.height == 0
            || !(1..=2048).contains(&state.depth)
            || state.render_mips > 1
            || state.render_mips != 0 && state.mip_bytes != 0
            || state.atomic_views && (state.render_mips == 0 || !cast)
            || state.autogen_filter > 2
            || (state.autogen_filter != 0) != (state.flags & SVGA3D_SURFACE_AUTOGENMIPMAPS != 0)
            || state.autogen_dirty && state.autogen_filter == 0
            || state.realization_missing && !self.svga3 && !state.initial
            // An imported surface table keeps a buffer's stream-output
            // marker on the metadata-only definition until it realizes.
            || state.initial && !state.realization_missing
            || state.cache && !self.svga3
            || state.native_buffer && (!state.cache || state.realization_missing || state.buffer_bytes == 0)
            || state.stream_initialized && (!state.realization_missing || state.format != SVGA3D_BUFFER)
            || state.stream_filled != 0 && !state.stream_initialized
            || state.stream_filled > state.width.into();
        let Some(flags) = flags.filter(|_| !invalid) else {
            return false;
        };
        if state.buffer_bytes != 0 {
            return flags & !SVGA3D_BUFFER_HINTS == 0
                && state.format == SVGA3D_BUFFER
                && state.height == 1
                && state.buffer_bytes == state.width
                && state.mip_bytes == 0
                && state.width <= self.resource_limit();
        }
        if slot >= self.image_capacity
            || state.width > THUFUR_TEXTURE_DIMENSION
            || state.height > THUFUR_TEXTURE_DIMENSION
        {
            return false;
        }
        let layout = &state.layout;
        if state.samples != 0 {
            let unit = match pixels::depth::planes::unit(state.format) {
                0 => pixels::render_unit(state.format),
                unit => unit,
            };
            let bytes = u64::from(state.width)
                * u64::from(state.height)
                * u64::from(state.samples)
                * u64::from(layout.faces)
                * u64::from(unit);
            let mut expected = mips::Layout {
                levels: 1,
                faces: layout.faces,
                bytes: bytes as u32,
                ..mips::Layout::default()
            };
            (expected.width[0], expected.height[0], expected.depth[0]) =
                (state.width, state.height, 1);
            return state.depth == 1
                && state.mip_bytes == 0
                && state.render_mips == 0
                && (1..=2048).contains(&layout.faces)
                && bytes <= u64::from(u32::MAX)
                && *layout == expected
                && self.multisample_valid(state.format, state.flags, state.samples);
        }
        if format::raw_depth(state.format) && !native_depth {
            let allowed = SVGA3D_SURFACE_HINT_STATIC
                | SVGA3D_SURFACE_HINT_DYNAMIC
                | SVGA3D_SURFACE_HINT_TEXTURE
                | SVGA3D_SURFACE_HINT_DEPTHSTENCIL;
            return state.depth == 1
                && state.mip_bytes == 0
                && state.render_mips == 0
                && state.autogen_filter == 0
                && layout.levels == 0
                && flags & !allowed == 0;
        }
        if state.mip_bytes == 0 && state.render_mips == 0 {
            return true;
        }
        if !(1..=THUFUR_ALPHA_MIP_LEVELS).contains(&layout.levels)
            || state.render_mips == 0 && layout.bytes != state.mip_bytes
        {
            return false;
        }
        if state.format == SVGA3D_Z_D16 && !native_depth {
            return state.depth == 1
                && layout.faces == 1
                && layout.levels == 1
                && layout.depth[0] == 1
                && (layout.width[0], layout.height[0]) == (state.width, state.height)
                && layout.bytes == state.width * state.height * 2;
        }
        if !(1..=2048).contains(&layout.faces) {
            return false;
        }
        let wire_faces = if state.flags & 1 != 0 { 6 } else { 1 };
        let mut words = vec![state.guest_id, state.flags, state.format, 0, 0, 0, 0, 0, 0];
        for face in 0..wire_faces {
            words[3 + face] = layout.levels;
            for level in 0..layout.levels as usize {
                words.extend([
                    layout.width[level],
                    layout.height[level],
                    layout.depth[level],
                ]);
            }
        }
        let kind = if format::packed_rgb(state.format) {
            Kind::PackedRgb
        } else if native_depth {
            Kind::Depth
        } else if pixels::compressed::unit(state.format).is_some() {
            Kind::Compressed
        } else if format::video(state.format) {
            Kind::Video
        } else if matches!(state.format, 1 | 2) {
            Kind::Color
        } else if pixels::texel_unit(state.format) != 0 {
            Kind::Texel
        } else {
            Kind::Byte
        };
        let layers = if wire_faces == 6 { 1 } else { layout.faces };
        let parsed = (12..=THUFUR_ALPHA_MIP_WORDS as usize)
            .contains(&words.len())
            .then(|| mips::parse(kind, &words, layers).ok())
            .flatten();
        let matches = parsed.is_some_and(|parsed| {
            parsed == *layout
                && (parsed.width[0], parsed.height[0], parsed.depth[0])
                    == (state.width, state.height, state.depth)
        });
        if !matches {
            return false;
        }
        let native = matches!(kind, Kind::Color | Kind::Texel | Kind::Depth)
            || state.format == SVGA3D_NV12 && state.flags & (1 << 23 | 1 << 24) != 0;
        (state.render_mips != 0) == native
    }

    /// Whether a loaded context is one this device could hold.
    fn context_valid(&self, slot: u32, c: &Context) -> Io {
        let dx = c.kind == ContextKind::Dx;
        let level = THUFUR_ALPHA_MIP_LEVELS;
        let non_finite = |bits: u32| bits & 0x7f80_0000 == 0x7f80_0000;
        let invalid = c.guest_id == u32::MAX
            || c.target_face >= 2048
            || c.target_level >= level
            || c.depth_face >= 2048
            || c.depth_level >= level
            || c.last_pixel > 1
            || c.stencil_face >= 2048
            || c.stencil_level >= level
            || c.multisample_antialias > 1
            || c.alpha_to_coverage > if dx { 3 } else { 2 }
            || c.color_mask[..3].iter().any(|&mask| mask > 15)
            || c.clip_mask > 63
            || c.clip_disabled > 1
            || c.transform_set > 63
            || c.vertex_blend > 3
                && c.vertex_blend != THUFUR_VERTEX_BLEND_TWEENING
                && c.vertex_blend != THUFUR_VERTEX_BLEND_ZERO_WEIGHTS
            || non_finite(c.tween_factor)
            || c.indexed_blend > 1
            || c.fill_mode.iter().any(|mode| !(1..=3).contains(mode));
        if invalid {
            return Err(-libc::EINVAL);
        }
        for i in 0..3 {
            if c.color_faces[i] >= 2048 || c.color_levels[i] >= level {
                return Err(-libc::EINVAL);
            }
            if c.color_targets[i] != 0 && self.targets().maximum() < THUFUR_LEGACY_COLOR_TARGETS {
                return Err(-libc::ENOTSUP);
            }
        }
        for (face, material) in [&c.material, &c.back_material].into_iter().enumerate() {
            let mut words = [0; 19];
            (words[0], words[1]) = (c.guest_id, face as u32 + 2);
            words[2..].copy_from_slice(material);
            if thufur_svga::state::raster(SVGA_3D_CMD_SETMATERIAL, &words).is_err() {
                return Err(-libc::EINVAL);
            }
        }
        let valid = !c
            .depth_stencil
            .depth_bias
            .iter()
            .any(|&bias| non_finite(bias))
            && draw::gamma_valid(f32::from_bits(c.output_gamma))
            && c.points.valid()
            && c.lines.valid()
            && c.fog.valid()
            && (0..THUFUR_SAMPLERS as usize).all(|unit| {
                !non_finite(c.sampler_lod_bias[unit])
                    && c.sampler_anisotropy[unit] <= 16
                    && c.sampler_address_w[unit] <= 6
                    && draw::gamma_valid(c.sampler(unit as u32).gamma)
                    && !c.bump[unit].iter().any(|&value| non_finite(value))
            });
        if !valid {
            return Err(-libc::EINVAL);
        }
        let slot_valid = |slot: u16| u32::from(slot) <= VMSVGA3D_SHADER_SLOTS;
        for stage in 0..2 {
            let owned = self.shader.ids[slot as usize][stage]
                .iter()
                .all(|&slot| slot_valid(slot) && (slot == 0 || c.kind == ContextKind::Legacy));
            if !slot_valid(c.bound[stage])
                || !slot_valid(c.positiont_slots[stage])
                || !owned
                || !c.fixed_slots.iter().all(|slots| slot_valid(slots[stage]))
            {
                return Err(-libc::EINVAL);
            }
        }
        Ok(())
    }

    /// Loads a surface's definition, storage and pixels into its slot.
    fn surface_load(&mut self, f: &mut Stream, slot: u32, state: SurfaceState) -> Io {
        let mut next = Surface::zeroed();
        next.defined = true;
        (next.guest_id, next.flags, next.format) = (state.guest_id, state.flags, state.format);
        (next.width, next.height, next.depth) = (state.width, state.height, state.depth);
        (next.render_mips, next.autogen_filter, next.autogen_dirty) = (
            state.render_mips != 0,
            state.autogen_filter,
            state.autogen_dirty,
        );
        (next.samples, next.mip_layout, next.luminance_dirty) = (state.samples, state.layout, true);
        (next.realization_missing, next.initial, next.atomic_views) =
            (state.realization_missing, state.initial, state.atomic_views);
        next.placed = state.placed;
        (next.cache, next.stream_initialized, next.stream_filled) =
            (state.cache, state.stream_initialized, state.stream_filled);
        next.dirty = !state.realization_missing;
        let image_bytes = next.backend_bytes(false);
        let budget = self.graphics_bytes();
        if !thufur_svga::resource_fits(budget, self.resource_bytes, 0, image_bytes) {
            return Err(-libc::EINVAL);
        }
        self.surfaces[slot as usize] = Slot {
            surface: next,
            storage: Storage::default(),
        };
        self.resource_bytes += image_bytes;
        self.surface_name(state.guest_id, slot);
        if state.realization_missing {
            return Ok(());
        }
        self.cache_stream_define = state.native_buffer;
        let prepared = self.cache_prepare(slot, &next);
        self.cache_stream_define = false;
        status(prepared)?;
        let cpu = if state.cache {
            0
        } else {
            u64::from(state.buffer_bytes) + u64::from(state.mip_bytes)
        };
        let held = self.cpu_reserve(0, cpu).ok_or(-libc::ENOMEM)?;
        let stored = self.surface_storage(f, slot, &state);
        if held {
            self.cpu_finish(stored.is_ok());
        }
        stored?;
        if self.backend_surface(slot) {
            self.surface_define_backend(slot, &state)?;
            for (face, level, width, height) in state.images() {
                self.level_pixels(f, slot, face, level, [width, height], true)?;
            }
        }
        Ok(())
    }

    /// Loads a surface's CPU buffer or mips.
    fn surface_storage(&mut self, f: &mut Stream, slot: u32, state: &SurfaceState) -> Io {
        if state.buffer_bytes != 0 {
            let bytes = state.buffer_bytes;
            let buffer = if state.native_buffer {
                let id = cache_id(slot, state.format);
                self.surface_mut(slot).stream_initialized = true;
                self.residency().buffer(id, bytes, None)
            } else {
                zeroed_storage(bytes.into()).map(Buffer::Cpu)
            };
            self.storage_mut(slot).buffer = buffer.ok_or(-libc::ENOMEM)?;
            self.buffer_bytes += u64::from(bytes);
            self.content_generation += 1;
            self.surface_mut(slot).content_generation = self.content_generation;
            f.read(self.buffer_bytes_mut(slot).expect("the buffer just made"));
            f.status().map_err(|_| -libc::EIO)?;
        }
        if state.mip_bytes != 0 {
            let mips = zeroed_storage(state.mip_bytes.into()).ok_or(-libc::ENOMEM)?;
            f.read(self.storage_mut(slot).mips.insert(mips));
            f.status().map_err(|_| -libc::EIO)?;
        }
        Ok(())
    }

    fn surface_define_backend(&mut self, slot: u32, state: &SurfaceState) -> Io {
        let wide_depth = matches!(state.format, SVGA3D_Z_D15S1 | SVGA3D_Z_D32);
        let kind = mips::texture_kind(state.flags, state.depth, state.layout.faces);
        let (width, height) = (state.width, state.height);
        let result = if state.samples > 1 {
            let format = format::depth_alias(state.format);
            self.multisample().define(
                slot,
                width,
                height,
                format,
                state.samples,
                state.layout.faces.max(1),
            )
        } else if state.render_mips != 0 {
            let depth = if kind == mips::TextureKind::Array {
                state.layout.faces
            } else {
                state.depth
            };
            let views = u32::from(state.atomic_views);
            self.mip_storage().define(
                slot,
                width,
                height,
                depth,
                kind as u32,
                state.format,
                state.layout.levels,
                views,
            )
        } else if format::packed_depth(state.format) && !wide_depth {
            self.depth_stencil().define(slot, width, height)
        } else {
            let format = if format::depth16(state.format) {
                SVGA3D_Z_D16
            } else {
                state.format
            };
            self.formats().define(slot, width, height, format)
        };
        status(result)
    }

    /// Loads the graphics state, onto a reset backend.
    pub fn graphics_load(&mut self, f: &mut Stream) -> Io {
        self.surfaces_clear();
        self.gb_clear();
        self.contexts_clear();
        self.gmr_clear_all();
        self.backend().reset();
        self.residency_active = false;
        if !self.residency_scope(true) {
            return Err(-libc::EIO);
        }
        self.cursor_state_load(f)?;
        let count = f.get32();
        if count > VMSVGA3D_CONTEXT_SLOTS {
            return Err(-libc::EINVAL);
        }
        for slot in 0..count {
            context_state(f, self.context_mut(slot))?;
            f.field(&mut self.shader.ids[slot as usize]);
        }
        for slot in 0..VMSVGA3D_CONTEXT_SLOTS {
            let c = *self.context(slot);
            if c.defined {
                self.context_valid(slot, &c)?;
            }
        }
        let capacity = f.get32();
        if capacity > self.buffer_capacity {
            return Err(-libc::EINVAL);
        }
        self.surfaces_allocate(capacity).ok_or(-libc::ENOMEM)?;
        for slot in 0..capacity {
            match f.get(1) {
                0 => continue,
                1 => {}
                _ => return Err(-libc::EINVAL),
            }
            let mut state = SurfaceState::default();
            f.field(&mut state);
            f.status()?;
            if !self.surface_valid(&state, slot) || self.surface_named(state.guest_id) {
                return Err(-libc::EINVAL);
            }
            self.surface_load(f, slot, state)?;
        }
        self.shaders_load(f)?;
        self.gmrs_load(f)?;
        f.status()?;
        self.gb_state(f)
    }

    fn cursor_state_load(&mut self, f: &mut Stream) -> Io {
        let width = f.get32();
        if width == 0 {
            return Ok(());
        }
        let [height, hot_x, hot_y] = [(); 3].map(|_| f.get32());
        let dimension = 1..=SVGA_CURSOR_MAX_DIMENSION;
        if !dimension.contains(&width)
            || !dimension.contains(&height)
            || hot_x >= width
            || hot_y >= height
        {
            return Err(-libc::EINVAL);
        }
        let mut cursor = CursorImage::new(width, height);
        (cursor.hot_x, cursor.hot_y) = (hot_x, hot_y);
        f.read(cursor.bytes_mut());
        f.status().map_err(|_| -libc::EIO)?;
        self.cursor.shape = Some(cursor);
        Ok(())
    }

    /// Loads shader tokens, then lets each context claim the programs it
    /// owns: context-owned programs have one owner, and guest-backed and DX
    /// owners claim theirs later.
    fn shaders_load(&mut self, f: &mut Stream) -> Io {
        for stage in 0..2 {
            let count = f.get32();
            if count > VMSVGA3D_SHADER_SLOTS {
                return Err(-libc::EINVAL);
            }
            for _ in 0..count {
                let (slot, bytes) = (f.get32(), f.get32());
                let taken = slot < VMSVGA3D_SHADER_SLOTS
                    && slots::test(
                        &self.shader.slots[stage as usize],
                        VMSVGA3D_SHADER_SLOTS,
                        slot,
                    );
                if slot >= VMSVGA3D_SHADER_SLOTS || taken || bytes == 0 || bytes % 4 != 0 {
                    return Err(-libc::EINVAL);
                }
                let mut tokens =
                    crate::svga3d::transfers::zeroed_bytes(bytes.into()).ok_or(-libc::ENOMEM)?;
                f.read(&mut tokens);
                f.status().map_err(|_| -libc::EIO)?;
                status(self.shader_define(slot, stage, &tokens).code())?;
                slots::update(
                    &mut self.shader.slots[stage as usize],
                    VMSVGA3D_SHADER_SLOTS,
                    slot,
                    true,
                );
            }
        }
        for id in 0..VMSVGA3D_CONTEXT_SLOTS {
            let c = *self.context(id);
            if !c.defined {
                continue;
            }
            for stage in 0..2 {
                let owned = self.shader.ids[id as usize][stage]
                    .iter()
                    .chain(c.fixed_slots.iter().map(|slots| &slots[stage]))
                    .chain([&c.positiont_slots[stage]]);
                let claimed: Vec<u16> = owned.copied().filter(|&slot| slot != 0).collect();
                for slot in claimed {
                    if !self.shader_claim(stage as u32, u32::from(slot) - 1) {
                        return Err(-libc::EINVAL);
                    }
                }
                if c.bound[stage] != 0
                    && self
                        .shader_tokens(stage as u32, u32::from(c.bound[stage]) - 1)
                        .is_none()
                {
                    return Err(-libc::EINVAL);
                }
            }
        }
        Ok(())
    }

    fn gmrs_load(&mut self, f: &mut Stream) -> Io {
        let (mut total_bytes, mut total_ranges) = (0u64, 0u32);
        let budget = u64::from(SVGA_GMRS_MAX_PAGES) << SVGA_GMR_PAGE_SHIFT;
        for id in 0..SVGA_GMR_MAX_IDS {
            let count = f.get32();
            if count > SVGA_GMRS_MAX_PAGES - total_ranges {
                return Err(-libc::EINVAL);
            }
            total_ranges += count;
            if count == 0 {
                continue;
            }
            let mut ranges = Vec::with_capacity(count as usize);
            let mut length = 0u64;
            for _ in 0..count {
                let range = memory::Range {
                    address: f.get(8),
                    length: f.get(8),
                };
                let unmapped =
                    range.address == u64::MAX && range.length == u64::from(SVGA_GMR_PAGE_SIZE);
                if range.length == 0
                    || !unmapped && range.address > u64::MAX - range.length
                    || length > u64::MAX - range.length
                {
                    return Err(-libc::EINVAL);
                }
                length += range.length;
                ranges.push(range);
            }
            if length > budget - total_bytes {
                return Err(-libc::EINVAL);
            }
            total_bytes += length;
            self.gmrs[id as usize].map(&ranges, length);
        }
        Ok(())
    }
}
