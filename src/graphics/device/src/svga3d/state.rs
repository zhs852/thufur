use crate::base::*;
use thufur_svga::draw;
use thufur_svga::state::{self, Binding, Render, Texture};

const STATE_WORDS: usize = 0x20000 / 4;

impl Context {
    pub fn sampler(&self, unit: u32) -> draw::Sampler {
        let u = unit as usize;
        let first = [
            self.address[0],
            self.address[1],
            self.mip_filter,
            self.filters[1],
            self.filters[0],
        ];
        let state = match unit {
            0 => &first,
            1 => &self.second_sampler,
            _ => &self.extra_sampler[u - 2],
        };
        let dx = self.dx_output;
        draw::Sampler {
            u: state[0],
            v: state[1],
            mip: state[2],
            min: state[4],
            mag: state[3],
            lod_bias: f32::from_bits(self.sampler_lod_bias[u]),
            mip_base: self.sampler_mip_base[u],
            anisotropy: self.sampler_anisotropy[u],
            border: self.sampler_border[u],
            gamma: f32::from_bits(self.sampler_gamma[u]),
            w: self.sampler_address_w[u],
            view: self.sampler_views[u],
            compare: self.sampler_compare[u],
            min_lod: if dx {
                self.sampler_min_lod[u]
            } else {
                -f32::MAX
            },
            max_lod: if dx {
                self.sampler_max_lod[u]
            } else {
                f32::MAX
            },
            buffer_elements: if dx {
                self.sampler_buffer_elements[u]
            } else {
                0
            },
            view_format: if dx { self.sampler_formats[u] } else { 0 },
        }
    }

    pub fn texture_init(&mut self) {
        self.set_texture_state(&state::texture_defaults());
        self.texture_views = [0; THUFUR_SAMPLERS as usize];
    }

    fn texture_state(&self) -> Texture {
        let mut sampler = [[0; 5]; THUFUR_SAMPLERS as usize];
        sampler[0] = [
            self.address[0],
            self.address[1],
            self.mip_filter,
            self.filters[1],
            self.filters[0],
        ];
        sampler[1] = self.second_sampler;
        sampler[2..].copy_from_slice(&self.extra_sampler);
        Texture {
            texture: self.texture,
            mask: self.texture_set,
            fixed_set: self.fixed_stage_set,
            combiner: self.combiner,
            sampler,
            lod_bias: self.sampler_lod_bias,
            mip_base: self.sampler_mip_base,
            anisotropy: self.sampler_anisotropy,
            border: self.sampler_border,
            gamma: self.sampler_gamma,
            address_w: self.sampler_address_w,
            bump: self.bump,
            arg0: self.combiner_arg0,
            constant: self.combiner_constant,
            transform: self.texture_transform,
            coordinate: self.coordinate_index,
            generation: self.coordinate_generation,
            legacy_defaults: self.legacy_defaults.into(),
        }
    }

    fn set_texture_state(&mut self, state: &Texture) {
        self.texture = state.texture;
        self.texture_set = state.mask;
        self.sampler_lod_bias = state.lod_bias;
        self.sampler_mip_base = state.mip_base;
        self.sampler_anisotropy = state.anisotropy;
        self.sampler_border = state.border;
        self.bump = state.bump;
        self.sampler_address_w = state.address_w;
        self.sampler_gamma = state.gamma;
        self.combiner_arg0 = state.arg0;
        self.combiner_constant = state.constant;
        self.coordinate_index = state.coordinate;
        self.coordinate_generation = state.generation;
        self.combiner = state.combiner;
        self.second_sampler = state.sampler[1];
        self.extra_sampler.copy_from_slice(&state.sampler[2..]);
        self.address.copy_from_slice(&state.sampler[0][..2]);
        (self.filters[0], self.filters[1], self.mip_filter) = (
            state.sampler[0][4],
            state.sampler[0][3],
            state.sampler[0][2],
        );
        self.fixed_stage_set = state.fixed_set;
        self.texture_transform = state.transform;
        self.legacy_defaults = state.legacy_defaults != 0;
    }

    fn render_state(&self) -> Render {
        let mut depth = [0; 18];
        // The traditional states end before D3D12's back-face values.
        depth.copy_from_slice(&words_of(&self.depth_stencil)[..18]);
        let mut color_mask = [0; 3];
        color_mask.copy_from_slice(&self.color_mask[..3]);
        Render {
            mask: 0,
            depth,
            points: self.points,
            lines: self.lines,
            fog: self.fog,
            dither: self.dither.into(),
            output_gamma: self.output_gamma,
            specular: self.specular.into(),
            local_viewer: self.local_viewer.into(),
            texture_factor: self.texture_factor,
            cull: self.cull_face,
            winding: self.front_winding,
            shade: self.shade_mode,
            last_pixel: self.last_pixel,
            fill: self.fill_mode,
            scissor: self.scissor_enabled.into(),
            alpha: self.alpha_test,
            alpha_set: self.alpha_test_set,
            blend: self.blend,
            blend_set: self.blend_set,
            wrap: self.coordinate_wrap,
            lighting: self.lighting.enabled.into(),
            normalize: self.lighting.normalize.into(),
            vertex_color: self.lighting.vertex_color.into(),
            ambient: self.lighting.ambient,
            sources: self.lighting.source,
            legacy_defaults: self.legacy_defaults.into(),
            sample_mask: self.sample_mask,
            color_mask,
            clip_mask: self.clip_mask,
            vertex_blend: self.vertex_blend,
            indexed_blend: self.indexed_blend,
            multisample_antialias: self.multisample_antialias,
            clip_disabled: self.clip_disabled,
            alpha_to_coverage: self.alpha_to_coverage,
            tween_factor: self.tween_factor,
        }
    }

    fn set_render_state(&mut self, state: &Render) {
        (self.points, self.lines, self.fog) = (state.points, state.lines, state.fog);
        self.raster_set |= state.mask;
        self.dither = state.dither != 0;
        (self.output_gamma, self.sample_mask) = (state.output_gamma, state.sample_mask);
        (self.multisample_antialias, self.alpha_to_coverage) =
            (state.multisample_antialias, state.alpha_to_coverage);
        (self.clip_mask, self.clip_disabled) = (state.clip_mask, state.clip_disabled);
        self.color_mask[..3].copy_from_slice(&state.color_mask);
        (self.specular, self.local_viewer) = (state.specular != 0, state.local_viewer != 0);
        self.texture_factor = state.texture_factor;
        (self.cull_face, self.front_winding) = (state.cull, state.winding);
        (self.shade_mode, self.last_pixel, self.fill_mode) =
            (state.shade, state.last_pixel, state.fill);
        self.scissor_enabled = state.scissor != 0;
        (self.alpha_test_set, self.blend_set) = (state.alpha_set, state.blend_set);
        self.lighting.enabled = state.lighting != 0;
        self.lighting.normalize = state.normalize != 0;
        self.lighting.vertex_color = state.vertex_color != 0;
        self.lighting.ambient = state.ambient;
        self.legacy_defaults = state.legacy_defaults != 0;
        (self.vertex_blend, self.indexed_blend, self.tween_factor) =
            (state.vertex_blend, state.indexed_blend, state.tween_factor);
        words_of_mut(&mut self.depth_stencil)[..18].copy_from_slice(&state.depth);
        (self.alpha_test, self.blend, self.coordinate_wrap) =
            (state.alpha, state.blend, state.wrap);
        self.lighting.source = state.sources;
    }
}

impl State {
    pub fn render_state(&mut self, c: &mut Context, w: &[u32]) -> R {
        let cid = w[0];
        if w.len() < 3 || !(w.len() - 1).is_multiple_of(2) || w.len() > STATE_WORDS {
            return Err(c"invalid raster command length");
        }
        let pairs = w[1..].as_chunks::<2>().0;
        for &[id, value] in pairs {
            trace_vmware_3d_render_state_request(cid, id, value);
        }
        let mut next = c.render_state();
        if let Err(error) = state::render(&mut next, w) {
            if error.trace != 0 {
                self.stat_errors += 1;
                trace_vmware_3d_render_state_reject(cid, error.id, error.value);
            }
            return Err(error.reason);
        }
        c.set_render_state(&next);
        if next.mask & 1 << 30 != 0 {
            trace_vmware_3d_shade_state(cid, next.shade);
        }
        for &[id, value] in pairs
            .iter()
            .filter(|[id, _]| state::alpha_index(*id).is_some())
        {
            trace_vmware_3d_alpha_test_state(cid, id, value);
        }
        for &[id, value] in pairs
            .iter()
            .filter(|[id, _]| state::blend_index(*id).is_some())
        {
            trace_vmware_3d_blend_state(cid, id, value);
        }
        Ok(())
    }

    pub fn texture_state(&mut self, c: &mut Context, w: &[u32]) -> R {
        let cid = w[0];
        if !(4..=STATE_WORDS).contains(&w.len()) || !(w.len() - 1).is_multiple_of(3) {
            return Err(c"invalid raster command length");
        }
        let mut next = c.texture_state();
        let applied = state::texture(&mut next, w, |id| {
            let slot = self.surface_slot(id);
            let sampleable = slot.is_some_and(|slot| self.sample_surface(slot));
            Binding {
                slot: slot.unwrap_or(u32::MAX),
                sampleable,
            }
        });
        if let Err(error) = applied {
            if error.trace != 0 {
                self.stat_errors += 1;
                let (stage, id, value) = (error.stage, error.id, error.value);
                if error.trace == 2 {
                    trace_vmware_3d_texture_reject(cid, stage, id, value);
                } else {
                    trace_vmware_3d_texture_state_reject(cid, stage, id, value);
                }
            }
            return Err(error.reason);
        }
        for (unit, (&texture, &mask)) in next.texture.iter().zip(&next.mask).enumerate() {
            if texture != c.texture[unit] || mask != c.texture_set[unit] {
                let sid = self
                    .surface_guest(texture.wrapping_sub(1))
                    .unwrap_or(u32::MAX);
                trace_vmware_3d_texture_state(cid, unit as u32, sid, mask);
            }
        }
        let filters = (next.sampler[0][4], next.sampler[0][3]);
        if (c.filters[0], c.filters[1]) != filters {
            trace_vmware_3d_sampler_filters(cid, filters.0, filters.1);
        }
        if c.mip_filter != next.sampler[0][2] {
            trace_vmware_3d_mip_filter(cid, next.sampler[0][2]);
        }
        c.set_texture_state(&next);
        Ok(())
    }
}
