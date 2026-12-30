use crate::CursorImage;
use crate::base::*;
use std::sync::atomic::Ordering;
use thufur_svga::cursor::Layout;

/// Screen flags that hide a screen's cursor: blanked or deactivated.
const HIDDEN: u32 = 8 | 16;
pub const MOB_DIMENSION: u32 = 256;
const MOB_HEADER: u32 = 32;
pub const MOB_BYTES: u32 = MOB_HEADER + MOB_DIMENSION * MOB_DIMENSION * 4;

impl State {
    fn fifo_cursor(&self) -> bool {
        !self.svga3
            && self.config
            && self.fifo_register(SVGA_FIFO_MIN).load(Ordering::Relaxed)
                > SVGA_FIFO_CURSOR_SCREEN_ID * 4
    }

    pub fn cursor_clear(&mut self) {
        self.cursor.shape = None;
    }

    pub fn cursor_define(&mut self, shape: CursorImage) {
        self.cursor.shape = Some(shape);
        self.cursor_restore();
    }

    pub fn cursor_restore(&mut self) {
        self.cursor_show(true);
    }

    pub fn cursor_update(&mut self) {
        if !self.extension_display_enabled() {
            self.cursor.screen_id = if self.fifo_cursor() {
                self.fifo_register(SVGA_FIFO_CURSOR_SCREEN_ID)
                    .load(Ordering::Relaxed)
            } else {
                u32::MAX
            };
        }
        self.cursor_show(false);
    }

    fn cursor_show(&mut self, define: bool) {
        let shape = self.cursor.shape.as_ref().filter(|_| define);
        let cursor = &self.cursor;
        let (on, x, y, screen_id) = (cursor.on, cursor.x, cursor.y, cursor.screen_id);
        if self.extension_display_enabled() {
            // The extension places the image's top-left, as WDDM does, and
            // the host the hot spot.
            let (x, y) = cursor.shape.as_ref().map_or((x, y), |shape| {
                (
                    x.saturating_add_unsigned(shape.hot_x),
                    y.saturating_add_unsigned(shape.hot_y),
                )
            });
            let count = self.display_count as usize;
            let mut extension = self.extension.take().expect("an enabled extension");
            let powered = extension.powered;
            for (id, display) in extension.displays[..count].iter_mut().enumerate() {
                if !display.bound {
                    continue;
                }
                let head = id as u32;
                if let Some(shape) = shape {
                    self.cursor_shape(head, shape);
                }
                let visible = on != 0
                    && screen_id == head
                    && powered
                    && display.mode != 0
                    && !display.blanked;
                self.cursor_position(head, x, y, visible);
                // The host composes the cursor over each published lease.
                display.dirty |= display.shown.is_some();
            }
            self.extension = Some(extension);
            return;
        }
        let (mut x, mut y) = (i64::from(x), i64::from(y));
        let mut visible = on != 0;
        if screen_id != u32::MAX {
            let screen = self
                .screens
                .get(screen_id as usize)
                .filter(|screen| screen.bytes != 0);
            match screen.filter(|_| self.screen_objects) {
                Some(screen) => {
                    (x, y) = (
                        x + i64::from(screen.definition.x),
                        y + i64::from(screen.definition.y),
                    )
                }
                None if self.screen_objects || screen_id != 0 => visible = false,
                None => {}
            }
        }
        for (id, screen) in self.screens.iter().enumerate() {
            let definition = &screen.definition;
            if self.screen_objects && (screen.bytes == 0 || !screen.bound) {
                continue;
            }
            let head = if self.screen_objects { id as u32 } else { 0 };
            if let Some(shape) = shape {
                self.cursor_shape(head, shape);
            }
            let (mut local_x, mut local_y, mut on) = (x, y, visible);
            if self.screen_objects {
                (local_x, local_y) = (
                    local_x - i64::from(definition.x),
                    local_y - i64::from(definition.y),
                );
                on &= definition.flags & HIDDEN == 0;
            }
            let clamp = |value: i64| value.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
            self.cursor_position(head, clamp(local_x), clamp(local_y), on);
            if !self.screen_objects {
                break;
            }
        }
    }

    /// CURSOR_MOBID: the cursor a memory object holds, an SVGAGBCursorHeader
    /// (its type, hotspot, size, the color masks' depths and its bytes) and
    /// then its pixels, alpha or the color cursor's AND and XOR masks.
    pub fn cursor_mob(&mut self, mob: u32) {
        (self.cursor.mob, self.cursor.unresolved) = (mob, false);
        let mut header = [0; MOB_HEADER as usize];
        if mob == u32::MAX {
            return;
        }
        if !self.mob_read(mob, 0, &mut header) {
            // Linux defines the object in a command buffer it has not yet
            // run, so the image waits for the buffers.
            self.cursor.unresolved = true;
            return;
        }
        let word = |at: usize| u32::from_le_bytes(header[at * 4..at * 4 + 4].try_into().unwrap());
        let (alpha, hot_x, hot_y, width, height) =
            (word(0) == 1, word(1), word(2), word(3), word(4));
        let layout = Layout {
            width,
            height,
            hot_x,
            hot_y,
            and_depth: if alpha { 0 } else { word(5) },
            xor_depth: if alpha { 0 } else { word(6) },
        };
        let words = if alpha {
            Some(width as usize * height as usize)
        } else {
            layout.words()
        };
        let fits = width <= MOB_DIMENSION && height <= MOB_DIMENSION && width * height != 0;
        let refused = || trace_vmware_cursor_shape(width, height, hot_x, hot_y, !alpha, false);
        let Some(words) = words.filter(|_| fits && (alpha || word(0) == 0)) else {
            return refused();
        };
        let mut bytes = vec![0; words * 4];
        if !self.mob_read(mob, MOB_HEADER.into(), &mut bytes) {
            return refused();
        }
        let source: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        let mut shape = CursorImage::new(width, height);
        (shape.hot_x, shape.hot_y, shape.xor) = (hot_x, hot_y, !alpha);
        if alpha {
            shape.pixels_mut().copy_from_slice(&source);
        } else if !thufur_svga::cursor::decode(layout, &source, shape.pixels_mut()) {
            return refused();
        }
        trace_vmware_cursor_shape(width, height, hot_x, hot_y, !alpha, true);
        self.cursor_define(shape);
    }

    /// CURSOR4_SUBMIT: the position the CURSOR4 registers hold, relative to
    /// a screen or, for the invalid one, to the whole desktop.
    pub fn cursor_submit(&mut self) {
        let [on, x, y, screen_id] = self.cursor.pending;
        let cursor = &mut self.cursor;
        (cursor.on, cursor.x, cursor.y, cursor.screen_id) = (
            std::ffi::c_int::from(on != 0),
            x as i32,
            y as i32,
            screen_id,
        );
        trace_vmware_cursor_control(screen_id, on != 0, x as i32, y as i32);
        self.cursor_show(false);
    }

    pub fn cursor_poll(&mut self) {
        if !self.fifo_cursor() {
            return;
        }
        let count = self
            .fifo_register(SVGA_FIFO_CURSOR_COUNT)
            .load(Ordering::Acquire);
        if count == self.cursor.count {
            return;
        }
        let read = |index| self.fifo_register(index).load(Ordering::Relaxed);
        let (on, x, y, screen) = (
            read(SVGA_FIFO_CURSOR_ON),
            read(SVGA_FIFO_CURSOR_X),
            read(SVGA_FIFO_CURSOR_Y),
            read(SVGA_FIFO_CURSOR_SCREEN_ID),
        );
        if count
            != self
                .fifo_register(SVGA_FIFO_CURSOR_COUNT)
                .load(Ordering::Acquire)
        {
            return;
        }
        let cursor = &mut self.cursor;
        (
            cursor.x,
            cursor.y,
            cursor.on,
            cursor.screen_id,
            cursor.count,
        ) = (x as i32, y as i32, (on != 0).into(), screen, count);
        self.cursor_show(false);
        self.fifo_register(SVGA_FIFO_CURSOR_LAST_UPDATED)
            .store(count, Ordering::Release);
    }

    pub fn cursor_save(&self, f: &mut Stream) -> Io {
        let cursor = self.cursor.shape.as_ref().ok_or(-libc::EINVAL)?;
        for value in [cursor.width, cursor.height, cursor.hot_x, cursor.hot_y] {
            f.put(value.into(), 4);
        }
        f.put(cursor.xor.into(), 1);
        cursor
            .pixels()
            .iter()
            .for_each(|&pixel| f.put(pixel.into(), 4));
        f.status()
    }

    pub fn cursor_load(&mut self, f: &mut Stream) -> Io {
        let [width, height, hot_x, hot_y] = [(); 4].map(|()| f.get32());
        let layout = Layout {
            width,
            height,
            hot_x,
            hot_y,
            and_depth: 0,
            xor_depth: 0,
        };
        let masked = f.get(1);
        f.status()?;
        if layout.words().is_none() || masked > 1 {
            return Err(-libc::EINVAL);
        }
        let mut cursor = CursorImage::new(width, height);
        (cursor.hot_x, cursor.hot_y, cursor.xor) = (hot_x, hot_y, masked != 0);
        cursor
            .pixels_mut()
            .iter_mut()
            .for_each(|pixel| *pixel = f.get32());
        let alpha_valid = masked == 0
            || cursor
                .pixels()
                .iter()
                .all(|pixel| matches!(pixel >> 24, 0 | 255));
        if f.status().is_err() || !alpha_valid {
            return Err(f.status().err().unwrap_or(-libc::EINVAL));
        }
        self.cursor.shape = Some(cursor);
        Ok(())
    }
}
