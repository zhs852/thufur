use super::transfers::zeroed_bytes;
use crate::base::*;
use std::{ffi::CStr, ptr, slice};
use thufur_svga::{
    format, mips, staging,
    transfer::{self, CopyStorage, Layout, Plan, RECTS, ScreenPlan, Stretch},
};

struct Source {
    layout: Layout,
    bgra: Layout,
    conversion: Stretch,
}

impl Source {
    fn bytes(&self) -> u64 {
        u64::from(self.layout.image_width) * u64::from(self.layout.image_height) * 4
    }
}

type Shown = (ScreenView, ScreenPlan);

fn plan_rects(plan: &ScreenPlan) -> &[transfer::Rect] {
    &plan.transfer.rects[..plan.count as usize]
}

fn screen_layout(width: u32, height: u32) -> Layout {
    Layout {
        image_depth: 1,
        image_width: width,
        image_height: height,
        framebuffer_width: 1,
        framebuffer_height: 1,
        framebuffer_stride: 4,
        ..Layout::zeroed()
    }
}

fn on(layout: Layout, view: &ScreenView) -> Layout {
    Layout {
        framebuffer_width: view.width,
        framebuffer_height: view.height,
        framebuffer_stride: view.stride,
        ..layout
    }
}

impl State {
    fn screen_source(
        &self,
        slot: Option<u32>,
        face: u32,
        level: u32,
    ) -> Result<Source, &'static CStr> {
        let undefined = c"screen transfer requires a defined 2D image";
        let slot = slot.ok_or(undefined)?;
        let layout = self
            .image_layout(slot, face, level)
            .filter(|layout| layout.image_depth == 1 && self.surface(slot).samples <= 1)
            .ok_or(undefined)?;
        let bgra = Layout {
            format: SVGA3D_A8R8G8B8,
            unit: 4,
            ..layout
        };
        let mut w = [0; 19];
        w[..3].copy_from_slice(&[slot, face, level]);
        for at in [9, 15] {
            w[at..at + 3].copy_from_slice(&[layout.image_width, layout.image_height, 1]);
        }
        let conversion = transfer::stretch_plan(&w, &layout, &bgra)?;
        Ok(Source {
            layout,
            bgra,
            conversion,
        })
    }

    fn screen_image(&mut self, source: &Source) -> Result<Vec<u8>, &'static CStr> {
        let image = &source.conversion;
        let failed = c"screen transfer readback failed";
        let mut pixels =
            zeroed_bytes(source.bytes()).ok_or(c"screen transfer staging allocation failed")?;
        if matches!(source.layout.format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8) {
            let read = self.image_io(
                image.source,
                image.source_face,
                image.source_level,
                &mut pixels,
                false,
            );
            return if read { Ok(pixels) } else { Err(failed) };
        }
        let raw_bytes = format::image_bytes(&source.layout);
        let mut raw =
            zeroed_bytes(raw_bytes).ok_or(c"screen transfer conversion allocation failed")?;
        if !self.image_io(
            image.source,
            image.source_face,
            image.source_level,
            &mut raw,
            false,
        ) {
            return Err(failed);
        }
        staging::stretch_raw(&raw, &mut pixels, &source.layout, &source.bgra, image)?;
        Ok(pixels)
    }

    fn screen_regions(&self, image: &Stretch) -> bool {
        let surface = self.surface(image.source);
        self.mips(image.source).is_none()
            && mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces)
                != mips::TextureKind::Volume
            && matches!(surface.format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8)
    }

    pub(super) fn screen_gpu_image(&self, slot: u32) -> bool {
        self.screen_source(Some(slot), 0, 0)
            .is_ok_and(|source| self.screen_regions(&source.conversion))
    }

    fn screen_read_regions(
        &mut self,
        image: &Stretch,
        plan: &Plan,
        count: u32,
    ) -> Result<Vec<u8>, &'static CStr> {
        let mut pixels =
            zeroed_bytes(plan.total).ok_or(c"screen transfer staging allocation failed")?;
        if image.source_level != 0 && !self.mips_sync(image.source)
            || self.mipmaps().read_regions(
                image.source,
                image.source_face,
                image.source_level,
                plan,
                count,
                &mut pixels,
            ) != 0
        {
            return Err(c"screen region readback failed");
        }
        Ok(pixels)
    }

    /// Reads every screen's regions before changing any screen, so a
    /// failure leaves them all.
    fn screen_present_regions(&mut self, image: &Stretch, shown: &mut [Shown]) -> R {
        let mut staged = Vec::with_capacity(shown.len());
        for (_, plan) in shown.iter() {
            let mut pixels = self.screen_read_regions(image, &plan.transfer, plan.count)?;
            staging::opaque(&mut pixels);
            staged.push(pixels);
        }
        for ((view, plan), pixels) in shown.iter_mut().zip(&staged) {
            let mut copy = plan.transfer;
            copy.surface_stride = view.stride;
            for rect in &mut copy.rects[..plan.count as usize] {
                rect.surface_offset = rect.peer_offset;
            }
            staging::copy_rows(
                pixels,
                view.pixels_mut(),
                &copy,
                plan.count as usize,
                CopyStorage::Unpack,
                false,
            )?;
            self.screen_notify(view, plan);
        }
        Ok(())
    }

    fn screen_notify(&mut self, view: &ScreenView, plan: &ScreenPlan) {
        let stride = u64::from(view.stride);
        let (mut left, mut top, mut right, mut bottom) = (view.width, view.height, 0, 0);
        for rect in plan_rects(plan) {
            let x = (rect.peer_offset % stride / 4) as u32;
            let y = (rect.peer_offset / stride) as u32;
            (left, top) = (left.min(x), top.min(y));
            (right, bottom) = (right.max(x + rect.row_bytes / 4), bottom.max(y + rect.rows));
        }
        self.screen_changed(view, left, top, right - left, bottom - top);
    }

    /// Clips `rect` to the screen: vmwgfx rounds fractional plane sources
    /// outward, so damage can exceed the screen by a pixel.
    pub fn screen_update(&mut self, id: u32, image: [u32; 3], rect: [u32; 4]) -> R {
        let mut view = (self.enable && self.config)
            .then(|| self.screen_place(id))
            .flatten()
            .ok_or(c"screen target update requires an enabled screen")?;
        let [x, y, width, height] = rect;
        let width = width.min(view.width.saturating_sub(x));
        let height = height.min(view.height.saturating_sub(y));
        let rect = [x, y, width, height];
        if width == 0 || height == 0 {
            return Ok(());
        }
        if image == [u32::MAX, 0, 0] {
            self.target_sync(id);
            let (size, stride) = ([view.width, view.height], view.stride as usize);
            thufur_svga::pixels::fill_rect(
                view.pixels_mut(),
                size,
                stride,
                rect,
                u32::MAX,
                0xff00_0000,
            );
            self.screen_changed(&view, x, y, width, height);
            return Ok(());
        }
        let slot = self.surface_slot(image[0]);
        let source = self.screen_source(slot, image[1], image[2])?;
        let image_width = source.layout.image_width;
        if view.width > image_width || view.height > source.layout.image_height {
            return Err(c"screen target is larger than its image");
        }
        let regions = self.screen_regions(&source.conversion);
        // A GPU pass shows a whole image; the CPU copies other faces and
        // mips.
        if regions && image[1..] == [0, 0] && self.target_present(&view, image[0]) {
            return Ok(());
        }
        self.target_sync(id);
        let mut plan = Plan {
            total: u64::from(width) * u64::from(height) * 4,
            surface_stride: image_width * 4,
            ..Plan::zeroed()
        };
        plan.rects[0] = transfer::Rect {
            surface_offset: (u64::from(y) * u64::from(image_width) + u64::from(x)) * 4,
            row_bytes: width * 4,
            rows: height,
            depth: 1,
            ..Default::default()
        };
        let staged;
        let read = if regions && self.command_active {
            let image = &source.conversion;
            let mut status = Status::Done;
            if !self.readback_active {
                if image.source_level != 0 && !self.mips_sync(image.source) {
                    return Err(c"screen mip synchronization failed");
                }
                let (wake, data) = (
                    crate::svga::command_buffers::command_buffer_wake,
                    self.wake_data(),
                );
                let total = plan.total as usize;
                status = self.async_ops().read_begin(
                    image.source,
                    image.source_face,
                    image.source_level,
                    &plan,
                    1,
                    total,
                    wake,
                    data,
                );
                self.readback_active = status == Status::Done;
            }
            let mut data = ptr::null();
            if status == Status::Done {
                (status, data) = self.async_ops().read_poll();
            }
            self.command_waiting = status == Status::Pending;
            if status == Status::Pending {
                return Ok(());
            }
            self.readback_active = false;
            if status.failed() {
                return Err(c"asynchronous screen readback failed");
            }
            // SAFETY: A finished read lends its `total` bytes until the
            // next read begins.
            unsafe { slice::from_raw_parts(data, plan.total as usize) }
        } else {
            staged = if regions {
                self.screen_read_regions(&source.conversion, &plan, 1)?
            } else {
                self.screen_image(&source)?
            };
            &staged[..]
        };
        let (row_bytes, stride) = (width as usize * 4, view.stride as usize);
        let pixels = view.pixels_mut();
        for row in 0..height as usize {
            let at = (y as usize + row) * stride + x as usize * 4;
            let from = if regions {
                row * row_bytes
            } else {
                ((y as usize + row) * image_width as usize + x as usize) * 4
            };
            pixels[at..at + row_bytes].copy_from_slice(&read[from..from + row_bytes]);
        }
        self.screen_changed(&view, x, y, width, height);
        Ok(())
    }

    pub fn screen_present(&mut self, slot: u32, boxes: &[u32]) -> R {
        if !self.enable || !self.config {
            return Err(c"screen PRESENT requires an enabled display");
        }
        let source = self.screen_source(Some(slot), 0, 0)?;
        if !self.screen_objects && !self.check_size() {
            return Err(c"screen PRESENT requires a valid framebuffer mode");
        }
        let surface = *self.surface(slot);
        let layout = screen_layout(surface.width, surface.height);
        transfer::present_plan(boxes, &layout, [0, 0])?;
        let (mut total, mut rectangles) = (0u64, 0);
        let mut shown = Vec::new();
        for id in 0..THUFUR_SCREENS {
            let Some(view) = self.screen_view(id) else {
                continue;
            };
            let plan = transfer::present_plan(
                boxes,
                &on(layout, &view),
                [-i64::from(view.x), -i64::from(view.y)],
            )?;
            if plan.transfer.total > self.host.vram_bytes - total {
                return Err(c"screen PRESENT multi-screen byte budget exceeded");
            }
            (total, rectangles) = (total + plan.transfer.total, rectangles + plan.count);
            if plan.count != 0 {
                shown.push((view, plan));
            }
        }
        if rectangles != 0 && total <= source.bytes() && self.screen_regions(&source.conversion) {
            self.screen_present_regions(&source.conversion, &mut shown)?;
        } else if rectangles != 0 {
            let pixels = self.screen_image(&source)?;
            for (view, plan) in &mut shown {
                staging::copy_rows(
                    &pixels,
                    view.pixels_mut(),
                    &plan.transfer,
                    plan.count as usize,
                    CopyStorage::Peer,
                    true,
                )?;
                self.screen_notify(view, plan);
            }
        }
        trace_vmware_3d_transfer(
            SVGA_3D_CMD_PRESENT,
            surface.guest_id,
            u32::MAX,
            0,
            rectangles,
            total,
        );
        Ok(())
    }

    pub fn screen_command(&mut self, cmd: u32, bytes: u32) {
        let w = self.fifo_words::<{ 12 + 4 * RECTS }>(bytes / 4);
        if let Err(reason) = self.screen_blit(cmd, &w, bytes as usize / 4) {
            self.reject(cmd, bytes, reason);
        }
    }

    fn screen_blit(&mut self, cmd: u32, w: &[u32], words: usize) -> R {
        if cmd == SVGA_3D_CMD_SCREEN_DMA {
            return Err(c"SCREEN_DMA change map layout is not supported");
        }
        if words < 12 || words > w.len() || !(words - 12).is_multiple_of(4) {
            return Err(c"invalid screen blit rectangle list");
        }
        let w = &w[..words];
        let slot = self.surface_slot(w[0]);
        // The source is the surface's base image: VMware's Linux driver
        // leaves the face and mipmap words unset, which VMware ignores.
        let source = self.screen_source(slot, 0, 0)?;
        let undefined = c"undefined screen blit display or screen ID";
        if !self.enable || !self.config || !self.screen_objects && self.screen_view(0).is_none() {
            return Err(undefined);
        }
        let origin = match w[7] {
            u32::MAX => ScreenView::zeroed(),
            id => self.screen_view(id).ok_or(undefined)?,
        };
        let layout = screen_layout(source.layout.image_width, source.layout.image_height);
        let validation = transfer::screen_plan(w, &layout, [0, 0])?;
        let (mut total, mut count) = (0, 0);
        let mut shown = Vec::new();
        for id in 0..THUFUR_SCREENS {
            let Some(view) = self.screen_view(id) else {
                continue;
            };
            let translation = [
                i64::from(origin.x) - i64::from(view.x),
                i64::from(origin.y) - i64::from(view.y),
            ];
            let plan = transfer::screen_plan(w, &on(layout, &view), translation)?;
            (total, count) = (total + plan.transfer.total, count + plan.count);
            if plan.count != 0 {
                shown.push((view, plan));
            }
        }
        if count != 0 {
            self.screen_blit_shown(&source, &validation, total, &mut shown)?;
        }
        trace_vmware_3d_transfer(cmd, w[0], u32::MAX, 0, count, total);
        Ok(())
    }

    fn screen_blit_shown(
        &mut self,
        source: &Source,
        validation: &ScreenPlan,
        total: u64,
        shown: &mut [Shown],
    ) -> R {
        let width = source.layout.image_width;
        let unstretched =
            validation.width == validation.crop[2] && validation.height == validation.crop[3];
        if unstretched && total <= source.bytes() && self.screen_regions(&source.conversion) {
            for (_, plan) in shown.iter_mut() {
                let (stride, origin, crop) =
                    (u64::from(plan.transfer.peer_stride), plan.origin, plan.crop);
                plan.transfer.surface_stride = width * 4;
                for rect in &mut plan.transfer.rects[..plan.count as usize] {
                    let x = (rect.peer_offset % stride / 4) as i64 - origin[0] + i64::from(crop[0]);
                    let y = (rect.peer_offset / stride) as i64 - origin[1] + i64::from(crop[1]);
                    rect.surface_offset = ((y * i64::from(width) + x) * 4) as u64;
                }
            }
            return self.screen_present_regions(&source.conversion, shown);
        }
        let pixels = self.screen_image(source)?;
        let layout = screen_layout(width, source.layout.image_height);
        for (view, plan) in shown.iter_mut() {
            let layout = on(layout, view);
            staging::screen_blit(&pixels, view.pixels_mut(), &layout, plan)?;
            self.screen_notify(view, plan);
        }
        Ok(())
    }

    pub fn present_readback(&mut self, bytes: u32) {
        let rects = self.fifo_words::<{ 4 * RECTS }>(bytes / 4);
        if let Err(reason) = self.readback(&rects, bytes as usize / 4) {
            self.reject(SVGA_3D_CMD_PRESENT_READBACK, bytes, reason);
        }
    }

    fn readback(&mut self, rects: &[u32], words: usize) -> R {
        let rects = rects.get(..words).filter(|_| words.is_multiple_of(4));
        let rects = rects.ok_or(c"invalid PRESENT_READBACK rectangle list")?;
        let stride = if self.enable && self.config {
            self.framebuffer_stride()
        } else {
            None
        };
        let stride = stride.ok_or(c"PRESENT_READBACK requires a valid 32-bit framebuffer mode")?;
        transfer::readback_rects(rects, self.new_width as u32, self.new_height as u32)?;
        self.screens_readback(rects, stride)?;
        trace_vmware_3d_transfer(
            SVGA_3D_CMD_PRESENT_READBACK,
            u32::MAX,
            u32::MAX,
            0,
            (words / 4) as u32,
            0,
        );
        Ok(())
    }

    fn screens_readback(&mut self, rects: &[u32], stride: u32) -> R {
        let boxes: Vec<u32> = rects
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|r| r[2] != 0 && r[3] != 0)
            .flat_map(|&[x, y, width, height]| [x, y, width, height, x, y])
            .collect();
        if boxes.is_empty() {
            return Ok(());
        }
        let layout = Layout {
            pitch: stride,
            ..screen_layout(self.new_width as u32, self.new_height as u32)
        };
        let mut budget = 0;
        let mut staged = Vec::new();
        for id in 0..THUFUR_SCREENS {
            let Some(view) = self.screen_view(id) else {
                continue;
            };
            let plan = transfer::present_plan(
                &boxes,
                &on(layout, &view),
                [-i64::from(view.x), -i64::from(view.y)],
            )?;
            if plan.count == 0 {
                continue;
            }
            if plan.transfer.total > self.host.vram_bytes - budget {
                return Err(c"PRESENT_READBACK multi-screen byte budget exceeded");
            }
            budget += plan.transfer.total;
            // Snapshot every source before a framebuffer destination can
            // alias a screen's backing store.
            let mut pixels = zeroed_bytes(plan.transfer.total)
                .ok_or(c"PRESENT_READBACK staging allocation failed")?;
            let (screen, mut offset) = (view.pixels(), 0);
            for rect in plan_rects(&plan) {
                let row_bytes = rect.row_bytes as usize;
                for row in 0..rect.rows as usize {
                    let at = rect.peer_offset as usize + row * view.stride as usize;
                    pixels[offset..offset + row_bytes].copy_from_slice(&screen[at..at + row_bytes]);
                    offset += row_bytes;
                }
            }
            staging::opaque(&mut pixels);
            staged.push((plan, pixels));
        }
        let stride = u64::from(stride);
        for (plan, pixels) in &staged {
            staging::copy_rows(
                pixels,
                self.vram(),
                &plan.transfer,
                plan.count as usize,
                CopyStorage::Unpack,
                false,
            )?;
            for rect in plan_rects(plan) {
                for row in 0..u64::from(rect.rows) {
                    self.vram_dirty(rect.surface_offset + row * stride, rect.row_bytes.into());
                }
                let bytes = u64::from(rect.rows - 1) * stride + u64::from(rect.row_bytes);
                self.screens_vram_changed(rect.surface_offset, bytes);
            }
        }
        Ok(())
    }
}
