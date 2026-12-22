//! Submitting a traditional or DX draw: the backend's draw record, completed
//! from the context's state, and the entry that draws it.
use crate::{
    base::*,
    guest::{dx::DxDrawState, wire::VertexBuffer},
};
use std::ptr;

/// What a draw submits beside its context and command words.
pub struct Submission<'a> {
    /// The record with the draw's own part filled: its target, programs,
    /// vertices and raster state. The context's bound state completes it.
    pub draw: ThufurDraw,
    pub fixed: bool,
    pub textures: u32,
    pub transformed: bool,
    pub fetch: Option<&'a ThufurVertexFetch>,
}

impl Context {
    /// The slot a draw's depth or stencil attachment names, bound or not.
    pub fn attachment_slot(&self, depth: bool, stencil: bool) -> u32 {
        if depth {
            self.depth_target.wrapping_sub(1)
        } else if stencil {
            self.stencil_target.wrapping_sub(1)
        } else {
            u32::MAX
        }
    }
}

impl State {
    /// Submits a draw to the backend: what the backend made of it, or `None`
    /// to run its command again.
    pub fn draw_submit(
        &mut self,
        c: &mut Context,
        w: &[u32],
        submission: Submission,
    ) -> R<Option<Status>> {
        let mut draw = submission.draw;
        if c.kind == ContextKind::Dx {
            self.dx_sm5_raster(c.guest_id, &mut draw.raster);
        }
        let (cid, decls) = (w[0], w[1] as usize);
        for (unit, texture) in draw.textures.iter_mut().enumerate() {
            *texture = if submission.textures & 1 << unit == 0 {
                u32::MAX
            } else if c.texture_views[unit] != 0 {
                c.texture_views[unit] - 1
            } else {
                c.texture[unit].wrapping_sub(1)
            };
        }
        let inputs = draw.attribute_count as usize;
        for (i, slot) in draw.slots.iter_mut().enumerate().take(inputs) {
            *slot = if submission.fixed {
                match i {
                    0 => 0,
                    5 => 176,
                    i => 80 + i as u32 - 1,
                }
            } else if i == decls {
                176
            } else {
                let d = &w[3 + i * 9..];
                if submission.transformed && d[2] == 9 {
                    0
                } else {
                    d[2] * 16 + d[3]
                }
            };
        }
        (draw.blend, draw.alpha_test, draw.dither) = (c.blend, c.alpha_test, c.dither.into());
        draw.depth_stencil = c.depth_stencil;
        let depth = &mut draw.depth_stencil;
        if c.kind != ContextKind::Dx {
            depth.back_reference = depth.reference;
            (depth.back_read_mask, depth.back_write_mask) = (depth.read_mask, depth.write_mask);
        }
        // DX tests pass while their view has no stencil plane; the bound
        // state stays so a later view restores the requested tests.
        if c.kind == ContextKind::Dx && c.stencil_target == 0 {
            (depth.stencil_enable, depth.two_sided) = (0, 0);
        }
        let stencil = depth.stencil_enable != 0 || depth.two_sided != 0;
        if c.depth_target == 0 && c.stencil_target == 0 && !stencil {
            (depth.depth_enable, depth.depth_write) = (0, 0);
        }
        let depth_enable = depth.depth_enable != 0;
        draw.depth_attachment = c.attachment_slot(depth_enable, stencil);
        let empty = draw.raster.width == 0 || draw.raster.height == 0;
        if self.packed_attachment(c, depth_enable, stencil).is_none()
            && !(empty && c.depth_target == 0 && c.stencil_target == 0)
        {
            return Err(c"D24S8 draw attachments missing or distinct");
        }
        // Every unit takes its own sampler. Unit zero's addressing and
        // magnification fall back to D3D's defaults where unset, and the
        // fixed pipeline's texture wrapping turns the first two units'
        // addressing to wrap on the axes it names.
        draw.samplers = std::array::from_fn(|unit| c.sampler(unit as u32));
        let or = |value: u32, default: u32| if value == 0 { default } else { value };
        let unit = &mut draw.samplers[0];
        (unit.u, unit.v, unit.mag) = (or(unit.u, 3), or(unit.v, 3), or(unit.mag, 1));
        if submission.fixed {
            for (stage, unit) in draw.samplers[..2].iter_mut().enumerate() {
                let wrap = c.fixed_wrap(stage as u32, submission.transformed);
                if wrap & 1 != 0 {
                    unit.u = 1;
                }
                if wrap & 2 != 0 {
                    unit.v = 1;
                }
            }
        }
        let (count, cull, winding) = (
            draw.vertex_count,
            draw.raster.cull_face,
            draw.raster.front_winding,
        );
        let attachment = draw.depth_attachment;
        let dx = if c.kind == ContextKind::Dx {
            self.dx_draw_state(c.guest_id)
        } else {
            None
        };
        let geometry = dx.is_some_and(|dx| {
            dx.geometry_shader != u32::MAX
                || dx.vertex_writes
                || dx.stream_output != u32::MAX
                || dx.topology >= 7
                || self.auto_draw
        });
        let status = if submission.fetch.is_some() || geometry {
            match self.geometry_submit(c, w, draw, dx, submission.fetch)? {
                Some(status) => status,
                None => return Ok(None),
            }
        } else if self.command_active && self.batch_active {
            let status = self.async_ops().draw(
                &draw,
                crate::svga::command_buffers::command_buffer_wake,
                self.wake_data(),
            );
            let Some(status) = status else {
                return Ok(None);
            };
            if status == Status::Pending {
                (self.draw_pending, self.command_waiting) = (true, true);
            }
            status
        } else {
            self.renderer().draw(&draw)
        };
        trace_vmware_3d_mesh_draw(cid, cull, winding, count, status.code());
        let attachment = self.surface_guest(attachment).unwrap_or(u32::MAX);
        let (depth, stencil) = (depth_enable.into(), stencil.into());
        trace_vmware_3d_packed_draw(cid, attachment, depth, stencil, status.code());
        Ok(Some(status))
    }

    /// Submits a draw with geometry the GPU produces or fetches, as
    /// `draw_submit` does.
    fn geometry_submit(
        &mut self,
        c: &Context,
        w: &[u32],
        draw: ThufurDraw,
        dx: Option<DxDrawState>,
        fetch: Option<&ThufurVertexFetch>,
    ) -> R<Option<Status>> {
        let decls = w[1] as usize;
        let mut geometry = ThufurGeometryDraw {
            draw,
            fetch: fetch.map_or(ptr::null(), ptr::from_ref),
            root: self.d3d12_block(w[0], false),
            ..ThufurGeometryDraw::zeroed()
        };
        let lease = ThufurPipelineLease {
            context: w[0],
            slot: dx.map_or(u32::MAX, |dx| dx.pipeline_slot),
            ..ThufurPipelineLease::zeroed()
        };
        geometry.pipeline = if !self.pipeline_preparing.is_null() {
            self.pipeline_preparing
        } else if lease.slot != u32::MAX {
            &lease
        } else {
            ptr::null()
        };
        self.dx_geometry_state(c.guest_id, &mut geometry)?;
        self.dx_sm5_graphics(c.guest_id, &mut geometry)?;
        let dx = dx.unwrap_or(DxDrawState {
            geometry_shader: u32::MAX,
            stream_output: u32::MAX,
            vertex_writes: false,
            topology: 0,
            pipeline_slot: u32::MAX,
            auto_buffer: VertexBuffer {
                buffer: u32::MAX,
                stride: 0,
                offset: 0,
            },
            stream_targets: [u32::MAX; 4],
        });
        if let Some(fetch) = fetch {
            let source = self.surface_slot(dx.auto_buffer.buffer);
            if self.auto_draw {
                geometry.auto_buffer =
                    source.map_or(ptr::null_mut(), |slot| self.buffer(slot).native());
                geometry.auto_stride = dx.auto_buffer.stride;
            }
            geometry.auto_offset = dx.auto_buffer.offset;
            for (j, decl) in w[3..3 + decls * 9].as_chunks::<9>().0.iter().enumerate() {
                geometry.vertex_formats[j] = decl[0];
                geometry.vertex_offsets[j] = decl[5];
                geometry.vertex_strides[j] = decl[6];
                geometry.vertex_rates[j] = fetch.rates[j];
                if decl[4] == u32::MAX {
                    continue;
                }
                self.stream_buffer(decl[4])?;
                (geometry.vertex_buffers[j], geometry.vertex_lengths[j]) =
                    (self.buffer(decl[4]).native(), self.surface(decl[4]).width);
            }
        }
        let status = match (self.command_active && self.batch_active).then(|| self.async_geometry())
        {
            Some(async_geometry) => {
                let data = self.wake_data();
                let status = async_geometry.draw(
                    &geometry,
                    crate::svga::command_buffers::command_buffer_wake,
                    data,
                );
                let Some(status) = status else {
                    return Ok(None);
                };
                if status == Status::Pending {
                    (self.draw_pending, self.command_waiting) = (true, true);
                }
                status
            }
            None => Status::of(self.geometry().draw(&geometry)),
        };
        if self.pipeline_preparing.is_null()
            && !status.failed()
            && (geometry.capture != 0 || fetch.is_some())
        {
            self.stream_pending = true;
            self.stream_written |= geometry.capture != 0;
            let user = self.stream_generation + 1;
            if fetch.is_some() {
                let buffers = w[3..3 + decls * 9]
                    .as_chunks::<9>()
                    .0
                    .iter()
                    .map(|decl| decl[4]);
                for slot in buffers.filter(|&slot| slot != u32::MAX) {
                    self.surface_mut(slot).stream_user = user;
                }
                if !geometry.auto_buffer.is_null()
                    && let Some(slot) = self.surface_lookup(dx.auto_buffer.buffer)
                {
                    self.surface_mut(slot).stream_user = user;
                }
                let index = w[3 + decls * 9 + 2];
                if index != u32::MAX {
                    self.surface_mut(index).stream_user = user;
                }
            }
            for (j, &target) in dx.stream_targets.iter().enumerate() {
                // D3D12 targets are runs of windows, which no surface tracks.
                if geometry.stream_targets.mask & 1 << j == 0 || target == u32::MAX {
                    continue;
                }
                let slot = self.surface_slot(target).unwrap_or(u32::MAX);
                self.surface_mut(slot).stream_user = user;
                self.content_written(slot);
                self.command_surface_write(slot);
            }
        }
        Ok(Some(status))
    }
}
