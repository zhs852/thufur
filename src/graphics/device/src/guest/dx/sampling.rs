use super::{DEPTH_AS_COLOR, DxShader, RESOURCE_BINDINGS, UNNORMALIZED_FORMATS};
use crate::guest::wire::*;
use crate::{backend::format_support, base::*};
use thufur_shader::bindings;
use thufur_svga::{
    draw, format,
    guest::{device_storage_format, view_compatible},
    pixels::{self, compressed},
};

const CONSTANT_VIEW: u32 = 0x8000_0000;
/// R32G32B32A32_UINT: how dynamically indexed constant buffers read.
const CONSTANT_FORMAT: u32 = 47;
const FILTER_BITS: u32 = 0xd5;
const COMPARISON: u32 = 0x80;
const ANISOTROPIC: u32 = 64;
/// The filter of a missing sampler: linear, as D3D's default.
const DEFAULT_FILTER: u32 = 0x15;

fn packed_border(border: [u32; 4]) -> Option<u32> {
    border.iter().enumerate().try_fold(0, |argb, (i, &bits)| {
        let value = f32::from_bits(bits);
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return None;
        }
        let byte = (value * 255.0).round() as u32;
        (byte as f32 / 255.0 == value).then(|| argb | byte << if i == 3 { 24 } else { 16 - i * 8 })
    })
}

fn sampler_state(sampler: Option<&DxSampler>, comparison: bool) -> R<draw::Sampler> {
    let filter = sampler.map_or(DEFAULT_FILTER, |sampler| sampler.filter);
    if sampler.is_some_and(|_| (filter & COMPARISON != 0) != comparison) {
        return Err(c"DX sampler comparison does not match the shader");
    }
    let mut border = 0;
    if let Some(sampler) = sampler {
        let address_valid = sampler.address.iter().all(|&mode| (1..=5).contains(&mode));
        let finite = [sampler.lod_bias, sampler.min_lod, sampler.max_lod]
            .iter()
            .all(|&bits| f32::from_bits(bits).is_finite());
        let anisotropy = filter & ANISOTROPIC == 0 || (1..=16).contains(&sampler.anisotropy);
        let packed = packed_border(sampler.border);
        if filter & !FILTER_BITS != 0 || !address_valid || !anisotropy || !finite {
            return Err(c"DX sampler state or border precision is unsupported");
        }
        let Some(packed) = packed else {
            return Err(c"DX sampler state or border precision is unsupported");
        };
        border = packed;
    }
    let mut state = draw::Sampler::zeroed();
    let [u, v, w] = sampler.map_or([3; 3], |sampler| sampler.address.map(u32::from));
    (state.u, state.v, state.w) = (u, v, w);
    state.mip = if filter & 1 != 0 { 2 } else { 1 };
    state.mag = if filter & 4 != 0 { 2 } else { 1 };
    state.min = if filter & 64 != 0 {
        3
    } else if filter & 16 != 0 {
        2
    } else {
        1
    };
    state.lod_bias = sampler.map_or(0.0, |sampler| f32::from_bits(sampler.lod_bias));
    state.anisotropy = match sampler {
        Some(sampler) if filter & ANISOTROPIC != 0 => sampler.anisotropy.into(),
        _ => 1,
    };
    state.border = border;
    state.gamma = 1.0;
    state.compare = match (comparison, sampler) {
        (false, _) => 0,
        (true, Some(sampler)) => sampler.comparison.into(),
        (true, None) => 1,
    };
    state.min_lod = sampler.map_or(f32::MIN, |sampler| f32::from_bits(sampler.min_lod));
    state.max_lod = sampler.map_or(f32::MAX, |sampler| f32::from_bits(sampler.max_lod));
    Ok(state)
}

impl State {
    pub fn dx_sampling_invalidate(&mut self, slot: u32) {
        for cid in self.dx_ids() {
            let c = self.dx_mut(cid);
            let mask = if slot == u32::MAX {
                7
            } else {
                c.sampling_sources.get(&slot).copied().unwrap_or(0)
            };
            for (stage, sampling) in c.sampling.iter_mut().enumerate() {
                sampling.dirty |= mask & 1 << stage != 0;
            }
        }
    }

    pub(super) fn sampling_current(
        &mut self,
        cid: u32,
        stage: usize,
        shader: &DxShader,
        process: u32,
    ) -> R<bool> {
        let sampling = &self.dx(cid).sampling[stage];
        if !sampling.bound
            || sampling.dirty
            || sampling.shader != shader.slot
            || sampling.process != process
        {
            return Ok(false);
        }
        let count = shader.bindings.resource_count as usize;
        let (slots, textures) = (sampling.slots, sampling.textures);
        for (&slot, &texture) in slots.iter().zip(&textures).take(count) {
            if slot != u32::MAX && !self.surface_resident(slot) {
                return Err(c"DX sampled resource is no longer resident or accessible");
            }
            if texture != u32::MAX && texture != slot {
                self.residency().touch(texture);
            }
        }
        Ok(!self.dx(cid).sampling[stage].dirty)
    }

    fn constant_view(&mut self, binding: ConstantBuffer) -> R<Option<DxView>> {
        if binding.buffer == INVALID {
            return Ok(None);
        }
        let slot = self.slot_of(binding.buffer).filter(|&slot| {
            self.buffer(slot).is_some()
                && (binding.offset | binding.bytes) & 15 == 0
                && binding.bytes <= 65536
        });
        let Some(slot) = slot else {
            return Err(c"DX constant buffer resource or bound range is unavailable");
        };
        let width = self.surface(slot).width;
        let bytes = if binding.offset >= width {
            0
        } else {
            binding.bytes.min((width - binding.offset) & !15)
        };
        Ok((bytes != 0).then_some(DxView {
            resource: binding.buffer,
            format: CONSTANT_FORMAT,
            dimension: VIEW_BUFFER,
            range: [binding.offset / 16, bytes / 16, 0, 0, 0],
        }))
    }

    fn image_view(
        &mut self,
        cid: u32,
        id: u32,
        view: &DxView,
        binding: &bindings::ResourceBinding,
        output: &mut ThufurDXResourceView,
    ) -> R<u32> {
        let sampled = binding.samplers != 0;
        let [first_level, first_layer, levels, layers, _] = view.range;
        if view.format == 0
            || !(VIEW_1D..=VIEW_3D).contains(&view.dimension)
            || levels == 0
            || layers == 0
        {
            crate::report::error(
                "DX resource view rejected: sampling requires a nonempty 1D, 2D or 3D image view",
                Some(format!(
                    "cid {cid}, resource {id}, format {}, dimension {}, levels {levels}, layers {layers}",
                    view.format, view.dimension,
                )),
            );
            return Err(c"DX sampling requires a nonempty 1D, 2D or 3D image view");
        }
        if (view.dimension == VIEW_1D) != (binding.one_dimensional != 0) {
            return Err(c"DX resource view dimension does not match the shader");
        }
        let slot = self.surface_slot(view.resource).unwrap_or(u32::MAX);
        let format = view.format;
        if self.dx_format_capability(format) & format_support::SAMPLED == 0 {
            return Err(c"DX resource view format has no shader read support");
        }
        if slot == u32::MAX || !self.view_storage(slot, format, view.dimension, sampled) {
            return Err(c"DX shader resource format or storage is unavailable");
        }
        let surface = *self.surface(slot);
        let (total_levels, total_layers) = (
            surface.mip_layout.levels.max(1),
            surface.mip_layout.faces.max(1),
        );
        if first_level >= total_levels
            || levels > total_levels - first_level
            || first_layer >= total_layers
            || layers > total_layers - first_layer
        {
            return Err(c"DX shader resource view exceeds its subresources");
        }
        let range = draw::TextureView {
            first_level,
            levels,
            first_layer,
            layers,
        };
        output.range = range;
        let interpreted = device_storage_format(format);
        if surface.format == SVGA3D_YUY2 {
            output.texture = self.dx_yuy2_view(cid, id, slot, interpreted, &range)?;
            output.range.first_layer = 0;
        } else if surface.format == SVGA3D_NV12 {
            output.format = interpreted;
        } else if format::stencil_view(format) {
            if sampled {
                return Err(c"DX stencil views support integer loads only");
            }
            output.format = format;
        } else if interpreted != surface.format && compressed::unit(surface.format).is_some() {
            output.texture = self.dx_compressed_view(cid, id, slot, interpreted)?;
        } else if interpreted != surface.format && pixels::texel_unit(surface.format) != 0 {
            output.format = interpreted;
        }
        let gamma = format::srgb(format);
        let normalized = !UNNORMALIZED_FORMATS.contains(&format);
        output.flags = u32::from(gamma) | if normalized { 2 } else { 0 };
        Ok(slot)
    }

    fn view_storage(&mut self, slot: u32, format: u32, dimension: u32, sampled: bool) -> bool {
        let surface = *self.surface(slot);
        let readable = self.sample_surface(slot)
            || (surface.samples > 1
                && !sampled
                && (pixels::render_unit(surface.format) != 0
                    || pixels::depth::planes::unit(surface.format) != 0))
            || surface.format == SVGA3D_YUY2
            || (surface.format == SVGA3D_NV12 && surface.render_mips);
        let compatible = view_compatible(surface.format, device_storage_format(format))
            || DEPTH_AS_COLOR.contains(&(format, surface.format));
        let kind =
            thufur_svga::mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces);
        readable
            && compatible
            && (dimension == VIEW_3D) == (kind == thufur_svga::mips::TextureKind::Volume)
    }

    pub fn dx_sampling(&mut self, cid: u32, context: u32, stage: u32, shader: &DxShader) -> R {
        if self.native() {
            return self.dx_sm5_sampling(cid, context, stage, shader);
        }
        let process = self.command_process().unwrap_or(u32::MAX);
        if self.sampling_current(cid, stage as usize, shader, process)? {
            return Ok(());
        }
        let stage_state = self.dx(cid).state.stages[stage as usize];
        let count = shader.bindings.resource_count as usize;
        let mut resources = [ThufurDXResourceView::zeroed(); RESOURCE_BINDINGS];
        let mut slots = [u32::MAX; RESOURCE_BINDINGS];
        let mut sampler_mask = 0;
        for (i, binding) in shader.bindings.resources[..count].iter().enumerate() {
            let output = &mut resources[i];
            output.texture = u32::MAX;
            sampler_mask |= binding.samplers;
            let index = binding.index as usize;
            let (id, view) = if index >= DX_RESOURCES {
                // Large dynamically indexed constant buffers read their bound
                // range as R32G32B32A32_UINT elements through a buffer view.
                let buffer = index - DX_RESOURCES;
                match self.constant_view(stage_state.constant_buffers[buffer])? {
                    Some(view) => (CONSTANT_VIEW | stage << 8 | buffer as u32, Some(view)),
                    None => (INVALID, None),
                }
            } else {
                let id = stage_state.resources[index];
                (
                    id,
                    self.dx_entry::<DxResourceView>(cid, id).map(|view| view.0),
                )
            };
            let mut slot = u32::MAX;
            match view {
                _ if id == INVALID => {}
                Some(view) if view.is_buffer() => {
                    if binding.samplers != 0 {
                        return Err(c"DX buffer resources support integer loads only");
                    }
                    let (buffer, texture) = self.dx_buffer_view(cid, id, &view)?;
                    slot = buffer;
                    output.range = draw::TextureView {
                        first_level: 0,
                        levels: 1,
                        first_layer: 0,
                        layers: 1,
                    };
                    output.elements = view.elements();
                    output.texture = texture;
                }
                Some(view) => slot = self.image_view(cid, id, &view, binding, output)?,
                None => return Err(c"DX sampling requires a nonempty 1D, 2D or 3D image view"),
            }
            if output.texture == u32::MAX {
                output.texture = slot;
            }
            if slot != u32::MAX && self.surface(slot).samples > 1 {
                let entry = self.resident::<SurfaceEntry>(self.surface(slot).guest_id);
                if entry.is_some_and(|entry| entry.sample_pattern == 2) {
                    output.flags |= 4;
                }
            }
            slots[i] = slot;
            let stencil = format::stencil_view(output.format);
            if slot != u32::MAX
                && !(stencil && self.surface(slot).samples > 1)
                && !self.byte_texture_sync(slot, true)
            {
                return Err(c"DX shader texture synchronization failed");
            }
        }
        let mut samplers = [draw::Sampler::zeroed(); DX_SAMPLERS];
        for (i, sampler) in samplers
            .iter_mut()
            .enumerate()
            .filter(|(i, _)| sampler_mask & 1 << i != 0)
        {
            let id = stage_state.samplers[i];
            let descriptor = self.dx_entry::<DxSampler>(cid, id);
            if descriptor.is_none() && id != INVALID {
                return Err(c"DX sampled shader requires a defined sampler");
            }
            *sampler = sampler_state(
                descriptor.as_ref(),
                shader.bindings.comparisons & 1 << i != 0,
            )?;
        }
        let bindings = self
            .geometry()
            .bindings(stage, shader.slot, &resources[..count], &samplers);
        let Some(bindings) = bindings else {
            return Err(c"DX stage binding allocation failed");
        };
        let stage = stage as usize;
        let previous = self.dx(cid).sampling[stage].bindings;
        if !previous.is_null() {
            self.geometry().release_bindings(previous);
        }
        self.dx_mut(cid).sampling[stage].bindings = bindings;
        self.sampling_record(cid, stage, shader, process, &resources[..count], &slots);
        Ok(())
    }

    pub(super) fn sampling_record(
        &mut self,
        cid: u32,
        stage: usize,
        shader: &DxShader,
        process: u32,
        resources: &[ThufurDXResourceView],
        slots: &[u32],
    ) {
        let c = self.dx_mut(cid);
        let sampling = &mut c.sampling[stage];
        sampling.bound = true;
        sampling.shader = shader.slot;
        sampling.process = process;
        sampling.dirty = false;
        sampling.constants = 0;
        c.sampling_sources.retain(|_, mask| {
            *mask &= !(1 << stage);
            *mask != 0
        });
        for (i, (resource, &slot)) in resources.iter().zip(slots).enumerate() {
            c.sampling[stage].textures[i] = resource.texture;
            let index = shader.bindings.resources[i].index;
            if index >= THUFUR_DX_RESOURCES {
                c.sampling[stage].constants |= 1 << (index - THUFUR_DX_RESOURCES);
            }
            for source in [slot, resource.texture]
                .into_iter()
                .filter(|&source| source != u32::MAX)
            {
                *c.sampling_sources.entry(source).or_default() |= 1 << stage;
            }
        }
        c.sampling[stage].slots[..slots.len()].copy_from_slice(slots);
    }
}
