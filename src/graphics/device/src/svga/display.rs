//! The SVGA framebuffer: its mode, the device's committed copy of the
//! guest's pixels and the rectangles that update what a head shows.
use crate::Scanout;
use crate::base::*;
use std::{ffi::CStr, ptr};
use thufur_svga::{pixels, screen, transfer};

/// Opaque black.
const BLACK: u32 = 0xff00_0000;

/// Whether a guest rectangle lies within what a head shows, tracing the
/// first bound it breaks.
fn verify_rect(shown: &Scanout, name: &CStr, [x, y, w, h]: [i32; 4]) -> bool {
    let (max_width, max_height) = (SVGA_MAX_WIDTH as i32, SVGA_MAX_HEIGHT as i32);
    for (value, axis, bound) in [(x, c"x", max_width), (w, c"w", max_width)] {
        if value < 0 {
            trace_vmware_verify_rect_less_than_zero(name, axis, value);
            return false;
        }
        if value > bound {
            trace_vmware_verify_rect_greater_than_bound(name, axis, bound, value);
            return false;
        }
    }
    if i64::from(x) + i64::from(w) > i64::from(shown.width) {
        trace_vmware_verify_rect_surface_bound_exceeded(
            name,
            c"width",
            shown.width as i32,
            c"x",
            x,
            c"w",
            w,
        );
        return false;
    }
    for (value, axis, bound) in [(y, c"y", max_height), (h, c"h", max_height)] {
        if value < 0 {
            trace_vmware_verify_rect_less_than_zero(name, axis, value);
            return false;
        }
        if value > bound {
            trace_vmware_verify_rect_greater_than_bound(name, axis, bound, value);
            return false;
        }
    }
    if i64::from(y) + i64::from(h) > i64::from(shown.height) {
        trace_vmware_verify_rect_surface_bound_exceeded(
            name,
            c"height",
            shown.height as i32,
            c"y",
            y,
            c"h",
            h,
        );
        return false;
    }
    true
}

pub fn black_pixels(width: u32, height: u32) -> Option<Box<[u8]>> {
    let count = width as usize * height as usize;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(count * 4).ok()?;
    pixels.extend(std::iter::repeat_n(BLACK.to_le_bytes(), count).flatten());
    Some(pixels.into_boxed_slice())
}

/// Where a head's scanout pixels are.
fn address(pixels: &mut Option<Box<[u8]>>) -> *mut u8 {
    pixels
        .as_deref_mut()
        .map_or(ptr::null_mut(), <[u8]>::as_mut_ptr)
}

impl State {
    /// The pitch of the guest's framebuffer mode, if it is a valid 32-bit
    /// mode that fits the VRAM and graphics memory.
    pub fn framebuffer_stride(&mut self) -> Option<u32> {
        let (width, height) = (self.new_width, self.new_height);
        if self.new_depth != 32 || width <= 0 || height <= 0 {
            return None;
        }
        if width > SVGA_MAX_WIDTH as i32 || height > SVGA_MAX_HEIGHT as i32 {
            return None;
        }
        let (rows, tight) = (height as u64, width as u64 * 4);
        let pitch = if self.pitchlock != 0 {
            u64::from(self.pitchlock)
        } else {
            tight
        };
        let bytes = if self.screen_objects {
            self.framebuffer_bytes()
        } else {
            (pitch + tight) * rows
        };
        let fits = thufur_svga::resource_fits(self.graphics_bytes(), self.resource_bytes, 0, bytes);
        let valid = pitch >= tight
            && pitch.is_multiple_of(4)
            && pitch <= i32::MAX as u64
            && pitch * rows <= self.host.vram_bytes
            && fits;
        valid.then_some(pitch as u32)
    }

    /// Shows the committed framebuffer on its head.
    fn framebuffer_bind(&mut self) {
        let head = self.framebuffer_head();
        let (width, height) = (self.mode.width, self.mode.height);
        let scanout = Scanout {
            pixels: address(&mut self.mode.pixels),
            width,
            height,
            stride: width * 4,
            enabled: true,
            primary: true,
            ..Scanout::zeroed()
        };
        self.scanout(head, &scanout);
        self.invalidated = true;
    }

    /// Commits the guest's mode: the device's copy of its pixels and the
    /// head that shows them.
    pub fn check_size(&mut self) -> bool {
        if self.extension_display_enabled() {
            return false;
        }
        if self.screen_objects {
            return true;
        }
        let Some(stride) = self.framebuffer_stride() else {
            return false;
        };
        let (width, height) = (self.new_width as u32, self.new_height as u32);
        if self.mode.pixels.is_none() || (self.mode.width, self.mode.height) != (width, height) {
            let Some(mut pixels) = black_pixels(width, height) else {
                return false;
            };
            // A rejected restore can leave dimensions without committed pixels.
            if let Some(old) = &self.mode.pixels {
                let (from, to) = (self.mode.width as usize * 4, width as usize * 4);
                let kept = from.min(to);
                for (dst, src) in pixels.chunks_exact_mut(to).zip(old.chunks_exact(from)) {
                    dst[..kept].copy_from_slice(&src[..kept]);
                }
            }
            // The previous pixels go once the head shows the new ones.
            let _previous = self.mode.pixels.replace(pixels);
            (self.mode.width, self.mode.height) = (width, height);
            trace_vmware_setmode(width, height, self.new_depth as u32);
            self.framebuffer_bind();
        } else if self.shown(self.framebuffer_head()).pixels
            != address(&mut self.mode.pixels).cast_const()
        {
            // The VGA core showed its own frame meanwhile.
            self.framebuffer_bind();
        }
        self.mode.stride = stride;
        true
    }

    /// Drops the committed framebuffer, leaving its head a black pixel if
    /// it showed it.
    pub fn framebuffer_clear(&mut self) {
        let head = self.framebuffer_head();
        if self.mode.pixels.is_some()
            && self.shown(head).pixels == address(&mut self.mode.pixels).cast_const()
        {
            let blank = Scanout {
                width: 1,
                height: 1,
                stride: 4,
                enabled: true,
                primary: true,
                ..Scanout::zeroed()
            };
            self.scanout(head, &blank);
        }
        self.mode = Default::default();
    }

    /// Picks up writes the guest made to a framebuffer it scans out without
    /// commands.
    pub fn framebuffer_trace(&mut self) {
        if self.extension_display_enabled() || self.config || !self.enable {
            return;
        }
        let Some(stride) = self.framebuffer_stride() else {
            return;
        };
        if !self.screen_objects && !self.check_size() {
            return;
        }
        let (width, height) = (self.new_width as u32, self.new_height as u32);
        if !self.vram_written(0, u64::from(stride) * u64::from(height)) {
            return;
        }
        // A direct VRAM mapping can report a write on every refresh. Avoid
        // copying and publishing an unchanged framebuffer, ignoring row padding.
        if let Some(front) = &self.mode.pixels {
            let rows = self.host.vram_ref().chunks_exact(stride as usize);
            let row_bytes = width as usize * 4;
            if rows
                .zip(front.chunks_exact(row_bytes))
                .all(|(src, dst)| &src[..row_bytes] == dst)
            {
                return;
            }
        }
        self.screens_update(0, 0, width, height);
    }

    /// Shows a mode restored from saved state.
    pub fn restore_mode(&mut self) -> Io {
        let mode = &self.mode;
        if mode.width == 0 {
            let empty = mode.height == 0 && mode.stride == 0 && mode.pixels.is_none();
            return if empty { Ok(()) } else { Err(-libc::EINVAL) };
        }
        let bytes =
            screen::framebuffer_bytes(mode.width, mode.height, mode.stride).unwrap_or(u64::MAX);
        if !mode.stride.is_multiple_of(4)
            || bytes > self.host.vram_bytes
            || mode.pixels.is_some() == self.screen_objects
        {
            return Err(-libc::EINVAL);
        }
        if !self.screen_objects {
            self.framebuffer_bind();
        }
        Ok(())
    }

    pub fn framebuffer_save(&mut self, f: &mut Stream) -> Io {
        f.put(u64::from(self.mode.pixels.is_some()), 1);
        if let Some(pixels) = &self.mode.pixels {
            f.write(pixels);
        }
        f.status()
    }

    pub fn framebuffer_load(&mut self, f: &mut Stream) -> Io {
        let present = f.get(1);
        let (width, height, stride) = (self.mode.width, self.mode.height, self.mode.stride);
        if present > 1 || present != u64::from(!self.screen_objects && width != 0) {
            let screens = self.screen_objects;
            crate::report::error(
                "The guest committed a framebuffer with an invalid presence",
                Some(format!(
                    "presence {present} for {width}x{height}, {screens} screens"
                )),
            );
            return Err(-libc::EINVAL);
        }
        if present == 0 {
            return f.status();
        }
        let guest = screen::framebuffer_bytes(width, height, stride).unwrap_or(u64::MAX);
        if !stride.is_multiple_of(4) || guest > self.host.vram_bytes || !self.resource_fits(0, 0) {
            crate::report::error(
                "The guest committed a framebuffer larger than its storage",
                Some(format!("{width}x{height}, stride {stride}, {guest} bytes")),
            );
            return Err(-libc::EINVAL);
        }
        let mut pixels = black_pixels(width, height).ok_or(-libc::ENOMEM)?;
        f.read(&mut pixels);
        f.status().map_err(|_| -libc::EIO)?;
        self.mode.pixels = Some(pixels);
        Ok(())
    }

    /// Copies the guest's rectangle of the VRAM into the committed pixels
    /// and queues its update.
    pub fn update_rect(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if !self.check_size() {
            return;
        }
        let head = self.framebuffer_head();
        let shown = self.shown(head);
        if !verify_rect(&shown, c"vmsvga_update_rect", [x, y, w, h]) {
            return;
        }
        let (width, stride) = (self.mode.width as usize, self.mode.stride as usize);
        let vram = self.host.vram_ref();
        let pixels = self.mode.pixels.as_deref_mut().unwrap_or_default();
        let (x, y, w) = (x as usize, y as usize, w as usize * 4);
        for row in y..y + h as usize {
            pixels[(row * width + x) * 4..][..w]
                .copy_from_slice(&vram[row * stride + x * 4..][..w]);
        }
        self.update_rect_delayed(x as i32, y as i32, (w / 4) as i32, h);
    }

    /// Tells the host the union of the queued rectangles changed; pixels
    /// already committed in FIFO order.
    pub fn update_rect_flush(&mut self) {
        let queued = self.redraw_fifo_last as usize;
        self.redraw_fifo_last = 0;
        if self.screen_objects || self.invalidated {
            return;
        }
        let head = self.framebuffer_head();
        let shown = self.shown(head);
        let mut bounds: Option<[i32; 4]> = None;
        for rect in &self.redraw_fifo[..queued] {
            if !verify_rect(
                &shown,
                c"vmsvga_update_rect_flush",
                [rect.x, rect.y, rect.w, rect.h],
            ) {
                return;
            }
            if rect.w == 0 || rect.h == 0 {
                continue;
            }
            let [x0, y0, x1, y1] =
                bounds.unwrap_or([shown.width as i32, shown.height as i32, 0, 0]);
            bounds = Some([
                x0.min(rect.x),
                y0.min(rect.y),
                x1.max(rect.x + rect.w),
                y1.max(rect.y + rect.h),
            ]);
        }
        let Some([x0, y0, x1, y1]) = bounds else {
            return;
        };
        let profile = tracing_vmware_display_timing();
        let started = if profile { self.now() } else { 0 };
        self.scanout_update(
            head,
            x0 as u32,
            y0 as u32,
            (x1 - x0) as u32,
            (y1 - y0) as u32,
        );
        if profile {
            let elapsed = self.now() - started;
            trace_vmware_display_timing((x1 - x0) as u64 * (y1 - y0) as u64, elapsed);
        }
    }

    /// Queues a rectangle's update, flushing a full queue first.
    pub fn update_rect_delayed(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if self.redraw_fifo_last as usize >= self.redraw_fifo.len() {
            trace_vmware_update_rect_delayed_flush();
            self.update_rect_flush();
        }
        self.redraw_fifo[self.redraw_fifo_last as usize] = Rect { x, y, w, h };
        self.redraw_fifo_last += 1;
    }

    /// Marks a rectangle of the framebuffer in the VRAM changed.
    fn framebuffer_changed(&mut self, stride: u32, [x, y, w, h]: [u32; 4]) {
        let stride = u64::from(stride);
        if w != 0 {
            for row in 0..u64::from(h) {
                self.vram_dirty(
                    (u64::from(y) + row) * stride + u64::from(x) * 4,
                    u64::from(w) * 4,
                );
            }
        }
        if !self.screen_objects {
            self.update_rect(x as i32, y as i32, w as i32, h as i32);
            return;
        }
        if w != 0 && h != 0 {
            let first = u64::from(y) * stride + u64::from(x) * 4;
            self.screens_vram_changed(first, u64::from(h - 1) * stride + u64::from(w) * 4);
        }
        self.screens_update(x, y, w, h);
    }

    fn checked_stride(&mut self) -> Option<u32> {
        self.check_size()
            .then(|| self.framebuffer_stride())
            .flatten()
    }

    pub fn copy_rect(&mut self, [x0, y0, x1, y1, w, h]: [u32; 6]) -> bool {
        let Some(stride) = self.checked_stride() else {
            return false;
        };
        let size = [self.new_width as u32, self.new_height as u32];
        if transfer::readback_rects(&[x0, y0, w, h, x1, y1, w, h], size[0], size[1]).is_err()
            || !pixels::copy_rect(self.vram(), size, stride as usize, [x0, y0, x1, y1, w, h])
        {
            return false;
        }
        self.framebuffer_changed(stride, [x1, y1, w, h]);
        true
    }

    pub fn fill_rect(&mut self, color: u32, [x, y, w, h]: [u32; 4]) -> bool {
        let Some(stride) = self.checked_stride() else {
            return false;
        };
        let size = [self.new_width as u32, self.new_height as u32];
        if transfer::readback_rects(&[x, y, w, h], size[0], size[1]).is_err()
            || !pixels::fill_rect(
                self.vram(),
                size,
                stride as usize,
                [x, y, w, h],
                u32::MAX,
                color,
            )
        {
            return false;
        }
        self.framebuffer_changed(stride, [x, y, w, h]);
        true
    }
}
