use super::{DxContext, SAMPLED_STAGES};
use crate::base::*;
use crate::guest::wire::*;
use thufur_svga::geometry::tessellation;

const UAV_TABLE: u32 = VMSVGA_DX_UAV_TABLE;
const INDEX_32: u32 = 77;
const INDEX_16: u32 = 89;

fn stage(stage: u32) -> Option<usize> {
    (1..=6).contains(&stage).then(|| stage as usize - 1)
}

impl DxContext {
    fn stage_dirty(&mut self, stage: usize) {
        if let Some(sampling) = self.sampling.get_mut(stage) {
            sampling.dirty = true;
        }
    }

    fn constants_changed(&mut self, stage: usize, buffer: u32) {
        if stage < SAMPLED_STAGES && self.sampling[stage].constants & 1 << buffer != 0 {
            self.sampling[stage].dirty = true;
        }
    }
}

impl State {
    fn buffer_range(&mut self, sid: u32, offset: u32, bytes: u32) -> bool {
        if sid == u32::MAX {
            return offset == 0 && bytes == 0;
        }
        self.slot_of(sid).is_some_and(|slot| {
            self.buffer(slot).is_some()
                && u64::from(offset) + u64::from(bytes) <= self.surface(slot).width.into()
        })
    }

    fn input_buffer(&mut self, sid: u32) -> R {
        match self.slot_of(sid) {
            Some(slot) if sid != u32::MAX => self.stream_ready(slot),
            _ => Ok(()),
        }
    }

    fn set_uavs(&mut self, cid: u32, compute: bool, w: &[u32]) -> R {
        let (first, ids) = (w.first().copied().unwrap_or(0), w.get(1..).unwrap_or(&[]));
        let invalid = |compute| {
            if compute {
                c"invalid CS UAV slot range"
            } else {
                c"invalid PS UAV slot range"
            }
        };
        if w.is_empty() || w.len() > 65 || first > 64 || !self.native() {
            return Err(invalid(compute));
        }
        if compute && ids.len() as u32 > 64 - first {
            return Err(invalid(compute));
        }
        for (i, &id) in ids.iter().enumerate() {
            let outside = !compute && id != u32::MAX && i as u32 >= 64 - first;
            if !self.dx_has(cid, UAV_TABLE, id) || outside {
                return Err(if compute {
                    c"CS UAV view ID is outside its context table"
                } else {
                    c"PS UAV view ID or output slot is invalid"
                });
            }
        }
        let c = self.dx_mut(cid);
        if compute {
            c.state.cs_uavs[first as usize..][..ids.len()].copy_from_slice(ids);
        } else {
            c.state.ps_uavs = [INVALID; DX_UAVS];
            c.state.ps_uavs[..ids.len()].copy_from_slice(ids);
            c.state.uav_splice = first;
            c.stage_dirty(1);
        }
        Ok(())
    }

    fn set_shader(&mut self, cid: u32, w: &[u32]) -> R {
        let native = self.native();
        let Some(stage) = w
            .get(1)
            .and_then(|&kind| stage(kind))
            .filter(|_| w.len() == 2)
        else {
            return Err(c"invalid DX shader stage or unsupported bound stage");
        };
        let id = w[0];
        let traditional = stage < 3 || stage == 5;
        if !traditional && id != u32::MAX && !native {
            return Err(c"invalid DX shader stage or unsupported bound stage");
        }
        if traditional || native {
            self.dx_shader_set(cid, stage as u32, id)?;
            if self.command_waiting {
                return Ok(());
            }
        }
        // A stage's bindings follow its shader; rebinding the same one,
        // as runtimes do between draws, keeps them.
        let c = self.dx_mut(cid);
        if c.state.stages[stage].shader != id {
            c.stage_dirty(stage);
        }
        c.state.stages[stage].shader = id;
        Ok(())
    }

    fn set_constant_buffer(&mut self, cid: u32, w: &[u32]) -> R {
        let [slot, kind, buffer, offset, bytes] = *w else {
            return Err(c"invalid DX constant buffer slot, alignment or range");
        };
        let stage = stage(kind).filter(|_| slot < 16 && (offset | bytes) & 15 == 0);
        let Some(stage) = stage.filter(|_| bytes <= 65536 && self.buffer_range(buffer, 0, 0))
        else {
            return Err(c"invalid DX constant buffer slot, alignment or range");
        };
        let c = self.dx_mut(cid);
        c.constants_changed(stage, slot);
        c.state.stages[stage].constant_buffers[slot as usize] = ConstantBuffer {
            buffer,
            offset,
            bytes,
        };
        Ok(())
    }

    fn set_constant_offset(&mut self, cid: u32, cmd: u32, w: &[u32]) -> R {
        let &[slot, offset] = w else {
            return Err(c"invalid DX constant buffer offset");
        };
        if slot >= 16 || offset & 15 != 0 {
            return Err(c"invalid DX constant buffer offset");
        }
        let stage = (cmd - SVGA_3D_CMD_DX_SET_VS_CONSTANT_BUFFER_OFFSET) as usize;
        let buffer = self.dx(cid).state.stages[stage].constant_buffers[slot as usize].buffer;
        if !self.buffer_range(buffer, 0, 0) {
            return Err(c"DX constant buffer resource is unavailable");
        }
        let c = self.dx_mut(cid);
        c.constants_changed(stage, slot);
        c.state.stages[stage].constant_buffers[slot as usize].offset = offset;
        Ok(())
    }

    fn set_views(&mut self, cid: u32, sampler: bool, w: &[u32]) -> R {
        let limit = if sampler { DX_SAMPLERS } else { DX_RESOURCES } as u32;
        let found = w
            .get(1)
            .and_then(|&kind| stage(kind))
            .filter(|_| w.len() >= 2 && w[0] <= limit && w.len() as u32 - 2 <= limit - w[0]);
        let Some(stage) = found else {
            return Err(c"invalid DX resource or sampler binding range");
        };
        let kind = if sampler {
            DxSampler::TABLE
        } else {
            DxResourceView::TABLE
        };
        if !w[2..].iter().all(|&id| self.dx_has(cid, kind, id)) {
            return Err(c"DX resource or sampler ID is outside its context table");
        }
        // Redefined entries mark their stages themselves: only new IDs do.
        let c = self.dx_mut(cid);
        let state = &mut c.state.stages[stage];
        let bindings = if sampler {
            &mut state.samplers[..]
        } else {
            &mut state.resources[..]
        };
        let bindings = &mut bindings[w[0] as usize..][..w.len() - 2];
        if bindings != &w[2..] {
            bindings.copy_from_slice(&w[2..]);
            c.stage_dirty(stage);
        }
        Ok(())
    }

    fn set_vertex_buffers(&mut self, cid: u32, w: &[u32]) -> R {
        let first = w.first().copied().unwrap_or(u32::MAX);
        let triples = w.len().saturating_sub(1);
        if w.is_empty()
            || first > 32
            || !triples.is_multiple_of(3)
            || triples as u32 / 3 > 32 - first
        {
            return Err(c"invalid DX vertex buffer binding range");
        }
        let bindings: Vec<_> = w[1..]
            .chunks(3)
            .map(|b| VertexBuffer {
                buffer: b[0],
                stride: b[1],
                offset: b[2],
            })
            .collect();
        for binding in &bindings {
            if !self.buffer_range(binding.buffer, binding.offset, 0) || binding.stride > 2048 {
                return Err(c"invalid DX vertex buffer resource, stride or offset");
            }
        }
        for binding in &bindings {
            self.input_buffer(binding.buffer)?;
        }
        self.dx_mut(cid).state.vertex_buffers[first as usize..][..bindings.len()]
            .copy_from_slice(&bindings);
        Ok(())
    }

    /// The sized bindings VMware's UMD sends once CAP2 has DX3. D3D11 has no
    /// vertex buffer size, so a size is the rest of the buffer and fetch keeps
    /// bounding by the buffer. The offset form keeps the bound buffers.
    fn set_vertex_buffers_sized(&mut self, cid: u32, cmd: u32, w: &[u32]) -> R {
        let Some((&first, records)) = w.split_first() else {
            return Err(c"invalid DX vertex buffer binding range");
        };
        let named = cmd == SVGA_3D_CMD_DX_SET_VERTEX_BUFFERS_V2;
        let width = if named { 4 } else { 3 };
        if !records.len().is_multiple_of(width) || first > 32 {
            return Err(c"invalid DX vertex buffer binding range");
        }
        let mut triples = vec![first];
        for (index, record) in records.chunks(width).enumerate() {
            let buffer = if named {
                record[0]
            } else {
                let slot = (first as usize + index).min(31);
                self.dx(cid).state.vertex_buffers[slot].buffer
            };
            let at = usize::from(named);
            triples.extend([buffer, record[at], record[at + 1]]);
        }
        self.set_vertex_buffers(cid, &triples)
    }

    fn set_index_buffer(&mut self, cid: u32, w: &[u32]) -> R {
        let &[buffer, format, offset] = w else {
            return Err(c"invalid DX index buffer resource, format or offset");
        };
        let bound = buffer != u32::MAX;
        let width = if format == INDEX_32 { 4 } else { 2 };
        if (bound && format != INDEX_32 && format != INDEX_16)
            || !self.buffer_range(buffer, offset, 0)
            || (bound && offset % width != 0)
        {
            return Err(c"invalid DX index buffer resource, format or offset");
        }
        self.input_buffer(buffer)?;
        let state = &mut self.dx_mut(cid).state;
        (state.index_buffer, state.index_offset, state.index_format) = (buffer, offset, format);
        Ok(())
    }

    fn set_stream_output(&mut self, cid: u32, w: &[u32]) -> R {
        let &[id] = w else {
            return Err(c"invalid DX stream-output binding length");
        };
        if id != u32::MAX && self.dx_stream_layout(cid, id)?.native && !self.native() {
            return Err(c"SM5 stream output requires the native extension");
        }
        self.dx_mut(cid).state.stream_output = id;
        Ok(())
    }

    fn set_targets(&mut self, cid: u32, w: &[u32]) -> R {
        let valid = !w.is_empty() && w.len() <= 9 && self.dx_has(cid, DxDepthView::TABLE, w[0]);
        if !valid {
            return Err(c"invalid DX render target count or depth view");
        }
        if !w[1..]
            .iter()
            .all(|&id| self.dx_has(cid, DxTargetView::TABLE, id))
        {
            return Err(c"DX render target ID is outside its context table");
        }
        let state = &mut self.dx_mut(cid).state;
        state.depth_view = w[0];
        state.targets = [INVALID; DX_TARGETS];
        state.targets[..w.len() - 1].copy_from_slice(&w[1..]);
        Ok(())
    }

    fn set_viewports(&mut self, cid: u32, viewport: bool, w: &[u32]) -> R {
        let stride = if viewport { 6 } else { 4 };
        let entries = w.get(1..).unwrap_or(&[]);
        if w.is_empty() || entries.len() % stride != 0 || entries.len() / stride > 16 {
            return Err(c"invalid DX viewport or scissor count");
        }
        let mut viewports = [0; 16 * 6];
        if viewport {
            for (at, viewport) in entries.chunks(6).enumerate() {
                let viewport: [u32; 6] = viewport.try_into().unwrap();
                let [x, y, width, height, near, far] = viewport.map(f32::from_bits);
                // The runtimes pass any depth range, as Mesa's [-1, 1] for
                // GL, and the hardware clamps it.
                let [near, far] = [near, far].map(|v| v.clamp(0.0, 1.0));
                if ![x, y, width, height, near, far]
                    .iter()
                    .all(|v| v.is_finite())
                    || width < 0.0
                    || height < 0.0
                    || far < near
                {
                    return Err(c"invalid DX viewport extent or depth range");
                }
                viewports[at * 6..][..6]
                    .copy_from_slice(&[x, y, width, height, near, far].map(f32::to_bits));
            }
        }
        let count = entries.len() / stride;
        let state = &mut self.dx_mut(cid).state;
        if viewport {
            state.viewports.as_flattened_mut()[..entries.len()]
                .copy_from_slice(&viewports[..entries.len()]);
            state.viewport_count = count as u8;
        } else {
            state.scissors.as_flattened_mut()[..entries.len()].copy_from_slice(entries);
            state.scissor_count = count as u8;
        }
        Ok(())
    }

    fn predicate_valid(&mut self, cid: u32, id: u32, value: u32) -> bool {
        value <= 1
            && self.dx_has(cid, DxQuery::TABLE, id)
            && (id == u32::MAX
                || self.dx_entry::<DxQuery>(cid, id).is_some_and(|query| {
                    query.kind == 4 || thufur_svga::queries::stream_bytes(query.kind.into()) == 4
                }))
    }

    pub fn dx_state_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let cid = self.selected_dx();
        if !self.dx_exists(cid) {
            return Err(c"DX state command requires a selected DX context");
        }
        let result = self.dx_state_apply(cid, cmd, w);
        // What the last draw derived goes with the state it came from. A
        // stage's images stay while the command left its bindings current.
        let kept = self.dx(cid).sampling.iter().enumerate();
        let kept = kept.fold(0, |mask, (stage, sampling)| {
            mask | u32::from(sampling.bound && !sampling.dirty) << stage
        });
        if let Some(sm5) = self.sm5_mut() {
            sm5.clear_graphics(cid, kept);
        }
        result
    }

    fn dx_state_apply(&mut self, cid: u32, cmd: u32, w: &[u32]) -> R {
        let (size, invalid): (usize, &std::ffi::CStr) = match cmd {
            SVGA_3D_CMD_DX_SET_UA_VIEWS => return self.set_uavs(cid, false, w),
            SVGA_3D_CMD_DX_SET_CS_UA_VIEWS => return self.set_uavs(cid, true, w),
            SVGA_3D_CMD_DX_SET_SOTARGETS => return self.dx_stream_bind(cid, w),
            SVGA_3D_CMD_DX_SET_SHADER => return self.set_shader(cid, w),
            SVGA_3D_CMD_DX_SET_SINGLE_CONSTANT_BUFFER => return self.set_constant_buffer(cid, w),
            SVGA_3D_CMD_DX_SET_VS_CONSTANT_BUFFER_OFFSET
            | SVGA_3D_CMD_DX_SET_PS_CONSTANT_BUFFER_OFFSET
            | SVGA_3D_CMD_DX_SET_GS_CONSTANT_BUFFER_OFFSET
            | SVGA_3D_CMD_DX_SET_HS_CONSTANT_BUFFER_OFFSET
            | SVGA_3D_CMD_DX_SET_DS_CONSTANT_BUFFER_OFFSET
            | SVGA_3D_CMD_DX_SET_CS_CONSTANT_BUFFER_OFFSET => {
                return self.set_constant_offset(cid, cmd, w);
            }
            SVGA_3D_CMD_DX_SET_SHADER_RESOURCES => return self.set_views(cid, false, w),
            SVGA_3D_CMD_DX_SET_SAMPLERS => return self.set_views(cid, true, w),
            SVGA_3D_CMD_DX_SET_VERTEX_BUFFERS => return self.set_vertex_buffers(cid, w),
            SVGA_3D_CMD_DX_SET_INDEX_BUFFER => return self.set_index_buffer(cid, w),
            SVGA_3D_CMD_DX_SET_VERTEX_BUFFERS_V2
            | SVGA_3D_CMD_DX_SET_VERTEX_BUFFERS_OFFSET_AND_SIZE => {
                return self.set_vertex_buffers_sized(cid, cmd, w);
            }
            SVGA_3D_CMD_DX_SET_INDEX_BUFFER_V2 => match w {
                &[buffer, format, offset, _size] => {
                    return self.set_index_buffer(cid, &[buffer, format, offset]);
                }
                _ => return Err(c"invalid DX index buffer resource, format or offset"),
            },
            SVGA_3D_CMD_DX_SET_INDEX_BUFFER_OFFSET_AND_SIZE => match w {
                &[format, offset, _size] => {
                    let buffer = self.dx(cid).state.index_buffer;
                    return self.set_index_buffer(cid, &[buffer, format, offset]);
                }
                _ => return Err(c"invalid DX index buffer format or offset"),
            },
            SVGA_3D_CMD_DX_SET_STREAMOUTPUT => return self.set_stream_output(cid, w),
            SVGA_3D_CMD_DX_SET_RENDERTARGETS => return self.set_targets(cid, w),
            SVGA_3D_CMD_DX_SET_VIEWPORTS => return self.set_viewports(cid, true, w),
            SVGA_3D_CMD_DX_SET_SCISSORRECTS => return self.set_viewports(cid, false, w),
            SVGA_3D_CMD_DX_SET_INPUT_LAYOUT => {
                (1, c"DX input layout ID is outside its context table")
            }
            SVGA_3D_CMD_DX_SET_TOPOLOGY => (1, c"DX primitive topology is not supported"),
            SVGA_3D_CMD_DX_SET_BLEND_STATE => {
                (6, c"DX blend state ID is outside its context table")
            }
            SVGA_3D_CMD_DX_SET_DEPTHSTENCIL_STATE => {
                (2, c"invalid DX depth/stencil state or stencil reference")
            }
            SVGA_3D_CMD_DX_SET_RASTERIZER_STATE => {
                (1, c"DX rasterizer state ID is outside its context table")
            }
            SVGA_3D_CMD_DX_SET_PREDICATION => (2, c"invalid DX predication query or value"),
            _ => return Err(c"DX pipeline command is not implemented"),
        };
        if w.len() != size {
            return Err(c"invalid DX state command length");
        }
        let valid = match cmd {
            SVGA_3D_CMD_DX_SET_INPUT_LAYOUT => self.dx_has(cid, DxInputLayout::TABLE, w[0]),
            SVGA_3D_CMD_DX_SET_TOPOLOGY => {
                w[0] <= 10 || (self.native() && tessellation::patch(w[0]).points != 0)
            }
            SVGA_3D_CMD_DX_SET_BLEND_STATE => self.dx_has(cid, DxBlend::TABLE, w[0]),
            SVGA_3D_CMD_DX_SET_DEPTHSTENCIL_STATE => {
                self.dx_has(cid, DxDepthStencil::TABLE, w[0]) && w[1] <= 255
            }
            SVGA_3D_CMD_DX_SET_RASTERIZER_STATE => self.dx_has(cid, DxRasterizer::TABLE, w[0]),
            _ => self.predicate_valid(cid, w[0], w[1]),
        };
        if !valid {
            return Err(invalid);
        }
        let state = &mut self.dx_mut(cid).state;
        match cmd {
            SVGA_3D_CMD_DX_SET_INPUT_LAYOUT => state.input_layout = w[0],
            SVGA_3D_CMD_DX_SET_TOPOLOGY => state.topology = w[0],
            SVGA_3D_CMD_DX_SET_BLEND_STATE => {
                state.blend_state = w[0];
                state.blend_factor.copy_from_slice(&w[1..5]);
                state.sample_mask = w[5];
            }
            SVGA_3D_CMD_DX_SET_DEPTHSTENCIL_STATE => {
                (state.depth_stencil_state, state.stencil_reference) = (w[0], w[1]);
            }
            SVGA_3D_CMD_DX_SET_RASTERIZER_STATE => state.rasterizer_state = w[0],
            _ => (state.predicate, state.predicate_value) = (w[0], w[1]),
        }
        Ok(())
    }
}
