use super::surfaces::zeroed_storage;
use crate::{base::*, guest::cache_id};
use std::ffi::CStr;
use thufur_svga::{format, mips, pixels};

pub enum Refused {
    Reason(&'static CStr),
    Backend(i32),
}

impl From<&'static CStr> for Refused {
    fn from(reason: &'static CStr) -> Self {
        Self::Reason(reason)
    }
}

fn mips_format(format: u32, flags: u32, count: usize, w: &[u32], layers: u32, depth: bool) -> bool {
    let flags_normal = mips::surface_flags(format, flags).unwrap_or(u32::MAX);
    depth
        || pixels::compressed::unit(format).is_some()
        || format::packed_rgb(format)
        || matches!(format, SVGA3D_ALPHA8 | SVGA3D_LUMINANCE8)
        || format::video(format)
        || pixels::texel_unit(format) != 0
        || matches!(format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8)
            && (layers > 1
                || flags & 1 << 19 != 0
                || count > 12
                || count == 12 && w[11] > 1
                || flags_normal
                    & (SVGA3D_SURFACE_HINT_TEXTURE | 1 | 1 << 15 | SVGA3D_SURFACE_AUTOGENMIPMAPS)
                    != 0)
}

impl State {
    pub fn multisample_valid(&self, format: u32, flags: u32, samples: u32) -> bool {
        let normalized = mips::surface_flags(format, flags).unwrap_or(u32::MAX);
        let target = if pixels::render_unit(format) != 0 {
            SVGA3D_SURFACE_HINT_RENDERTARGET
        } else {
            SVGA3D_SURFACE_HINT_DEPTHSTENCIL
        };
        let hints = SVGA3D_SURFACE_HINT_STATIC
            | SVGA3D_SURFACE_HINT_DYNAMIC
            | SVGA3D_SURFACE_HINT_TEXTURE
            | SVGA3D_SURFACE_MASKABLE_ANTIALIAS
            | 1 << 12
            | target;
        let rejected = 1 | 1 << 14 | 1 << 15 | 1 << 16 | 1 << 18 | SVGA3D_SURFACE_AUTOGENMIPMAPS;
        (2..=8).contains(&samples)
            && normalized & !hints == 0
            && flags & rejected == 0
            && self.multisample().counts(format::depth_alias(format)) & 1 << samples != 0
    }

    fn multisample_define(
        &mut self,
        w: &[u32],
        samples: u32,
        layers: u32,
        metadata_only: bool,
    ) -> Result<(), Refused> {
        let unsupported = c"unsupported multisample format, flags or count";
        let [
            sid,
            flags,
            format,
            faces,
            f1,
            f2,
            f3,
            f4,
            f5,
            width,
            height,
            depth,
        ] = *w
        else {
            return Err(unsupported.into());
        };
        if sid == u32::MAX
            || faces != 1
            || [f1, f2, f3, f4, f5] != [0; 5]
            || !(1..=VMSVGA3D_SURFACE_MAX_DIMENSION).contains(&width)
            || !(1..=VMSVGA3D_SURFACE_MAX_DIMENSION).contains(&height)
            || depth != 1
            || !(1..=2048).contains(&layers)
            || !self.multisample_valid(format, flags, samples)
        {
            return Err(unsupported.into());
        }
        let (slot, old_slot) = self
            .definition_slot(sid, false)
            .ok_or(c"surface slot budget exhausted")?;
        let old_at = old_slot.unwrap_or(slot);
        let old = *self.surface(old_at);
        let mut next = Surface {
            defined: true,
            realization_missing: metadata_only,
            initial: metadata_only,
            cache: self.cache_define,
            guest_id: sid,
            flags,
            format,
            width,
            height,
            depth: 1,
            samples,
            ..Surface::zeroed()
        };
        let unit = match pixels::depth::planes::unit(format) {
            0 => pixels::render_unit(format),
            unit => unit,
        };
        let raw_bytes = u64::from(width)
            * u64::from(height)
            * u64::from(unit)
            * u64::from(samples)
            * u64::from(layers);
        next.mip_layout = mips::Layout {
            levels: 1,
            faces: layers,
            bytes: u32::try_from(raw_bytes)
                .map_err(|_| c"multisample image layout exceeds its byte range")?,
            ..Default::default()
        };
        next.mip_layout.width[0] = width;
        next.mip_layout.height[0] = height;
        next.mip_layout.depth[0] = 1;
        let bytes = next.backend_bytes(false);
        let replaced = self.replaced_bytes(old_at);
        if !self.resource_fits(replaced, bytes) {
            return Err(c"multisample storage budget exhausted".into());
        }
        let refused = c"multisample CPU replacement budget exhausted";
        let held = self.surface_cpu_bytes(old_at);
        self.cpu_replace::<_, Refused>(held, 0, refused, |s| {
            if s.cache_prepare(slot, &next) != 0 {
                return Err(c"multisample cache budget exhausted".into());
            }
            if !metadata_only {
                let status = s.multisample().define(
                    slot,
                    width,
                    height,
                    format::depth_alias(format),
                    samples,
                    layers,
                );
                s.stored(slot, format, status)?;
            }
            trace_vmware_3d_surface_define(sid, old.defined, bytes);
            s.surface_commit(slot, old_slot, next, Storage::default());
            Ok(())
        })?;
        self.resource_bytes += bytes;
        trace_vmware_3d_surface_slot(sid, slot);
        Ok(())
    }

    fn uncache(&mut self, slot: u32, format: u32, refused: impl Into<Refused>) -> Refused {
        if self.cache_define {
            self.residency().remove(cache_id(slot, format));
        }
        refused.into()
    }

    fn stored(&mut self, slot: u32, format: u32, status: i32) -> Result<(), Refused> {
        match status {
            0 => Ok(()),
            status => Err(self.uncache(slot, format, Refused::Backend(status))),
        }
    }

    pub fn depth_mips_supported(&mut self, format: u32) -> bool {
        match pixels::depth::planes::storage_format(format) {
            0 => false,
            61.. => self.dx_capability(95) != 0,
            _ => true,
        }
    }

    fn mips_define(
        &mut self,
        w: &[u32],
        autogen_filter: u32,
        layers: u32,
        metadata_only: bool,
        atomic_views: bool,
    ) -> Result<(), Refused> {
        let (sid, flags, format) = (w[0], w[1], w[2]);
        let color = matches!(format, SVGA3D_A8R8G8B8 | SVGA3D_X8R8G8B8);
        let texel = pixels::texel_unit(format) != 0;
        let native_depth = self.depth_mips_supported(format);
        let luminance = format == SVGA3D_LUMINANCE8;
        let packed = matches!(format, 3..=6);
        let video = format::video(format);
        let nv12 = format == SVGA3D_NV12 && flags & (1 << 23 | 1 << 24) != 0;
        let compressed = pixels::compressed::unit(format).is_some();
        let render_mips = color || texel || native_depth || nv12;
        let kind = if format::packed_rgb(format) {
            mips::Kind::PackedRgb
        } else if native_depth {
            mips::Kind::Depth
        } else if texel {
            mips::Kind::Texel
        } else if compressed {
            mips::Kind::Compressed
        } else if video {
            mips::Kind::Video
        } else if color {
            mips::Kind::Color
        } else {
            mips::Kind::Byte
        };
        let layout = mips::parse(kind, w, layers);
        let autogen = flags & SVGA3D_SURFACE_AUTOGENMIPMAPS != 0;
        if sid == u32::MAX {
            return Err(c"surface id exceeds local limit".into());
        }
        if autogen && !(1..=2).contains(&autogen_filter) {
            return Err(c"automatic mip generation has an invalid filter".into());
        }
        let layout = layout?;
        trace_vmware_3d_surface_request(sid, flags, format, w[9], w[10], w[11]);
        let (slot, old_slot) = self
            .definition_slot(sid, false)
            .ok_or(c"surface slot budget exhausted")?;
        let old_at = old_slot.unwrap_or(slot);
        let old = *self.surface(old_at);
        let next = Surface {
            defined: true,
            realization_missing: metadata_only,
            initial: metadata_only,
            cache: self.cache_define,
            guest_id: sid,
            flags,
            format,
            width: w[9],
            height: w[10],
            depth: w[11],
            render_mips,
            atomic_views,
            autogen_filter: if autogen { autogen_filter } else { 0 },
            autogen_dirty: autogen,
            mip_layout: layout,
            ..Surface::zeroed()
        };
        let replaced = self.replaced_bytes(old_at);
        if !self.resource_fits(replaced, next.backend_bytes(false)) {
            return Err(if texel {
                c"texel mip budget exhausted"
            } else if compressed {
                c"compressed mip budget exhausted"
            } else if video {
                c"YUV storage budget exhausted"
            } else if packed {
                c"packed color mip budget exhausted"
            } else if color {
                c"A8R8G8B8 mip budget exhausted"
            } else if luminance {
                c"LUMINANCE8 mip budget exhausted"
            } else {
                c"ALPHA8 mip budget exhausted"
            }
            .into());
        }
        let cpu = if metadata_only || next.cache || render_mips {
            0
        } else {
            layout.bytes.into()
        };
        let held = self.surface_cpu_bytes(old_at);
        self.cpu_replace::<_, Refused>(held, cpu, c"CPU mip budget exhausted", |s| {
            if s.cache_prepare(slot, &next) != 0 {
                return Err(c"mip cache budget exhausted".into());
            }
            let mut storage = Storage::default();
            if !metadata_only && !render_mips {
                let mips = zeroed_storage(layout.bytes.into());
                let failed = c"CPU mip allocation failed";
                storage.mips = Some(mips.ok_or_else(|| s.uncache(slot, format, failed))?);
            }
            if render_mips && !metadata_only {
                let kind = mips::texture_kind(next.flags, next.depth, layout.faces);
                let extent = if kind == mips::TextureKind::Array {
                    layout.faces
                } else {
                    next.depth
                };
                let status = s.mip_storage().define(
                    slot,
                    next.width,
                    next.height,
                    extent,
                    kind as u32,
                    format,
                    layout.levels,
                    atomic_views.into(),
                );
                s.stored(slot, format, status)?;
                trace_vmware_3d_backend_state(c"define", s.backend().allocated_bytes());
            } else if old.defined && s.backend_image(old_at) {
                s.backend().surface_destroy(slot);
            }
            trace_vmware_3d_surface_define(sid, old.defined, layout.bytes.into());
            s.surface_commit(slot, old_slot, next, storage);
            Ok(())
        })?;
        trace_vmware_3d_surface_slot(sid, slot);
        self.resource_bytes += next.backend_bytes(false);
        let (levels, bytes, total) = (layout.levels, layout.bytes, self.resource_bytes);
        if color || packed {
            trace_vmware_3d_color_mips(c"define", sid, levels, bytes, total);
        } else if luminance {
            trace_vmware_3d_luminance_mips(c"define", sid, levels, bytes, total);
        } else if !video {
            trace_vmware_3d_alpha_mips(c"define", sid, levels, bytes, total);
        }
        Ok(())
    }

    pub fn surface_define_words(
        &mut self,
        w: &[u32],
        autogen_filter: u32,
        layers: u32,
        samples: u32,
        metadata_only: bool,
        atomic_views: bool,
    ) {
        let sid = w.first().copied().unwrap_or(u32::MAX);
        let result = if samples > 1 {
            self.multisample_define(w, samples, layers, metadata_only)
        } else if w.len() >= 3
            && mips_format(
                w[2],
                w[1],
                w.len(),
                w,
                layers,
                self.depth_mips_supported(w[2]),
            )
        {
            self.mips_define(w, autogen_filter, layers, metadata_only, atomic_views)
        } else if layers != 1 {
            self.stat_errors += 1;
            let reason = c"array storage is unavailable for this format";
            self.command_error(SVGA_3D_CMD_SURFACE_DEFINE, w.len() as u32 * 4, reason);
            return;
        } else if w.len() != 12 {
            // A 36-byte header with six face counts, then one 12-byte size.
            self.stat_errors += 1;
            let reason = c"unsupported define length";
            self.command_error(SVGA_3D_CMD_SURFACE_DEFINE, w.len() as u32 * 4, reason);
            trace_define_layout(w);
            return;
        } else {
            self.image_define(w, metadata_only)
        };
        if let Err(refused) = result {
            self.stat_errors += 1;
            match refused {
                Refused::Reason(reason) => trace_vmware_3d_surface_error(sid, reason),
                Refused::Backend(status) => trace_vmware_3d_backend_error(sid, status),
            }
        }
    }

    fn image_define(&mut self, w: &[u32], metadata_only: bool) -> Result<(), Refused> {
        let [
            sid,
            flags,
            format,
            faces,
            f1,
            f2,
            f3,
            f4,
            f5,
            width,
            height,
            depth,
        ] = *w
        else {
            unreachable!("the caller checked the length")
        };
        let normalized = mips::surface_flags(format, flags).unwrap_or(u32::MAX);
        let buffer = format == SVGA3D_BUFFER;
        let native16 = format::depth16(format);
        let depth16 = !native16 && format == SVGA3D_Z_D16;
        let packed = native16 || format::packed_depth(format);
        trace_vmware_3d_surface_request(sid, flags, format, width, height, depth);
        for (face, &mips) in w[3..9].iter().enumerate() {
            trace_vmware_3d_surface_face(sid, face as u32, mips);
        }
        let hints = SVGA3D_SURFACE_HINT_STATIC | SVGA3D_SURFACE_HINT_DYNAMIC;
        let unsupported = if buffer {
            normalized & !SVGA3D_BUFFER_HINTS != 0
        } else if packed {
            normalized & !(hints | SVGA3D_SURFACE_HINT_TEXTURE | SVGA3D_SURFACE_HINT_DEPTHSTENCIL)
                != 0
        } else if depth16 {
            normalized != 0
        } else {
            normalized & !(hints | SVGA3D_SURFACE_HINT_RENDERTARGET | SVGA3D_SURFACE_HINT_TEXTURE)
                != 0
                || !matches!(format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8)
        };
        let dimensions = width != 0
            && height != 0
            && depth == 1
            && if buffer {
                height == 1 && width <= self.resource_limit()
            } else {
                width <= VMSVGA3D_SURFACE_MAX_DIMENSION && height <= VMSVGA3D_SURFACE_MAX_DIMENSION
            };
        if sid == u32::MAX {
            return Err(c"surface id exceeds local limit".into());
        } else if unsupported {
            return Err(c"unsupported surface flags or format".into());
        } else if faces != 1 || [f1, f2, f3, f4, f5] != [0; 5] {
            return Err(c"only one face and one mip are implemented".into());
        } else if !dimensions {
            return Err(c"unsupported surface dimensions".into());
        }
        let (slot, old_slot) = self
            .definition_slot(sid, buffer)
            .ok_or(c"surface slot budget exhausted")?;
        let old_at = old_slot.unwrap_or(slot);
        let old = *self.surface(old_at);
        let mut next = Surface {
            realization_missing: metadata_only,
            initial: metadata_only,
            cache: self.cache_define,
            flags,
            format,
            width,
            height,
            depth,
            ..Surface::zeroed()
        };
        let replaced = self.replaced_bytes(old_at);
        if !self.resource_fits(replaced, next.backend_bytes(false)) {
            return Err(c"image storage budget exhausted".into());
        }
        let cpu = if metadata_only || next.cache {
            0
        } else if buffer {
            width.into()
        } else if depth16 {
            u64::from(width) * u64::from(height) * 2
        } else {
            0
        };
        let held = self.surface_cpu_bytes(old_at);
        self.cpu_replace::<_, Refused>(held, cpu, c"CPU surface budget exhausted", |s| {
            if !depth16 && s.cache_prepare(slot, &next) != 0 {
                return Err(c"surface cache budget exhausted".into());
            }
            let mut storage = Storage::default();
            if buffer && !metadata_only {
                let bytes = if next.cache && s.cache_stream_define {
                    s.residency().buffer(next.cache_id(slot), width, None)
                } else {
                    zeroed_storage(width.into()).map(Buffer::Cpu)
                };
                let failed = c"CPU buffer allocation failed";
                storage.buffer = bytes.ok_or_else(|| s.uncache(slot, format, failed))?;
                s.content_generation += 1;
                next.content_generation = s.content_generation;
            }
            if depth16 {
                let bytes = width * height * 2;
                next.mip_layout.bytes = bytes;
                if !metadata_only {
                    if s.cache_prepare(slot, &next) != 0 {
                        return Err(c"D16 cache budget exhausted".into());
                    }
                    let mips = zeroed_storage(bytes.into());
                    let failed = c"D16 allocation failed";
                    storage.mips = Some(mips.ok_or_else(|| s.uncache(slot, format, failed))?);
                }
                let layout = &mut next.mip_layout;
                (layout.faces, layout.levels, layout.bytes) = (1, 1, bytes);
                (layout.width[0], layout.height[0], layout.depth[0]) = (width, height, 1);
            }
            if !metadata_only && !buffer && !depth16 {
                let status = if native16 || matches!(format, SVGA3D_Z_D15S1 | SVGA3D_Z_D32) {
                    let format = if native16 { SVGA3D_Z_D16 } else { format };
                    s.formats().define(slot, width, height, format)
                } else if packed {
                    s.depth_stencil().define(slot, width, height)
                } else {
                    s.formats().define(slot, width, height, format)
                };
                s.stored(slot, format, status)?;
                trace_vmware_3d_backend_state(c"define", s.backend().allocated_bytes());
            }
            if (buffer || depth16) && old.defined && s.backend_image(old_at) {
                s.backend().surface_destroy(slot);
            }
            next.defined = true;
            next.guest_id = sid;
            s.surface_commit(slot, old_slot, next, storage);
            Ok(())
        })?;
        if buffer && !metadata_only {
            self.buffer_bytes += u64::from(width);
            trace_vmware_3d_buffer(c"define", sid, width.into(), self.buffer_bytes);
        }
        self.resource_bytes += next.backend_bytes(false);
        trace_vmware_3d_surface_slot(sid, slot);
        let unit = if buffer {
            1
        } else if depth16 || native16 || format == SVGA3D_Z_D15S1 {
            2
        } else {
            4
        };
        trace_vmware_3d_surface_define(
            sid,
            old.defined,
            u64::from(width) * u64::from(height) * unit,
        );
        if depth16 {
            self.trace_depth(slot, c"define");
        }
        Ok(())
    }

    /// Caller must have verified that the full aligned frame is present in the FIFO.
    pub fn surface_define(&mut self, cmd: u32, payload_bytes: u32) {
        let mut words = [0; mips::WORDS + 2];
        let count = payload_bytes as usize / 4;
        for i in 0..count {
            let value = self.fifo_read();
            if let Some(word) = words.get_mut(i) {
                *word = value;
            }
        }
        if count > words.len() {
            self.stat_errors += 1;
            let reason = c"unsupported define length";
            self.command_error(cmd, payload_bytes, reason);
            return;
        }
        let (mut autogen_filter, mut samples) = (2, 0);
        let mut count = count;
        if cmd == SVGA_3D_CMD_SURFACE_DEFINE_V2 {
            (samples, autogen_filter) = (words[9], words[10]);
            if let Err(reason) = mips::normalize_v2(&mut words[..count]) {
                self.reject(cmd, payload_bytes, reason);
                return;
            }
            count -= 2;
        }
        self.surface_define_words(&words[..count], autogen_filter, 1, samples, false, false);
    }
}

fn trace_define_layout(w: &[u32]) {
    let Some(remaining) = w.len().checked_sub(9) else {
        return;
    };
    let (sid, sizes) = (w[0], &w[9..]);
    trace_vmware_3d_surface_layout(
        sid,
        w[1],
        w[2],
        (remaining / 3) as u32,
        (remaining % 3) as u32,
    );
    for (face, &mips) in w[3..9].iter().enumerate() {
        trace_vmware_3d_surface_face(sid, face as u32, mips);
    }
    for (image, size) in sizes
        .as_chunks::<3>()
        .0
        .iter()
        .take(mips::LEVELS)
        .enumerate()
    {
        trace_vmware_3d_surface_image(sid, image as u32, size[0], size[1], size[2]);
    }
}
