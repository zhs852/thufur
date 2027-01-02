use super::*;

impl State {
    fn uav_readback(&mut self, cid: u32, mob: u32) -> bool {
        let Some(table) = self.uav_table(cid).map(|table| table.to_vec()) else {
            return false;
        };
        self.writable_mob(mob)
            && self.mob_check(mob, 0, table.len() as u64, true)
            && self.mob_write(mob, 0, &table)
    }

    pub fn dx_uav_table_command(&mut self, cid: u32, cmd: u32, w: &[u32]) -> R {
        let readback = cmd == SVGA_3D_CMD_DX_READBACK_COTABLE;
        let copy = cmd == SVGA_3D_CMD_DX_COPY_COTABLE_INTO_MOB;
        let grow = cmd == SVGA_3D_CMD_DX_GROW_COTABLE;
        let wanted = match (readback, copy) {
            (true, _) => 2,
            (_, true) => 3,
            _ => 4,
        };
        if w.len() != wanted || !self.native() {
            return Err(c"invalid native UAV table command");
        }
        if self.sm5_init().is_none() {
            return Err(c"native UAV backend is unavailable");
        }
        if (readback || copy || grow) && self.sm5_live().read_counters(cid).is_err() {
            return Err(c"UAV counter readback failed");
        }
        let held = self.uav_table(cid).map(|table| table.len() as u32);
        let binding = self.dx(cid).state.cotables[DxUav::TABLE as usize];
        if readback || copy {
            let mob = if copy { w[2] } else { binding };
            return if self.uav_readback(cid, mob) {
                Ok(())
            } else {
                Err(c"UAV table readback range is unavailable")
            };
        }
        let (mob, valid) = (w[1], w[3]);
        if mob != INVALID && !self.writable_mob(mob) {
            return Err(c"UAV table backing is not writable");
        }
        let bytes = match mob {
            INVALID => 0,
            mob => self.mob(mob).map_or(u32::MAX, |mob| mob.bytes),
        };
        let held_bytes = held.unwrap_or(0);
        if bytes > VMSVGA_OTABLE_MAX_BYTES
            || bytes % UAV_ENTRY != 0
            || valid > bytes
            || valid % UAV_ENTRY != 0
            || (grow && (held.is_none() || bytes < held_bytes || valid > held_bytes))
            || self.dx_table_bytes() - u64::from(held_bytes) + u64::from(bytes)
                > VMSVGA_DX_TABLE_BUDGET.into()
        {
            return Err(c"invalid UAV table extent, growth or budget");
        }
        if !grow && held.is_some() && (bytes == 0 || valid != 0) {
            let published =
                self.sm5_live().read_counters(cid).is_ok() && self.uav_readback(cid, binding);
            if !published {
                return Err(c"previous UAV table readback failed");
            }
        }
        if bytes == 0 {
            if self.sm5_live().replace_uav_table(cid, Vec::new()).is_err() {
                return Err(c"UAV table release failed");
            }
            self.dx_mut(cid).state.cotables[DxUav::TABLE as usize] = INVALID;
            return Ok(());
        }
        let mut data = vec![0; bytes as usize];
        if grow {
            data[..valid as usize].copy_from_slice(&self.uav_table(cid).unwrap()[..valid as usize]);
        } else if valid != 0 && !self.mob_read(mob, 0, &mut data[..valid as usize]) {
            return Err(c"UAV table input range is unavailable");
        }
        if !self.mob_check(mob, 0, bytes.into(), true)
            || !self.mob_write(mob, 0, &data)
            || self.sm5_live().replace_uav_table(cid, data).is_err()
        {
            return Err(c"UAV table publication failed");
        }
        self.dx_mut(cid).state.cotables[DxUav::TABLE as usize] = mob;
        Ok(())
    }

    pub fn dx_counter_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let reset = cmd == SVGA_3D_CMD_DX_SET_STRUCTURE_COUNT;
        if w.len() != if reset { 2 } else { 3 } || !self.native() {
            return Err(c"invalid native UAV counter command");
        }
        let cid = self.selected_dx();
        let view = self
            .dx_exists(cid)
            .then(|| self.dx_entry::<DxUav>(cid, w[0]))
            .flatten();
        let flags = view.map_or(0, |view| view.view.range[2]);
        let view = view.filter(|view| {
            view.view.format == 0
                && view.view.is_buffer()
                && matches!(flags, COUNTER_APPEND | COUNTER_ORDERED)
        });
        let Some(view) = view else {
            return Err(c"UAV has no structured buffer counter");
        };
        let surface = self.entry::<SurfaceEntry>(view.view.resource);
        let Some(surface) = surface.filter(|_| self.surface_lookup(view.view.resource).is_some())
        else {
            return Err(c"UAV counter resource is unavailable");
        };
        let counter = if flags == COUNTER_ORDERED {
            Counter::Ordered
        } else {
            Counter::Append
        };
        let stride = surface.buffer_stride.into();
        guest::buffer_view(surface.head(), view.head(), stride, 0, counter, true)?;
        if self.sm5_init().is_none() {
            return Err(c"native UAV backend is unavailable");
        }
        if reset {
            if self.sm5_live().reset_counter(cid, w[0], w[1]).is_err() {
                return Err(c"UAV counter reset failed");
            }
        } else {
            let (target, offset) = (w[1], w[2]);
            // The GPU never writes a dynamic buffer.
            let slot = self.slot_of(target).filter(|&slot| {
                let surface = *self.surface(slot);
                surface.format == SVGA3D_BUFFER
                    && !self.surface_dynamic(slot)
                    && offset & 3 == 0
                    && u64::from(offset) + 4 <= surface.width.into()
            });
            let Some(slot) = slot.filter(|_| self.writable_surface(target)) else {
                return Err(c"UAV counter copy destination is unavailable");
            };
            self.stream_ready(slot)?;
            let buffer = self.buffer(slot).native();
            if self
                .sm5_live()
                .copy_counter(cid, w[0], buffer, offset)
                .is_err()
            {
                return Err(c"UAV counter copy failed");
            }
            self.command_surface_use(slot);
            self.command_surface_write(slot);
            self.surface_changed(slot);
        }
        self.stream_pending = true;
        self.stream_written = true;
        Ok(())
    }

    pub fn dx_uav_clear(&mut self, cmd: u32, w: &[u32]) -> R {
        let clear_view = cmd == THUFUR_EXT_CLEAR_VIEW;
        let header = THUFUR_EXT_CLEAR_HEADER_WORDS as usize;
        let valid = if clear_view {
            w.len() >= header
                && matches!(
                    w[0],
                    4 | crate::guest::dx::clear::UAV_CLEAR_UINT
                        | crate::guest::dx::clear::UAV_CLEAR_FLOAT
                )
        } else {
            w.len() == 5
        };
        if !self.native() || !valid {
            return Err(c"invalid native UAV clear command");
        }
        let cid = self.selected_dx();
        let id = w[usize::from(clear_view)];
        let view = self
            .dx_exists(cid)
            .then(|| self.dx_entry::<DxUav>(cid, id))
            .flatten();
        let Some(view) = view.filter(|view| self.writable_surface(view.view.resource)) else {
            return Err(c"UAV clear view is undefined or not writable");
        };
        let sid = view.view.resource;
        let slot = self.slot_of(sid);
        let surface = self
            .entry::<SurfaceEntry>(sid)
            .map(|entry| *entry.head())
            .or_else(|| self.d3d12_surface_head(sid));
        let (Some(slot), Some(surface)) = (slot, surface) else {
            return Err(c"UAV clear resource is unavailable");
        };
        let raw = clear_view && w[0] != 4;
        let values: [u32; 4] = if raw {
            [w[2], w[3], w[4], w[5]]
        } else if clear_view {
            [0; 4]
        } else {
            [w[1], w[2], w[3], w[4]]
        };
        let floating = cmd == SVGA_3D_CMD_DX_CLEAR_UA_VIEW_FLOAT
            || raw && w[0] == crate::guest::dx::clear::UAV_CLEAR_FLOAT;
        let mut plan = guest::uav_clear(&surface, view.head(), values, floating)?;
        let rects = if clear_view {
            if !raw && view.view.dimension == VIEW_3D {
                return Err(c"ClearView does not support volume UAVs");
            }
            let image = self.surface(slot);
            let (width, height) = if plan.buffer != 0 {
                (plan.count, 1)
            } else {
                (
                    (image.width >> plan.level).max(1),
                    (image.height >> plan.level).max(1),
                )
            };
            if !clear::valid(w, width, height) {
                return Err(c"invalid UAV ClearView rectangles");
            }
            if !raw {
                let color: [f32; 4] = std::array::from_fn(|i| f32::from_bits(w[2 + i]));
                let format = match view.view.format {
                    0 | 75 => 77,
                    format => device_storage_format(format),
                };
                match pixels::clear::texel(color, format, false) {
                    Some((pixel, unit)) if unit as u32 == plan.unit => plan.pixel = pixel,
                    _ => return Err(c"ClearView UAV format is unsupported"),
                }
            }
            crate::guest::dx::clear::clear_rects(w)
        } else {
            Vec::new()
        };
        let skip = self.dx_predicated(cid);
        if skip || self.command_waiting || self.batch_failed {
            return Ok(());
        }
        let pixel = &plan.pixel[..plan.unit as usize];
        if plan.buffer != 0 {
            self.stream_ready(slot)?;
            if !self.clear_buffer_elements(slot, (plan.first, plan.count), pixel, &rects) {
                return Err(c"UAV buffer clear failed");
            }
        } else if !self.clear_image(slot, (plan.level, plan.first, plan.count), pixel, &rects) {
            return Err(c"UAV image clear failed");
        }
        self.autogen_stale(slot, plan.level);
        self.command_surface_write(slot);
        Ok(())
    }
}
