use super::gmr::FRAMEBUFFER;
use crate::{base::*, host::Access};
use thufur_svga::{
    staging,
    transfer::{GmrBlit, GmrFramebuffer, Layout, gmrfb_plan},
};

const BLIT_BYTES: u32 = 28;

impl State {
    fn gmrfb_blit(&mut self, cmd: u32, w: &[u32; 7], fb: &GmrFramebuffer) {
        if let Err(reason) = self.gmrfb_transfer(cmd, w, fb) {
            self.reject(cmd, BLIT_BYTES, reason);
        }
    }

    fn gmrfb_transfer(&mut self, cmd: u32, w: &[u32; 7], fb: &GmrFramebuffer) -> R {
        if !self.enable || !self.screen_objects && self.screen_view(0).is_none() {
            return Err(c"GMR framebuffer blit requires a valid screen mode");
        }
        let readback = cmd == SVGA_CMD_BLIT_SCREEN_TO_GMRFB;
        let origin = if readback || w[6] != u32::MAX {
            self.screen_view(w[6])
                .ok_or(c"undefined GMR framebuffer screen ID")?
        } else {
            ScreenView::zeroed()
        };
        // Check framing without requiring an intersection with an absent
        // screen.
        if !readback {
            let validation = Layout {
                image_depth: 1,
                framebuffer_width: 1,
                framebuffer_height: 1,
                framebuffer_stride: 4,
                ..Layout::zeroed()
            };
            gmrfb_plan(w, fb, &validation, false, [u32::MAX.into(); 2])?;
        }
        let vram = self.host.vram_bytes;
        let (mut total, mut staged_bytes, mut count) = (0u64, 0u64, 0);
        let mut work = 0;
        let mut blits: Vec<(ScreenView, GmrBlit, Vec<u8>)> = Vec::new();
        for id in 0..THUFUR_SCREENS {
            let view = if readback && id != w[6] {
                None
            } else {
                self.screen_view(id)
            };
            let Some(view) = view else {
                continue;
            };
            let translation = [
                i64::from(origin.x) - i64::from(view.x),
                i64::from(origin.y) - i64::from(view.y),
            ];
            let layout = Layout {
                image_depth: 1,
                framebuffer_width: view.width,
                framebuffer_height: view.height,
                framebuffer_stride: view.stride,
                ..Layout::zeroed()
            };
            let plan = gmrfb_plan(w, fb, &layout, readback, translation)?;
            let texels = u64::from(plan.width) * u64::from(plan.height);
            if texels == 0 {
                continue;
            }
            let bytes = u64::from(plan.guest_row_bytes) * u64::from(plan.height);
            let staged = if readback { bytes } else { texels * 4 };
            if staged > vram - staged_bytes {
                return Err(c"GMR framebuffer multi-screen staging budget exceeded");
            }
            (staged_bytes, total, count) = (staged_bytes + staged, total + bytes, count + 1);
            let staging = super::super::svga3d::transfers::zeroed_bytes(staged)
                .ok_or(c"GMR framebuffer blit staging allocation failed")?;
            for row in 0..u64::from(plan.height) {
                let offset = plan.guest_offset + row * u64::from(fb.pitch);
                let check = Access::Check {
                    bytes: plan.guest_row_bytes.into(),
                    write: readback,
                };
                if !self.gmr_io(fb.gmr, offset, check, Some(&mut work)) {
                    return Err(c"GMR framebuffer blit requires bounded writable/readable RAM");
                }
            }
            blits.push((view, plan, staging));
        }
        let mut guest_row = vec![0; THUFUR_SCREEN_DIMENSION as usize * 4];
        for (view, plan, staging) in &mut blits {
            let (row_bytes, width) = (plan.guest_row_bytes as usize, plan.width as usize * 4);
            for row in 0..plan.height as usize {
                let converted = if readback {
                    let at = plan.screen_offset as usize + row * view.stride as usize;
                    let source = &view.pixels()[at..at + width];
                    staging::gmrfb_pixels(
                        source,
                        &mut staging[row * row_bytes..][..row_bytes],
                        fb.format,
                        true,
                    )
                } else {
                    let offset = plan.guest_offset + row as u64 * u64::from(fb.pitch);
                    let guest = &mut guest_row[..row_bytes];
                    if !self.gmr_io(fb.gmr, offset, Access::Read(guest), None) {
                        return Err(c"GMR framebuffer blit read failed");
                    }
                    staging::gmrfb_pixels(
                        guest,
                        &mut staging[row * width..][..width],
                        fb.format,
                        false,
                    )
                };
                if !converted {
                    return Err(c"GMR framebuffer pixel conversion failed");
                }
            }
        }
        for (view, plan, staging) in &mut blits {
            let (row_bytes, width) = (plan.guest_row_bytes as usize, plan.width as usize * 4);
            for row in 0..plan.height as usize {
                if readback {
                    let offset = plan.guest_offset + row as u64 * u64::from(fb.pitch);
                    let data = &staging[row * row_bytes..][..row_bytes];
                    if !self.gmr_io(fb.gmr, offset, Access::Write(data), None) {
                        return Err(c"GMR framebuffer blit write failed");
                    }
                } else {
                    let at = plan.screen_offset as usize + row * view.stride as usize;
                    view.pixels_mut()[at..at + width]
                        .copy_from_slice(&staging[row * width..][..width]);
                }
            }
            if !readback {
                self.screen_changed(view, plan.x, plan.y, plan.width, plan.height);
            }
        }
        let direction = if readback { 2 } else { 1 };
        trace_vmware_3d_transfer(cmd, u32::MAX, fb.gmr, direction, count, total);
        Ok(())
    }

    pub fn gmrfb_command(&mut self, cmd: u32) {
        let words = if cmd == SVGA_CMD_DEFINE_GMRFB { 4 } else { 7 };
        let mut w = [0; 7];
        w[..words]
            .iter_mut()
            .for_each(|word| *word = self.fifo_read());
        let reason = if cmd == SVGA_CMD_DEFINE_GMRFB {
            let fb = GmrFramebuffer {
                gmr: w[0],
                offset: w[1],
                pitch: w[2],
                format: w[3],
            };
            match fb.unit() {
                Ok(_) => {
                    (self.gmrfb, self.gmrfb_defined) = (fb, true);
                    return;
                }
                Err(reason) => reason,
            }
        } else if self.gmrfb_defined {
            let fb = self.gmrfb;
            return self.gmrfb_blit(cmd, &w, &fb);
        } else {
            c"GMR framebuffer is undefined"
        };
        self.reject(cmd, words as u32 * 4, reason);
    }

    pub fn screens_update(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let Some(stride) = self.framebuffer_stride() else {
            return self.reject(
                SVGA_CMD_UPDATE,
                16,
                c"screen UPDATE requires a valid GFB mode",
            );
        };
        let update = thufur_svga::screen::Update {
            x,
            y,
            width,
            height,
        };
        let clipped = update.clipped(self.new_width as u32, self.new_height as u32);
        let (x, y, width, height) = (clipped.x, clipped.y, clipped.width, clipped.height);
        if width == 0 || height == 0 {
            return;
        }
        if !self.screen_objects {
            return self.update_rect(x as i32, y as i32, width as i32, height as i32);
        }
        let fb = GmrFramebuffer {
            gmr: FRAMEBUFFER,
            offset: 0,
            pitch: stride,
            format: 0x1820,
        };
        let words = [x, y, x, y, x + width, y + height, u32::MAX];
        self.gmrfb_blit(SVGA_CMD_UPDATE, &words, &fb);
    }
}
