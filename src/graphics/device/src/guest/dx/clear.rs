use super::render::TargetView;
use crate::base::*;
use crate::guest::wire::*;
use thufur_driver_protocol::{allocation::resource, clear};
use thufur_svga::transfer;
use thufur_svga::{format, pixels};

const DEPTH_FLAG: u32 = 2;
const STENCIL_FLAG: u32 = 4;
const UAV_CLEAR: u32 = 4;
const DEPTH_STENCIL_CLEAR: u32 = 5;
pub(super) const UAV_CLEAR_UINT: u32 = 6;
pub(super) const UAV_CLEAR_FLOAT: u32 = 7;
const RECTS: usize = THUFUR_EXT_CLEAR_RECTS as usize;
const HEADER: usize = THUFUR_EXT_CLEAR_HEADER_WORDS as usize;
const DEPTH_FORMATS: [u32; 2] = [8, 76];
const RECTS_PER_CLEAR: usize = 64;

fn srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

pub fn clear_rects(w: &[u32]) -> Vec<ThufurClearRect> {
    let count = w[6] as usize;
    w[HEADER..][..count * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|r| ThufurClearRect {
            x: r[0],
            y: r[1],
            width: r[2] - r[0],
            height: r[3] - r[1],
        })
        .collect()
}

impl State {
    pub fn clear_buffer_elements(
        &mut self,
        slot: u32,
        (first, count): (u32, u32),
        pixel: &[u8],
        rects: &[ThufurClearRect],
    ) -> bool {
        let buffer = self.buffer(slot).native();
        let cleared = self
            .targets()
            .clear_buffer(buffer, first, count, pixel, rects);
        if cleared {
            self.stream_pending = true;
            self.stream_written = true;
            self.surface_changed(slot);
        }
        cleared
    }

    pub fn clear_image(
        &mut self,
        slot: u32,
        (level, first, count): (u32, u32, u32),
        pixel: &[u8],
        rects: &[ThufurClearRect],
    ) -> bool {
        self.mip_storage()
            .clear(slot, level, first, count, pixel, rects)
    }

    fn color_clear(&mut self, view: &TargetView, color: &[u32], execute: bool) -> R {
        let face = if view.volume { 0 } else { view.first };
        let unit = pixels::render_unit(view.format);
        let layout = if view.buffer {
            Some(transfer::Layout::zeroed())
        } else {
            self.image_layout(view.slot, face, view.level)
        };
        let Some(mut target) = layout.filter(|_| unit != 0) else {
            return Err(c"DX clear requires a color attachment");
        };
        target.format = view.format;
        target.unit = unit;
        (target.image_width, target.image_height, target.image_depth) = (1, 1, 1);
        let mut pixel = [0; 16];
        for (i, (&bits, bytes)) in color.iter().zip(pixel.as_chunks_mut::<4>().0).enumerate() {
            let value = f32::from_bits(bits);
            let value = if view.srgb && i < 3 {
                srgb(value)
            } else {
                value
            };
            bytes.copy_from_slice(&value.to_le_bytes());
        }
        let mut source = transfer::Layout::zeroed();
        (source.image_width, source.image_height, source.image_depth) = (1, 1, 1);
        (source.unit, source.format) = (16, 25);
        let mut fill = transfer::Stretch::zeroed();
        fill.src = transfer::StretchBox {
            x: 0,
            y: 0,
            z: 0,
            width: 1,
            height: 1,
            depth: 1,
        };
        fill.dst = fill.src;
        let mut encoded = [0; 16];
        thufur_svga::staging::stretch_raw(
            &pixel,
            &mut encoded[..unit as usize],
            &source,
            &target,
            &fill,
        )?;
        if !execute {
            return Ok(());
        }
        let encoded = &encoded[..unit as usize];
        if view.buffer {
            self.stream_ready(view.slot)?;
            if !self.clear_buffer_elements(view.slot, (view.first, view.count), encoded, &[]) {
                return Err(c"DX buffer clear failed");
            }
        } else if !self.clear_image(
            view.slot,
            (view.level, view.first, view.count),
            encoded,
            &[],
        ) {
            return Err(c"DX clear color failed");
        }
        self.autogen_stale(view.slot, view.level);
        self.command_surface_write(view.slot);
        Ok(())
    }

    fn depth_clear(&mut self, cid: u32, view: &TargetView, w: &[u32], execute: bool) -> R {
        // Mesa sends its whole clear mask, the color bit among them, which
        // VMware ignores here.
        let flags = w[0] & !1;
        if flags & !0x00ff_0006 != 0 {
            return Err(c"invalid DX depth/stencil clear flags or stencil reference");
        }
        let read_only = self
            .dx_entry::<DxDepthView>(cid, w[1])
            .map_or(0, |view| view.0.read_only());
        if (flags >> 1) & read_only != 0 {
            return Err(c"DX clear cannot write a read-only depth/stencil aspect");
        }
        let mut clear = ThufurDepthStencilClear::zeroed();
        clear.color = u32::MAX;
        clear.attachment = view.slot;
        clear.depth_level = view.level;
        clear.flags = flags & (DEPTH_FLAG | STENCIL_FLAG);
        clear.stencil = flags >> 16;
        if !format::stencil(self.surface(view.slot).format) {
            clear.flags &= !STENCIL_FLAG;
        }
        clear.depth = f32::from_bits(w[2]);
        if clear.flags & DEPTH_FLAG != 0 && !(0.0..=1.0).contains(&clear.depth) {
            return Err(c"invalid DX clear depth");
        }
        if !execute || clear.flags == 0 {
            return Ok(());
        }
        for face in view.first..view.first + view.count {
            clear.depth_face = face;
            if !self.depth_stencil().clear(&clear) {
                return Err(c"DX attachment clear failed");
            }
            self.command_surface_write(view.slot);
        }
        Ok(())
    }

    pub fn dx_clear_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let color = cmd == SVGA_3D_CMD_DX_CLEAR_RENDERTARGET_VIEW;
        if w.len() != if color { 5 } else { 3 } {
            return Err(c"invalid DX clear length");
        }
        let cid = self.selected_dx();
        if !self.dx_exists(cid) {
            return Err(c"DX clear requires a selected context");
        }
        let execute = !self.dx_predicated(cid);
        if self.command_waiting || self.batch_failed {
            return Ok(());
        }
        let (kind, id) = if color {
            (DxTargetView::TABLE, w[0])
        } else {
            (DxDepthView::TABLE, w[1])
        };
        let resource = self
            .dx_entry_bytes(cid, kind, id)
            .map(|entry| DxView::read(entry).resource);
        if resource.is_some_and(|sid| !self.writable_surface(sid)) {
            return Err(c"DX clear destination is not writable");
        }
        let view = self.target_view(cid, !color, id)?;
        if view.slot == u32::MAX {
            return Err(c"DX clear view is not bound");
        }
        if color {
            self.color_clear(&view, &w[1..5], execute)
        } else {
            self.depth_clear(cid, &view, w, execute)
        }
    }

    pub fn dx_clear_view(&mut self, w: &[u32]) -> R {
        if w.len() >= HEADER && matches!(w[0], UAV_CLEAR | UAV_CLEAR_UINT | UAV_CLEAR_FLOAT) {
            return self.dx_uav_clear(THUFUR_EXT_CLEAR_VIEW, w);
        }
        if w.len() < HEADER || !matches!(w[0], 1 | 2 | DEPTH_STENCIL_CLEAR) {
            return Err(c"invalid ClearView header");
        }
        let depth = w[0] != 1;
        let (cid, id) = (self.selected_dx(), w[1]);
        let kind = if depth {
            DxDepthView::TABLE
        } else {
            DxTargetView::TABLE
        };
        let entry = self
            .dx_exists(cid)
            .then(|| self.dx_entry_bytes(cid, kind, id).map(DxView::read))
            .flatten();
        let Some(entry) = entry.filter(|entry| self.writable_surface(entry.resource)) else {
            return Err(c"ClearView destination is not writable");
        };
        let view = self.target_view(cid, depth, id)?;
        // A volume view's first and count are its W slices, which the
        // rectangles clear alike.
        if view.slot == u32::MAX {
            return Err(c"ClearView view is not bound");
        }
        let surface = *self.surface(view.slot);
        let (mut width, mut height) = if view.buffer {
            (view.count, 1)
        } else {
            (
                (surface.width >> view.level).max(1),
                (surface.height >> view.level).max(1),
            )
        };
        if surface.format == SVGA3D_NV12 {
            let plane = resource::nv12_plane(view.format).unwrap_or(0);
            (width, height) = (width >> plane, height >> plane);
        }
        if !clear::valid(w, width, height) {
            return Err(c"invalid ClearView rectangles");
        }
        let color: [f32; 4] = std::array::from_fn(|i| f32::from_bits(w[2 + i]));
        let (pixel, bytes) = if depth {
            let read_only = DxView::read(entry.bytes()).read_only();
            if w[0] != DEPTH_STENCIL_CLEAR && !DEPTH_FORMATS.contains(&view.format)
                || read_only & 1 != 0
            {
                return Err(c"ClearView requires a writable depth-only view");
            }
            ([0; 16], 0)
        } else {
            pixels::clear::texel(color, view.format, view.srgb)
                .ok_or(c"ClearView color format is unsupported")?
        };
        let skip = self.dx_predicated(cid);
        if self.command_waiting || self.batch_failed || skip {
            return Ok(());
        }
        let rects = clear_rects(w);
        if depth {
            let value = if color[0].is_nan() {
                0.0
            } else {
                color[0].clamp(0.0, 1.0)
            };
            let (mut flags, stencil) = if w[0] == DEPTH_STENCIL_CLEAR {
                (w[4] & (DEPTH_FLAG | STENCIL_FLAG), w[3])
            } else {
                (DEPTH_FLAG, 0)
            };
            // As in D3D11, a format without stencil clears none.
            if !format::stencil(surface.format) {
                flags &= !STENCIL_FLAG;
            }
            if flags != 0 {
                self.depth_view_clear(&view, value, flags, stencil, &rects)?;
            }
        } else {
            let pixel = &pixel[..bytes];
            if view.buffer {
                self.stream_ready(view.slot)?;
                if !self.clear_buffer_elements(view.slot, (view.first, view.count), pixel, &rects) {
                    return Err(c"ClearView buffer clear failed");
                }
            } else if !self.clear_image(
                view.slot,
                (view.level, view.first, view.count),
                pixel,
                &rects,
            ) {
                return Err(c"ClearView color clear failed");
            }
            self.autogen_stale(view.slot, view.level);
        }
        self.command_surface_write(view.slot);
        Ok(())
    }

    fn depth_view_clear(
        &mut self,
        view: &TargetView,
        depth: f32,
        flags: u32,
        stencil: u32,
        rects: &[ThufurClearRect],
    ) -> R {
        let mut clear = ThufurDepthStencilClear::zeroed();
        clear.color = u32::MAX;
        clear.attachment = view.slot;
        clear.depth_level = view.level;
        clear.flags = flags;
        clear.stencil = stencil;
        clear.depth = depth;
        for face in view.first..view.first + view.count {
            clear.depth_face = face;
            let batches = rects.chunks(RECTS_PER_CLEAR);
            // An empty list still clears the whole view once.
            for batch in batches
                .clone()
                .chain((rects.is_empty()).then_some(&rects[..0]))
            {
                clear.rectangle_count = batch.len() as u32;
                clear.rectangles = batch.as_ptr();
                if !self.depth_stencil().clear(&clear) {
                    return Err(c"ClearView depth clear failed");
                }
            }
        }
        Ok(())
    }
}

const _: () = assert!(RECTS >= RECTS_PER_CLEAR);
