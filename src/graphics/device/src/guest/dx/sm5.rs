//! SM5 work of DX contexts on the native extension: shader stages beyond the
//! traditional three, UAVs, compute dispatch, tessellation, shader interfaces
//! and indirect draws.
use super::{DEPTH_AS_COLOR, DxShader, RESOURCE_BINDINGS, UNNORMALIZED_FORMATS};
use crate::guest::{
    sm5::{self, Sm5},
    wire::*,
};
use crate::{backend::format_support, base::*};
use std::ptr;
use thufur_driver_protocol::{allocation::resource, clear};
use thufur_shader::bindings;
use thufur_svga::{
    draw, format,
    guest::{self, Counter, device_storage_format, view_compatible},
    pixels::{self, compressed},
};

mod dispatch;
mod linkage;
mod stream;
mod tessellation;
mod uav;

const HULL: u32 = 3;
const COMPUTE: u32 = 5;
const UAV_ENTRY: u32 = 64;
const STORAGE_BINDINGS: usize = THUFUR_STORAGE_BINDINGS as usize;
const CONSTANT_BASE: u32 = THUFUR_STORAGE_CONSTANT_BASE;
const SURFACE_BIND_UAV: u64 = THUFUR_SURFACE_BIND_UAV;
const R32_FORMATS: [u32; 3] = [77, 78, 131];
const COUNTER_APPEND: u32 = 2;
const COUNTER_ORDERED: u32 = 4;

fn writable(index: u32) -> bool {
    (THUFUR_DX_RESOURCES..CONSTANT_BASE).contains(&index)
}

struct Images {
    resources: [ThufurDXResourceView; RESOURCE_BINDINGS],
    samplers: [ThufurSM5Sampler; DX_SAMPLERS],
    slots: [u32; RESOURCE_BINDINGS],
}

struct Storage {
    memory: [ThufurSM5Memory; STORAGE_BINDINGS],
    slots: [u32; STORAGE_BINDINGS],
}

impl Storage {
    fn new() -> Box<Self> {
        Box::new(Self {
            memory: [ThufurSM5Memory::zeroed(); STORAGE_BINDINGS],
            slots: [u32::MAX; STORAGE_BINDINGS],
        })
    }
}

/// What a shader binds, from either kind of shader record.
struct ShaderBindings<'a> {
    resources: &'a [bindings::ResourceBinding],
    comparisons: u32,
    indexed_shapes: u32,
}

/// Where a stage's UAV IDs live in a context's state block.
#[derive(Clone, Copy, PartialEq)]
enum UavSet {
    Graphics,
    Compute,
}

impl State {
    pub fn dx_stage_writes(&self, cid: u32, stage: usize) -> bool {
        let id = self.dx(cid).state.stages[stage].shader;
        let Some(shader) = self.shader_of(cid, id) else {
            return false;
        };
        let images = &shader.bindings.resources[..shader.bindings.resource_count as usize];
        images
            .iter()
            .any(|binding| binding.access & THUFUR_DX_RESOURCE_WRITE != 0)
            || self
                .sm5()
                .and_then(|sm5| sm5.graphics_plan(stage as u32, shader.slot))
                .is_some_and(|plan| {
                    plan.bindings[..plan.count as usize]
                        .iter()
                        .any(|binding| writable(binding.index))
                })
    }

    pub fn dx_sm5_device_fences(&self) -> bool {
        self.sm5_api().device_fences()
    }

    /// The SM5 objects, which an earlier `sm5_init` made.
    fn sm5_live(&mut self) -> &mut Sm5 {
        self.sm5_mut().expect("the SM5 objects exist")
    }

    /// One sample distinguishes a host reporting no MSAA from one predating
    /// per-format sample counts.
    pub fn dx_sample_counts(&self, format: u32) -> u32 {
        let offered = resource::sample_counts(format);
        if offered == 0 {
            return 0;
        }
        let available = self.multisample().counts(device_storage_format(format));
        [2, 4, 8]
            .into_iter()
            .filter(|&n| offered & n != 0 && available & (1 << n) != 0)
            .fold(1, |mask, n| mask | n)
    }

    /// Whether the backend can use the required formats in an FL11.1 context.
    pub fn dx_sm5_formats(&self) -> bool {
        if !self.sm5_api().supports_fl11() {
            return false;
        }
        let storage = self.mip_storage();
        if [147, 148, 150].iter().any(|&f| storage.compressed(f) == 0) {
            return false;
        }
        (1..thufur_driver_protocol::D3D12_FORMATS as u32).all(|format| {
            // The runtimes accept a GPU without the eight that D3D11.3 §19.2.5
            // also requires below 128 bits.
            let required = resource::sample_counts(format) & 4;
            required == 0
                || format != device_storage_format(format)
                || self.dx_sample_counts(format) & required == required
        })
    }

    pub fn dx_sm5_shader(&mut self, cid: u32, id: u32, tokens: &[u8]) -> Status {
        if !self.native() {
            return Status::Failed(-libc::EINVAL);
        }
        let wake = self
            .command_active
            .then_some(crate::svga::command_buffers::command_buffer_wake as extern "C" fn(_));
        let data = self.wake_data();
        let Some(sm5) = self.sm5_init() else {
            return Status::Failed(-libc::ENOSYS);
        };
        let result = Status::of(sm5.define(cid, id, tokens, wake, data).err().unwrap_or(0));
        if self.command_active {
            self.command_waiting = result == Status::Pending;
        }
        result
    }

    pub fn dx_sm5_state(&mut self, cid: u32, f: &mut Stream) -> Io {
        if !f.loading() && self.sm5().is_none() {
            (0..9).for_each(|_| f.put(0, 4));
            return f.status();
        }
        let Some(sm5) = self.sm5_init() else {
            if f.loading() && (0..9).map(|_| f.get32()).all(|word| word == 0) {
                return f.status();
            }
            return Err(-libc::EINVAL);
        };
        sm5.state(cid, f)?;
        if !f.loading() {
            return Ok(());
        }
        let bytes = self.uav_table_bytes(cid);
        let mob = self.dx(cid).state.cotables[DxUav::TABLE as usize];
        let backing = self.mob(mob).map(|mob| mob.bytes);
        let backing_valid = backing.is_some_and(|backing| {
            backing % UAV_ENTRY == 0 && backing <= VMSVGA_OTABLE_MAX_BYTES && bytes <= backing
        });
        let shaders = &self.dx(cid).tables[DxShaderEntry::TABLE as usize];
        let shaders_valid = self.sm5().unwrap().shader_table_valid(cid, shaders);
        if (mob == INVALID && bytes != 0)
            || (mob != INVALID && !backing_valid)
            || self.dx_table_bytes() > VMSVGA_DX_TABLE_BUDGET.into()
            || !shaders_valid
        {
            return Err(-libc::EINVAL);
        }
        Ok(())
    }

    /// A constant buffer a stage reads as memory; returns its slot.
    fn constant_memory(
        &mut self,
        stage: &DxStage,
        binding: &ThufurStorageBinding,
        out: &mut ThufurSM5Memory,
    ) -> R<u32> {
        let index = binding.index - CONSTANT_BASE;
        if index >= THUFUR_DX_CONSTANT_BUFFERS || binding.counter != 0 {
            return Err(c"invalid constant buffer declaration");
        }
        let buffer = stage.constant_buffers[index as usize];
        if buffer.buffer == INVALID {
            return Ok(u32::MAX);
        }
        let slot = self.slot_of(buffer.buffer).filter(|&slot| {
            self.surface(slot).format == SVGA3D_BUFFER
                && (buffer.offset | buffer.bytes) & 15 == 0
                && buffer.bytes <= 65536
        });
        let Some(slot) = slot else {
            return Err(c"constant buffer resource or range is unavailable");
        };
        let width = self.surface(slot).width;
        let bytes = if buffer.offset >= width {
            0
        } else {
            buffer.bytes.min((width - buffer.offset) & !15)
        };
        if bytes != 0 {
            self.stream_ready(slot)?;
            *out = ThufurSM5Memory::zeroed();
            out.buffer = self.buffer(slot).native();
            (out.offset, out.bytes, out.elements) = (buffer.offset, bytes, bytes / 16);
        }
        Ok(slot)
    }

    /// A raw, structured or typed buffer view a stage reads or writes;
    /// returns its slot, or `u32::MAX` for a view the declaration skips.
    fn buffer_memory(
        &mut self,
        binding: &ThufurStorageBinding,
        view: &DxUav,
        out: &mut ThufurSM5Memory,
    ) -> R<u32> {
        let write = writable(binding.index);
        let (uav, view) = (view.head(), view.view);
        if binding.indexed != 0 && view.dimension != VIEW_BUFFER {
            return Ok(u32::MAX);
        }
        if write && !self.writable_surface(view.resource) {
            return Err(c"CS UAV resource is not writable");
        }
        let slot = self
            .slot_of(view.resource)
            .filter(|&slot| self.surface(slot).format == SVGA3D_BUFFER);
        let entry = self.entry::<SurfaceEntry>(view.resource);
        let (Some(slot), Some(entry)) = (slot, entry) else {
            return Err(c"CS buffer view does not match the shader declaration");
        };
        if binding.typed_read != 0 && !R32_FORMATS.contains(&view.format) {
            return Err(c"typed buffer UAV loads and atomics require an R32 format");
        }
        let [offset, bytes, elements, stride, kind] = if binding.indexed != 0 {
            guest::indexed_buffer_view(entry.head(), uav)?
        } else {
            let counter =
                Counter::from_abi(binding.counter).ok_or(c"invalid buffer counter kind")?;
            let (stride, typed) = (binding.stride, binding.typed);
            let [offset, bytes, elements] =
                guest::buffer_view(entry.head(), uav, stride, typed, counter, write)?;
            [offset, bytes, elements, 0, 0]
        };
        *out = ThufurSM5Memory::zeroed();
        (out.elements, out.kind) = (elements, kind);
        if kind == 3 {
            return Ok(u32::MAX);
        }
        self.stream_ready(slot)?;
        out.buffer = self.buffer(slot).native();
        (out.offset, out.bytes, out.stride) = (offset, bytes, stride);
        out.format = if binding.typed != 0 { view.format } else { 0 };
        Ok(slot)
    }

    fn declared_view(
        &mut self,
        cid: u32,
        stage: &DxStage,
        index: u32,
        uavs: UavSet,
    ) -> Option<(u32, DxUav)> {
        let state = &self.dx(cid).state;
        let id = if writable(index) {
            let slot = index - THUFUR_DX_RESOURCES;
            match uavs {
                UavSet::Graphics if state.uav_splice <= slot => {
                    state.ps_uavs[(slot - state.uav_splice) as usize]
                }
                UavSet::Compute => state.cs_uavs[slot as usize],
                _ => INVALID,
            }
        } else {
            stage.resources[index as usize]
        };
        if id == INVALID {
            return Some((id, DxUav::empty()));
        }
        let kind = if writable(index) {
            DxUav::TABLE
        } else {
            DxResourceView::TABLE
        };
        let bytes = self.dx_entry_bytes(cid, kind, id)?;
        let mut view = DxUav::empty();
        view.bytes_mut()[..bytes.len()].copy_from_slice(bytes);
        Some((id, view))
    }

    pub fn dx_sm5_raster(&mut self, cid: u32, draw: &mut ThufurRasterState) {
        if self.native() && self.dx_exists(cid) {
            let id = self.dx(cid).state.rasterizer_state;
            draw.forced_samples = self
                .dx_entry::<DxRasterizer>(cid, id)
                .map_or(0, |r| r.forced_samples);
        }
    }

    /// Whether a buffer a pixel stage reads is also an output of its draw.
    fn aliases_outputs(&mut self, cid: u32, sid: u32) -> R {
        let state = &self.dx(cid).state;
        let (targets, streams) = (state.targets, state.stream_targets);
        for id in targets {
            if self
                .dx_entry::<DxTargetView>(cid, id)
                .is_some_and(|view| view.0.resource == sid)
            {
                return Err(c"graphics buffer input aliases a render target");
            }
        }
        if streams.contains(&sid) {
            return Err(c"graphics buffer input aliases stream output");
        }
        Ok(())
    }

    /// The buffers the traditional stages of a draw read and write.
    pub fn dx_sm5_graphics(&mut self, cid: u32, draw: &mut ThufurGeometryDraw) -> R {
        if !self.dx_exists(cid) {
            return Err(c"graphics memory context is unavailable");
        }
        self.dx_tessellation(cid, draw)?;
        for stage in 0..3u32 {
            if self.native() {
                draw.bindings[stage as usize] = self
                    .sm5()
                    .map_or(ptr::null_mut(), |sm5| sm5.image_handle(cid, stage));
            }
            let state = self.dx(cid).state.stages[stage as usize];
            let shader = self
                .shader_of(cid, state.shader)
                .filter(|s| s.bindings.storage_count != 0);
            let Some(shader) = shader else {
                let released = self
                    .sm5_mut()
                    .map(|sm5| sm5.graphics_bindings(cid, stage, u32::MAX, &[]));
                draw.storage[stage as usize] = released
                    .transpose()
                    .map_err(|_| c"graphics buffer binding release failed")?
                    .unwrap_or(ptr::null_mut());
                continue;
            };
            let plan = self
                .sm5_init()
                .and_then(|sm5| sm5.graphics_plan(stage, shader.slot));
            let Some(plan) = plan.filter(|plan| plan.count == shader.bindings.storage_count) else {
                return Err(c"graphics memory shader is unavailable");
            };
            if plan.count as usize > STORAGE_BINDINGS {
                return Err(c"graphics memory declaration budget exceeded");
            }
            let mut storage = Storage::new();
            for (i, binding) in plan.bindings[..plan.count as usize].iter().enumerate() {
                let write = writable(binding.index);
                let slot = if binding.index >= CONSTANT_BASE {
                    self.constant_memory(&state, binding, &mut storage.memory[i])?
                } else {
                    if !self.native() {
                        return Err(
                            c"raw and structured graphics views require the native extension",
                        );
                    }
                    let Some((id, view)) =
                        self.declared_view(cid, &state, binding.index, UavSet::Graphics)
                    else {
                        return Err(c"graphics buffer view is not defined");
                    };
                    if id == INVALID {
                        continue;
                    }
                    let slot = self.buffer_memory(binding, &view, &mut storage.memory[i])?;
                    if binding.counter != 0 {
                        storage.memory[i].counter = self
                            .sm5_live()
                            .bound_counter(cid, id)
                            .map_err(|_| c"PS buffer counter is unavailable")?;
                    }
                    slot
                };
                if slot == u32::MAX {
                    continue;
                }
                self.aliases_outputs(cid, self.surface(slot).guest_id)?;
                self.command_surface_use(slot);
                let generation = self.stream_generation + 1;
                self.surface_mut(slot).stream_user = generation;
                self.stream_pending = true;
                if write && self.pipeline_preparing.is_null() {
                    self.stream_written = true;
                    self.surface_changed(slot);
                    self.command_surface_write(slot);
                }
            }
            let memory = &storage.memory[..plan.count as usize];
            draw.storage[stage as usize] = self
                .sm5_live()
                .graphics_bindings(cid, stage, shader.slot, memory)
                .map_err(|_| c"graphics buffer binding failed")?;
        }
        Ok(())
    }

    /// Resolves one image view a SM5 stage binds; returns its slot.
    fn sm5_image(
        &mut self,
        cid: u32,
        id: u32,
        view: &DxView,
        binding: &bindings::ResourceBinding,
        indexed: bool,
        output: &mut ThufurDXResourceView,
    ) -> R<Option<u32>> {
        let write = binding.access & THUFUR_DX_RESOURCE_WRITE != 0;
        let sampled = binding.samplers != 0;
        let dimension = view.dimension;
        output.dimension = dimension;
        let mut resource_format = 0;
        if write {
            let entry = self.entry::<SurfaceEntry>(view.resource);
            let readable =
                binding.access & THUFUR_DX_RESOURCE_READ == 0 || R32_FORMATS.contains(&view.format);
            let valid = entry
                .is_some_and(|e| u64::from(e.flags_high) << 32 & SURFACE_BIND_UAV != 0)
                && self.writable_surface(view.resource)
                && resource::typed_uav_format(view.format).is_some()
                && readable
                && (VIEW_1D..=VIEW_3D).contains(&dimension);
            if !valid {
                return Err(c"DX typed image UAV resource or format is unavailable");
            }
            resource_format = entry.unwrap().format;
        }
        if dimension == VIEW_BUFFER {
            if indexed && (view.format == 0 || view.range[2] != 0) {
                // Raw and structured views are not texture objects.
                return Ok(None);
            }
            if sampled && !indexed {
                return Err(c"DX typed buffers support integer loads only");
            }
            let (slot, texture) = self.dx_buffer_view(cid, id, view)?;
            output.texture = texture;
            output.range = draw::TextureView {
                first_level: 0,
                levels: 1,
                first_layer: 0,
                layers: 1,
            };
            output.elements = view.elements();
            return Ok(Some(slot));
        }
        let format = view.format;
        let slot = self.surface_slot(view.resource).unwrap_or(u32::MAX);
        if !(VIEW_1D..=VIEW_3D).contains(&dimension)
            || self.dx_format_capability(format) & format_support::SAMPLED == 0
            || slot == u32::MAX
        {
            return Err(c"DX image view dimension, format or resource is unavailable");
        }
        let surface = *self.surface(slot);
        let readable = self.sample_surface(slot)
            || (surface.samples > 1
                && (!sampled || indexed)
                && (pixels::render_unit(surface.format) != 0
                    || pixels::depth::planes::unit(surface.format) != 0))
            || surface.format == SVGA3D_YUY2
            || (surface.format == SVGA3D_NV12 && surface.render_mips);
        let compatible = view_compatible(surface.format, device_storage_format(format))
            || (write && resource::uav_cast(resource_format, format))
            || DEPTH_AS_COLOR.contains(&(format, surface.format));
        let volume =
            thufur_svga::mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces)
                == thufur_svga::mips::TextureKind::Volume;
        if !readable || !compatible || (dimension == VIEW_3D) != volume {
            return Err(c"DX image view storage is unavailable");
        }
        let levels = surface.mip_layout.levels.max(1);
        let mut layers = surface.mip_layout.faces.max(1);
        if write && dimension == VIEW_3D {
            layers = (surface.depth >> view.range[0].min(31)).max(1);
        }
        let [first_level, first_layer, a, b, _] = view.range;
        let range = if write {
            draw::TextureView {
                first_level,
                levels: 1,
                first_layer,
                layers: a,
            }
        } else {
            draw::TextureView {
                first_level,
                levels: a,
                first_layer,
                layers: b,
            }
        };
        output.range = range;
        if range.levels == 0
            || range.layers == 0
            || range.first_level >= levels
            || range.levels > levels - range.first_level
            || range.first_layer >= layers
            || range.layers > layers - range.first_layer
        {
            return Err(c"DX image view exceeds its subresources");
        }
        let interpreted = device_storage_format(format);
        if surface.format == SVGA3D_YUY2 {
            output.texture = self.dx_yuy2_view(cid, id, slot, interpreted, &range)?;
            output.range.first_layer = 0;
        } else if surface.format == SVGA3D_NV12 {
            output.format = interpreted;
        } else if format::stencil_view(format) {
            if sampled && !indexed {
                return Err(c"DX stencil views support integer loads only");
            }
            output.format = format;
        } else if interpreted != surface.format && compressed::unit(surface.format).is_some() {
            output.texture = self.dx_compressed_view(cid, id, slot, interpreted)?;
        } else if interpreted != surface.format
            && (pixels::texel_unit(surface.format) != 0
                || (write && resource::uav_cast(resource_format, format)))
        {
            output.format = interpreted;
        }
        let gamma = format::srgb(format);
        let normalized = !UNNORMALIZED_FORMATS.contains(&format);
        output.flags = u32::from(gamma) | if normalized { 2 } else { 0 };
        if surface.samples > 1 {
            let entry = self.resident::<SurfaceEntry>(surface.guest_id);
            if entry.is_some_and(|entry| entry.sample_pattern == 2) {
                output.flags |= 4;
            }
        }
        Ok(Some(slot))
    }

    fn image_views(&mut self, cid: u32, stage: u32, shader: &ShaderBindings) -> R<Box<Images>> {
        let stage_state = self.dx(cid).state.stages[stage as usize];
        let mut images = Box::new(Images {
            resources: [ThufurDXResourceView::zeroed(); RESOURCE_BINDINGS],
            samplers: [ThufurSM5Sampler::zeroed(); DX_SAMPLERS],
            slots: [u32::MAX; RESOURCE_BINDINGS],
        });
        let (mut sampler_mask, mut indexed_samplers) = (0, false);
        let uavs = match stage {
            COMPUTE => UavSet::Compute,
            // A draw's UAVs are bound once, for every stage it runs.
            _ => UavSet::Graphics,
        };
        for (i, binding) in shader.resources.iter().enumerate() {
            images.resources[i].texture = u32::MAX;
            let write = binding.access & THUFUR_DX_RESOURCE_WRITE != 0;
            let indexed = shader.indexed_shapes != 0 && binding.index < THUFUR_DX_RESOURCES;
            if binding.index >= THUFUR_DX_RESOURCES + 64
                || write != (binding.index >= THUFUR_DX_RESOURCES)
                || (write && binding.samplers != 0)
            {
                return Err(c"DX image resource index is invalid");
            }
            sampler_mask |= binding.samplers;
            indexed_samplers |= binding.access & THUFUR_SM5_RESOURCE_INDEXED_SAMPLER != 0;
            let Some((id, view)) = self.declared_view(cid, &stage_state, binding.index, uavs)
            else {
                return Err(c"DX image view is undefined");
            };
            if id == INVALID {
                continue;
            }
            let mut output = images.resources[i];
            let Some(slot) = self.sm5_image(cid, id, &view.view, binding, indexed, &mut output)?
            else {
                continue;
            };
            if output.texture == u32::MAX {
                output.texture = slot;
            }
            images.resources[i] = output;
            let stencil = format::stencil_view(output.format);
            if !(stencil && self.surface(slot).samples > 1) && !self.byte_texture_sync(slot, true) {
                return Err(c"DX image synchronization failed");
            }
            images.slots[i] = slot;
            let volume = {
                let surface = self.surface(slot);
                thufur_svga::mips::texture_kind(
                    surface.flags,
                    surface.depth,
                    surface.mip_layout.faces,
                ) == thufur_svga::mips::TextureKind::Volume
            };
            for j in 0..i {
                let either_writes =
                    (shader.resources[j].access | binding.access) & THUFUR_DX_RESOURCE_WRITE != 0;
                if images.slots[j] != slot || !either_writes {
                    continue;
                }
                let (a, b) = (images.resources[j].range, output.range);
                let levels = a.first_level < b.first_level + b.levels
                    && b.first_level < a.first_level + a.levels;
                let layers = a.first_layer < b.first_layer + b.layers
                    && b.first_layer < a.first_layer + a.layers;
                if levels && (volume || layers) {
                    return Err(c"DX image UAV overlaps another bound image view");
                }
            }
        }
        for (i, sampler) in images
            .samplers
            .iter_mut()
            .enumerate()
            .filter(|(i, _)| sampler_mask & 1 << i != 0)
        {
            let id = stage_state.samplers[i];
            let descriptor = self.dx_entry::<DxSampler>(cid, id);
            if id != INVALID && descriptor.is_none() {
                return Err(c"DX sampler descriptor is unavailable");
            }
            let comparison = shader.comparisons & 1 << i != 0;
            *sampler = sm5::sampler(descriptor.as_ref(), comparison, indexed_samplers)?;
        }
        Ok(images)
    }

    /// Records a stage's images as used, and written ones as changed.
    fn images_used(
        &mut self,
        images: &Images,
        bindings: &[bindings::ResourceBinding],
        published: bool,
    ) {
        for (i, binding) in bindings.iter().enumerate() {
            let slot = images.slots[i];
            if slot == u32::MAX {
                continue;
            }
            self.command_surface_use(slot);
            if published && binding.access & THUFUR_DX_RESOURCE_WRITE != 0 {
                self.command_surface_write(slot);
                self.surface_changed(slot);
                self.autogen_stale(slot, images.resources[i].range.first_level);
            }
        }
    }

    pub fn dx_sm5_sampling(&mut self, cid: u32, context: u32, stage: u32, shader: &DxShader) -> R {
        let count = shader.bindings.resource_count as usize;
        let at = stage as usize;
        if count == 0 {
            self.dx_mut(cid).sampling[at].bound = false;
            let released = self.sm5_mut().is_none_or(|sm5| {
                sm5.image_bindings(context, stage, u32::MAX, &[], &[])
                    .is_ok()
            });
            return if released {
                Ok(())
            } else {
                Err(c"DX image binding release failed")
            };
        }
        let bindings = &shader.bindings.resources[..count];
        // A stage that only reads keeps its images until a binding, a view
        // or a sampled surface changes. Written images change at every draw.
        let published = self.pipeline_preparing.is_null();
        let kept = published
            && bindings
                .iter()
                .all(|binding| binding.access & THUFUR_DX_RESOURCE_WRITE == 0);
        let process = self.command_process().unwrap_or(u32::MAX);
        let held = self
            .sm5()
            .is_some_and(|sm5| !sm5.image_handle(context, stage).is_null());
        if kept && held && self.sampling_current(cid, at, shader, process)? {
            return Ok(());
        }
        self.dx_mut(cid).sampling[at].bound = false;
        let declared = ShaderBindings {
            resources: bindings,
            comparisons: shader.bindings.comparisons,
            indexed_shapes: shader.bindings.indexed_shapes,
        };
        let images = self.image_views(cid, stage, &declared)?;
        let resources = &images.resources[..count];
        let bound = self.sm5_init().is_some_and(|sm5| {
            sm5.image_bindings(context, stage, shader.slot, resources, &images.samplers)
                .is_ok()
        });
        if !bound {
            return Err(c"DX image binding allocation failed");
        }
        self.images_used(&images, bindings, published);
        if kept {
            self.sampling_record(cid, at, shader, process, resources, &images.slots[..count]);
        }
        Ok(())
    }

    /// The memory a SM5 stage reads and writes; compute stages also bind UAVs
    /// and counters.
    fn stage_storage(
        &mut self,
        cid: u32,
        stage: u32,
        plan: &sm5::ShaderPlan,
        images: &Images,
    ) -> R<Box<Storage>> {
        let state = self.dx(cid).state.stages[stage as usize];
        let mut storage = Storage::new();
        for (i, binding) in plan.storage[..plan.storage_count as usize]
            .iter()
            .enumerate()
        {
            let write = writable(binding.index);
            let slot = if binding.index >= CONSTANT_BASE {
                self.constant_memory(&state, binding, &mut storage.memory[i])?
            } else {
                let uavs = if stage == COMPUTE {
                    UavSet::Compute
                } else {
                    UavSet::Graphics
                };
                let Some((id, view)) = self.declared_view(cid, &state, binding.index, uavs) else {
                    return Err(if stage == COMPUTE {
                        c"CS memory view is not defined"
                    } else {
                        c"DX tessellation memory view is undefined"
                    });
                };
                if id == INVALID {
                    continue;
                }
                let slot = self.buffer_memory(binding, &view, &mut storage.memory[i])?;
                if binding.counter != 0 {
                    let counter = self.sm5_mut().map(|sm5| sm5.bound_counter(cid, id));
                    storage.memory[i].counter = counter
                        .and_then(Result::ok)
                        .ok_or(c"CS buffer counter is unavailable")?;
                }
                slot
            };
            storage.slots[i] = slot;
            if slot == u32::MAX {
                continue;
            }
            let images = &images.slots[..plan.resource_count as usize];
            if write && images.contains(&slot) {
                return Err(c"CS sampled buffer and UAV overlap");
            }
            for j in 0..i {
                let (a, b) = (&storage.memory[j], &storage.memory[i]);
                let overlap = u64::from(a.offset) < u64::from(b.offset) + u64::from(b.bytes)
                    && u64::from(b.offset) < u64::from(a.offset) + u64::from(a.bytes);
                if storage.slots[j] == slot && writable(plan.storage[j].index) != write && overlap {
                    return Err(c"CS SRV and UAV views overlap");
                }
            }
        }
        Ok(storage)
    }

    fn shader_plan(&self, cid: u32, id: u32, stage: u32) -> Option<Box<sm5::ShaderPlan>> {
        let plan = self.sm5()?.shader_plan(cid, id)?;
        (plan.stage == stage).then_some(plan)
    }

    fn plan_bindings(plan: &sm5::ShaderPlan) -> ShaderBindings<'_> {
        ShaderBindings {
            resources: &plan.resources[..plan.resource_count as usize],
            comparisons: plan.comparisons,
            indexed_shapes: plan.indexed_shapes,
        }
    }

    /// Reads a stage's constants into floats for a SM5 binding.
    fn stage_constants(
        &mut self,
        cid: u32,
        stage: u32,
        plan: &sm5::ShaderPlan,
    ) -> R<Box<[[u32; 4]; 256]>> {
        let state = self.dx(cid).state.stages[stage as usize];
        let mut constants = Box::new([[0; 4]; 256]);
        let reads = &plan.constants[..plan.constant_count as usize];
        self.dx_constants(&state.constant_buffers, reads, &mut constants)?;
        Ok(constants)
    }
}
