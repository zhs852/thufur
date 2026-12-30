use crate::base::*;
use std::ffi::CStr;
use thufur_svga::{format, mips, pixels, sampling};

const STATS_BYTES: u64 = 256 << 20;

impl State {
    pub fn color_surface(&mut self, sid: u32) -> bool {
        sid < self.image_capacity && self.surface_resident(sid) && {
            let surface = self.surface(sid);
            pixels::render_unit(surface.format) != 0
                && !self.buffer(sid).is_some()
                && self.mips(sid).is_none()
        }
    }

    pub fn pixel_surface(&mut self, sid: u32) -> bool {
        self.color_surface(sid) && {
            let surface = self.surface(sid);
            surface.flags & 1 << 15 == 0
                && surface.depth == 1
                && matches!(surface.format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8)
        }
    }

    pub fn sample_surface(&mut self, sid: u32) -> bool {
        if !self.surface_resident(sid) {
            return false;
        }
        let surface = *self.surface(sid);
        if self.buffer(sid).is_some() {
            return true;
        }
        if surface.samples > 1 {
            return false;
        }
        if self.pixel_surface(sid) {
            return true;
        }
        if sid >= self.image_capacity {
            return false;
        }
        let format = surface.format;
        if format::depth16(format) || format::packed_depth(format) {
            true
        } else if surface.render_mips {
            format != SVGA3D_NV12
        } else {
            matches!(format, SVGA3D_LUMINANCE8 | SVGA3D_ALPHA8)
                || pixels::compressed::unit(format).is_some()
                || format::packed_rgb(format)
        }
    }

    pub fn compressed_sampling_format(&self, format: u32) -> u32 {
        if self.mip_storage().compressed(format) != 0 {
            format
        } else {
            pixels::compressed::sample_format(format)
        }
    }

    pub fn byte_texture_sync(&mut self, sid: u32, dx: bool) -> bool {
        if dx
            && self.defined(sid).is_some_and(|surface| {
                surface.samples > 1 && pixels::depth::planes::unit(surface.format) != 0
            })
        {
            return self.depth_textures().prepare(sid, 2) == 0;
        }
        if sid >= self.surface_capacity() || !self.sample_surface(sid) || self.buffer(sid).is_some()
        {
            return true;
        }
        if !self.mips_sync(sid) {
            return false;
        }
        let surface = *self.surface(sid);
        if format::depth16(surface.format) || format::packed_depth(surface.format) {
            let compare = if dx {
                2
            } else {
                u32::from(
                    !format::raw_depth(surface.format) && !matches!(surface.format, 61 | 76 | 80),
                )
            };
            let status = self.depth_textures().prepare(sid, compare);
            if status != 0 {
                trace_vmware_3d_backend_error(surface.guest_id, status);
            }
            return status == 0;
        }
        if self.mips(sid).is_none() || surface.luminance_texture && !surface.luminance_dirty {
            return true;
        }
        if !surface.luminance_texture {
            let layout = &surface.mip_layout;
            let kind = mips::texture_kind(surface.flags, surface.depth, layout.faces);
            let extent = if kind == mips::TextureKind::Array {
                layout.faces
            } else {
                surface.depth
            };
            let format = match self.compressed_sampling_format(surface.format) {
                0 => SVGA3D_A8R8G8B8,
                format => format,
            };
            let status = self.mip_storage().define(
                sid,
                surface.width,
                surface.height,
                extent,
                kind as u32,
                format,
                layout.levels,
                surface.atomic_views.into(),
            );
            if status != 0 {
                self.stat_errors += 1;
                trace_vmware_3d_backend_error(surface.guest_id, status);
                return false;
            }
            self.surface_mut(sid).luminance_texture = true;
        }
        // A partial upload retries every mip; the CPU bytes stay
        // authoritative.
        self.surface_mut(sid).luminance_dirty = true;
        if !self.byte_texture_upload(sid, sid, surface.format) {
            return false;
        }
        self.surface_mut(sid).luminance_dirty = false;
        true
    }

    pub fn byte_texture_upload(&self, sid: u32, texture: u32, format: u32) -> bool {
        let surface = self.surface(sid);
        let Some(pixels) = self.mips(sid) else {
            return false;
        };
        let compressed = pixels::compressed::unit(format);
        let native = compressed.is_some() && self.compressed_sampling_format(format) == format;
        let layout = &surface.mip_layout;
        let face_bytes = (layout.bytes / layout.faces) as usize;
        for face in 0..layout.faces {
            for level in 0..layout.levels as usize {
                let (width, height, depth) = (
                    layout.width[level],
                    layout.height[level],
                    layout.depth[level],
                );
                let texels = width * height * depth;
                let start = layout.offset[level] as usize + face as usize * face_bytes;
                let Some(source) = pixels.get(start..) else {
                    return false;
                };
                let level = level as u32;
                if let Some(unit) = compressed.filter(|_| native) {
                    let bytes = (width.div_ceil(4) * height.div_ceil(4) * depth * unit) as usize;
                    let Some(source) = source.get(..bytes) else {
                        return false;
                    };
                    if self.mip_storage().upload(texture, face, level, source) != 0 {
                        return false;
                    }
                    continue;
                }
                let decoded = if format::packed_rgb(format) {
                    sampling::packed_rgb(source, width, height, depth, format)
                } else if compressed.is_some() {
                    sampling::compressed(source, width, height, depth, format)
                } else {
                    sampling::expand(source, texels, format)
                };
                let Some(decoded) = decoded else {
                    return false;
                };
                let status = self.mip_storage().upload(texture, face, level, &decoded);
                let bytes = texels * 4;
                if surface.format == SVGA3D_ALPHA8 {
                    trace_vmware_3d_alpha8_sample(surface.guest_id, bytes, status);
                } else if surface.format == SVGA3D_LUMINANCE8 {
                    trace_vmware_3d_luminance_sample(surface.guest_id, bytes, status);
                }
                if status != 0 {
                    return false;
                }
            }
        }
        true
    }

    pub fn surface_stats(&mut self, operation: &CStr, sid: u32) {
        if !tracing_vmware_3d_pixel_stats() || !self.pixel_surface(sid) {
            return;
        }
        let surface = *self.surface(sid);
        let bytes = u64::from(surface.width) * u64::from(surface.height) * 4;
        if bytes == 0 || bytes > STATS_BYTES {
            return;
        }
        let mut pixels = Vec::new();
        let read = pixels.try_reserve_exact(bytes as usize).is_ok() && {
            pixels.resize(bytes as usize, 0);
            self.renderer().readback(sid, &mut pixels)
        };
        if !read {
            self.stat_errors += 1;
            trace_vmware_3d_pixel_stats_error(operation, surface.guest_id);
            return;
        }
        self.trace_pixels(operation, surface.guest_id, &pixels);
    }

    /// The slot of a context's depth or stencil attachment, `Some(None)`
    /// when a draw uses neither, or `None` when they are not one resident
    /// surface of a format that holds them.
    pub fn packed_attachment(
        &mut self,
        c: &Context,
        depth: bool,
        stencil: bool,
    ) -> Option<Option<u32>> {
        if !depth && !stencil {
            return Some(None);
        }
        let shared = c.depth_target == c.stencil_target
            && c.depth_face == c.stencil_face
            && c.depth_level == c.stencil_level;
        let slot = if depth {
            c.depth_target
        } else {
            c.stencil_target
        }
        .wrapping_sub(1);
        let valid = (!depth || !stencil || shared)
            && slot < self.image_capacity
            && self.surface_resident(slot)
            && {
                let format = self.surface(slot).format;
                format::stencil(format)
                    || !stencil && (format::packed_depth(format) || format::depth16(format))
            };
        valid.then_some(Some(slot))
    }
}
