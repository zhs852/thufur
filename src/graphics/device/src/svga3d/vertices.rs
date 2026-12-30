use crate::base::*;
use thufur_svga::lighting;
use thufur_svga::{
    draw, staging,
    vertex::{self, Batch, Coordinates, Report},
};

pub struct Expansion<'a> {
    pub decls: usize,
    pub ranges: usize,
    pub count: u32,
    pub inputs: u32,
    pub first: u32,
    pub fixed: bool,
    pub sampled: bool,
    pub transformed: bool,
    pub lit: bool,
    pub positiont_color: bool,
    pub divisors: bool,
    pub generated_normal: bool,
    pub sampled_mask: u32,
    pub attributes: &'a mut [[f32; 4]],
    pub points: &'a mut [[f32; 4]],
}

impl State {
    fn vertex_flags(&self, c: &Context, w: &[u32], e: &Expansion) -> u32 {
        let flag = |set: bool, flag: u32| if set { flag } else { 0 };
        let legacy_fog = c.bound[1] != 0
            && self.shader.pixel_profiles[c.bound[1] as usize - 1] as u32 & THUFUR_PIXEL_LEGACY_FOG
                != 0;
        let dx = c.kind == ContextKind::Dx;
        let range = &w[3 + e.decls * 9..];
        flag(
            e.fixed && c.fill_mode.contains(&1),
            THUFUR_VERTEX_POLYGON_POINTS,
        ) | flag(e.fixed, THUFUR_VERTEX_FIXED | THUFUR_VERTEX_COORDINATES)
            | flag(e.sampled, THUFUR_VERTEX_SAMPLED)
            | flag(e.transformed, THUFUR_VERTEX_TRANSFORMED)
            | flag(e.lit, THUFUR_VERTEX_LIT)
            | flag(
                c.fog.enabled != 0 && (e.fixed || e.transformed && legacy_fog),
                THUFUR_VERTEX_FOG,
            )
            | flag(c.texture_transform[0] != 0, THUFUR_VERTEX_TEXTURE)
            | flag(e.positiont_color, THUFUR_VERTEX_UNIT_POSITIONT)
            | flag(e.fixed && c.fixed_specular(), THUFUR_VERTEX_SPECULAR)
            | flag(c.local_viewer, THUFUR_VERTEX_LOCAL_VIEWER)
            | flag(e.generated_normal, THUFUR_VERTEX_GENERATED_NORMAL)
            | flag(
                e.fixed && !e.transformed && c.indexed_blend != 0,
                THUFUR_VERTEX_INDEXED_BLEND,
            )
            | flag(e.divisors, THUFUR_VERTEX_DIVISORS)
            | flag(c.clip_disabled != 0, THUFUR_VERTEX_CLIP_DISABLED)
            | flag(dx, THUFUR_VERTEX_DX_INPUTS)
            | flag(
                dx && e.ranges == 1 && range[2] == u32::MAX && range[4] != 0,
                THUFUR_VERTEX_ZERO_INDEX,
            )
    }

    fn vertex_buffer(&self, slot: u32) -> Option<&[u8]> {
        self.surfaces.get(slot as usize)?.buffer_bytes()
    }

    pub fn draw_vertices(
        &mut self,
        c: &Context,
        w: &[u32],
        e: Expansion,
        lighting: &lighting::Prepared,
    ) -> R<u32> {
        if self.auto_draw {
            return Ok(0);
        }
        if !self.stream_read_sync() {
            return Err(c"stream-output vertex synchronization failed");
        }
        let flags = self.vertex_flags(c, w, &e);
        let layout = c"invalid vertex batch layout";
        let declarations: &[[u32; 9]] = w.get(3..3 + e.decls * 9).ok_or(layout)?.as_chunks().0;
        let ranges_start = 3 + e.decls * 9;
        let ranges: &[[u32; 7]] = w
            .get(ranges_start..ranges_start + e.ranges * 7)
            .ok_or(layout)?
            .as_chunks()
            .0;
        let divisors_start = ranges_start + e.ranges * 7;
        let divisors = if e.divisors {
            w.get(divisors_start..divisors_start + e.decls)
                .ok_or(layout)?
        } else {
            &[]
        };
        let dx = c.kind == ContextKind::Dx;
        let mut buffers: Vec<&[u8]> = vec![&[]; e.decls + e.ranges];
        for (buffer, d) in buffers.iter_mut().zip(declarations) {
            if d[0] == THUFUR_VERTEX_ID || dx && d[4] == u32::MAX {
                continue;
            }
            *buffer = self
                .vertex_buffer(d[4])
                .ok_or(c"vertex buffer surface is not defined")?;
        }
        for (buffer, r) in buffers[e.decls..].iter_mut().zip(ranges) {
            if r[2] != u32::MAX {
                *buffer = self
                    .vertex_buffer(r[2])
                    .ok_or(c"index buffer surface is not defined")?;
            }
        }
        let coordinates = Coordinates {
            index: c.coordinate_index,
            generation: c.coordinate_generation,
            transform: c.texture_transform,
            matrix: c.texture_matrix,
            wrap: std::array::from_fn(|stage| c.fixed_wrap(stage as u32, e.transformed)),
            sampled: e.sampled_mask,
        };
        let mut inactive = 0;
        if !e.fixed && !e.transformed && c.bound[0] != 0 {
            let shader = u32::from(c.bound[0]) - 1;
            if self.shader_tokens(0, shader).is_none() {
                return Err(c"vertex shader bytecode is not defined");
            }
            let used = &self.shader.vertex_inputs[shader as usize];
            for (i, d) in declarations.iter().enumerate() {
                let semantic = d[2] * 16 + d[3];
                inactive |=
                    u32::from(used[semantic as usize / 32] & 1 << (semantic % 32) == 0) << i;
            }
        }
        let valid = flags <= 262_143
            && (1..=draw::VERTICES).contains(&e.count)
            && (1..=draw::ATTRIBUTES as u32).contains(&e.inputs)
            && (1..=draw::ATTRIBUTES).contains(&e.decls)
            && inactive.checked_shr(e.decls as u32).unwrap_or(0) == 0
            && (1..=draw::RANGES).contains(&e.ranges);
        if !valid {
            return Err(layout);
        }
        let batch = Batch {
            flags,
            blend: if e.fixed && !e.transformed {
                c.vertex_blend
            } else {
                0
            },
            tween_factor: f32::from_bits(c.tween_factor),
            inputs: e.inputs as usize,
            inactive,
            first: e.first,
            declarations,
            ranges,
            divisors,
            buffers: &buffers,
            viewport: &c.viewport,
            transforms: &c.transforms,
            texture: &c.texture_matrix[0],
            material: &c.material,
            back_material: &c.back_material,
            winding: c.front_winding,
            lighting: (flags & (THUFUR_VERTEX_LIT | THUFUR_VERTEX_GENERATED_NORMAL) != 0)
                .then_some((&c.lighting, lighting)),
            coordinates: e.fixed.then_some(&coordinates),
            points: &c.points,
            fog: (flags & THUFUR_VERTEX_FOG != 0).then_some(&c.fog),
        };
        let mut report = Report {
            declaration: u32::MAX,
            ..Report::default()
        };
        let expanded = staging::expand_vertices(&batch, e.attributes, e.points, &mut report);
        if report.positiont != 0 {
            let [x, y, z, rhw] = report.bits;
            trace_vmware_3d_positiont_input(w[0], report.positiont_index, x, y, z, rhw);
        }
        if let Some(d) = declarations.get(report.declaration as usize) {
            let (guest, width) = self
                .surface_at(d[4])
                .map_or((u32::MAX, 0), |b| (b.guest_id, b.width));
            self.stat_errors += 1;
            let size = vertex::size(d[0]);
            trace_vmware_3d_array_error(
                guest,
                d[0],
                report.index,
                d[5],
                d[6],
                width,
                size,
                c"range",
            );
        }
        expanded?;
        for r in ranges.iter().filter(|r| r[0] == 5) {
            trace_vmware_3d_strip_triangle(w[0], 0, 0, 1, 2);
            if r[1] > 1 {
                trace_vmware_3d_strip_triangle(w[0], 1, 2, 1, 3);
            }
        }
        Ok(report.reused)
    }
}
