use crate::base::*;
use thufur_shader::combiner::{self, FixedState};
use thufur_svga::mips;

const STAGES: usize = 8;

impl Context {
    pub fn fixed_state(&self) -> FixedState {
        let mut stages = [[0; 8]; STAGES];
        for (stage, (combiner, arg0)) in stages
            .iter_mut()
            .zip(self.combiner.iter().zip(&self.combiner_arg0))
        {
            stage[..6].copy_from_slice(combiner);
            stage[6..].copy_from_slice(arg0);
        }
        let mut texture = [0; STAGES];
        texture.copy_from_slice(&self.texture[..STAGES]);
        let mut bump = [[0; 6]; STAGES];
        bump.copy_from_slice(&self.bump[..STAGES]);
        FixedState {
            stages,
            texture,
            coordinate_index: self.coordinate_index,
            transform: self.texture_transform,
            wrap: self.coordinate_wrap,
            bump,
            specular: self.specular.into(),
            fog_enabled: self.fog.enabled,
            fog_mode: self.fog.mode,
        }
    }

    pub fn fixed_constants(&self, output: &mut [[f32; 4]; 58]) {
        combiner::constants(
            &self.fixed_state(),
            self.texture_factor,
            &self.combiner_constant,
            output,
        );
    }

    pub fn fixed_specular(&self) -> bool {
        combiner::fixed_profile(&self.fixed_state(), false).specular != 0
    }

    pub fn fixed_wrap(&self, stage: u32, transformed: bool) -> u32 {
        combiner::fixed_profile(&self.fixed_state(), transformed).wrap[stage as usize]
    }
}

impl State {
    pub fn fixed_shaders(
        &mut self,
        c: &mut Context,
        positiont: bool,
        transformed: bool,
        point_size: bool,
    ) -> bool {
        let programmable = positiont && c.bound[1] != 0;
        let mut sampler_types = 0;
        for (unit, &texture) in c.texture[..STAGES].iter().enumerate() {
            if let Some(surface) = self.surface_at(texture.wrapping_sub(1)) {
                let kind =
                    mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces);
                sampler_types |= (kind as u32 - 2) << (unit * 2);
            }
        }
        let flags = 1
            | u32::from(positiont) << 1
            | u32::from(transformed) << 2
            | u32::from(programmable) << 3
            | u32::from(point_size) << 4;
        let generated = combiner::fixed_programs(&c.fixed_state(), flags, sampler_types);
        if generated.bytes.contains(&0) {
            return false;
        }
        let programs = [&generated.vertex[..], &generated.pixel[..]];
        for stage in 0..2 {
            if stage == 1 && programmable {
                continue;
            }
            let tokens = &programs[stage][..generated.bytes[stage] as usize];
            let held = if positiont {
                c.positiont_slots[stage]
            } else {
                c.fixed_slots[generated.slot as usize][stage]
            };
            let stage_id = stage as u32;
            let slot = match held {
                0 => match self.free_shader_slot(stage_id) {
                    Some(slot) => slot,
                    None => return false,
                },
                held if self.shader_tokens(stage_id, u32::from(held) - 1) == Some(tokens) => {
                    continue;
                }
                held => u32::from(held) - 1,
            };
            let status = self.shader_define(slot, stage_id, tokens);
            trace_vmware_3d_fixed_shader(c.guest_id, stage_id, slot, status.code());
            if status != Status::Done {
                return false;
            }
            let slots = if positiont {
                &mut c.positiont_slots
            } else {
                &mut c.fixed_slots[generated.slot as usize]
            };
            slots[stage] = (slot + 1) as u16;
            self.mark_shader_slot(stage_id, slot, true);
        }
        true
    }
}
