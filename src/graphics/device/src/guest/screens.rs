use super::wire::{ScreenEntry, Wire};
use crate::base::*;

fn definition(id: u32, entry: &ScreenEntry) -> [u32; 7] {
    let flags = 1 | (entry.flags & 1) << 1;
    [
        28,
        id,
        flags,
        entry.width,
        entry.height,
        entry.x as u32,
        entry.y as u32,
    ]
}

impl State {
    fn screen_binding(&mut self, entry: &ScreenEntry, image: [u32; 3]) -> R {
        let [surface, face, level] = image;
        if surface == u32::MAX {
            return if face != 0 || level != 0 {
                Err(c"invalid screen target unbinding")
            } else {
                Ok(())
            };
        }
        let layout = self
            .surface_slot(surface)
            .and_then(|slot| self.image_layout(slot, face, level));
        if !layout.is_some_and(|layout| {
            layout.image_depth == 1
                && matches!(layout.format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8)
                && layout.image_width >= entry.width
                && layout.image_height >= entry.height
        }) {
            return Err(c"screen target binding requires a matching color image");
        }
        Ok(())
    }

    fn gb_screen_define(&mut self, w: &[u32]) -> R {
        if w.len() != 7 || w[5] & !1 != 0 {
            return Err(c"invalid screen target definition");
        }
        let mut entry = ScreenEntry::empty();
        entry.image[0] = u32::MAX;
        (entry.width, entry.height) = (w[1], w[2]);
        (entry.x, entry.y) = (w[3] as i32, w[4] as i32);
        (entry.flags, entry.dpi) = (w[5], w[6]);
        let words = definition(w[0], &entry);
        let errors = self.stat_errors;
        self.screen_define(&words);
        if errors != self.stat_errors {
            return Err(c"screen target definition failed");
        }
        self.store(w[0], &entry);
        Ok(())
    }

    pub fn gb_screen_command(&mut self, cmd: u32, w: &[u32]) -> R {
        if self.extension_enabled() {
            return Err(c"legacy screen target while extension owns scanout");
        }
        if w.is_empty() || w[0] >= THUFUR_SCREENS {
            return Err(c"invalid screen target ID");
        }
        let id = w[0];
        let Some(mut entry) = self.entry::<ScreenEntry>(id) else {
            return Err(c"screen target ID is outside its object table");
        };
        if cmd == SVGA_3D_CMD_DEFINE_GB_SCREENTARGET {
            return self.gb_screen_define(w);
        }
        if entry.width == 0 {
            return Err(c"screen target is not defined");
        }
        match (cmd, w.len()) {
            (SVGA_3D_CMD_DESTROY_GB_SCREENTARGET, 1) => {
                self.screen_destroy(id);
                self.store(id, &ScreenEntry::empty());
                Ok(())
            }
            (SVGA_3D_CMD_BIND_GB_SCREENTARGET, 4) => {
                let image = [w[1], w[2], w[3]];
                self.screen_binding(&entry, image)?;
                entry.image = image;
                self.store(id, &entry);
                Ok(())
            }
            // The frame type and move source only describe the update.
            (SVGA_3D_CMD_UPDATE_GB_SCREENTARGET, 5)
            | (SVGA_3D_CMD_UPDATE_GB_SCREENTARGET_V2, 6)
            | (SVGA_3D_CMD_UPDATE_GB_SCREENTARGET_MOVE, 8) => {
                self.screen_update(id, entry.image, [w[1], w[2], w[3], w[4]])
            }
            _ => Err(c"unsupported screen target command or length"),
        }
    }

    pub fn gb_screen_table(&mut self, data: &[u8]) -> R {
        if !data.len().is_multiple_of(size_of::<ScreenEntry>()) {
            return Err(c"imported screen table has a partial entry");
        }
        for (id, entry) in ScreenEntry::all(data) {
            if entry.width == 0 {
                if !entry.is_empty() {
                    return Err(c"undefined imported screen has nonempty metadata");
                }
                continue;
            }
            if id >= THUFUR_SCREENS || entry.flags & !1 != 0 {
                return Err(c"imported screen ID or flags are invalid");
            }
            if entry.reserved != [0; 7] {
                return Err(c"imported screen has unsupported extended metadata");
            }
            thufur_svga::screen::decode(&definition(id, &entry), self.host.vram_bytes)?;
            self.screen_binding(&entry, entry.image)?;
        }
        for (id, entry) in ScreenEntry::all(data).filter(|(_, entry)| entry.width != 0) {
            let [surface, face, level] = entry.image;
            let define = [
                id,
                entry.width,
                entry.height,
                entry.x as u32,
                entry.y as u32,
                entry.flags,
                entry.dpi,
            ];
            self.gb_screen_command(SVGA_3D_CMD_DEFINE_GB_SCREENTARGET, &define)?;
            let bind = [id, surface, face, level];
            self.gb_screen_command(SVGA_3D_CMD_BIND_GB_SCREENTARGET, &bind)?;
        }
        Ok(())
    }
}
