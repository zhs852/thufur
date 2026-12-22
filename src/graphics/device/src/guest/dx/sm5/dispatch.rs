//! Compute dispatches and the arguments indirect draws and dispatches read.
use super::*;

impl State {
    fn indirect_arguments(&mut self, sid: u32, offset: u32, words: u32) -> R<u32> {
        let entry = self.entry::<SurfaceEntry>(sid);
        let slot = self.slot_of(sid).filter(|&slot| {
            self.surface(slot).gpu_only && offset & 3 == 0
                || entry.is_some_and(|entry| guest::indirect_arguments(entry.head(), offset, words))
        });
        let Some(slot) = slot else {
            return Err(c"invalid indirect dispatch argument buffer");
        };
        self.stream_ready(slot)?;
        Ok(slot)
    }

    pub fn dx_dispatch(&mut self, cmd: u32, w: &[u32]) -> R {
        self.dx_dispatch_counted(cmd, w, None)
    }

    /// A dispatch; an indirect one with `count`, an ExecuteIndirect count's
    /// surface, offset and this command's index, runs only while the index
    /// is under the count, which the GPU reads.
    pub fn dx_dispatch_counted(&mut self, cmd: u32, w: &[u32], count: Option<[u32; 3]>) -> R {
        let indirect = cmd == SVGA_3D_CMD_DX_DISPATCH_INDIRECT;
        let valid = if indirect {
            w.len() == 2
        } else {
            w.len() == 3 && w.iter().all(|&groups| groups <= 65535)
        };
        if !valid || !self.native() {
            return Err(c"invalid native compute dispatch");
        }
        let cid = self.selected_dx();
        if !self.dx_exists(cid) {
            return Err(c"CS dispatch requires a selected DX context");
        }
        let id = self.dx(cid).state.stages[COMPUTE as usize].shader;
        if id == INVALID {
            return Ok(());
        }
        self.dx_shader_set(cid, COMPUTE, id)?;
        if self.command_waiting {
            return Ok(());
        }
        let Some(plan) = self.shader_plan(cid, id, COMPUTE) else {
            return Err(c"CS shader is not resident");
        };
        // Constant readback may drain earlier writers and advance the stream
        // generation. Prepare buffers afterward so their upcoming uses belong
        // to the new batch.
        let constants = self.stage_constants(cid, COMPUTE, &plan)?;
        let images = self.image_views(cid, COMPUTE, &Self::plan_bindings(&plan))?;
        let storage = self.stage_storage(cid, COMPUTE, &plan, &images)?;
        if self.dx_predicated(cid) {
            return Ok(());
        }
        let arguments = if indirect {
            Some(self.indirect_arguments(w[0], w[1], 3)?)
        } else {
            None
        };
        let counted = match count {
            Some([sid, offset, _]) if indirect => Some(self.indirect_arguments(sid, offset, 1)?),
            Some(_) => return Err(c"a direct dispatch takes no count"),
            None => None,
        };
        let mut dispatch = ThufurSM5Dispatch::zeroed();
        dispatch.shader = plan.handle;
        dispatch.groups = if indirect { [0; 3] } else { [w[0], w[1], w[2]] };
        dispatch.arguments = arguments.map_or(ptr::null_mut(), |slot| self.buffer(slot).native());
        dispatch.argument_offset = if indirect { w[1] } else { 0 };
        dispatch.root = self.d3d12_block(cid, true);
        if let (Some(slot), Some([_, offset, index])) = (counted, count) {
            dispatch.count = self.buffer(slot).native();
            dispatch.count_offset = offset;
            dispatch.count_index = index;
        }
        dispatch.memory_count = plan.storage_count;
        dispatch.memory = storage.memory.as_ptr();
        dispatch.constants = constants.as_ptr().cast();
        dispatch.constant_count = plan.constant_count;
        dispatch.resource_count = plan.resource_count;
        dispatch.resources = images.resources.as_ptr();
        dispatch.samplers = images.samplers.as_ptr();
        let sm5 = self.sm5().expect("the compute shader is resident");
        dispatch.classes = sm5.classes(cid, COMPUTE);
        let Some(context) = self.dx_slot(cid) else {
            return Err(c"CS query context is unavailable");
        };
        self.dx_query_select(context, true)?;
        let pipeline = self.dx(cid).pipeline_slot;
        let pipelines = (pipeline != u32::MAX).then(|| self.pipelines());
        let mut status = pipelines.map_or(0, |api| api.select(cid, pipeline));
        if status == 0 {
            let sm5 = self.sm5().expect("the compute shader is resident");
            status = sm5.dispatch(&dispatch).err().unwrap_or(0);
        }
        if let Some(pipelines) = pipelines {
            pipelines.select(u32::MAX, u32::MAX);
        }
        let deselected = self.dx_query_select(context, false);
        if status > 0 {
            self.command_waiting = true;
            return deselected;
        }
        if status != 0 {
            return Err(c"CS backend rejected dispatch; buffers retained");
        }
        deselected?;
        if indirect || w.iter().all(|&groups| groups != 0) {
            for slot in arguments.into_iter().chain(counted) {
                self.command_surface_use(slot);
            }
            let resources = &plan.resources[..plan.resource_count as usize];
            self.images_used(&images, resources, true);
            for (i, binding) in plan.storage[..plan.storage_count as usize]
                .iter()
                .enumerate()
            {
                let slot = storage.slots[i];
                if slot == u32::MAX {
                    continue;
                }
                self.command_surface_use(slot);
                self.stream_pending = true;
                if writable(binding.index) {
                    self.stream_written = true;
                    self.surface_changed(slot);
                    self.command_surface_write(slot);
                }
            }
        }
        Ok(())
    }

    pub fn dx_indirect_draw_plan(
        &mut self,
        cmd: u32,
        w: &[u32],
        plan: &mut ThufurIndirectDrawPlan,
    ) -> R {
        if w.len() != 2 || !self.native() {
            return Err(c"invalid native indirect draw command");
        }
        let cid = self.selected_dx();
        let indexed = cmd == SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED_INDIRECT;
        let entry = self.entry::<SurfaceEntry>(w[0]);
        let slot = self.slot_of(w[0]).filter(|&slot| {
            self.dx_exists(cid)
                && (self.surface(slot).gpu_only && w[1] & 3 == 0
                    || entry.is_some_and(|e| {
                        guest::indirect_arguments(e.head(), w[1], if indexed { 5 } else { 4 })
                    }))
        });
        let Some(slot) = slot else {
            return Err(c"invalid indirect draw argument buffer");
        };
        self.stream_ready(slot)?;
        let state = self.dx(cid).state;
        let mut input = ThufurIndirectDrawInput::zeroed();
        input.arguments = self.buffer(slot).native();
        input.argument_offset = w[1];
        input.topology = state.topology;
        input.indexed = indexed.into();
        let mut index_slot = None;
        if indexed {
            let (buffer, format) = (state.index_buffer, state.index_format);
            input.index_width = match (buffer, format) {
                (INVALID, _) | (_, 77) => 4,
                (_, 89) => 2,
                _ => 0,
            };
            if buffer != INVALID {
                input.index_offset = state.index_offset;
                let Some(slot) = self.slot_of(buffer) else {
                    return Err(c"indirect draw index buffer is unavailable");
                };
                self.stream_ready(slot)?;
                input.indices = self.buffer(slot).native();
                index_slot = Some(slot);
            }
        }
        let planned = self.sm5_init().map(|sm5| sm5.indirect_draw(cid, &input));
        let Some(Ok(planned)) = planned else {
            return Err(c"indirect draw arguments, assembly or budget rejected");
        };
        *plan = planned;
        self.command_surface_use(slot);
        if let Some(slot) = index_slot {
            self.command_surface_use(slot);
        }
        Ok(())
    }
}
