use crate::base::*;
use crate::guest::wire::*;
use thufur_svga::{draw, transfer};
use thufur_svga::{
    guest::{device_storage_format, view_compatible},
    mips::{self, tile::transfer_tile},
    pixels, sampling, slots,
};

const BASE: u32 = VMSVGA3D_SURFACE_SLOTS;
const PACKED_YUY2: u32 = 99;

pub struct SampleView {
    /// The backend slot, above every surface's.
    slot: u32,
    count: u32,
    format: u32,
    first: u32,
    generation: u64,
}

struct Storage {
    width: u32,
    height: u32,
    volume: u32,
    kind: mips::TextureKind,
    format: u32,
    levels: u32,
}

fn single_rect(total: u64, stride: u32, offset: u64, row_bytes: u32, rows: u32) -> transfer::Plan {
    let mut plan = transfer::Plan::zeroed();
    plan.total = total;
    plan.surface_stride = stride;
    plan.rects[0].surface_offset = offset;
    plan.rects[0].row_bytes = row_bytes;
    plan.rects[0].rows = rows;
    plan.rects[0].depth = 1;
    plan
}

impl State {
    pub fn sample_view_release(&mut self, view: SampleView) {
        self.backend().surface_destroy(view.slot);
        self.residency().remove(view.slot);
        self.dx_sampling_invalidate(view.slot);
        slots::update(&mut self.dx_view_slots, BASE, view.slot - BASE, false);
    }

    pub fn dx_sample_view_evict(&mut self, slot: u32) -> bool {
        for cid in self.dx_ids() {
            let views = &self.dx(cid).sample_views;
            if let Some(id) = views
                .iter()
                .find(|(_, view)| view.slot == slot)
                .map(|(&id, _)| id)
            {
                self.dx_sample_view_destroy(cid, id);
                return true;
            }
        }
        false
    }

    pub fn dx_sample_view_destroy(&mut self, cid: u32, id: u32) {
        if let Some(view) = self.dx_mut(cid).sample_views.remove(&id) {
            self.sample_view_release(view);
        }
    }

    pub fn dx_sample_views_clear(&mut self, cid: u32) {
        let views = std::mem::take(&mut self.dx_mut(cid).sample_views);
        views
            .into_values()
            .for_each(|view| self.sample_view_release(view));
    }

    pub fn dx_sample_views_invalidate(&mut self, sid: u32) {
        for cid in self.dx_ids() {
            let ids: Vec<_> = self.dx(cid).sample_views.keys().copied().collect();
            for id in ids {
                let view = self.dx_entry::<DxResourceView>(cid, id);
                if view.is_some_and(|view| view.0.resource == sid) {
                    self.dx_sample_view_destroy(cid, id);
                }
            }
        }
    }

    fn define_view(&mut self, cid: u32, id: u32, storage: Storage) -> Option<&mut SampleView> {
        let old = self.dx(cid).sample_views.get(&id).map(|view| view.slot);
        let slot = match old {
            Some(slot) => slot - BASE,
            None => slots::first(&self.dx_view_slots, BASE),
        };
        // The backend budgets the storage it keeps resident, so a view adds
        // nothing to the device's.
        let residency = self.residency();
        if slot >= BASE || residency.update(BASE + slot, 0) != 0 {
            return None;
        }
        let Storage {
            width,
            height,
            volume,
            kind,
            format,
            levels,
        } = storage;
        let status = self.mip_storage().define(
            BASE + slot,
            width,
            height,
            volume,
            kind as u32,
            format,
            levels,
            0,
        );
        if status != 0 {
            if old.is_none() {
                residency.remove(BASE + slot);
            }
            return None;
        }
        slots::update(&mut self.dx_view_slots, BASE, slot, true);
        let view = SampleView {
            slot: BASE + slot,
            count: 0,
            format,
            first: 0,
            generation: 0,
        };
        let views = &mut self.dx_mut(cid).sample_views;
        views.insert(id, view);
        views.get_mut(&id)
    }

    fn touch_view(&mut self, cid: u32, id: u32) -> u32 {
        let slot = self.dx(cid).sample_views[&id].slot;
        self.residency().touch(slot);
        slot
    }

    fn view_mut(&mut self, cid: u32, id: u32) -> &mut SampleView {
        self.dx_mut(cid)
            .sample_views
            .get_mut(&id)
            .expect("the view was just defined")
    }

    fn upload_elements(&self, slot: u32, source: &[u8], count: u32, width: u32, unit: u32) -> bool {
        let height = 1 + (count - 1) / width;
        for index in 0.. {
            let Some(tile) = transfer_tile([width, height, 1], unit, 1, index) else {
                return false;
            };
            let [x, y, _, columns, rows, _] = tile.region;
            let row_bytes = (columns * unit) as usize;
            let bytes = row_bytes * rows as usize;
            let uploaded = self.workspace_with(|data| {
                let data = &mut data[..bytes];
                for (row, destination) in data.chunks_mut(row_bytes).enumerate() {
                    let first = (u64::from(y) + row as u64) * u64::from(width) + u64::from(x);
                    let copied =
                        u64::from(count).saturating_sub(first).min(columns.into()) as usize;
                    let (head, tail) = destination.split_at_mut(copied * unit as usize);
                    head.copy_from_slice(&source[first as usize * unit as usize..][..head.len()]);
                    tail.fill(0);
                }
                let offset = (u64::from(y) * u64::from(width) + u64::from(x)) * u64::from(unit);
                let plan = single_rect(bytes as u64, width * unit, offset, row_bytes as u32, rows);
                self.image_regions()
                    .transfer_regions(slot, 0, 0, &plan, 1, data, true)
            });
            if uploaded != Some(true) {
                return false;
            }
            if index + 1 == tile.tiles {
                return true;
            }
        }
        unreachable!()
    }

    pub fn dx_buffer_view(&mut self, cid: u32, id: u32, view: &DxView) -> R<(u32, u32)> {
        let slot = self.surface_slot(view.resource).unwrap_or(u32::MAX);
        let (first, count) = (view.first_element(), view.elements());
        let format = device_storage_format(view.format);
        let unit = match pixels::texel_unit(format) {
            0 => pixels::color_unit(format),
            unit => unit,
        };
        let width = count.min(THUFUR_TEXTURE_DIMENSION);
        let height = if count != 0 {
            1 + (count - 1) / width
        } else {
            0
        };
        let valid = slot != u32::MAX && unit != 0 && {
            let surface = self.surface(slot);
            self.buffer(slot).is_some()
                && count != 0
                && count <= THUFUR_BUFFER_ELEMENTS
                && height <= THUFUR_TEXTURE_DIMENSION
                && u64::from(first) + u64::from(count) <= u64::from(surface.width / unit)
        };
        if !valid {
            return Err(c"DX buffer view requires a bounded typed element range");
        }
        let held = self.dx(cid).sample_views.get(&id);
        let changed = !held.is_some_and(|view| view.count == count && view.format == format);
        if changed {
            let storage = Storage {
                width,
                height,
                volume: 1,
                kind: mips::TextureKind::Flat,
                format,
                levels: 1,
            };
            let Some(defined) = self.define_view(cid, id, storage) else {
                return Err(c"DX buffer view storage or budget is unavailable");
            };
            defined.count = count;
        }
        let texture = self.touch_view(cid, id);
        let generation = self.surface(slot).content_generation;
        let held = &self.dx(cid).sample_views[&id];
        let mut stale = changed || held.generation != generation || held.first != first;
        // A queue-ordered copy follows the buffer's GPU writers without a
        // drain, as a GPU reads the buffer itself; converted formats upload.
        if stale && self.stream_ready(slot).is_ok() {
            let buffer = self.buffer(slot).native();
            let offset = u64::from(first) * u64::from(unit);
            if self
                .stream()
                .copy_view(buffer, offset, texture, width, count, unit)
            {
                self.command_surface_use(slot);
                self.stream_pending = true;
                stale = false;
            }
        }
        if stale {
            if !self.stream_surface_read_sync(slot) {
                return Err(c"stream-output buffer view synchronization failed");
            }
            let start = (u64::from(first) * u64::from(unit)) as usize;
            let source = self.buffer_bytes(slot).and_then(|data| data.get(start..));
            let Some(source) = source else {
                return Err(c"DX buffer view upload failed");
            };
            if !self.upload_elements(texture, source, count, width, unit) {
                return Err(c"DX buffer view upload failed");
            }
        }
        let view = self.view_mut(cid, id);
        view.generation = generation;
        view.first = first;
        Ok((slot, texture))
    }

    pub fn dx_compressed_view(&mut self, cid: u32, id: u32, slot: u32, format: u32) -> R<u32> {
        let decoded = self.compressed_sampling_format(format);
        let surface = *self.surface(slot);
        if decoded == 0
            || self.mips(slot).is_none()
            || !view_compatible(surface.format, format)
            || !self.mips_sync(slot)
        {
            return Err(c"DX compressed view requires compatible packed storage");
        }
        let changed = !self.dx(cid).sample_views.contains_key(&id);
        if changed {
            let layout = surface.mip_layout;
            let kind = mips::texture_kind(surface.flags, surface.depth, layout.faces);
            let volume = if kind == mips::TextureKind::Array {
                layout.faces
            } else {
                surface.depth
            };
            let (width, height, levels) = (surface.width, surface.height, layout.levels);
            let storage = Storage {
                width,
                height,
                volume,
                kind,
                format: decoded,
                levels,
            };
            if self.define_view(cid, id, storage).is_none() {
                return Err(c"DX compressed view storage or budget is unavailable");
            }
        }
        let texture = self.touch_view(cid, id);
        let generation = self.surface(slot).content_generation;
        let stale = changed || self.dx(cid).sample_views[&id].generation != generation;
        if stale && !self.byte_texture_upload(slot, texture, format) {
            self.dx_sample_view_destroy(cid, id);
            return Err(c"DX compressed view upload failed");
        }
        self.view_mut(cid, id).generation = generation;
        Ok(texture)
    }

    fn yuy2_face(
        &mut self,
        slot: u32,
        texture: u32,
        face: u32,
        layer: u32,
        width: u32,
        format: u32,
    ) -> R {
        let surface = *self.surface(slot);
        let face_bytes = u64::from(surface.mip_layout.bytes / surface.mip_layout.faces);
        let packed = format == PACKED_YUY2;
        let height = surface.height;
        for index in 0.. {
            let tile = transfer_tile([width, height, 1], 4, 1, index).unwrap_or_default();
            let [x, y, _, columns, rows, _] = tile.region;
            if tile.tiles == 0 || x != 0 || columns != width {
                return Err(c"DX YUY2 view transfer exceeds its workspace");
            }
            let source =
                u64::from(layer) * face_bytes + u64::from(y) * u64::from(surface.width) * 2;
            let bytes = (u64::from(width) * u64::from(rows) * 4) as usize;
            let held = if packed {
                width.div_ceil(2) as usize * 4 * rows as usize
            } else {
                bytes
            };
            let rows_at = self.mips(slot).and_then(|mips| {
                let source = source as usize;
                mips.get(source..source.checked_add(held)?)
            });
            let Some(rows_at) = rows_at else {
                return Err(c"DX YUY2 view rows are unavailable");
            };
            let uploaded = self.workspace_with(|data| {
                let decoded = if packed {
                    sampling::packed_rgb_into(rows_at, width, rows, format, data)
                } else {
                    data[..bytes].copy_from_slice(rows_at);
                    true
                };
                let offset = u64::from(y) * u64::from(width) * 4;
                let plan = single_rect(bytes as u64, width * 4, offset, width * 4, rows);
                decoded
                    && self.image_regions().transfer_regions(
                        texture,
                        face,
                        0,
                        &plan,
                        1,
                        &mut data[..bytes],
                        true,
                    )
            });
            match uploaded {
                None => return Err(c"DX YUY2 view workspace is unavailable"),
                Some(false) => return Err(c"DX YUY2 view upload failed"),
                Some(true) if index + 1 == tile.tiles => return Ok(()),
                Some(true) => {}
            }
        }
        unreachable!()
    }

    pub fn dx_yuy2_view(
        &mut self,
        cid: u32,
        id: u32,
        slot: u32,
        format: u32,
        range: &draw::TextureView,
    ) -> R<u32> {
        let surface = *self.surface(slot);
        let packed = format == PACKED_YUY2;
        let decoded = if packed { SVGA3D_A8R8G8B8 } else { format };
        let width = if packed {
            surface.width
        } else {
            surface.width / 2
        };
        if surface.format != SVGA3D_YUY2
            || !surface.width.is_multiple_of(2)
            || surface.mip_layout.levels != 1
            || !view_compatible(surface.format, format)
            || !self.mips_sync(slot)
            || self.mips(slot).is_none()
        {
            return Err(c"DX YUY2 view requires compatible packed storage");
        }
        let held = self.dx(cid).sample_views.get(&id);
        let changed = !held.is_some_and(|view| {
            view.format == decoded && view.first == range.first_layer && view.count == range.layers
        });
        if changed {
            let kind = mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces);
            let storage = Storage {
                width,
                height: surface.height,
                volume: range.layers,
                kind,
                format: decoded,
                levels: 1,
            };
            let Some(view) = self.define_view(cid, id, storage) else {
                return Err(c"DX YUY2 view storage or budget is unavailable");
            };
            view.first = range.first_layer;
            view.count = range.layers;
        }
        let texture = self.touch_view(cid, id);
        let generation = surface.content_generation;
        if changed || self.dx(cid).sample_views[&id].generation != generation {
            for face in 0..range.layers {
                let layer = range.first_layer + face;
                if let Err(reason) = self.yuy2_face(slot, texture, face, layer, width, format) {
                    self.dx_sample_view_destroy(cid, id);
                    return Err(reason);
                }
            }
        }
        self.view_mut(cid, id).generation = generation;
        Ok(texture)
    }
}
