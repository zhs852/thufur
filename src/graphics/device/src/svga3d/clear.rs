use crate::base::*;
use thufur_svga::state::clear;

const SRGB_GAMMA: u32 = 0x400c_cccd;

impl State {
    pub fn clear_execute(&mut self, c: &Context, w: &[u32]) -> R {
        let (colors, primary) = self.color_views(c)?;
        let mrt = c.color_targets.iter().any(|&target| target != 0);
        let primary = primary.map(|index| colors[index as usize]);
        let sid = primary.map_or(u32::MAX, |view| view.surface);
        let level = primary.map_or(0, |view| view.level);
        let target = self.color_surface(sid).then(|| *self.surface(sid));
        let size = |surface: Option<Surface>, level: u32| {
            surface.map_or([0, 0], |surface| {
                [
                    (surface.width >> level).max(1),
                    (surface.height >> level).max(1),
                ]
            })
        };
        let mut attachment_size = [0, 0];
        let (depth_bit, stencil_bit) = (
            w.get(1).is_some_and(|f| f & 2 != 0),
            w.get(1).is_some_and(|f| f & 4 != 0),
        );
        let attachment = if depth_bit {
            c.depth_target.wrapping_sub(1)
        } else if stencil_bit {
            c.stencil_target.wrapping_sub(1)
        } else {
            u32::MAX
        };
        let (mut depth_face, mut depth_level) = (0, 0);
        if w.len() >= 5
            && (depth_bit || stencil_bit)
            && self.packed_attachment(c, depth_bit, stencil_bit).is_some()
        {
            (depth_face, depth_level) = if depth_bit {
                (c.depth_face, c.depth_level)
            } else {
                (c.stencil_face, c.stencil_level)
            };
            attachment_size = size(Some(*self.surface(attachment)), depth_level);
        }
        let plan = clear(size(target, level), attachment_size, w)?;
        let rectangles: Vec<_> = w[5..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[x, y, width, height]| ThufurClearRect {
                x,
                y,
                width,
                height,
            })
            .collect();
        let input = ThufurDepthStencilClear {
            color: if plan.flags & 1 != 0 { sid } else { u32::MAX },
            attachment,
            flags: plan.flags,
            argb: w[2],
            stencil: if plan.flags & 4 != 0 { plan.stencil } else { 0 },
            depth: if plan.flags & 2 != 0 { plan.depth } else { 0.0 },
            rectangle_count: plan.rectangles,
            rectangles: rectangles.as_ptr(),
            color_face: primary.map_or(0, |view| view.face),
            color_level: level,
            depth_face,
            depth_level,
            color_srgb: u32::from(
                plan.flags & 1 != 0
                    && w[1] & 8 == 0
                    && target.is_some()
                    && c.output_gamma == SRGB_GAMMA,
            ),
        };
        let cleared = if mrt {
            self.targets()
                .clear_group(&ThufurTargetClear { input, colors })
        } else {
            self.depth_stencil().clear(&input)
        };
        if !cleared {
            return Err(c"depth/stencil clear backend failed");
        }
        if attachment < self.surface_capacity() {
            self.command_surface_write(attachment);
        }
        if plan.flags & 1 != 0 {
            for view in colors.iter().filter(|view| view.surface != u32::MAX) {
                self.command_surface_write(view.surface);
                let surface = self.surface_mut(view.surface);
                if view.level == 0 && surface.autogen_filter != 0 {
                    surface.autogen_dirty = true;
                }
            }
        }
        let guest = self.surface_guest(attachment).unwrap_or(u32::MAX);
        trace_vmware_3d_packed_clear(c.guest_id, guest, plan.flags, plan.rectangles);
        Ok(())
    }
}
