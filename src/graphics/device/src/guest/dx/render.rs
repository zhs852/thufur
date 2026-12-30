use crate::base::*;
use crate::guest::wire::*;
use thufur_svga::{
    format,
    guest::{DXBlendInput, device_storage_format, dx_blend, view_compatible},
    pixels,
};

const TARGETS: usize = THUFUR_COLOR_TARGETS as usize;
const MAX_DIMENSION: f64 = VMSVGA3D_SURFACE_MAX_DIMENSION as f64;
const RENDER_TARGET: u32 = 1 << 2;
const DEPTH_TARGET: u32 = 1 << 3;
const BUFFER_TARGET: u32 = 1 << 24;
const SRGB_FORMATS: [u32; 3] = [69, 115, 117];
const CONSTANT_BYTES: u32 = 65536;

#[derive(Clone, Copy, PartialEq)]
pub struct TargetView {
    pub slot: u32,
    pub first: u32,
    pub count: u32,
    pub level: u32,
    pub format: u32,
    pub sample_pattern: u32,
    pub volume: bool,
    pub srgb: bool,
    pub buffer: bool,
}

impl TargetView {
    const NONE: Self = Self {
        slot: u32::MAX,
        first: 0,
        count: 0,
        level: 0,
        format: 0,
        sample_pattern: u32::MAX,
        volume: false,
        srgb: false,
        buffer: false,
    };
}

type Targets = [TargetView; TARGETS + 1];

/// Resolved afresh on every draw so targets stay validated and resident even
/// when the cached draw context is reused.
#[derive(Clone, Copy, PartialEq)]
pub struct RenderKey {
    slot: u32,
    native: bool,
    bound: [u16; 2],
    viewport_count: u8,
    scissor_count: u8,
    viewports: [[u32; 6]; 16],
    scissors: [[u32; 4]; 16],
    blend_factor: [u32; 4],
    sample_mask: u32,
    stencil_reference: u32,
    d12_dynamic: [u32; 6],
    /// Blend, depth/stencil, rasterizer and depth view IDs.
    ids: [u32; 4],
    blend: Option<[u8; size_of::<DxBlend>()]>,
    depth_stencil: Option<[u8; size_of::<DxDepthStencil>()]>,
    rasterizer: Option<[u8; size_of::<DxRasterizer>()]>,
    depth_view: Option<[u8; size_of::<DxDepthView>()]>,
    targets: Targets,
}

/// A viewport's extent as the device's clip rectangle covers it: pixel
/// centers inside the float viewport.
fn covered(origin: f32, extent: f32) -> (u32, u32) {
    let first = (f64::from(origin) - 0.5).ceil().clamp(0.0, MAX_DIMENSION);
    let end = if extent == 0.0 {
        first
    } else {
        (f64::from(origin + extent) - 0.5)
            .ceil()
            .max(first)
            .min(MAX_DIMENSION)
    };
    (first as u32, (end.max(first) - first) as u32)
}

impl State {
    /// Native FL11 keeps D3D's signed viewport range, clipped by the integer
    /// work rectangle.
    fn viewport_bounds(&mut self) -> (f32, f32) {
        if self.native() {
            (THUFUR_VIEWPORT_MIN as f32, THUFUR_VIEWPORT_MAX as f32)
        } else {
            (
                -(THUFUR_TEXTURE_DIMENSION as f32),
                THUFUR_TEXTURE_DIMENSION as f32,
            )
        }
    }

    pub fn target_view(&mut self, cid: u32, depth: bool, id: u32) -> R<TargetView> {
        if id == INVALID {
            return Ok(TargetView::NONE);
        }
        let kind = if depth {
            DxDepthView::TABLE
        } else {
            DxTargetView::TABLE
        };
        let view = self.dx_entry_bytes(cid, kind, id).map(DxView::read);
        let supported = |view: &DxView| match view.dimension {
            VIEW_2D => true,
            VIEW_3D | VIEW_BUFFER => !depth,
            _ => false,
        };
        let Some(view) = view.filter(|view| view.format != 0 && supported(view)) else {
            return Err(c"DX target view dimension is unsupported");
        };
        let mut target = TargetView {
            slot: self.surface_slot(view.resource).unwrap_or(u32::MAX),
            level: view.range[0],
            first: view.range[1],
            count: view.range[2],
            format: device_storage_format(view.format),
            volume: view.dimension == VIEW_3D,
            buffer: view.is_buffer(),
            ..TargetView::NONE
        };
        let capability = self.dx_format_capability(view.format);
        if depth && capability & DEPTH_TARGET == 0 {
            return Err(c"DX depth view format has no depth/stencil support");
        }
        if !depth && capability & RENDER_TARGET == 0 {
            return Err(c"DX color view format has no render-target support");
        }
        if target.buffer {
            let unit = pixels::render_unit(target.format);
            (target.first, target.count, target.level) = (view.first_element(), view.elements(), 0);
            let valid = target.slot != u32::MAX && unit != 0 && {
                let surface = self.surface(target.slot);
                target.count != 0
                    && target.count <= THUFUR_TEXTURE_DIMENSION
                    && surface.format == SVGA3D_BUFFER
                    && surface.flags & BUFFER_TARGET != 0
                    && (u64::from(target.first) + u64::from(target.count)) * u64::from(unit)
                        <= surface.width.into()
            };
            return if valid {
                Ok(target)
            } else {
                Err(c"DX buffer target range or binding is invalid")
            };
        }
        let available = target.slot != u32::MAX && {
            let surface = self.surface(target.slot);
            let cast = crate::extension::d3d12::placed(surface.guest_id) && {
                let unit = pixels::render_unit(device_storage_format(surface.format));
                unit != 0 && unit == pixels::render_unit(target.format)
            };
            let compatible = target.format == surface.format
                || (!depth && (view_compatible(surface.format, target.format) || cast));
            compatible && target.level < surface.mip_layout.levels.max(1)
        };
        if !available {
            return Err(c"DX target view resource, format or mip is unavailable");
        }
        let surface = *self.surface(target.slot);
        if surface.samples > 1 {
            let entry = self.resident::<SurfaceEntry>(surface.guest_id);
            target.sample_pattern = entry.map_or(0, |entry| entry.sample_pattern.into());
        }
        let kind =
            thufur_svga::mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces);
        if target.volume != (kind == thufur_svga::mips::TextureKind::Volume) {
            return Err(c"DX target view dimension does not match its resource");
        }
        let slices = if target.volume {
            (surface.depth >> target.level).max(1)
        } else {
            surface.mip_layout.faces.max(1)
        };
        if target.first >= slices {
            return Err(c"DX target view first slice is unavailable");
        }
        if target.volume && target.count == u32::MAX {
            target.count = slices - target.first;
        }
        if target.count == 0 || target.count > slices - target.first {
            return Err(c"DX target view slice range is unavailable");
        }
        target.srgb = SRGB_FORMATS.contains(&view.format);
        Ok(target)
    }

    pub fn dx_constants(
        &mut self,
        buffers: &[ConstantBuffer; DX_CONSTANT_BUFFERS],
        reads: &[[u32; 2]],
        output: &mut [[u32; 4]; 256],
    ) -> R {
        let mut resolved = None;
        for (i, &[buffer, vector]) in reads.iter().enumerate() {
            output[i] = [0; 4];
            if buffer == u32::MAX {
                continue;
            }
            let binding = buffers[buffer as usize];
            // Constants arrive grouped by buffer, each read many vectors.
            if resolved.is_none_or(|(held, _, _)| held != buffer) {
                let slot = if binding.buffer == INVALID {
                    None
                } else {
                    let slot = self.slot_of(binding.buffer).filter(|&slot| {
                        self.buffer(slot).is_some()
                            && (binding.offset | binding.bytes) & 15 == 0
                            && binding.bytes <= CONSTANT_BYTES
                    });
                    if slot.is_none() {
                        return Err(c"DX constant buffer resource or bound range is unavailable");
                    }
                    slot
                };
                resolved = Some((buffer, slot, false));
            }
            let Some((_, Some(slot), synchronized)) = &mut resolved else {
                continue;
            };
            // D3D constant-buffer reads outside the binding return zero.
            if u64::from(vector) * 16 + 16 > binding.bytes.into() {
                continue;
            }
            if !*synchronized && !self.stream_surface_read_sync(*slot) {
                return Err(c"stream-output constant buffer synchronization failed");
            }
            *synchronized = true;
            // D3D11.1 permits a binding to extend past the resource. Check
            // each read before forming it; untouched constants are zero.
            let data = self.buffer_bytes(*slot).unwrap_or_default();
            let address = u64::from(binding.offset) + u64::from(vector) * 16;
            for (lane, value) in output[i].iter_mut().enumerate() {
                let at = (address + lane as u64 * 4) as usize;
                if let Some(word) = data.get(at..at + 4) {
                    *value = ld32(word, 0);
                }
            }
        }
        Ok(())
    }

    fn shader_resources(
        &mut self,
        cid: u32,
        context: u32,
        constants: &mut [[u32; 4]; 256],
        stage: u32,
    ) -> R<usize> {
        let id = self.dx(cid).state.stages[stage as usize].shader;
        if stage == 1 && id == INVALID {
            return Ok(0);
        }
        let shader = self
            .shader_of(cid, id)
            .filter(|shader| shader.stage == stage);
        let Some(shader) = shader else {
            return Err(c"DX draw requires resident vertex and pixel shaders");
        };
        let bindings = &shader.bindings;
        let reads = &bindings.constants[..bindings.constant_count as usize];
        let buffers = self.dx(cid).state.stages[stage as usize].constant_buffers;
        self.dx_constants(&buffers, reads, constants)?;
        self.dx_sampling(cid, context, stage, &shader)?;
        Ok(reads.len())
    }

    fn stage_resources(&mut self, cid: u32, c: &mut Context) -> R {
        for stage in 0..2 {
            let bank = stage as usize;
            let left = std::mem::take(&mut c.dx_constant_extent[bank]);
            let loaded = self.shader_resources(cid, c.guest_id, &mut c.constants[bank], stage)?;
            c.constants[bank][loaded..usize::from(left).max(loaded)].fill([0; 4]);
            c.dx_constant_extent[bank] = loaded as u16;
        }
        Ok(())
    }

    /// Checks the complete output set before target realization or draw
    /// work. Bindings may outlive a process grant, so each draw rechecks.
    fn outputs_writable(&mut self, cid: u32) -> R {
        let state = &self.dx(cid).state;
        let (depth_view, targets, streams) =
            (state.depth_view, state.targets, state.stream_targets);
        let depth = self.dx_entry::<DxDepthView>(cid, depth_view);
        if depth
            .is_some_and(|view| view.0.read_only() != 3 && !self.writable_surface(view.0.resource))
        {
            return Err(c"DX draw attachment is not writable");
        }
        for id in targets {
            let view = self.dx_entry::<DxTargetView>(cid, id);
            if view.is_some_and(|view| !self.writable_surface(view.0.resource)) {
                return Err(c"DX draw attachment is not writable");
            }
        }
        if streams
            .iter()
            .any(|&sid| sid != INVALID && !self.writable_surface(sid))
        {
            return Err(c"DX stream-output target is not writable");
        }
        Ok(())
    }

    fn drawn_stages(&mut self) -> u32 {
        if self.native() { 5 } else { 3 }
    }

    fn check_stages(&mut self, cid: u32) -> R {
        let state = &self.dx(cid).state;
        let shaders = state.stages.map(|stage| stage.shader);
        let (splice, uavs, targets) = (state.uav_splice, state.ps_uavs, state.targets);
        let drawn = self.drawn_stages() as usize;
        if shaders[drawn..5].iter().any(|&shader| shader != INVALID) {
            return Err(c"DX draw has an unsupported shader stage");
        }
        for (i, _) in uavs.iter().enumerate().filter(|&(_, &id)| id != INVALID) {
            if !self.native() || i as u32 >= DX_UAVS as u32 - splice {
                return Err(c"DX pixel UAV output slot is invalid");
            }
            if targets[splice.min(8) as usize..]
                .iter()
                .any(|&id| id != INVALID)
            {
                return Err(c"DX render target and UAV slots overlap");
            }
        }
        for stage in 0..drawn as u32 {
            self.dx_shader_set(cid, stage, shaders[stage as usize])?;
            if self.command_waiting {
                break;
            }
        }
        Ok(())
    }

    fn apply_viewports(&mut self, state: &RenderKey, next: &mut Context) -> R {
        let (minimum, maximum) = self.viewport_bounds();
        let in_bounds = |origin: f32, extent: f32| {
            origin.is_finite()
                && extent.is_finite()
                && origin >= minimum
                && extent >= 0.0
                && origin + extent <= maximum
        };
        let count = state.viewport_count as usize;
        for axis in 0..2 {
            let (origin, extent) = if count != 0 {
                let viewport = state.viewports[0];
                (
                    f32::from_bits(viewport[axis]),
                    f32::from_bits(viewport[axis + 2]),
                )
            } else {
                (0.0, 0.0)
            };
            if !in_bounds(origin, extent) {
                return Err(c"DX viewport is outside the D3D bounds");
            }
            (next.viewport[axis], next.viewport[axis + 2]) = covered(origin, extent);
            (next.dx_viewport[axis], next.dx_viewport[axis + 2]) = (origin, extent);
        }
        next.dx_viewport_count = count as u32;
        for (viewport, words) in next
            .dx_viewports
            .iter_mut()
            .zip(&state.viewports)
            .take(count)
        {
            *viewport = words.map(f32::from_bits);
            if !(0..2).all(|axis| in_bounds(viewport[axis], viewport[axis + 2])) {
                return Err(c"DX viewport is outside the D3D bounds");
            }
        }
        for (scissor, words) in next
            .dx_scissors
            .iter_mut()
            .zip(&state.scissors)
            .take(state.scissor_count.into())
        {
            *scissor = words.map(|word| word as i32);
        }
        next.viewport_set = true;
        next.depth_range = [state.viewports[0][4], state.viewports[0][5]];
        next.scissor_set = true;
        if state.scissor_count != 0 {
            let [x, y, right, bottom] = state.scissors[0].map(|word| i64::from(word as i32));
            next.scissor[0] = x.max(0) as u32;
            next.scissor[1] = y.max(0) as u32;
            next.scissor[2] = (right - i64::from(next.scissor[0])).max(0) as u32;
            next.scissor[3] = (bottom - i64::from(next.scissor[1])).max(0) as u32;
        }
        Ok(())
    }

    fn render_key(&mut self, cid: u32, slot: u32) -> R<RenderKey> {
        let state = &self.dx(cid).state;
        let mut key = RenderKey {
            slot,
            native: false,
            bound: [0; 2],
            viewport_count: state.viewport_count,
            scissor_count: state.scissor_count,
            viewports: state.viewports,
            scissors: state.scissors,
            blend_factor: state.blend_factor,
            sample_mask: state.sample_mask,
            stencil_reference: state.stencil_reference,
            d12_dynamic: state.d12_dynamic,
            ids: [
                state.blend_state,
                state.depth_stencil_state,
                state.rasterizer_state,
                state.depth_view,
            ],
            blend: None,
            depth_stencil: None,
            rasterizer: None,
            depth_view: None,
            targets: [TargetView::NONE; TARGETS + 1],
        };
        let targets = state.targets;
        key.native = self.native();
        key.bound = self.context(slot).bound;
        let mut pattern = u32::MAX;
        let mut agree = |view: &TargetView, reason| {
            if view.sample_pattern != u32::MAX {
                if pattern != u32::MAX && pattern != view.sample_pattern {
                    return Err(reason);
                }
                pattern = view.sample_pattern;
            }
            Ok(())
        };
        for (i, &id) in targets.iter().enumerate().take(TARGETS) {
            key.targets[i] = self.target_view(cid, false, id)?;
            agree(
                &key.targets[i],
                c"DX targets require matching multisample patterns",
            )?;
        }
        key.targets[TARGETS] = self.target_view(cid, true, key.ids[3])?;
        agree(
            &key.targets[TARGETS],
            c"DX depth and color require matching multisample patterns",
        )?;
        // View-instanced draws offset targets, viewports, and scissors by the
        // view's base; out-of-range offsets fall back to index 0.
        let (layer, viewport) = self.d3d12_view_offsets(cid);
        for view in &mut key.targets {
            if view.slot != u32::MAX && !view.buffer && layer < view.count {
                view.first += layer;
                view.count -= layer;
            }
        }
        let viewport = viewport as usize;
        if viewport < usize::from(key.viewport_count) {
            key.viewports.copy_within(viewport.., 0);
            key.viewport_count -= viewport as u8;
        }
        if viewport < usize::from(key.scissor_count) {
            key.scissors.copy_within(viewport.., 0);
            key.scissor_count -= viewport as u8;
        }
        let [blend, depth_stencil, rasterizer, depth_view] = key.ids;
        key.blend = self.dx_entry::<DxBlend>(cid, blend).map(|e| *e.head());
        key.depth_stencil = self
            .dx_entry::<DxDepthStencil>(cid, depth_stencil)
            .map(|e| *e.head());
        key.rasterizer = self
            .dx_entry::<DxRasterizer>(cid, rasterizer)
            .map(|e| *e.head());
        key.depth_view = self
            .dx_entry::<DxDepthView>(cid, depth_view)
            .map(|e| *e.head());
        Ok(key)
    }

    fn apply_targets(&mut self, targets: &Targets, next: &mut Context) -> (u32, u32) {
        let mut bound = 0;
        let pattern = targets
            .iter()
            .map(|view| view.sample_pattern)
            .find(|&pattern| pattern != u32::MAX)
            .unwrap_or(u32::MAX);
        for (i, view) in targets[..TARGETS].iter().enumerate() {
            let set = view.slot != u32::MAX;
            bound |= u32::from(set) << i;
            next.color_srgb |= u32::from(set && view.srgb) << i;
            next.color_formats[i] = view.format;
            next.color_layers[i] = if view.buffer { 1 } else { view.count };
            let level = if view.buffer { view.count } else { view.level };
            if i == 0 {
                (next.target, next.target_level, next.target_face) =
                    (view.slot.wrapping_add(1), level, view.first);
            } else {
                next.color_targets[i - 1] = view.slot.wrapping_add(1);
                next.color_levels[i - 1] = level;
                next.color_faces[i - 1] = view.first;
            }
        }
        next.output_gamma = if next.color_srgb & 1 != 0 {
            0x400c_cccd
        } else {
            1f32.to_bits()
        };
        let depth = targets[TARGETS];
        next.depth_target = depth.slot.wrapping_add(1);
        (next.depth_face, next.depth_level, next.depth_layers) =
            (depth.first, depth.level, depth.count);
        (next.stencil_face, next.stencil_level) = (0, 0);
        if depth.slot != u32::MAX && format::stencil(self.surface(depth.slot).format) {
            next.stencil_target = depth.slot + 1;
            (next.stencil_face, next.stencil_level) = (depth.first, depth.level);
        }
        (bound, pattern)
    }

    fn apply_depth_stencil(&mut self, key: &RenderKey, next: &mut Context) -> R {
        let depth = key.depth_stencil.map(|bytes| DxDepthStencil::read(&bytes));
        if key.ids[1] != INVALID && depth.is_none() {
            return Err(c"DX depth/stencil state is unavailable");
        }
        let has_target = next.depth_target != 0;
        let ds = &mut next.depth_stencil;
        ds.depth_enable = (has_target && depth.is_none_or(|d| d.depth_enable != 0)).into();
        ds.depth_write = depth.map_or(1, |d| d.depth_write.into());
        ds.depth_func = depth.map_or(2, |d| d.depth_function.into());
        ds.reference = key.stencil_reference;
        ds.back_reference = ds.reference;
        if let Some(d) = depth.filter(|d| d.stencil_enable != 0) {
            (ds.stencil_enable, ds.two_sided) = (1, 1);
            (ds.read_mask, ds.write_mask) = (d.read_mask.into(), d.write_mask.into());
            (ds.back_read_mask, ds.back_write_mask) = (ds.read_mask, ds.write_mask);
            if key.d12_dynamic[0] != 0 {
                let [reference, read, write, _] = key.d12_dynamic[1].to_le_bytes();
                ds.back_reference = reference.into();
                (ds.back_read_mask, ds.back_write_mask) = (read.into(), write.into());
            }
            let face = |enabled: u8, face: DxStencilFace| {
                if enabled != 0 {
                    [face.fail, face.depth_fail, face.pass, face.function].map(u32::from)
                } else {
                    [1, 1, 1, 8]
                }
            };
            [ds.fail, ds.depth_fail, ds.pass, ds.stencil_func] = face(d.front_enable, d.front);
            [ds.back_fail, ds.back_depth_fail, ds.back_pass, ds.back_func] =
                face(d.back_enable, d.back);
        }
        let read_only = key
            .depth_view
            .map_or(0, |bytes| DxDepthView::read(&bytes).0.read_only());
        if read_only & 1 != 0 {
            ds.depth_write = 0;
        }
        if read_only & 2 != 0 {
            (ds.write_mask, ds.back_write_mask) = (0, 0);
        }
        Ok(())
    }

    fn apply_rasterizer(&mut self, key: &RenderKey, next: &mut Context) -> R {
        let raster = key.rasterizer.map(|bytes| DxRasterizer::read(&bytes));
        if key.ids[2] != INVALID && raster.is_none() {
            return Err(c"DX rasterizer state is unavailable");
        }
        next.cull_face = 3;
        let Some(raster) = raster else {
            return Ok(());
        };
        let forced = raster.forced_samples;
        if !matches!(forced, 0 | 1 | 4 | 8 | 16)
            || raster.stipple != 0
            || raster.provoking_last != 0
        {
            return Err(c"DX forced sampling, stipple or last-vertex provoking is not implemented");
        }
        if forced != 0 {
            // Without targets this is also D3D12's sample count with no
            // outputs, whose shader may run per sample.
            let targets = std::iter::once(next.target).chain(next.color_targets);
            let targeted = targets.clone().any(|target| target != 0);
            let per_sample = THUFUR_PIXEL_OUTPUT_DEPTH
                | if targeted {
                    THUFUR_PIXEL_SAMPLE_FREQUENCY
                } else {
                    0
                };
            let pixel = next.bound[1];
            let pixel_frequency = pixel != 0
                && self.shader.pixel_profiles[pixel as usize - 1] as u32 & per_sample != 0;
            if raster.multisample != 0 || next.depth_target != 0 || pixel_frequency {
                return Err(c"DX forced sampling requires disabled depth, pixel-frequency shading with targets and no depth view or multisample lines");
            }
            for target in targets.filter(|&target| target != 0) {
                if self.surface(target - 1).samples > 1 {
                    return Err(c"DX forced sampling requires single-sample targets");
                }
            }
        }
        let [set, _, bias, clamp, slope, _] = key.d12_dynamic;
        (
            next.depth_bias,
            next.depth_bias_clamp,
            next.depth_bias_slope,
        ) = if set != 0 {
            (
                f32::from_bits(bias),
                f32::from_bits(clamp),
                f32::from_bits(slope),
            )
        } else {
            (
                raster.depth_bias as f32,
                f32::from_bits(raster.depth_bias_clamp),
                f32::from_bits(raster.slope_scaled_bias),
            )
        };
        if !next.depth_bias_clamp.is_finite() || !next.depth_bias_slope.is_finite() {
            return Err(c"DX depth bias is not finite");
        }
        next.clip_disabled = (raster.depth_clip == 0).into();
        next.fill_mode = [raster.fill.into(); 2];
        next.cull_face = raster.cull.into();
        next.front_winding = if raster.front_counter_clockwise != 0 {
            2
        } else {
            1
        };
        next.scissor_enabled = raster.scissor != 0;
        next.multisample_antialias = raster.multisample.into();
        next.lines.antialias = raster.line_antialias.into();
        next.lines.width = raster.line_width;
        Ok(())
    }

    fn apply_blend(&mut self, key: &RenderKey, next: &mut Context, bound: u32) -> R {
        let blend = key.blend.map(|bytes| DxBlend::read(&bytes));
        if key.ids[0] != INVALID && blend.is_none() {
            return Err(c"DX blend state is unavailable");
        }
        next.blend_set = (1 << THUFUR_BLEND_COUNT) - 1;
        next.alpha_test_set = (1 << THUFUR_ALPHA_TEST_COUNT) - 1;
        // An unset blend state draws each view unblended with all channels.
        let mut input = DXBlendInput {
            descriptor: [0; 100],
            targets: bound,
        };
        input.descriptor[5..8].copy_from_slice(&[2, 1, 1]);
        input.descriptor[11] = 15;
        if let Some(blend) = blend {
            input.descriptor.copy_from_slice(&blend.descriptor[..100]);
        }
        let (states, coverage) = dx_blend(input)?;
        next.blend = states[0];
        next.color_blend = states;
        for (mask, states) in next.color_mask.iter_mut().zip(&states[1..]) {
            *mask = states[THUFUR_BLEND_WRITE_MASK as usize];
        }
        next.blend_color = key.blend_factor.map(f32::from_bits);
        // Mode 3 maps o0.a to coverage at every sample count.
        next.alpha_to_coverage = if coverage { 3 } else { 0 };
        next.sample_mask = key.sample_mask;
        Ok(())
    }

    pub fn dx_render_state(&mut self, cid: u32, slot: u32) -> R {
        self.outputs_writable(cid)?;
        self.check_stages(cid)?;
        if self.command_waiting {
            return Ok(());
        }
        let key = self.render_key(cid, slot);
        let kept = key
            .as_ref()
            .is_ok_and(|key| self.dx(cid).render.as_deref() == Some(key));
        if kept {
            let loaded = self.with_context(slot, |s, c| s.stage_resources(cid, c));
            if loaded.is_err() {
                self.dx_mut(cid).render = None;
            }
            return loaded;
        }
        let built = self.dx_mut(cid).render.take();
        let key = key?;
        // A rebuild fills the spare context, and the two change places: no
        // draw copies a context.
        let mut next = self.draw_context.take().unwrap_or_else(Context::boxed);
        let result = self.dx_render_context(cid, slot, &key, &mut next);
        if result.is_ok() {
            next = self.contexts.replace(slot as usize, next);
            // Forced sampling reads the pixel shader and the targets'
            // surfaces as well: such state is rebuilt every draw.
            if key
                .rasterizer
                .is_none_or(|bytes| DxRasterizer::read(&bytes).forced_samples == 0)
            {
                let mut kept = built.unwrap_or_else(|| Box::new(key));
                *kept = key;
                self.dx_mut(cid).render = Some(kept);
            }
        }
        self.draw_context = Some(next);
        result
    }

    fn dx_render_context(&mut self, cid: u32, slot: u32, key: &RenderKey, next: &mut Context) -> R {
        let c = self.context(slot);
        let (guest_id, kind, bound, fixed_slots) = (c.guest_id, c.kind, c.bound, c.fixed_slots);
        // Active DX queries keep counting across rebuilt draw state.
        let queries = (
            c.query_active,
            c.query_statistics,
            c.query_failed,
            c.query_samples,
        );
        next.reset(guest_id);
        next.kind = kind;
        next.bound = bound;
        next.fixed_slots = fixed_slots;
        (
            next.query_active,
            next.query_statistics,
            next.query_failed,
            next.query_samples,
        ) = queries;
        next.dx_output = true;
        self.apply_viewports(key, next)?;
        let (bound, pattern) = self.apply_targets(&key.targets, next);
        self.apply_depth_stencil(key, next)?;
        self.apply_rasterizer(key, next)?;
        if pattern == 1 || pattern == 2 {
            next.multisample_antialias = (pattern == 1).into();
        }
        self.apply_blend(key, next, bound)?;
        self.stage_resources(cid, next)
    }

    pub fn dx_geometry_state(&mut self, cid: u32, draw: &mut ThufurGeometryDraw) -> R {
        let state = &self.dx(cid).state;
        let (id, topology, stream_output, stream_targets) = (
            state.stages[2].shader,
            state.topology,
            state.stream_output,
            state.stream_targets,
        );
        let shader = self.shader_of(cid, id);
        let resident = shader.as_ref().is_some_and(|shader| shader.stage == 2);
        if id != INVALID && !resident {
            return Err(c"DX geometry shader is not resident");
        }
        // SAFETY: Null or the fetch the draw lends for its duration.
        let fetch = unsafe { draw.fetch.as_ref() };
        let topology = match fetch {
            Some(fetch) if !fetch.indirect.is_null() => fetch.topology,
            _ => topology,
        };
        draw.shader = shader.as_ref().map_or(u32::MAX, |shader| shader.slot);
        draw.topology = topology;
        draw.rasterize = 1;
        if stream_output != INVALID {
            self.geometry_stream(cid, stream_output, &stream_targets, draw)?;
        }
        let c = self.dx(cid);
        draw.bindings[0] = c.sampling[0].bindings;
        draw.bindings[1] = c.sampling[1].bindings;
        if let Some(sm5) = self.sm5() {
            for (stage, classes) in draw.classes.iter_mut().enumerate() {
                *classes = sm5.classes(cid, stage as u32);
            }
        }
        let Some(shader) = shader else {
            return Ok(());
        };
        let mut constants = [[0; 4]; 256];
        self.shader_resources(cid, cid, &mut constants, 2)?;
        draw.shader = shader.slot;
        draw.constants = constants.map(|vector| vector.map(f32::from_bits));
        draw.bindings[2] = self.dx(cid).sampling[2].bindings;
        Ok(())
    }

    fn geometry_stream(
        &mut self,
        cid: u32,
        output: u32,
        targets: &[u32; 4],
        draw: &mut ThufurGeometryDraw,
    ) -> R {
        let [plan, additional @ ..] = self.dx_stream_layout(cid, output)?.plans;
        let entry = self.dx_entry::<DxStreamOutput>(cid, output).unwrap();
        draw.capture = 1;
        draw.rasterize = (entry.rasterized_stream != INVALID).into();
        draw.raster_stream = entry.rasterized_stream;
        draw.stream_plan = plan;
        draw.additional_streams = additional;
        draw.stream = self.dx_stream_cursor(cid)?;
        if let Some((targets, buffers)) = self.d3d12_stream_targets(cid) {
            draw.stream_targets = targets;
            draw.stream_buffers = buffers;
            return Ok(());
        }
        draw.stream_targets = self.dx(cid).stream_targets;
        let mask = draw.stream_targets.mask;
        for (i, &sid) in targets
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & 1 << i != 0)
        {
            let buffer = self.slot_of(sid).map(|slot| self.buffer(slot).native());
            let Some(buffer) = buffer.filter(|buffer| !buffer.is_null()) else {
                return Err(c"DX stream-output target is no longer resident");
            };
            if draw.stream_buffers[..i].contains(&buffer) {
                return Err(c"DX stream-output targets alias one resource");
            }
            draw.stream_buffers[i] = buffer;
        }
        Ok(())
    }
}
