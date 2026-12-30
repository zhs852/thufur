use crate::backend::format_support::{
    ARRAY, BLENDED, COLOR_TARGET, DEPTH_TARGET, MIPPED, MULTISAMPLE, SAMPLED, SUPPORTED as IMAGE,
    VERTEX, VOLUME,
};
use crate::base::*;
use thufur_svga::{
    format,
    guest::{device_storage_format, typeless_format},
    pixels::{self, compressed},
};

const DX_CONTEXTS: u32 = 95;
const FORMATS: u32 = 99;
const LAST_FORMAT: u32 = 243;

impl State {
    pub fn dx_format_capability(&mut self, format: u32) -> u32 {
        if !(146..=151).contains(&format) {
            return self.dx_capability(format + FORMATS);
        }
        let storage = device_storage_format(format);
        let supported = self.native()
            && self.dx_capability(DX_CONTEXTS) != 0
            && self.mip_storage().compressed(storage) != 0;
        if !supported {
            return 0;
        }
        let sampled = if typeless_format(format) { 0 } else { SAMPLED };
        (IMAGE | MIPPED | ARRAY | VOLUME | sampled)
            & self.formats().support(format, format::srgb(format))
    }

    pub fn dx_capability(&mut self, cap: u32) -> u32 {
        match cap {
            DX_CONTEXTS => return 1,
            97 => return 32, // Vertex buffers.
            98 => return 16, // Constant buffers per stage.
            // SM4.1 includes required four-sample support.
            244 | 246 => {
                return (self.multisample_valid(68, 0, 4) && self.multisample_valid(76, 0, 4))
                    .into();
            }
            _ => {}
        }
        if !(FORMATS + 1..=LAST_FORMAT).contains(&cap) {
            return 0; // SM5 and later command families remain unavailable.
        }
        let format = cap - FORMATS;
        if format == 37 {
            return 1;
        }
        let kind = super::draw::vertex_type(format);
        let vertex = if kind != u32::MAX && self.formats().fetches(kind) {
            IMAGE | VERTEX
        } else {
            0
        };
        let image =
            self.image_capability(format) & self.formats().support(format, format::srgb(format));
        let flags = vertex | image;
        let storage = device_storage_format(format);
        if flags != 0 && self.multisample_valid(storage, 0, 4) {
            flags | MULTISAMPLE
        } else {
            flags
        }
    }

    fn image_capability(&self, format: u32) -> u32 {
        let storage = device_storage_format(format);
        let typeless = typeless_format(format);
        if format == 63 || format == 82 {
            return IMAGE | SAMPLED | MIPPED | ARRAY;
        }
        let mut flags = 0;
        if pixels::color_unit(storage) != 0
            || pixels::texel_type(storage) != 0
            || compressed::unit(storage).is_some()
            || format::packed_rgb(storage)
        {
            flags |= IMAGE | MIPPED | ARRAY | VOLUME;
            if !typeless {
                flags |= SAMPLED;
                if pixels::render_unit(storage) != 0 {
                    flags |= COLOR_TARGET;
                    if pixels::texel_type(storage) == 0 {
                        flags |= BLENDED;
                    }
                }
            }
        } else if matches!(storage, 8 | 61 | 76 | 80) {
            flags |= IMAGE | MIPPED | ARRAY;
            if format == 62 || format == 81 {
                flags |= SAMPLED;
            }
            if matches!(format, 8 | 61 | 76 | 80 | 134) {
                flags |= DEPTH_TARGET;
            }
        } else if storage == 9 || storage == 38 {
            flags |= IMAGE | DEPTH_TARGET;
        }
        flags
    }
}
