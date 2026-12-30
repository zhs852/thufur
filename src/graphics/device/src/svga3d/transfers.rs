use crate::{
    backend::{MipStorage, Workspace},
    base::*,
    guest::wire::SurfaceEntry,
    host::Access,
};
use std::{
    mem,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    slice,
};
use thufur_svga::{
    TRANSIENT_BYTES, format, mips, pixels, staging,
    transfer::{self, CopyStorage, Layout, Plan, Rect, Stretch},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Peer {
    Gmr,
    Mob,
    Buffer,
    /// A buffer whose bytes are also written back to its memory object.
    BufferReadback,
}

impl Peer {
    fn guest_memory(self) -> bool {
        matches!(self, Self::Gmr | Self::Mob)
    }
}

enum Staging {
    Lent(NonNull<u8>, usize),
    Workspace(Workspace),
    Owned(Vec<u8>),
}

impl Deref for Staging {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            // SAFETY: The backend lends the readback for the command.
            Self::Lent(data, bytes) => unsafe { slice::from_raw_parts(data.as_ptr(), *bytes) },
            Self::Workspace(workspace) => workspace,
            Self::Owned(data) => data,
        }
    }
}

impl DerefMut for Staging {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            // SAFETY: As for `deref`, and only this transfer uses it.
            Self::Lent(data, bytes) => unsafe { slice::from_raw_parts_mut(data.as_ptr(), *bytes) },
            Self::Workspace(workspace) => workspace,
            Self::Owned(data) => data,
        }
    }
}

fn rows(plans: &[Plan], count: usize) -> impl Iterator<Item = (&Plan, &Rect, u64, u64)> {
    plans.iter().flat_map(move |plan| {
        plan.rects[..count].iter().flat_map(move |rect| {
            (0..u64::from(rect.depth))
                .flat_map(move |z| (0..u64::from(rect.rows)).map(move |row| (plan, rect, z, row)))
        })
    })
}

fn peer_offset(plan: &Plan, rect: &Rect, z: u64, row: u64) -> u64 {
    rect.peer_offset + row * u64::from(plan.peer_stride) + z * plan.peer_slice
}

struct Timing {
    profile: bool,
    phase: i64,
    allocated: i64,
    readback: i64,
    copied: i64,
}

impl Timing {
    fn lap(&mut self, s: &State) -> i64 {
        if !self.profile {
            return 0;
        }
        let now = s.now();
        let elapsed = now - self.phase;
        self.phase = now;
        elapsed
    }
}

struct Span {
    peer: Peer,
    id: u32,
    offset: u64,
    bytes: u32,
    write: bool,
}

impl Slot {
    fn cpu_image(&mut self, face: u32, level: u32) -> Option<&mut [u8]> {
        if self.storage.mips.is_none() {
            return self.buffer_bytes_mut();
        }
        let start = self.surface.mip_layout.image_start(face, level);
        self.storage.mips.as_deref_mut()?.get_mut(start..)
    }

    fn holds_cpu_image(&self, face: u32, level: u32) -> bool {
        match &self.storage.mips {
            Some(mips) => self.surface.mip_layout.image_start(face, level) <= mips.len(),
            None => self.buffer_bytes().is_some(),
        }
    }
}

trait ImageStart {
    fn image_start(&self, face: u32, level: u32) -> usize;
}

impl ImageStart for mips::Layout {
    fn image_start(&self, face: u32, level: u32) -> usize {
        self.offset[level as usize] as usize + face as usize * (self.bytes / self.faces) as usize
    }
}

impl State {
    fn cpu_image(&mut self, slot: u32, face: u32, level: u32, bytes: u64) -> Option<&mut [u8]> {
        let bytes = usize::try_from(bytes).ok()?;
        self.surfaces[slot as usize]
            .cpu_image(face, level)?
            .get_mut(..bytes)
    }

    pub fn content_written(&mut self, slot: u32) {
        self.content_generation += 1;
        self.surface_mut(slot).content_generation = self.content_generation;
    }

    pub fn transfer_command(&mut self, cmd: u32, bytes: u32) {
        let w = self.fifo_words::<{ 10 + 9 * transfer::RECTS }>(bytes / 4);
        let words = bytes as usize / 4;
        if words > w.len() {
            self.stat_errors += 1;
            let reason = c"invalid transfer command length";
            self.command_error(cmd, bytes, reason);
            return;
        }
        self.transfer_words(cmd, &w[..words], Peer::Gmr, true, 0);
    }

    fn transfer_io(
        &mut self,
        span: Span,
        mut data: Option<&mut [u8]>,
        work: Option<&mut u32>,
    ) -> bool {
        let Span {
            peer,
            id,
            offset,
            bytes,
            write,
        } = span;
        let validate = data.is_none();
        // Guest backing is the guest's bytes, never native GPU buffer
        // storage; the caller checks the surface's dependency once.
        let access = |data, write| Access::new(data, bytes.into(), write);
        match peer {
            Peer::Gmr => return self.gmr_io(id, offset, access(data, write), work),
            Peer::Mob => return self.mob_io(id, offset, access(data, write), work),
            Peer::Buffer | Peer::BufferReadback => {}
        }
        let Some(slot) = self.surface_slot(id) else {
            return false;
        };
        let width = u64::from(self.surface(slot).width);
        if !self.buffer(slot).is_some() || offset > width || u64::from(bytes) > width - offset {
            return false;
        }
        if !validate && self.readback_source == Readback::None && !self.stream_surface_sync(slot) {
            return false;
        }
        if peer == Peer::BufferReadback {
            let entry = self
                .entry::<SurfaceEntry>(id)
                .filter(|entry| entry.format == SVGA3D_BUFFER);
            let Some(entry) = entry.filter(|_| write) else {
                return false;
            };
            if !self.mob_io(entry.mob, offset, access(data.as_deref_mut(), true), work) {
                return false;
            }
        }
        if let Some(data) = data {
            let range = offset as usize..offset as usize + bytes as usize;
            let buffer = &mut self.buffer_bytes_mut(slot).unwrap()[range];
            if write {
                buffer.copy_from_slice(data);
                self.content_written(slot);
                self.command_surface_write(slot);
            } else {
                data.copy_from_slice(buffer);
            }
        }
        true
    }

    fn depth_transfer(&mut self, slot: u32, pixels: &mut [u8], upload: bool) -> bool {
        let surface = *self.surface(slot);
        let state = self.state();
        let (width, height) = (surface.width, surface.height);
        let texels = width as usize * height as usize;
        let d16 = format::depth16(surface.format) || surface.format == SVGA3D_Z_D15S1;
        if upload {
            let words = if d16 {
                staging::depth16_unpack(pixels, width, height)
            } else {
                pixels.get(..texels * 4).map(|pixels| {
                    pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|word| u32::from_le_bytes(*word))
                        .collect()
                })
            };
            let Some(words) = words else {
                return false;
            };
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
            return state.write(slot, 0, &bytes) == 0;
        }
        let Some(mut bytes) = zeroed_bytes(texels as u64 * 4) else {
            return false;
        };
        if state.read(slot, 0, &mut bytes) != 0 {
            return false;
        }
        let words = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_ne_bytes(*word));
        if d16 {
            return staging::depth16_pack(&words.collect::<Vec<_>>(), pixels, width, height);
        }
        for (pixel, word) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *pixel = word.to_le_bytes();
        }
        true
    }

    pub fn image_layout(&self, sid: u32, face: u32, level: u32) -> Option<Layout> {
        let surface = self.defined(sid)?;
        let mips = &surface.mip_layout;
        if level >= mips.levels.max(1) || face >= mips.faces.max(1) {
            return None;
        }
        let format = surface.format;
        let depth_unit = pixels::depth::planes::unit(format);
        let unit = if (surface.render_mips || surface.samples > 1) && depth_unit != 0 {
            depth_unit
        } else if let Some(unit) = pixels::compressed::unit(format) {
            unit
        } else if pixels::texel_unit(format) != 0 {
            pixels::texel_unit(format)
        } else if self.buffer(sid).is_some()
            || format::planes(format) > 1
            || matches!(format, SVGA3D_ALPHA8 | SVGA3D_LUMINANCE8)
        {
            1
        } else if format::depth16(format) || format == SVGA3D_Z_D15S1 || matches!(format, 3..=6) {
            2
        } else {
            4
        };
        Some(Layout {
            image_width: (surface.width >> level).max(1),
            image_height: (surface.height >> level).max(1),
            image_depth: (surface.depth >> level).max(1),
            unit: unit * surface.samples.max(1),
            format,
            ..Layout::zeroed()
        })
    }

    pub fn image_io(
        &mut self,
        sid: u32,
        face: u32,
        level: u32,
        pixels: &mut [u8],
        upload: bool,
    ) -> bool {
        if !self.stream_surface_sync(sid) {
            return false;
        }
        let Some(layout) = self.image_layout(sid, face, level) else {
            return false;
        };
        if pixels.len() as u64 != format::image_bytes(&layout) {
            return false;
        }
        if upload {
            self.command_surface_write(sid);
        } else if level != 0 && !self.mips_sync(sid) {
            return false;
        }
        let surface = *self.surface(sid);
        if surface.samples > 1 {
            return self
                .multisample()
                .transfer(sid, face, 0, surface.height, pixels, upload)
                == 0;
        }
        if surface.render_mips {
            let (storage, mipmaps) = (self.mip_storage(), self.mipmaps());
            let status = if upload {
                storage.upload(sid, face, level, pixels)
            } else {
                mipmaps.read(sid, face, level, pixels)
            };
            if status != 0 {
                return false;
            }
            if upload && level == 0 && surface.autogen_filter != 0 {
                self.surface_mut(sid).autogen_dirty = true;
            }
            return true;
        }
        if !self.surfaces[sid as usize].holds_cpu_image(face, level) {
            if format::depth16(surface.format)
                || surface.format == SVGA3D_Z_D15S1
                || format::packed_depth(surface.format)
            {
                return self.depth_transfer(sid, pixels, upload);
            }
            return if upload {
                self.renderer().upload(sid, pixels) == 0
            } else {
                self.renderer().readback(sid, pixels)
            };
        }
        let Some(storage) = self.cpu_image(sid, face, level, pixels.len() as u64) else {
            return false;
        };
        if !upload {
            pixels.copy_from_slice(storage);
            return true;
        }
        if surface.format == SVGA3D_X8R8G8B8 {
            pixels
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .for_each(|pixel| pixel[3] = 255);
        }
        storage.copy_from_slice(pixels);
        self.content_written(sid);
        let mips = self.mips(sid).is_some();
        let surface = self.surface_mut(sid);
        if level == 0 && surface.autogen_filter != 0 {
            surface.autogen_dirty = true;
        }
        if mips {
            surface.luminance_dirty = true;
        }
        true
    }

    pub fn stretch_raw(&mut self, blit: &Stretch, source: &Layout, target: &Layout) -> R {
        let (Some(mut input), Some(mut output)) = (
            zeroed_bytes(format::image_bytes(source)),
            zeroed_bytes(format::image_bytes(target)),
        ) else {
            return Err(c"STRETCHBLT staging allocation failed");
        };
        if !self.image_io(
            blit.source,
            blit.source_face,
            blit.source_level,
            &mut input,
            false,
        ) || !self.image_io(
            blit.target,
            blit.target_face,
            blit.target_level,
            &mut output,
            false,
        ) {
            return Err(c"backend STRETCHBLT readback failed");
        }
        staging::stretch_raw(&input, &mut output, source, target, blit)?;
        if self.image_io(
            blit.target,
            blit.target_face,
            blit.target_level,
            &mut output,
            true,
        ) {
            Ok(())
        } else {
            Err(c"backend STRETCHBLT upload failed")
        }
    }

    /// Returns `true` while an async readback is pending.
    pub fn transfer_words(
        &mut self,
        cmd: u32,
        w: &[u32],
        peer: Peer,
        execute: bool,
        slice_pitch: u32,
    ) -> bool {
        match self.transfer(cmd, w, peer, execute, slice_pitch) {
            Ok(pending) => pending,
            Err(reason) => {
                self.reject(cmd, w.len() as u32 * 4, reason);
                false
            }
        }
    }

    fn transfer(
        &mut self,
        cmd: u32,
        w: &[u32],
        peer: Peer,
        execute: bool,
        slice_pitch: u32,
    ) -> R<bool> {
        let dma = cmd == SVGA_3D_CMD_SURFACE_DMA;
        if w.len() > 10 + 9 * transfer::RECTS {
            return Err(c"invalid transfer command length");
        }
        let request = transfer::decode(w, dma)?;
        let (count, mip, face) = (request.count, request.mip, request.face);
        let write = request.direction == 2;
        let sid = self
            .surface_slot(request.surface)
            .ok_or(c"invalid transfer surface or rectangle count")?;
        if execute && self.readback_source == Readback::None && !self.stream_surface_sync(sid) {
            return Err(c"stream-output transfer synchronization failed");
        }
        let surface = *self.surface(sid);
        if surface.samples > 1 && !dma {
            return Err(c"multisample surfaces require an explicit color resolve");
        }
        if !dma {
            self.screen_present(sid, &w[1..][..count as usize * 6])?;
            return Ok(false);
        }
        let mut layout = self
            .image_layout(sid, face, mip)
            .ok_or(c"invalid texture mip")?;
        let storage = self.surfaces[sid as usize].holds_cpu_image(face, mip);
        let planes = format::planes(surface.format) as usize;
        let surface_bytes = format::image_bytes(&layout);
        layout.dma = 1;
        (layout.pitch, layout.limit, layout.guest_offset) =
            (request.pitch, request.limit, request.guest_offset);
        layout.slice_pitch = slice_pitch;
        if !(1..=transfer::RECTS as u32).contains(&count) {
            return Err(c"invalid transfer pointers or rectangle count");
        }
        let plans = transfer::transfer_planes(&w[7..7 + 9 * count as usize], &layout)?;
        let plans = &plans[..planes];
        let count = count as usize;
        let total: u64 = plans.iter().map(|plan| plan.total).sum();
        // Validate every guest row before changing any destination; the
        // geometry, pitch and byte budgets hold for the whole list.
        let mut work = 0;
        for (plan, rect, z, row) in rows(plans, count) {
            let offset = peer_offset(plan, rect, z, row);
            let span = Span {
                peer,
                id: request.gmr,
                offset,
                bytes: rect.row_bytes,
                write,
            };
            if !self.transfer_io(span, None, Some(&mut work)) {
                return Err(if peer.guest_memory() {
                    c"DMA guest range is not accessible RAM"
                } else {
                    c"DMA buffer range or MOB backing is unavailable"
                });
            }
        }
        if !execute {
            return Ok(false);
        }
        let kind = mips::texture_kind(surface.flags, surface.depth, surface.mip_layout.faces);
        let color_regions = surface.samples <= 1
            && (!write || total < surface_bytes)
            && !storage
            && !(write && peer == Peer::Mob)
            && layout.image_depth == 1
            && matches!(surface.format, 1 | 2 | 68)
            && kind != mips::TextureKind::Volume;
        let raw_regions = !storage && !color_regions;
        let staged_bytes = total;
        if staged_bytes > TRANSIENT_BYTES {
            return Err(c"transfer staging exceeds the transient limit");
        }
        let profile = tracing_vmware_3d_transfer_timing();
        let started = if profile { self.now() } else { 0 };
        let mut timing = Timing {
            profile,
            phase: started,
            allocated: 0,
            readback: 0,
            copied: 0,
        };
        'transferred: {
            if color_regions && !write {
                let backend = self.shared_backend();
                let upload: &dyn MipStorage = &*backend;
                let mut fill =
                    |data: &mut [u8]| self.fill_upload(peer, request.gmr, &plans[0], count, data);
                if upload.upload_regions(
                    sid,
                    face,
                    mip,
                    &plans[0],
                    count as u32,
                    total as usize,
                    &mut fill,
                ) != 0
                {
                    return Err(c"backend color region upload failed");
                }
                if mip == 0 && surface.autogen_filter != 0 {
                    self.surface_mut(sid).autogen_dirty = true;
                }
                break 'transferred;
            }
            if storage && !write {
                // Move storage out of `self` so it can be mutated while
                // `transfer_io` borrows `self`.
                let mut held = Slot {
                    surface,
                    storage: mem::take(self.storage_mut(sid)),
                };
                let landed = (|| {
                    let image = held.cpu_image(face, mip).ok_or(c"invalid texture mip")?;
                    let limit = (image.len() as u64).min(surface_bytes);
                    for (plan, rect, z, row) in rows(plans, count) {
                        let at = rect.surface_offset
                            + row * u64::from(plan.surface_stride)
                            + z * plan.surface_slice;
                        if at + u64::from(rect.row_bytes) > limit {
                            return Err(c"transfer copy exceeds storage");
                        }
                        let target = &mut image[at as usize..][..rect.row_bytes as usize];
                        let span = Span {
                            peer,
                            id: request.gmr,
                            offset: peer_offset(plan, rect, z, row),
                            bytes: rect.row_bytes,
                            write: false,
                        };
                        if !self.transfer_io(span, Some(target), None) {
                            return Err(c"DMA mapping changed after validation");
                        }
                    }
                    Ok(())
                })();
                *self.storage_mut(sid) = held.storage;
                landed?;
                timing.copied = timing.lap(self);
                self.content_written(sid);
                if !self.buffer(sid).is_some() {
                    let surface = self.surface_mut(sid);
                    surface.luminance_dirty = true;
                    if mip == 0 && surface.autogen_filter != 0 {
                        surface.autogen_dirty = true;
                    }
                }
                break 'transferred;
            }
            let staged = staged_bytes as usize;
            let mut staging = if self.readback_source == Readback::Copy {
                let completion = self.commands().nodes[crate::extension::COPY].completion;
                self.copies()
                    .read_buffer(completion, staged)
                    .map(|data| Staging::Lent(data, staged))
            } else if self.readback_source == Readback::Display {
                self.residency()
                    .read_buffer(staged)
                    .map(|data| Staging::Lent(data, staged))
            } else if (raw_regions || storage) && staged <= self.image_workspace().bytes() {
                self.workspace().map(Staging::Workspace)
            } else {
                zeroed_bytes(staged_bytes).map(Staging::Owned)
            }
            .ok_or(c"transfer staging allocation failed")?;
            timing.allocated = timing.lap(self);
            let total_bytes = total as usize;
            if storage && write {
                if mip != 0 && !self.mips_sync(sid) {
                    return Err(c"CPU image mip generation failed");
                }
                let image = self
                    .cpu_image(sid, face, mip, surface_bytes)
                    .ok_or(c"invalid texture mip")?;
                let mut offset = 0;
                for plan in plans {
                    let target = &mut staging[offset..offset + plan.total as usize];
                    staging::copy_rows(image, target, plan, count, CopyStorage::Pack, false)?;
                    offset += plan.total as usize;
                }
            } else if self.readback_source == Readback::Copy && write && !storage {
                let node = THUFUR_COPY_ENGINE as usize;
                let completion = self.commands().nodes[node].completion;
                if !self.commands().nodes[node].readback_active {
                    let status = if surface.autogen_dirty {
                        Status::Failed(-1)
                    } else {
                        let data = &mut staging[..total_bytes];
                        self.copies().read_begin(
                            completion,
                            sid,
                            face,
                            mip,
                            plans,
                            count as u32,
                            data,
                        )
                    };
                    match status {
                        Status::Pending => return Ok(true),
                        Status::Failed(_) => {
                            return Err(c"completed paging source readback failed");
                        }
                        Status::Done => {}
                    }
                    self.commands_mut().nodes[node].readback_active = true;
                }
                let status = self.copies().read_poll(completion);
                if status == Status::Pending {
                    return Ok(true);
                }
                self.commands_mut().nodes[node].readback_active = false;
                if status.failed() {
                    return Err(c"completed paging source readback failed");
                }
            } else if self.readback_source == Readback::Display && write && !storage {
                if mip != 0 && !self.mips_sync(sid)
                    || self.residency().read(
                        sid,
                        face,
                        mip,
                        plans,
                        count as u32,
                        &mut staging[..total_bytes],
                    ) != 0
                {
                    return Err(c"completed display source readback failed");
                }
            } else if raw_regions && write {
                let reason = c"backend raw region readback failed";
                if mip != 0 && !self.mips_sync(sid) {
                    return Err(reason);
                }
                self.raw_regions(sid, face, mip, plans, count, &mut staging, false)
                    .ok_or(reason)?;
            } else if color_regions
                && (mip != 0 && !self.mips_sync(sid)
                    || self.mipmaps().read_regions(
                        sid,
                        face,
                        mip,
                        &plans[0],
                        count as u32,
                        &mut staging[..total_bytes],
                    ) != 0)
            {
                return Err(c"backend color region readback failed");
            }
            timing.readback = timing.lap(self);
            let mut staged_offset = 0;
            for (plan, rect, z, row) in rows(plans, count) {
                let data = staging.get_mut(staged_offset..staged_offset + rect.row_bytes as usize);
                let offset = peer_offset(plan, rect, z, row);
                if !data.is_some_and(|data| {
                    let span = Span {
                        peer,
                        id: request.gmr,
                        offset,
                        bytes: rect.row_bytes,
                        write,
                    };
                    self.transfer_io(span, Some(data), None)
                }) {
                    return Err(c"DMA mapping changed after validation");
                }
                staged_offset += rect.row_bytes as usize;
            }
            timing.copied = timing.lap(self);
            if raw_regions && !write {
                self.raw_regions(sid, face, mip, plans, count, &mut staging, true)
                    .ok_or(c"backend raw region upload failed")?;
                if mip == 0 && surface.autogen_filter != 0 {
                    self.surface_mut(sid).autogen_dirty = true;
                }
            }
        }
        if !write {
            self.command_surface_write(sid);
        }
        if profile {
            let finished = timing.lap(self);
            trace_vmware_3d_transfer_timing(
                cmd,
                total,
                timing.allocated,
                timing.readback,
                timing.copied,
                finished,
            );
        }
        let copied = if color_regions && write { total } else { 0 };
        let guest_sid = request.surface;
        trace_vmware_3d_transfer_staging(guest_sid, surface_bytes, staged_bytes, copied);
        trace_vmware_3d_transfer(
            cmd,
            guest_sid,
            request.gmr,
            request.direction,
            count as u32,
            total,
        );
        if surface.mip_layout.levels != 0 {
            let direction = request.direction;
            if matches!(surface.format, SVGA3D_A8R8G8B8 | SVGA3D_X8R8G8B8 | 3..=6) {
                trace_vmware_3d_color_dma(guest_sid, mip, direction, count as u32, total);
            } else if surface.format == SVGA3D_LUMINANCE8 {
                trace_vmware_3d_luminance_dma(guest_sid, mip, direction, count as u32, total);
            } else {
                trace_vmware_3d_alpha_dma(guest_sid, mip, direction, count as u32, total);
            }
        }
        Ok(false)
    }

    fn fill_upload(
        &mut self,
        peer: Peer,
        id: u32,
        plan: &Plan,
        count: usize,
        data: &mut [u8],
    ) -> bool {
        if data.len() as u64 != plan.total {
            return false;
        }
        let mut offset = 0;
        for rect in &plan.rects[..count] {
            for row in 0..u64::from(rect.rows) {
                let peer_offset = rect.peer_offset + row * u64::from(plan.peer_stride);
                let row_data = &mut data[offset..offset + rect.row_bytes as usize];
                let span = Span {
                    peer,
                    id,
                    offset: peer_offset,
                    bytes: rect.row_bytes,
                    write: false,
                };
                if !self.transfer_io(span, Some(row_data), None) {
                    return false;
                }
                offset += rect.row_bytes as usize;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn raw_regions(
        &self,
        sid: u32,
        face: u32,
        mip: u32,
        plans: &[Plan],
        count: usize,
        staging: &mut [u8],
        upload: bool,
    ) -> Option<()> {
        let mut offset = 0;
        for plan in plans {
            let data = &mut staging[offset..offset + plan.total as usize];
            self.image_regions()
                .transfer_regions(sid, face, mip, plan, count as u32, data, upload)
                .then_some(())?;
            offset += plan.total as usize;
        }
        Some(())
    }
}

pub fn zeroed_bytes(bytes: u64) -> Option<Vec<u8>> {
    let bytes = usize::try_from(bytes).ok()?;
    let mut data = Vec::new();
    data.try_reserve_exact(bytes).ok()?;
    data.resize(bytes, 0);
    Some(data)
}
