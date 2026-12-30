use super::wire::{SurfaceEntry, Wire};
use crate::{base::*, svga3d::transfers::Peer};
use thufur_driver_protocol::allocation::resource;
use thufur_svga::{
    format,
    guest::{
        BufferTransfer, DEFINE_SURFACE_V4, SurfaceCommand, SurfaceDefinition, buffer_transfer,
        device_storage_format, image_boxes, surface_command, surface_definition,
        surface_entry_words,
    },
    mips::{self, tile::transfer_tile},
    pixels::{self, compressed},
};

/// Render-target and stream-output bindings: a buffer with either keeps the
/// device's copy, whose filled count stream output keeps beside it.
const STREAM_OUTPUT_BINDINGS: u32 = (1 << 24) | (1 << 26);
const LAYOUT_MIP_PITCH: u32 = 1 << 17;
const CUBE_DEFINITION: u32 = 1;
const FINISHED: u64 = u64::MAX;

fn pixel_bytes(surface: &Surface) -> u32 {
    let format = surface.format;
    [
        pixels::depth::planes::unit(format),
        compressed::unit(format).unwrap_or(0),
        pixels::texel_unit(format),
    ]
    .into_iter()
    .find(|&unit| unit != 0)
    .unwrap_or_else(|| {
        if format::planes(format) > 1
            || matches!(format, SVGA3D_BUFFER | SVGA3D_ALPHA8 | SVGA3D_LUMINANCE8)
        {
            1
        } else if format::depth16(format) || format == SVGA3D_Z_D15S1 || matches!(format, 3..=6) {
            2
        } else {
            4
        }
    })
}

fn image_layout(surface: &Surface, entry: &SurfaceEntry, subresource: u32) -> Option<mips::Image> {
    let samples = surface.samples.max(1);
    let pitch = u32::try_from(u64::from(entry.pitch) * u64::from(samples)).ok()?;
    let format = surface.format;
    let layout = match format {
        SVGA3D_BUFFER => 6,
        SVGA3D_YV12 => 4,
        SVGA3D_NV12 => 1,
        SVGA3D_UYVY | SVGA3D_YUY2 => 3,
        _ if format::packed_rgb(format) => 5,
        _ if compressed::unit(format).is_some() => 2,
        _ => 0,
    };
    mips::image(
        [surface.width, surface.height, surface.depth],
        entry.levels,
        subresource,
        surface.mip_layout.faces.max(1),
        pixel_bytes(surface) * samples,
        [layout, pitch],
        surface.flags & LAYOUT_MIP_PITCH != 0,
    )
}

fn image_count(surface: &Surface, entry: &SurfaceEntry) -> u32 {
    entry.levels * surface.mip_layout.faces.max(1)
}

fn storage_bytes(surface: &Surface, entry: &SurfaceEntry, images: u32) -> Option<u64> {
    let last = images.checked_sub(1)?;
    let image = image_layout(surface, entry, last)?;
    Some(u64::from(image.offset) + u64::from(image.bytes))
}

#[derive(Clone, Copy, Default)]
pub struct Transfer {
    pub readback: bool,
    pub invalidate: bool,
    pub invert: bool,
}

impl Transfer {
    pub fn readback() -> Self {
        Self {
            readback: true,
            ..Self::default()
        }
    }
}

struct Definition(Box<SurfaceDefinition>);

impl Definition {
    fn new(cmd: u32, w: &[u32]) -> R<Self> {
        surface_definition(cmd, w).map(|plan| Self(Box::new(plan)))
    }

    fn from_entry(entry: &SurfaceEntry, id: u32) -> R<Self> {
        let words = surface_entry_words(entry.bytes().try_into().unwrap(), id)?;
        Self::new(DEFINE_SURFACE_V4, &words)
    }

    fn cube(&self) -> bool {
        self.0.definition[1] & CUBE_DEFINITION != 0
    }

    pub fn layers(&self) -> u32 {
        if self.cube() {
            1
        } else {
            self.0.metadata[9].max(1)
        }
    }

    pub fn entry(&self) -> SurfaceEntry {
        let mut entry = SurfaceEntry::empty();
        for (bytes, word) in entry
            .bytes_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.0.metadata)
        {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        entry
    }

    pub fn extended(&self) -> bool {
        u64::from(self.0.metadata[11]) << 32 & !resource::MULTISAMPLE != 0
    }

    fn atomic_views(&self) -> bool {
        // Typeless BGRX copies and staging must retain X bits too; only its
        // ordinary sampling view supplies alpha one.
        let [format, .., flags_high] = self.0.metadata[..12] else {
            unreachable!()
        };
        resource::uav_cast(format, 77)
            && (format == 116 || u64::from(flags_high) << 32 & THUFUR_SURFACE_BIND_UAV != 0)
    }

    pub fn matches(&self, surface: &Surface) -> bool {
        let (definition, metadata) = (&self.0.definition, &self.0.metadata);
        let faces = if self.cube() { 6 } else { metadata[9].max(1) };
        definition[1] == surface.flags
            && definition[2] == surface.format
            && definition[3] == surface.mip_layout.levels.max(1)
            && definition[9] == surface.width
            && definition[10] == surface.height
            && definition[11] == surface.depth
            && metadata[3].max(1) == surface.samples.max(1)
            && surface.mip_layout.faces.max(1) == faces
    }
}

impl State {
    fn define_surface(&mut self, plan: &mut Definition, metadata_only: bool) {
        let (layers, atomic) = (plan.layers(), plan.atomic_views());
        self.surface_define_words(
            &plan.0.definition[..plan.0.words as usize],
            plan.0.metadata[4],
            layers,
            plan.0.metadata[3],
            metadata_only,
            atomic,
        );
    }

    pub fn gb_image(&mut self, slot: u32, subresource: u32) -> Option<mips::Image> {
        if slot >= self.surface_capacity() || !self.surface(slot).defined {
            return None;
        }
        let entry = self.resident::<SurfaceEntry>(self.surface(slot).guest_id)?;
        image_layout(self.surface(slot), &entry, subresource)
    }

    pub fn gb_mob_fits(&mut self, id: u32, bytes: u64) -> bool {
        self.mob_surfaces(id).into_iter().all(|slot| {
            let guest = self.surface(slot).guest_id;
            self.resident::<SurfaceEntry>(guest).is_some_and(|entry| {
                let surface = self.surface(slot);
                let images = image_count(surface, &entry);
                storage_bytes(surface, &entry, images).is_some_and(|needed| needed <= bytes)
            })
        })
    }

    /// Moves part of an image; `Ok(true)` means the transfer must wait.
    fn image_transfer(
        &mut self,
        sid: u32,
        subresource: u32,
        region: Option<&[u32; 6]>,
        transfer: Transfer,
    ) -> R<bool> {
        let entry = self.entry::<SurfaceEntry>(sid);
        let slot = self.surface_lookup(sid).unwrap_or(u32::MAX);
        let found = entry.filter(|_| slot != u32::MAX).and_then(|entry| {
            image_layout(self.surface(slot), &entry, subresource).map(|image| (entry, image))
        });
        let Some((entry, image)) = found else {
            return Err(c"guest-backed image or format is unavailable");
        };
        let plan = image_boxes(
            image.width,
            image.height,
            image.depth,
            region,
            transfer.invert,
        )?;
        let readback = transfer.readback;
        // An unbound surface has no guest destination; resident pixels survive.
        // INVALIDATE permits discarding content; keeping them is legal.
        if (readback && entry.mob == u32::MAX) || transfer.invalidate {
            return Ok(false);
        }
        if self.surface(slot).placed && self.surface(slot).is_buffer() {
            if !readback {
                self.content_written(slot);
            }
            return Ok(false);
        }
        if !self.mob_check(entry.mob, image.offset.into(), image.bytes.into(), readback) {
            return Err(c"guest-backed image exceeds its memory object");
        }
        let missing = self.surface(slot).realization_missing;
        if !self.surface_resident(slot) {
            return Err(c"guest-backed image allocation is not resident");
        }
        let (face, level) = (subresource / entry.levels, subresource % entry.levels);
        let direction = if readback { 2 } else { 1 };
        let mut dma = vec![
            entry.mob,
            image.offset,
            image.pitch,
            sid,
            face,
            level,
            direction,
        ];
        for r in &plan.boxes[..plan.count as usize] {
            if r[3] != 0 && r[4] != 0 && r[5] != 0 {
                dma.extend(r);
                dma.extend(&r[..3]);
            }
        }
        if dma.len() == 7 {
            return Ok(false);
        }
        let errors = self.stat_errors;
        // A reload already copied the MOB, but format/block/plane alignment
        // and every region still use the normal transfer validator.
        let execute = !missing || readback;
        if self.transfer_words(SVGA_3D_CMD_SURFACE_DMA, &dma, Peer::Mob, execute, 0) {
            return Ok(true);
        }
        if errors != self.stat_errors {
            return Err(c"guest-backed image transfer failed");
        }
        if !execute && level == 0 && self.surface(slot).autogen_filter != 0 {
            self.surface_mut(slot).autogen_dirty = true;
        }
        Ok(false)
    }

    /// One bounded tile per call; progress packs the image index and tile
    /// index. Paging can yield between tiles without publishing a partially
    /// copied fence. `Ok(true)` means the step must wait.
    pub fn gb_surface_step(
        &mut self,
        sid: u32,
        readback: bool,
        invalidate: bool,
        progress: &mut u64,
    ) -> R<bool> {
        let slot = self.surface_lookup(sid);
        let found = self.entry::<SurfaceEntry>(sid).zip(slot);
        let Some((entry, slot)) = found else {
            return Err(c"guest-backed surface is not defined");
        };
        let images = image_count(self.surface(slot), &entry);
        let Some(total) = storage_bytes(self.surface(slot), &entry, images) else {
            return Err(c"guest-backed surface image layout is unavailable");
        };
        if readback && entry.mob == u32::MAX {
            *progress = FINISHED;
            return Ok(false);
        }
        if self.surface(slot).placed {
            // Its bytes already are the allocation: the CPU never reads a
            // placed texture, and writes a placed buffer there.
            if !readback && !invalidate {
                if !self.surface(slot).is_buffer() {
                    return Err(c"guest-backed update of a placed surface");
                }
                self.content_written(slot);
            }
            self.surface_mut(slot).dirty = false;
            *progress = FINISHED;
            return Ok(false);
        }
        let missing = self.surface(slot).realization_missing;
        if !invalidate && !self.surface_resident(slot) {
            return Err(c"guest-backed surface allocation is not resident");
        }
        if missing && !readback && !invalidate && entry.mob != u32::MAX && *progress == 0 {
            let surface = self.surface_mut(slot);
            surface.autogen_dirty = surface.autogen_filter != 0;
            *progress = FINISHED;
            return Ok(false);
        }
        if *progress == 0 && !invalidate && !self.mob_check(entry.mob, 0, total, readback) {
            return Err(c"guest-backed surface storage is unavailable");
        }
        let (mut index, mut tile) = ((*progress >> 32) as u32, *progress as u32);
        let image = (index < images)
            .then(|| image_layout(self.surface(slot), &entry, index))
            .flatten();
        let Some(image) = image else {
            return Err(c"guest-backed transfer cursor is invalid");
        };
        let transfer = Transfer {
            readback,
            invalidate,
            invert: false,
        };
        let waiting = if invalidate {
            let waiting = self.image_transfer(sid, index, None, transfer)?;
            index += 1;
            tile = 0;
            waiting
        } else {
            let surface = self.surface(slot);
            let planes = format::planes(surface.format);
            let alignment = match (compressed::unit(surface.format), planes) {
                (Some(_), _) => 4,
                (_, 2..) => 2,
                _ => 1,
            };
            let unit =
                (pixel_bytes(surface) * surface.samples.max(1)).max(if planes > 1 { 2 } else { 1 });
            let (width, height, depth) = (image.width, image.height, image.depth);
            let Some(plan) = transfer_tile([width, height, depth], unit, alignment, tile) else {
                return Err(c"guest-backed transfer tile is invalid");
            };
            let waiting = self.image_transfer(sid, index, Some(&plan.region), transfer)?;
            tile += 1;
            if tile == plan.tiles {
                index += 1;
                tile = 0;
            }
            waiting
        };
        if waiting {
            return Ok(true);
        }
        *progress = if index == images {
            FINISHED
        } else {
            u64::from(index) << 32 | u64::from(tile)
        };
        if index == images && !invalidate {
            self.surface_mut(slot).dirty = false;
        }
        Ok(false)
    }

    pub fn gb_first_pitch(&mut self, slot: u32) -> Option<u32> {
        let surface = *self.surface(slot);
        let entry = self.resident::<SurfaceEntry>(surface.guest_id)?;
        let image = image_layout(&surface, &entry, 0)?;
        (image.offset == 0).then_some(image.pitch)
    }

    pub fn gb_surface_transfer(&mut self, sid: u32, readback: bool, invalidate: bool) -> R {
        let mut progress = 0;
        while progress != FINISHED {
            let waiting = self.gb_surface_step(sid, readback, invalidate, &mut progress)?;
            assert!(!waiting, "only paging waits between tiles");
        }
        Ok(())
    }

    fn gb_surface_define(&mut self, cmd: u32, w: &[u32]) -> R {
        let mut plan = Definition::new(cmd, w)?;
        if plan.extended() && !self.extension_enabled() {
            return Err(c"extended resource flags require the native extension");
        }
        let id = w[0];
        let Some(previous) = self.entry::<SurfaceEntry>(id) else {
            return Err(c"surface ID is outside its object table");
        };
        let errors = self.stat_errors;
        self.define_surface(&mut plan, true);
        if errors != self.stat_errors {
            return Err(c"guest-backed surface definition failed");
        }
        self.surface_binding(id, previous.mob, plan.0.metadata[8]);
        self.store(id, &plan.entry());
        Ok(())
    }

    pub fn gb_residency_valid(&mut self) -> bool {
        (0..self.surface_capacity()).all(|slot| {
            let surface = *self.surface(slot);
            if !surface.defined || (!surface.realization_missing && !surface.cache) {
                return true;
            }
            let Some(entry) = self.resident::<SurfaceEntry>(surface.guest_id) else {
                return false;
            };
            let valid = Definition::from_entry(&entry, surface.guest_id)
                .is_ok_and(|plan| plan.matches(&surface));
            valid
                && (entry.mob == u32::MAX || self.mob(entry.mob).is_some())
                && (!surface.cache
                    || surface.realization_missing
                    || self.mob_segment(entry.mob, 0, 0))
        })
    }

    pub fn gb_surface_mark_placed(&mut self, id: u32) -> bool {
        let Some(slot) = self.surface_lookup(id) else {
            return false;
        };
        let surface = *self.surface(slot);
        if surface.is_buffer() || !surface.realization_missing {
            return false;
        }
        self.surface_mut(slot).placed = true;
        true
    }

    /// Falls back to an unplaced copy if the texture cannot sit at the segment offset.
    fn gb_surface_settle(&mut self, slot: u32) -> bool {
        let surface = *self.surface(slot);
        let placement = self
            .entry::<SurfaceEntry>(surface.guest_id)
            .and_then(|entry| {
                let bytes = self.mob(entry.mob)?.bytes;
                Some((self.mob_segment_offset(entry.mob)?, bytes))
            });
        let Some((offset, room)) = placement else {
            return false;
        };
        if surface.is_buffer() {
            return self.gb_buffer_settle(slot, offset, room.into());
        }
        let layout = &surface.mip_layout;
        let kind = thufur_svga::mips::texture_kind(surface.flags, surface.depth, layout.faces);
        let depth = if kind == thufur_svga::mips::TextureKind::Array {
            layout.faces
        } else {
            surface.depth
        };
        let samples = surface.samples.max(1);
        let format = if samples > 1 {
            format::depth_alias(surface.format)
        } else {
            surface.format
        };
        let segment = self.ext().segment;
        if !self.spaces().settle(
            segment,
            slot,
            offset,
            room.into(),
            [surface.width, surface.height, depth],
            kind,
            format,
            layout.levels.max(1),
            samples,
            surface.atomic_views,
        ) {
            return false;
        }
        let surface = self.surface_mut(slot);
        surface.realization_missing = false;
        surface.cache = true;
        surface.dirty = false;
        // Compressed images otherwise copy through CPU pixels it does not have.
        surface.render_mips |= compressed::unit(surface.format).is_some();
        true
    }

    /// Whether a native driver's buffer lives in its allocation: every one
    /// but those stream output or a render target writes. The UMD writes an
    /// allocation only where no GPU work uses those bytes (a dynamic buffer's
    /// renamed version, a fresh version, or a stage and a copy), and the
    /// device copies into one only once its GPU users are done.
    fn gb_buffer_placeable(&mut self, slot: u32) -> bool {
        let surface = *self.surface(slot);
        surface.format == SVGA3D_BUFFER
            && surface.flags & STREAM_OUTPUT_BINDINGS == 0
            && self.extension_enabled()
            && !self.ext().segment.is_null()
    }

    /// Makes a buffer read its allocation's bytes where they are: updates
    /// copy nothing, and nothing is written back. The backend tracks hazards
    /// on one the GPU may write, so its readers wait for the writes.
    fn gb_buffer_settle(&mut self, slot: u32, offset: u64, room: u64) -> bool {
        let surface = *self.surface(slot);
        if u64::from(surface.width) > room {
            return false;
        }
        let segment = self.ext().segment;
        let tracked = !self.surface_dynamic(slot);
        let Some(placed) = self
            .segments()
            .buffer(segment, offset, surface.width, tracked)
        else {
            return false;
        };
        self.storage_mut(slot).buffer = placed;
        self.buffer_bytes += u64::from(surface.width);
        self.content_generation += 1;
        let generation = self.content_generation;
        let placed = self.surface_mut(slot);
        placed.content_generation = generation;
        placed.realization_missing = false;
        placed.cache = true;
        placed.dirty = false;
        let (id, total) = (surface.guest_id, self.buffer_bytes);
        trace_vmware_3d_buffer(c"placed", id, surface.width.into(), total);
        true
    }

    pub fn gb_surface_realize(&mut self, slot: u32) -> bool {
        if !self.surface(slot).placed && self.gb_buffer_placeable(slot) {
            self.surface_mut(slot).placed = true;
        }
        let saved = *self.surface(slot);
        if saved.placed {
            if self.gb_surface_settle(slot) {
                return true;
            }
            self.surface_mut(slot).placed = false;
        }
        let Some(entry) = self.entry::<SurfaceEntry>(saved.guest_id) else {
            return false;
        };
        let Ok(mut plan) = Definition::from_entry(&entry, saved.guest_id) else {
            return false;
        };
        let images = image_count(&saved, &entry);
        let Some(total) = storage_bytes(&saved, &entry, images) else {
            return false;
        };
        let backed = if entry.mob == u32::MAX {
            saved.initial
        } else {
            self.mob_check(entry.mob, 0, total, false)
        };
        if !backed {
            return false;
        }
        let errors = self.stat_errors;
        self.cache_define = self.mob_segment(entry.mob, 0, 0);
        // Segment buffers are populated directly in shared native storage,
        // rather than allocating and then copying a full CPU buffer on first
        // GPU use.
        self.cache_stream_define = self.cache_define && saved.format == SVGA3D_BUFFER;
        self.define_surface(&mut plan, false);
        self.cache_define = false;
        self.cache_stream_define = false;
        if self.stat_errors != errors {
            return false;
        }
        // The definition now exists, so recursive transfer lookups find storage.
        let shared = self.buffer(slot).handle().is_some();
        let surface = self.surface_mut(slot);
        surface.stream_initialized = saved.stream_initialized || shared;
        surface.stream_filled = saved.stream_filled;
        surface.autogen_filter = saved.autogen_filter;
        let restored = (entry.mob == u32::MAX
            || self
                .gb_surface_transfer(saved.guest_id, false, false)
                .is_ok())
            && (!saved.stream_initialized || self.restore_stream_filled(slot));
        if !restored {
            self.surface_unrealize(slot);
            return false;
        }
        self.surface_mut(slot).autogen_dirty = saved.autogen_dirty;
        true
    }

    fn restore_stream_filled(&mut self, slot: u32) -> bool {
        if self.stream_buffer(slot).is_err() {
            return false;
        }
        let (buffer, mut filled) = (self.buffer(slot).native(), self.surface(slot).stream_filled);
        let restored = self.stream().filled(buffer, &mut filled, true);
        self.surface_mut(slot).stream_filled = filled;
        restored
    }

    pub fn gb_surface_readback(&mut self) -> R {
        for slot in 0..self.surface_capacity() {
            let surface = *self.surface(slot);
            if !surface.defined {
                continue;
            }
            let Some(mut entry) = self.entry::<SurfaceEntry>(surface.guest_id) else {
                continue;
            };
            let mut filled = surface.stream_filled;
            let buffer = self.buffer(slot).native();
            // A placed buffer has no stream-output count.
            if !buffer.is_null()
                && !surface.placed
                && !self.stream().filled(buffer, &mut filled, false)
            {
                return Err(c"surface stream-output readback failed");
            }
            // The native filled byte count and its validity share the two
            // reserved words; the standard flags, sample pattern and stride
            // keep their wire layout.
            let initialized = surface.stream_initialized || !buffer.is_null() && !surface.placed;
            entry.stream_marker = filled | u64::from(initialized) << 63;
            self.store(surface.guest_id, &entry);
        }
        Ok(())
    }

    pub fn gb_surface_table(&mut self, data: &[u8]) -> R {
        if !data.len().is_multiple_of(size_of::<SurfaceEntry>()) {
            return Err(c"imported surface table has a partial entry");
        }
        let defined = || SurfaceEntry::all(data).filter(|(_, entry)| entry.format != 0);
        for (id, entry) in defined() {
            let plan = Definition::from_entry(&entry, id)?;
            if plan.extended() && !self.extension_enabled() {
                return Err(c"extended resource flags require the native extension");
            }
            if self.surface_lookup(id).is_some() {
                return Err(c"imported surface ID is already resident");
            }
        }
        for (id, entry) in defined() {
            let result = self.import_surface(id, &entry);
            if result.is_err() {
                for (undo, _) in defined().take_while(|&(undo, _)| undo <= id) {
                    if self.surface_lookup(undo).is_some() {
                        self.surface_destroy_id(undo);
                    }
                }
                return result;
            }
        }
        Ok(())
    }

    fn import_surface(&mut self, id: u32, entry: &SurfaceEntry) -> R {
        let mut plan = Definition::from_entry(entry, id)?;
        let errors = self.stat_errors;
        self.define_surface(&mut plan, true);
        if let Some(slot) = self.surface_lookup(id) {
            let surface = self.surface_mut(slot);
            surface.stream_filled = entry.stream_marker & i64::MAX as u64;
            surface.stream_initialized = entry.stream_marker >> 63 != 0;
        }
        if errors != self.stat_errors {
            return Err(c"imported surface definition failed");
        }
        if entry.mob != u32::MAX && !self.mob_empty(entry.mob) {
            self.gb_surface_transfer(id, false, false)?;
        }
        Ok(())
    }

    fn surface_bind(
        &mut self,
        id: u32,
        slot: u32,
        entry: &SurfaceEntry,
        plan: &SurfaceCommand,
    ) -> R {
        const READ_BACK_FIRST: u32 = 1;
        const UPDATE_AFTER: u32 = 2;
        let mob = plan.mob;
        let empty = self.mob_empty(mob);
        let mut next = *entry;
        next.mob = mob;
        next.pitch = plan.pitch;
        if mob != u32::MAX {
            let surface = self.surface(slot);
            let total = storage_bytes(surface, &next, image_count(surface, entry));
            let fits = total.is_some_and(|total| {
                if empty {
                    plan.flags & UPDATE_AFTER == 0
                } else {
                    self.mob_check(mob, 0, total, true)
                }
            });
            if !fits {
                return Err(c"surface binding exceeds its memory object");
            }
        }
        // Binding can happen before VidMm chooses physical storage. The later mapping
        // validates this layout; rendering still requires resident bytes.
        let old_segment = self.mob_segment(entry.mob, 0, 0);
        if plan.flags & READ_BACK_FIRST != 0 || (old_segment && self.surface(slot).dirty) {
            self.gb_surface_transfer(id, true, false)?;
        }
        if (old_segment || self.mob_segment(mob, 0, 0)) && !self.surface_unrealize(slot) {
            return Err(c"surface realization release failed");
        }
        self.surface_binding(id, entry.mob, mob);
        self.store(id, &next);
        if self.surface(slot).realization_missing {
            let cache = self.mob_segment(mob, 0, 0);
            self.surface_mut(slot).cache = cache;
        }
        if plan.flags & UPDATE_AFTER != 0 {
            self.gb_surface_transfer(id, false, false)
        } else {
            Ok(())
        }
    }

    /// A complete CPU upload can replace an input's host storage while older
    /// draws keep reading their immutable version.
    fn replace_upload_storage(&mut self, id: u32, slot: u32, mob: u32) -> R {
        let surface = *self.surface(slot);
        // Validate the complete guest source before replacing live storage.
        if !self.mob_check(mob, 0, surface.width.into(), false) {
            return Err(c"buffer upload exceeds its memory object");
        }
        let (mut handle, mut data) = (std::ptr::null_mut(), std::ptr::null_mut());
        if !self
            .stream()
            .replace_buffer(self.buffer(slot).native(), &mut handle, &mut data)
        {
            return Err(c"native buffer upload storage allocation failed");
        }
        let Some(data) = std::ptr::NonNull::new(data.cast()) else {
            return Err(c"native buffer upload storage allocation failed");
        };
        self.storage_mut(slot).buffer = Buffer::Native { handle, data };
        let generation = self.stream_generation;
        let surface = self.surface_mut(slot);
        surface.stream_user = generation;
        let (width, total) = (surface.width.into(), self.buffer_bytes);
        trace_vmware_3d_buffer(c"upload-version", id, width, total);
        Ok(())
    }

    fn upload_replaces(&self, entry: &SurfaceEntry, slot: u32) -> bool {
        let surface = self.surface(slot);
        surface.format == SVGA3D_BUFFER
            && surface.cache
            && !surface.placed
            && self.buffer(slot).handle().is_some()
            && self.stream_pending
            && surface.stream_user > self.stream_generation
            && !self.stream_written
            && !self.draw_pending
            && surface.flags & STREAM_OUTPUT_BINDINGS == 0
            && entry.levels == 1
            && surface.height == 1
            && surface.depth == 1
    }

    pub fn gb_surface_command(&mut self, cmd: u32, w: &[u32]) -> R {
        // VMware's UMD names a new surface it never wrote, usually before it
        // has a memory object. Uninitialized resources are undefined in D3D, so
        // only a surface with zeroed backing has anything to take.
        let cmd = match cmd {
            SVGA_3D_CMD_UPDATE_ZERO_SURFACE => {
                let bound = w.first().and_then(|&id| self.entry::<SurfaceEntry>(id));
                if bound.is_none_or(|entry| entry.mob == u32::MAX) {
                    return Ok(());
                }
                SVGA_3D_CMD_UPDATE_GB_SURFACE
            }
            _ => cmd,
        };
        if matches!(
            cmd,
            SVGA_3D_CMD_DEFINE_GB_SURFACE
                | SVGA_3D_CMD_DEFINE_GB_SURFACE_V2
                | SVGA_3D_CMD_DEFINE_GB_SURFACE_V3
                | SVGA_3D_CMD_DEFINE_GB_SURFACE_V4
        ) {
            return self.gb_surface_define(cmd, w);
        }
        let Some(&id) = w.first() else {
            return Err(c"missing guest-backed surface ID");
        };
        let found = self
            .entry::<SurfaceEntry>(id)
            .filter(|entry| entry.format != 0);
        let Some((entry, slot)) = found.zip(self.surface_lookup(id)) else {
            return Err(c"guest-backed surface is not defined");
        };
        let buffer = self.surface(slot).format == SVGA3D_BUFFER;
        let metadata = entry.words();
        let plan = surface_command(cmd, w, &metadata, buffer)?;
        if plan.kind == 0 {
            return Ok(());
        }
        let (readback, invalidate) = (plan.readback != 0, plan.invalidate != 0);
        let upload = plan.kind >= 3 && !readback && !invalidate;
        if plan.kind >= 3 {
            let writable = if readback && !invalidate {
                entry.mob == u32::MAX
                    || self.extension_write_access(THUFUR_EXT_OBJECT_MOB, entry.mob)
            } else {
                self.extension_write_access(THUFUR_EXT_OBJECT_SURFACE, id)
            };
            if !writable {
                return Err(c"guest-backed transfer destination is not writable");
            }
        }
        if plan.kind == 4 && upload && self.upload_replaces(&entry, slot) {
            self.replace_upload_storage(id, slot, entry.mob)?;
        }
        let surface = self.surface(slot);
        let stale = !buffer || surface.stream_user > self.stream_generation;
        if self.extension_enabled()
            && upload
            && self.stream_pending
            && !self.surface_dynamic(slot)
            && stale
        {
            match self.command_publish() {
                Status::Done => {}
                Status::Pending => return Ok(()),
                Status::Failed(_) => return Err(c"guest-backed upload synchronization failed"),
            }
        }
        match plan.kind {
            1 => {
                self.surface_destroy_id(id);
                self.store(id, &SurfaceEntry::empty());
                Ok(())
            }
            2 => self.surface_bind(id, slot, &entry, &plan),
            4 => self.gb_surface_transfer(id, readback, invalidate),
            _ => {
                let region = (plan.has_box != 0).then_some(&plan.box_);
                let transfer = Transfer {
                    readback,
                    invalidate,
                    invert: plan.invert != 0,
                };
                self.image_transfer(id, plan.level, region, transfer)
                    .map(|_| ())
            }
        }
    }

    pub fn gb_buffer_transfer(&mut self, cmd: u32, w: &[u32], execute: bool) -> R {
        let mut plan = buffer_transfer(cmd, w)?;
        let target = if plan.dma[6] == 2 {
            plan.dma[0]
        } else {
            plan.dma[3]
        };
        if !self.extension_write_access(THUFUR_EXT_OBJECT_SURFACE, target) {
            return Err(c"buffer transfer destination is not writable");
        }
        if plan.readback != 0 && !self.backing_writable(target) {
            return Err(c"buffer transfer readback memory object is not writable");
        }
        if let Some(slot) = self.surface_slot(plan.dma[3]) {
            let levels = self.surface(slot).mip_layout.levels.max(1);
            plan.dma[4] = plan.dma[5] / levels;
            plan.dma[5] %= levels;
        }
        if execute && cmd != SVGA_3D_CMD_DX_TRANSFER_TO_BUFFER && self.buffer_load(&plan) {
            return Ok(());
        }
        let errors = self.stat_errors;
        let peer = if plan.readback != 0 {
            Peer::BufferReadback
        } else {
            Peer::Buffer
        };
        self.transfer_words(
            SVGA_3D_CMD_SURFACE_DMA,
            &plan.dma,
            peer,
            execute,
            plan.slice_pitch,
        );
        if errors == self.stat_errors {
            Ok(())
        } else {
            Err(c"buffer transfer failed")
        }
    }

    /// GPU-copies rows when both ends live in the segment. The guest keeps the
    /// rows until the submission retires, and the buffer's own storage is used
    /// as source because the segment buffer aliases the texture and partial
    /// self-copies are disallowed.
    fn buffer_load(&mut self, plan: &BufferTransfer) -> bool {
        let [buffer, offset, pitch, image, face, level, _] = plan.dma[..7] else {
            return false;
        };
        let (Some(source), Some(target)) = (self.surface_slot(buffer), self.surface_slot(image))
        else {
            return false;
        };
        if !self.surface(target).placed
            || self.surface(target).is_buffer()
            || !self.surface_resident(source)
            || !self.surface_resident(target)
            || !self.surface(source).placed
        {
            return false;
        }
        let Some(layout) = self.image_layout(target, face, level) else {
            return false;
        };
        let [x, y, z, width, height, depth] = plan.dma[7..13] else {
            return false;
        };
        // Blocks reach the image's edge or end on a block's.
        let block = if compressed::unit(layout.format).is_some() {
            4
        } else {
            1
        };
        let whole = |at: u32, size: u32, limit: u32| {
            size != 0
                && at.is_multiple_of(block)
                && at
                    .checked_add(size)
                    .is_some_and(|end| end <= limit && (end == limit || end.is_multiple_of(block)))
        };
        let (unit, slice) = (layout.unit, plan.slice_pitch);
        let rows = u64::from(height.div_ceil(block));
        let row = u64::from(width.div_ceil(block)) * u64::from(unit);
        let end = u64::from(offset)
            + u64::from(depth.saturating_sub(1)) * u64::from(slice)
            + rows.saturating_sub(1) * u64::from(pitch)
            + row;
        if self.surface(target).samples > 1
            || !whole(x, width, layout.image_width)
            || !whole(y, height, layout.image_height)
            || depth == 0
            || z.checked_add(depth)
                .is_none_or(|end| end > layout.image_depth)
            || !offset.is_multiple_of(unit)
            || !pitch.is_multiple_of(unit)
            || u64::from(pitch) < row
            || u64::from(slice) < rows * u64::from(pitch)
            || end > u64::from(self.surface(source).width)
        {
            return false;
        }
        // The backend copies nothing into a texture that holds other bytes
        // than these rows, which the transfer below converts.
        let rows_of = self.buffer(source).native();
        let copied = !rows_of.is_null()
            && self.segments().load(
                rows_of,
                offset,
                pitch,
                slice,
                target,
                face,
                level,
                &[x, y, z, width, height, depth],
            ) == 0;
        if copied {
            self.content_written(target);
            self.command_surface_write(target);
            let surface = self.surface_mut(target);
            if level == 0 && surface.autogen_filter != 0 {
                surface.autogen_dirty = true;
            }
        }
        copied
    }

    fn backing_writable(&mut self, sid: u32) -> bool {
        self.entry::<SurfaceEntry>(sid)
            .is_none_or(|entry| self.extension_write_access(THUFUR_EXT_OBJECT_MOB, entry.mob))
    }

    /// Both slots may refer to the same buffer.
    pub fn copy_buffer_bytes(&mut self, slots: (u32, u32), from: u32, to: u32, bytes: u32) {
        // Callers checked both ranges against their buffers.
        let (from, to, bytes) = (from as usize, to as usize, bytes as usize);
        let slots = [slots.0 as usize, slots.1 as usize];
        if slots[0] == slots[1] {
            if let Some(data) = self.surfaces[slots[0]].buffer_bytes_mut() {
                data.copy_within(from..from + bytes, to);
            }
        } else if let Ok([source, target]) = self.surfaces.get_disjoint_mut(slots)
            && let Some((source, target)) = source.buffer_bytes().zip(target.buffer_bytes_mut())
        {
            target[to..to + bytes].copy_from_slice(&source[from..from + bytes]);
        }
        let slots = (slots[0] as u32, slots[1] as u32);
        self.content_generation += 1;
        self.surface_mut(slots.1).content_generation = self.content_generation;
        self.command_surface_write(slots.1);
    }

    fn copy_buffers(&mut self, slots: (u32, u32), dst: u32, cmd: u32, w: &[u32]) -> R {
        let whole = cmd == SVGA_3D_CMD_WHOLE_SURFACE_COPY;
        let intra = cmd == SVGA_3D_CMD_INTRA_SURFACE_COPY;
        let staging = cmd == SVGA_3D_CMD_DX_STAGING_BUFFER_COPY;
        let (source, target) = (self.surface(slots.0).width, self.surface(slots.1).width);
        let (from, to, bytes) = if whole {
            (0, 0, source)
        } else if intra {
            (w[9], w[3], w[6])
        } else {
            (w[3], w[2], w[4])
        };
        if from > source
            || bytes > source - from
            || to > target
            || bytes > target - to
            || (whole && source != target)
            || (intra
                && (w[2] != 0 || w[4..6] != [0, 0] || w[7..9] != [1, 1] || w[10..12] != [0, 0]))
        {
            return Err(c"buffer copy exceeds source or destination");
        }
        let readback = staging && w[5] & 1 != 0;
        if readback {
            let available = self
                .entry::<SurfaceEntry>(dst)
                .is_some_and(|entry| self.mob_check(entry.mob, to.into(), bytes.into(), true));
            if !available {
                return Err(c"staging readback range is unavailable");
            }
        }
        if !self.stream_sync() {
            return Err(c"stream-output copy synchronization failed");
        }
        self.copy_buffer_bytes(slots, from, to, bytes);
        if readback {
            let region = [to, 0, 0, bytes, 1, 1];
            self.image_transfer(dst, 0, Some(&region), Transfer::readback())?;
        }
        Ok(())
    }

    pub fn gb_copy_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let whole = cmd == SVGA_3D_CMD_WHOLE_SURFACE_COPY;
        let intra = cmd == SVGA_3D_CMD_INTRA_SURFACE_COPY;
        let staging = cmd == SVGA_3D_CMD_DX_STAGING_BUFFER_COPY;
        let wanted = match (whole, intra, staging) {
            (true, ..) => 2,
            (_, true, _) => 12,
            (_, _, true) => 6,
            _ => 5,
        };
        if w.len() != wanted {
            return Err(c"invalid surface or buffer copy length");
        }
        let src = if intra || whole { w[0] } else { w[1] };
        let dst = if whole { w[1] } else { w[0] };
        if !self.extension_write_access(THUFUR_EXT_OBJECT_SURFACE, dst) {
            return Err(c"copy destination is not writable");
        }
        if staging && w[5] & 1 != 0 && !self.backing_writable(dst) {
            return Err(c"staging readback destination is not writable");
        }
        let source_slot = self.surface_slot(src).unwrap_or(u32::MAX);
        let target_slot = self.surface_slot(dst).unwrap_or(u32::MAX);
        if source_slot == u32::MAX
            || target_slot == u32::MAX
            || (intra && w[1] != 0)
            || (staging && w[5] & !0x101 != 0)
        {
            return Err(c"copy resource, subresource or staging flags are unsupported");
        }
        let (source, target) = (*self.surface(source_slot), *self.surface(target_slot));
        if self.buffer(source_slot).is_some() && self.buffer(target_slot).is_some() {
            return self.copy_buffers((source_slot, target_slot), dst, cmd, w);
        }
        let levels = source.mip_layout.levels.max(1);
        let faces = source.mip_layout.faces.max(1);
        if (!whole && !intra)
            || (whole
                && (source.width != target.width
                    || source.height != target.height
                    || source.depth != target.depth
                    || levels != target.mip_layout.levels.max(1)
                    || faces != target.mip_layout.faces.max(1)))
        {
            return Err(c"copy requires matching image layouts or buffer surfaces");
        }
        let mut copy = [
            src,
            0,
            0,
            dst,
            0,
            0,
            0,
            0,
            0,
            source.width,
            source.height,
            1,
            0,
            0,
            0,
        ];
        if intra {
            (copy[2], copy[5]) = (w[2], w[2]);
            copy[6..].copy_from_slice(&w[3..12]);
        }
        for face in 0..if whole { faces } else { 1 } {
            for level in 0..if whole { levels } else { 1 } {
                if whole {
                    (copy[1], copy[4]) = (face, face);
                    (copy[2], copy[5]) = (level, level);
                    copy[9] = (source.width >> level).max(1);
                    copy[10] = (source.height >> level).max(1);
                    copy[11] = (source.depth >> level).max(1);
                }
                let errors = self.stat_errors;
                self.copy_execute(&copy, true, false);
                if errors != self.stat_errors {
                    return Err(c"surface copy failed");
                }
            }
        }
        Ok(())
    }

    pub fn staging_readback(&mut self, dst: u32, region: Option<(u32, &[u32; 6])>) -> R {
        if !self.backing_writable(dst) {
            return Err(c"staging readback destination is not writable");
        }
        match region {
            None => self.gb_surface_transfer(dst, true, false),
            Some((subresource, region)) => self
                .image_transfer(dst, subresource, Some(region), Transfer::readback())
                .map(|_| ()),
        }
    }

    pub fn gb_copy_readback(&mut self, w: &[u32]) -> R {
        if w.len() != 11 {
            return Err(c"invalid surface copy/readback length");
        }
        let (src, dst) = (w[0], w[1]);
        if !self.extension_write_access(THUFUR_EXT_OBJECT_SURFACE, dst) {
            return Err(c"copy/readback surface is not writable");
        }
        let source = self.surface_slot(src).unwrap_or(u32::MAX);
        let target = self.surface_slot(dst).unwrap_or(u32::MAX);
        if !self.backing_writable(dst) {
            return Err(c"copy/readback memory object is not writable");
        }
        let bound = self.entry::<SurfaceEntry>(dst).filter(|entry| {
            source != u32::MAX
                && target != u32::MAX
                && device_storage_format(entry.format) == self.surface(target).format
        });
        let Some(entry) = bound else {
            return Err(c"copy/readback requires a bound guest-backed destination");
        };
        if self.buffer(source).is_some() && self.buffer(target).is_some() {
            if w[3..5] != [0, 0] || w[6..8] != [1, 1] || w[9..11] != [0, 0] {
                return Err(c"buffer copy/readback requires a one-dimensional box");
            }
            let copy = [dst, src, w[2], w[8], w[5], 1];
            return self.gb_copy_command(SVGA_3D_CMD_DX_STAGING_BUFFER_COPY, &copy);
        }
        let available = image_layout(self.surface(target), &entry, 0).is_some_and(|image| {
            self.mob_check(entry.mob, image.offset.into(), image.bytes.into(), true)
        });
        if !available {
            return Err(c"copy/readback destination memory is unavailable");
        }
        let mut copy = [0; 15];
        (copy[0], copy[3]) = (src, dst);
        copy[6..].copy_from_slice(&w[2..11]);
        let errors = self.stat_errors;
        self.copy_execute(&copy, true, false);
        if errors != self.stat_errors {
            return Err(c"surface copy/readback failed");
        }
        let region = w[2..].first_chunk::<6>();
        self.image_transfer(dst, 0, region, Transfer::readback())
            .map(|_| ())
    }
}
