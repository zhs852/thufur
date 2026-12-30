use super::{HULL, writable};
use crate::base::*;
use crate::guest::wire::*;

impl State {
    pub(super) fn dx_tessellation(&mut self, cid: u32, draw: &mut ThufurGeometryDraw) -> R {
        let stages = self.dx(cid).state.stages;
        let ids = [
            stages[HULL as usize].shader,
            stages[HULL as usize + 1].shader,
        ];
        let patch = (11..=42).contains(&draw.topology);
        if ids == [INVALID; 2] {
            return if patch {
                Err(c"DX patch draw requires HS and DS")
            } else {
                Ok(())
            };
        }
        if !self.native() || !patch || ids.contains(&INVALID) {
            return Err(c"DX tessellation requires a native patch draw with HS and DS");
        }
        // Drain both constant banks before preparing any GPU buffer users.
        let mut plans = Vec::new();
        for (i, &id) in ids.iter().enumerate() {
            let stage = HULL + i as u32;
            let Some(plan) = self.shader_plan(cid, id, stage) else {
                return Err(c"DX tessellation shader is not resident");
            };
            let constants = self.stage_constants(cid, stage, &plan)?;
            plans.push((stage, id, plan, constants));
        }
        for (i, (stage, id, plan, constants)) in plans.iter().enumerate() {
            let images = self.image_views(cid, *stage, &Self::plan_bindings(plan))?;
            let storage = self.stage_storage(cid, *stage, plan, &images)?;
            let mut bindings = ThufurTessellationBindings::zeroed();
            bindings.shader = plan.handle;
            bindings.constants = constants.as_ptr().cast();
            bindings.constant_count = plan.constant_count;
            bindings.memory = storage.memory.as_ptr();
            bindings.memory_count = plan.storage_count;
            bindings.resources = images.resources.as_ptr();
            bindings.resource_count = plan.resource_count;
            bindings.samplers = images.samplers.as_ptr();
            let sm5 = self.sm5_live();
            bindings.classes = sm5.classes(cid, *stage);
            draw.tessellation[i] = sm5
                .tessellation_bindings(cid, *stage, *id, &bindings)
                .map_err(|_| c"DX tessellation bindings were rejected")?;
            for &slot in images.slots[..plan.resource_count as usize]
                .iter()
                .filter(|&&slot| slot != u32::MAX)
            {
                self.command_surface_use(slot);
            }
            for (&slot, binding) in storage.slots[..plan.storage_count as usize]
                .iter()
                .zip(&plan.storage)
                .filter(|&(&slot, _)| slot != u32::MAX)
            {
                self.command_surface_use(slot);
                self.stream_pending = true;
                if writable(binding.index) && self.pipeline_preparing.is_null() {
                    self.stream_written = true;
                    self.surface_changed(slot);
                    self.command_surface_write(slot);
                }
            }
        }
        Ok(())
    }
}
