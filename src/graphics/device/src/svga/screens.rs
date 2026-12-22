//! Screen Objects: their definitions, the device's copy of each screen's
//! pixels, the heads that show them and their saved state.
use crate::Scanout;
use crate::{base::*, svga::display::black_pixels};
use std::{ptr, slice};
use thufur_svga::{pixels, screen};

/// Opaque black.
const BLACK: u32 = 0xff00_0000;
/// Screen flags: primary, blanked and deactivated.
const PRIMARY: u32 = 2;
const BLANKED: u32 = 8;
const DEACTIVATED: u32 = 16;
/// A definition carrying a VRAM offset and pitch.
const VRAM_SIZE: u32 = 40;

impl Screen {
    /// Whether the screen's pixels live in the VRAM.
    fn in_vram(&self) -> bool {
        self.definition.size >= VRAM_SIZE && self.definition.flags & BLANKED == 0
    }

    /// Whether a GPU pass may show it: it is shown, outside the VRAM.
    pub fn gpu_shown(&self) -> bool {
        self.definition.flags & (BLANKED | DEACTIVATED) == 0 && self.definition.size < VRAM_SIZE
    }

    /// The device's copy of the screen's pixels.
    fn pixels_mut(&mut self) -> &mut [u8] {
        self.pixels.as_deref_mut().unwrap_or_default()
    }

    fn blank(&mut self) {
        let (width, height) = (self.definition.width, self.definition.height);
        let whole = [0, 0, width, height];
        let pitch = width as usize * 4;
        pixels::fill_rect(
            self.pixels_mut(),
            [width, height],
            pitch,
            whole,
            u32::MAX,
            BLACK,
        );
    }

    /// Where its pixels are, for a view or a head.
    fn address(&mut self) -> *mut u8 {
        self.pixels
            .as_deref_mut()
            .map_or(ptr::null_mut(), <[u8]>::as_mut_ptr)
    }
}

impl ScreenView {
    fn bytes(&self) -> usize {
        self.stride as usize * self.height as usize
    }

    /// The view's rows, `stride` bytes apart.
    pub fn pixels(&self) -> &[u8] {
        // SAFETY: A view's pixels hold `height` rows `stride` bytes apart,
        // the screen's copy or the VRAM, which outlive the view.
        unsafe { slice::from_raw_parts(self.pixels, self.bytes()) }
    }

    pub fn pixels_mut(&mut self) -> &mut [u8] {
        // SAFETY: As for `pixels`.
        unsafe { slice::from_raw_parts_mut(self.pixels, self.bytes()) }
    }
}

/// The definition of the implicit screen zero a mode stands for.
fn implicit(width: u32, height: u32) -> screen::Definition {
    screen::Definition {
        size: 28,
        flags: 3,
        width,
        height,
        ..Default::default()
    }
}

impl State {
    fn graphics_fit(&self, definitions: &[screen::Definition]) -> bool {
        let bytes = screen::resident_bytes(definitions).unwrap_or(u64::MAX);
        thufur_svga::resource_fits(self.graphics_bytes(), self.resource_bytes, 0, bytes)
    }

    /// The bytes of graphics memory the display holds.
    pub fn framebuffer_bytes(&mut self) -> u64 {
        if self.extension_display_enabled() {
            return self.extension_display_bytes();
        }
        if self.screen_objects {
            let definitions: [screen::Definition; THUFUR_SCREENS as usize] =
                std::array::from_fn(|id| {
                    let screen = &self.screens[id];
                    if screen.bytes != 0 {
                        screen.definition
                    } else {
                        Default::default()
                    }
                });
            return screen::resident_bytes(&definitions).unwrap_or(u64::MAX);
        }
        let mode = &self.mode;
        if mode.width != 0 {
            let guest = screen::framebuffer_bytes(mode.width, mode.height, mode.stride);
            return guest.map_or(u64::MAX, |guest| {
                guest + u64::from(mode.width) * u64::from(mode.height) * 4
            });
        }
        // A host need not show anything before the first scanout.
        let shown = self.shown(0);
        if shown.width == 0 {
            return 0;
        }
        screen::framebuffer_bytes(shown.width, shown.height, shown.stride.max(shown.width * 4))
            .unwrap_or(u64::MAX)
    }

    /// Where a screen's pixels are, the committed framebuffer standing for
    /// screen zero without Screen Objects, brought up to what the screen
    /// shows.
    pub fn screen_view(&mut self, id: u32) -> Option<ScreenView> {
        if self.screen_objects && id < THUFUR_SCREENS {
            self.target_sync(id);
        }
        self.screen_place(id)
    }

    /// Where a screen's pixels are, which a GPU pass may have overtaken.
    pub fn screen_place(&mut self, id: u32) -> Option<ScreenView> {
        if id >= THUFUR_SCREENS || self.extension_display_enabled() {
            return None;
        }
        if !self.screen_objects {
            if id != 0 || !self.check_size() {
                return None;
            }
            let (width, height) = (self.mode.width, self.mode.height);
            let pixels = self
                .mode
                .pixels
                .as_deref_mut()
                .map_or(ptr::null_mut(), <[u8]>::as_mut_ptr);
            let view = ScreenView {
                width,
                height,
                stride: width * 4,
                pixels,
                ..Zeroed::zeroed()
            };
            return Some(view);
        }
        let screen = &mut self.screens[id as usize];
        if screen.bytes == 0 {
            return None;
        }
        let d = screen.definition;
        let mut view = ScreenView {
            id,
            width: d.width,
            height: d.height,
            x: d.x,
            y: d.y,
            stride: d.width * 4,
            pixels: screen.address(),
        };
        if screen.in_vram() {
            view.stride = d.pitch;
            // SAFETY: A validated definition's offset lies within the VRAM.
            view.pixels = unsafe { self.host.vram.add(d.offset as usize) };
        }
        Some(view)
    }

    /// Writes a screen's pixels to its place in the VRAM.
    fn screen_to_vram(&mut self, id: u32) {
        let d = self.screens[id as usize].definition;
        let (width, pitch, start) = (d.width as usize * 4, d.pitch as usize, d.offset as usize);
        let pixels = self.screens[id as usize].pixels.take().unwrap_or_default();
        for (row, source) in pixels.chunks(width).take(d.height as usize).enumerate() {
            self.vram()[start + row * pitch..][..width].copy_from_slice(source);
            self.vram_dirty((start + row * pitch) as u64, width as u64);
        }
        self.screens[id as usize].pixels = Some(pixels);
    }

    /// Shows a screen on its head.
    fn screen_bind(&mut self, id: u32) {
        let screen = &mut self.screens[id as usize];
        screen.bound = true;
        let d = screen.definition;
        let off = d.flags & (BLANKED | DEACTIVATED) != 0;
        let scanout = Scanout {
            pixels: if off {
                ptr::null_mut()
            } else {
                screen.address()
            },
            width: d.width,
            height: d.height,
            stride: d.width * 4,
            x: d.x,
            y: d.y,
            enabled: true,
            primary: d.flags & PRIMARY != 0,
            off,
        };
        self.scanout(d.id, &scanout);
    }

    /// Copies a changed range of the VRAM into the screens that live there
    /// and updates their heads.
    pub fn screens_vram_changed(&mut self, offset: u64, bytes: u64) {
        if !self.screen_objects || bytes == 0 {
            return;
        }
        let end = offset + bytes;
        let vram = self.host.vram_ref();
        for id in 0..THUFUR_SCREENS {
            let screen = &mut self.screens[id as usize];
            let d = screen.definition;
            let (start, pitch) = (u64::from(d.offset), u64::from(d.pitch));
            let limit = start + pitch * u64::from(d.height);
            if screen.bytes == 0 || !screen.in_vram() || end <= start || offset >= limit {
                continue;
            }
            let first = if offset > start {
                ((offset - start) / pitch) as u32
            } else {
                0
            };
            let last = d.height.min(((end - start - 1) / pitch + 1) as u32);
            let (mut left, mut right, mut top, mut bottom) = (d.width, 0, last, first);
            let width = d.width as usize * 4;
            let pixels = screen.pixels_mut();
            for row in first..last {
                let row_start = start + u64::from(row) * pitch;
                let (x0, x1) = (
                    row_start.max(offset),
                    (row_start + u64::from(d.width) * 4).min(end),
                );
                if x0 >= x1 {
                    continue;
                }
                let at = row as usize * width + (x0 - row_start) as usize;
                pixels[at..at + (x1 - x0) as usize]
                    .copy_from_slice(&vram[x0 as usize..x1 as usize]);
                left = left.min(((x0 - row_start) / 4) as u32);
                right = right.max((x1 - row_start).div_ceil(4) as u32);
                (top, bottom) = (top.min(row), bottom.max(row + 1));
            }
            if right > left && d.flags & DEACTIVATED == 0 {
                self.scanout_update(id, left, top, right - left, bottom - top);
            }
        }
    }

    /// Tells a screen's head that a rectangle of its pixels changed.
    pub fn screen_changed(&mut self, view: &ScreenView, x: u32, y: u32, width: u32, height: u32) {
        if !self.screen_objects {
            self.update_rect_delayed(x as i32, y as i32, width as i32, height as i32);
            return;
        }
        let screen = &mut self.screens[view.id as usize];
        let d = screen.definition;
        if d.flags & BLANKED != 0 {
            screen.blank();
        } else if d.size >= VRAM_SIZE {
            let pitch = u64::from(d.pitch);
            let first = u64::from(d.offset) + u64::from(y) * pitch + u64::from(x) * 4;
            for row in 0..u64::from(height) {
                self.vram_dirty(first + row * pitch, u64::from(width) * 4);
            }
            self.screens_vram_changed(
                first,
                u64::from(height.saturating_sub(1)) * pitch + u64::from(width) * 4,
            );
        } else if d.flags & DEACTIVATED == 0 {
            self.scanout_update(view.id, x, y, width, height);
        }
    }

    fn screen_release(&mut self, id: u32) {
        self.target_release(id);
        let screen = &mut self.screens[id as usize];
        if id == 0 || screen.bound {
            self.scanout_disable(id);
        }
        self.screens[id as usize] = Screen::default();
    }

    /// Forgets every screen, showing whatever the framebuffer head shows,
    /// which may be the VGA core's frame.
    pub fn screens_clear(&mut self) {
        (0..THUFUR_SCREENS).for_each(|id| self.screen_release(id));
        self.screen_objects = false;
        self.framebuffer_clear();
        let head = self.framebuffer_head();
        let shown = Scanout {
            enabled: true,
            primary: true,
            ..self.shown(head)
        };
        self.scanout(head, &shown);
    }

    fn screen_define_words(&mut self, words: &[u32], replace_all: bool) {
        if let Err(reason) = self.screen_definition(words, replace_all) {
            self.reject(SVGA_CMD_DEFINE_SCREEN, words.len() as u32 * 4, reason);
        }
    }

    fn screen_definition(&mut self, words: &[u32], replace_all: bool) -> R {
        let d = screen::decode(words, self.host.vram_bytes)?;
        let mut definitions = [screen::Definition::default(); THUFUR_SCREENS as usize];
        definitions[d.id as usize] = d;
        let adopted = (!self.screen_objects && d.id != 0)
            .then(|| self.screen_view(0))
            .flatten();
        if let Some(view) = adopted {
            definitions[0] = implicit(view.width, view.height);
        }
        for (id, screen) in self.screens.iter().enumerate() {
            if !replace_all && id as u32 != d.id && screen.bytes != 0 {
                definitions[id] = screen.definition;
            }
        }
        if !self.graphics_fit(&definitions) {
            return Err(c"Screen Object graphics memory exhausted");
        }
        let failed = c"Screen Object pixel allocation failed";
        let mut pixels = black_pixels(d.width, d.height).ok_or(failed)?;
        let implicit_pixels = adopted
            .map(|view| black_pixels(view.width, view.height).ok_or(failed))
            .transpose()?;
        let width = d.width as usize * 4;
        let new_pixels = &mut pixels[..];
        if d.flags & BLANKED == 0
            && let Some(old) = self.screen_view(d.id)
        {
            let kept = old.width.min(d.width) as usize * 4;
            for row in 0..old.height.min(d.height) as usize {
                // SAFETY: The old view's pixels hold its rows.
                let source = unsafe {
                    slice::from_raw_parts(old.pixels.add(row * old.stride as usize), kept)
                };
                new_pixels[row * width..][..kept].copy_from_slice(source);
            }
        }
        if replace_all {
            (1..THUFUR_SCREENS).for_each(|id| self.screen_release(id));
        }
        let screen = &mut self.screens[d.id as usize];
        // The replaced pixels go once the head shows the new ones.
        let _previous = screen.pixels.replace(pixels);
        (screen.definition, screen.bytes) = (d, (width * d.height as usize) as u32);
        (self.screen_objects, self.redraw_fifo_last) = (true, 0);
        if let (Some(view), Some(data)) = (adopted, implicit_pixels) {
            let zero = &mut self.screens[0];
            (zero.definition, zero.bytes, zero.pixels) = (
                implicit(view.width, view.height),
                view.width * view.height * 4,
                Some(data),
            );
            let row = view.width as usize * 4;
            let pixels = zero.pixels_mut();
            for y in 0..view.height as usize {
                // SAFETY: The implicit view's pixels hold its rows.
                let source = unsafe {
                    slice::from_raw_parts(view.pixels.add(y * view.stride as usize), row)
                };
                pixels[y * row..][..row].copy_from_slice(source);
            }
            self.screen_bind(0);
        }
        if self.screens[d.id as usize].in_vram() {
            self.screen_to_vram(d.id);
        }
        self.screen_bind(d.id);
        if let Some(view) = self.screen_view(d.id) {
            self.screen_changed(&view, 0, 0, d.width, d.height);
        }
        if self.screens[0].bytes == 0 {
            self.screen_release(0);
        }
        self.mode.pixels = None;
        self.cursor_restore();
        Ok(())
    }

    /// DEFINE_SCREEN, unless the extension owns scanout.
    pub fn screen_define(&mut self, words: &[u32]) {
        if self.extension_enabled() {
            let reason = c"legacy screen while extension owns scanout";
            return self.reject(SVGA_CMD_DEFINE_SCREEN, words.len() as u32 * 4, reason);
        }
        self.screen_define_words(words, false);
    }

    /// Replaces the screens with screen zero in the guest's new mode.
    pub fn screens_mode(&mut self) {
        if self.extension_display_enabled() || !self.screen_objects {
            return;
        }
        if self.framebuffer_stride().is_none() {
            return;
        }
        let words = [
            28,
            0,
            3,
            self.new_width as u32,
            self.new_height as u32,
            0,
            0,
        ];
        self.screen_define_words(&words, true);
        self.invalidated = true;
    }

    /// DESTROY_SCREEN: releasing an in-range ID is idempotent, and implicit
    /// screen zero exists before the driver programs a mode.
    pub fn screen_destroy(&mut self, id: u32) {
        let owned = self.extension_enabled();
        if id >= THUFUR_SCREENS || owned {
            return self.reject(SVGA_CMD_DESTROY_SCREEN, 4, c"invalid Screen Object ID");
        }
        let defined = if self.screen_objects {
            self.screens[id as usize].bytes != 0
        } else {
            id == 0
        };
        if !defined {
            return;
        }
        if !self.screen_objects {
            self.screen_objects = true;
            self.screens[0].bound = true;
        }
        self.screen_release(id);
        self.mode.pixels = None;
        self.cursor_restore();
    }

    pub fn screens_save(&mut self, f: &mut Stream) -> Io {
        for id in 0..THUFUR_SCREENS {
            let screen = &self.screens[id as usize];
            f.put(u64::from(screen.bytes != 0), 1);
            if screen.bytes == 0 {
                continue;
            }
            words_of(&screen.definition)
                .iter()
                .for_each(|&word| f.put(word.into(), 4));
            let view = self.screen_view(id).ok_or(-libc::EINVAL)?;
            let row_bytes = view.width as usize * 4;
            for row in view
                .pixels()
                .chunks(view.stride as usize)
                .take(view.height as usize)
            {
                f.write(&row[..row_bytes]);
            }
        }
        f.status()
    }

    pub fn screens_load(&mut self, f: &mut Stream) -> Io {
        if !self.screen_objects {
            return Err(-libc::EINVAL);
        }
        let mut staged: [Screen; THUFUR_SCREENS as usize] = Default::default();
        self.screens_stage(f, &mut staged)?;
        (0..THUFUR_SCREENS).for_each(|id| self.target_release(id));
        self.screens = staged;
        (self.screen_objects, self.redraw_fifo_last) = (true, 0);
        for id in 0..THUFUR_SCREENS {
            let screen = &self.screens[id as usize];
            if screen.bytes == 0 {
                continue;
            }
            if screen.in_vram() {
                self.screen_to_vram(id);
            }
            self.screen_bind(id);
        }
        if self.screens[0].bytes == 0 {
            self.screens[0].bound = true;
            self.screen_release(0);
        }
        Ok(())
    }

    /// Reads each saved screen into `staged`, checked before any takes
    /// effect.
    fn screens_stage(
        &mut self,
        f: &mut Stream,
        staged: &mut [Screen; THUFUR_SCREENS as usize],
    ) -> Io {
        let mut definitions = [screen::Definition::default(); THUFUR_SCREENS as usize];
        for id in 0..THUFUR_SCREENS as usize {
            let present = f.get(1);
            f.status()?;
            if present > 1 {
                return Err(-libc::EINVAL);
            }
            if present == 0 {
                continue;
            }
            let screen = &mut staged[id];
            words_of_mut(&mut screen.definition)
                .iter_mut()
                .for_each(|word| *word = f.get32());
            f.status()?;
            let d = screen.definition;
            if d.id as usize != id || d.validate(self.host.vram_bytes).is_err() {
                return Err(-libc::EINVAL);
            }
            definitions[id] = d;
            if !self.graphics_fit(&definitions) {
                return Err(-libc::EINVAL);
            }
            screen.bytes = d.width * d.height * 4;
            screen.pixels = Some(black_pixels(d.width, d.height).ok_or(-libc::ENOMEM)?);
            f.read(screen.pixels_mut());
            f.status()?;
            if d.flags & BLANKED != 0 {
                screen.blank();
            }
        }
        Ok(())
    }
}
