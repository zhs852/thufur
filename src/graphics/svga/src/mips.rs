#![forbid(unsafe_code)]
use std::ffi::CStr;
use zerocopy::FromZeros;
pub mod tile;

pub const DIMENSION: u32 = thufur_driver_protocol::allocation::resource::TEXTURE_DIMENSION;
pub const LEVELS: usize = thufur_driver_protocol::allocation::resource::MIP_LEVELS as usize;
pub const WORDS: usize = 9 + 18 * LEVELS;
pub(crate) const AUTOGEN: u32 = 1 << 10;
pub(crate) const VOLUME_EXTENT: u32 = 2048;
pub(crate) const ARRAY_LAYERS: u32 = 2048;

// Host-backed BIND_* declarations share the traditional storage paths.
// Views still validate the actual format and operation when consumed.
pub fn surface_flags(format: u32, flags: u32) -> Option<u32> {
    const VERTEX: u32 = 1 << 20;
    const INDEX: u32 = 1 << 21;
    const CONSTANT: u32 = 1 << 22;
    const STREAM: u32 = 1 << 26;
    const SHADER: u32 = 1 << 23;
    const TARGET: u32 = 1 << 24;
    const DEPTH: u32 = 1 << 25;
    const LOCKABLE: u32 = 1 << 14;
    const STAGING: u32 = (1 << 27) | (1 << 28);
    const TRANSFER_BUFFER: u32 = 1 << 30;
    let buffer = format == 37;
    let depth = matches!(format, 7..=10 | 38 | 118..=120)
        || crate::pixels::depth::planes::unit(format) != 0;
    if flags & (VERTEX | INDEX | CONSTANT | STREAM) != 0 && !buffer
        || flags & TRANSFER_BUFFER != 0
            && (!buffer
                || flags & (VERTEX | INDEX | CONSTANT | SHADER | TARGET | DEPTH | (1 << 26)) != 0)
        || flags & (1 << 19) != 0 && (buffer || flags & (1 << 15) != 0)
        || flags & (1 << 18) != 0 && (buffer || flags & (1 | (1 << 15)) != 0)
        || flags & DEPTH != 0 && !depth
        || flags & STAGING != 0
            && flags
                & (VERTEX
                    | INDEX
                    | CONSTANT
                    | SHADER
                    | TARGET
                    | DEPTH
                    | (1 << 26)
                    | (1 << 6)
                    | AUTOGEN
                    | (1 << 16)
                    | (1 << 29))
                != 0
        || flags & (TARGET | LOCKABLE) != 0
            && crate::pixels::render_unit(format) == 0
            && !(format == 44 && flags & LOCKABLE == 0)
            && !(buffer && flags & LOCKABLE == 0)
    {
        return None;
    }
    // Image alignment is applied to MOB offsets; ARRAY owns the native texture
    // dimension. WRITEONLY and INDIRECT_UPDATE are allocation hints.
    // TRANSFER_FROM_BUFFER uses the existing CPU upload buffer storage.
    let mut result = flags
        & !((1 << 8)
            | (1 << 13)
            | (1 << 17)
            | (1 << 18)
            | (1 << 19)
            | (1 << 29)
            | VERTEX
            | INDEX
            | CONSTANT
            | SHADER
            | TARGET
            | DEPTH
            | LOCKABLE
            | STAGING
            | TRANSFER_BUFFER
            | STREAM);
    for (binding, hint) in [
        (VERTEX, 1 << 4),
        (INDEX, 1 << 3),
        (TARGET, 1 << 6),
        (DEPTH, 1 << 7),
    ] {
        if flags & binding != 0 {
            result |= hint;
        }
    }
    if flags & SHADER != 0 && !buffer {
        result |= 1 << 5;
    }
    if flags & LOCKABLE != 0 {
        result |= 1 << 6;
    }
    Some(result)
}

/// A texture's shape, numbered as the backend's `THUFUR_TEXTURE_*` names it.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureKind {
    Flat = 2,
    Cube = 3,
    Volume = 4,
    Array = 5,
}

impl TryFrom<u32> for TextureKind {
    type Error = ();

    fn try_from(value: u32) -> Result<Self, ()> {
        Ok(match value {
            2 => Self::Flat,
            3 => Self::Cube,
            4 => Self::Volume,
            5 => Self::Array,
            _ => return Err(()),
        })
    }
}

pub fn texture_kind(flags: u32, depth: u32, faces: u32) -> TextureKind {
    if flags & 1 != 0 {
        TextureKind::Cube
    } else if flags & (1 << 15) != 0 || depth > 1 {
        TextureKind::Volume
    } else if faces > 1 || flags & (1 << 19) != 0 {
        TextureKind::Array
    } else {
        TextureKind::Flat
    }
}

pub fn texture_size(
    width: u32,
    height: u32,
    depth: u32,
    kind: TextureKind,
    levels: u32,
    unit: u32,
) -> Option<u64> {
    if !(1..=DIMENSION).contains(&width)
        || !(1..=DIMENSION).contains(&height)
        || !(1..=LEVELS as u32).contains(&levels)
        || !matches!(unit, 1 | 2 | 4 | 8 | 12 | 16)
        || match kind {
            TextureKind::Flat => depth != 1,
            TextureKind::Cube => depth != 1 || width != height,
            TextureKind::Volume => {
                !(1..=VOLUME_EXTENT).contains(&depth)
                    || width > VOLUME_EXTENT
                    || height > VOLUME_EXTENT
            }
            TextureKind::Array => !(1..=ARRAY_LAYERS).contains(&depth),
        }
    {
        return None;
    }
    let (mut w, mut h, mut d, mut bytes) = (width, height, depth, 0u64);
    for level in 0..levels {
        bytes += u64::from(w) * u64::from(h) * u64::from(d) * u64::from(unit);
        if level + 1 < levels && w == 1 && h == 1 && (d == 1 || kind == TextureKind::Array) {
            return None;
        }
        w = (w / 2).max(1);
        h = (h / 2).max(1);
        if kind != TextureKind::Array {
            d = (d / 2).max(1);
        }
    }
    Some(bytes * if kind == TextureKind::Cube { 6 } else { 1 })
}

pub fn compressed_texture_size(
    width: u32,
    height: u32,
    depth: u32,
    kind: TextureKind,
    levels: u32,
    format: u32,
) -> Option<u64> {
    texture_size(width, height, depth, kind, levels, 1)?;
    let unit = crate::pixels::compressed::unit(format)?;
    let mut bytes = 0u64;
    for level in 0..levels {
        bytes += u64::from((width >> level).max(1).div_ceil(4))
            * u64::from((height >> level).max(1).div_ceil(4))
            * u64::from(if kind == TextureKind::Array {
                depth
            } else {
                (depth >> level).max(1)
            })
            * u64::from(unit);
    }
    Some(bytes * if kind == TextureKind::Cube { 6 } else { 1 })
}

pub(crate) fn depth_texture_size(
    width: u32,
    height: u32,
    depth: u32,
    kind: TextureKind,
    format: u32,
    levels: u32,
) -> Option<u64> {
    let format = crate::pixels::depth::planes::storage_format(format);
    if kind == TextureKind::Volume || matches!(format, 7 | 9 | 10) && kind != TextureKind::Flat {
        return None;
    }
    texture_size(
        width,
        height,
        depth,
        kind,
        levels,
        crate::pixels::depth::planes::unit(format),
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Image {
    pub offset: u32,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub bytes: u32,
}

pub fn image(
    dimensions: [u32; 3],
    levels: u32,
    subresource: u32,
    faces: u32,
    unit: u32,
    storage: [u32; 2],
    align16: bool,
) -> Option<Image> {
    let [width, height, depth] = dimensions;
    let [mode, base_pitch] = storage;
    let limit = crate::memory::RESOURCE_BYTES;
    let unit_valid = match mode {
        0 => matches!(unit, 1 | 2 | 4 | 8 | 12 | 16 | 32 | 64 | 128),
        2 => matches!(unit, 8 | 16),
        3 | 5 => unit == 4,
        6 => unit == 1,
        1 | 4 => matches!(unit, 1 | 2 | 4 | 8 | 12 | 16),
        _ => false,
    };
    if !unit_valid
        || !(1..=if mode == 6 {
            crate::memory::RESOURCE_BYTES
        } else {
            DIMENSION
        })
            .contains(&width)
        || !(1..=DIMENSION).contains(&height)
        || !(1..=VOLUME_EXTENT).contains(&depth)
        || !(1..=LEVELS as u32).contains(&levels)
        || !(1..=ARRAY_LAYERS).contains(&faces)
        || subresource >= levels * faces
        || faces > 1 && depth != 1
        || mode == 6
            && (height != 1
                || depth != 1
                || levels != 1
                || faces != 1
                || unit != 1
                || (base_pitch != 0 && base_pitch != width))
        || depth > 1
            && (width > VOLUME_EXTENT || height > VOLUME_EXTENT || matches!(mode, 1 | 3 | 4))
    {
        return None;
    }
    let mut offset = 0u32;
    let mut result = None;
    for i in 0..levels {
        let w = (width >> i).max(1);
        let h = (height >> i).max(1);
        let d = (depth >> i).max(1);
        let row_bytes = if matches!(mode, 1 | 4) {
            w.div_ceil(2).checked_mul(2)?
        } else if matches!(mode, 3 | 5) {
            w.div_ceil(2).checked_mul(4)?
        } else if mode == 2 {
            w.div_ceil(4).checked_mul(unit)?
        } else {
            w.checked_mul(unit)?
        };
        let rows = if matches!(mode, 1 | 4) {
            h.div_ceil(2).checked_mul(3)?
        } else if mode == 2 {
            h.div_ceil(4)
        } else {
            h
        };
        let pitch = if i == 0 && base_pitch != 0 {
            base_pitch
        } else {
            row_bytes
        };
        let bytes = pitch.checked_mul(rows)?.checked_mul(d)?;
        let end = offset.checked_add(bytes)?;
        if pitch < row_bytes || mode == 4 && pitch % 2 != 0 || end > limit {
            return None;
        }
        if i == subresource % levels {
            result = Some(Image {
                offset,
                pitch,
                width: w,
                height: h,
                depth: d,
                bytes,
            });
        }
        offset = if align16 {
            end.checked_add(15)? & !15
        } else {
            end
        };
    }
    if let Some(image) = &mut result {
        image.offset = image
            .offset
            .checked_add(offset.checked_mul(subresource / levels)?)?;
        if image.offset.checked_add(image.bytes)? > limit {
            return None;
        }
    }
    result
}

pub fn normalize_v2(w: &mut [u32]) -> Result<(), &'static CStr> {
    if !(14..=WORDS + 2).contains(&w.len())
        || !(w.len() - 11).is_multiple_of(3)
        || !matches!(w[9], 0..=2 | 4 | 8)
        || w[10] > 2
        || w[1] & AUTOGEN != 0 && w[10] == 0
    {
        return Err(c"unsupported V2 layout, multisampling or autogen filter");
    }
    w.copy_within(11.., 9);
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, FromZeros)]
pub struct Layout {
    pub levels: u32,
    pub bytes: u32,
    pub faces: u32,
    pub width: [u32; LEVELS],
    pub height: [u32; LEVELS],
    pub depth: [u32; LEVELS],
    pub offset: [u32; LEVELS],
}

#[derive(Clone, Copy)]
pub enum Kind {
    Byte,
    Color,
    Video,
    Compressed,
    Texel,
    Depth,
    PackedRgb,
}

impl Kind {
    pub(crate) fn length_error(self) -> &'static CStr {
        match self {
            Self::Byte => c"invalid byte mip payload length",
            Self::Color => c"invalid color mip payload length",
            Self::Video => c"YUV requires one 2D image",
            Self::Compressed => c"invalid compressed mip payload length",
            Self::Texel => c"invalid texel mip payload length",
            Self::Depth => c"invalid depth mip payload length",
            Self::PackedRgb => c"invalid packed RGB mip payload length",
        }
    }
}

fn byte_layout(w: &[u32]) -> Result<Layout, &'static CStr> {
    if !(w.len() - 9).is_multiple_of(3) {
        return Err(c"invalid byte mip payload length");
    }
    let faces = if w[1] & 1 != 0 { 6 } else { 1 };
    let volume = texture_kind(w[1], w[11], faces as u32) == TextureKind::Volume;
    let levels = w[3] as usize;
    if !(1..=LEVELS).contains(&levels)
        || w.len() != 9 + 3 * faces * levels
        || w[3..9]
            .iter()
            .enumerate()
            .any(|(i, &n)| n != if i < faces { levels as u32 } else { 0 })
    {
        return Err(c"invalid texture faces or mip count");
    }
    let mut result = Layout {
        levels: levels as u32,
        faces: faces as u32,
        ..Layout::default()
    };
    for (image, dimensions) in w[9..].as_chunks::<3>().0.iter().enumerate() {
        let i = image % levels;
        let face = image / levels;
        let (width, height) = (dimensions[0], dimensions[1]);
        let depth = dimensions[2];
        if !(1..=DIMENSION).contains(&width)
            || !(1..=DIMENSION).contains(&height)
            || !(1..=VOLUME_EXTENT).contains(&depth)
            || (faces == 6 && (width != height || depth != 1))
            || (volume && (width > VOLUME_EXTENT || height > VOLUME_EXTENT))
        {
            return Err(c"invalid byte mip dimensions");
        }
        if i > 0
            && ((result.width[i - 1] == 1 && result.height[i - 1] == 1 && result.depth[i - 1] == 1)
                || width != (result.width[i - 1] / 2).max(1)
                || height != (result.height[i - 1] / 2).max(1)
                || depth != (result.depth[i - 1] / 2).max(1))
        {
            return Err(c"invalid byte mip size progression");
        }
        if face == 0 {
            result.width[i] = width;
            result.height[i] = height;
            result.depth[i] = depth;
            result.offset[i] = result.bytes;
            result.bytes = result
                .bytes
                .checked_add(
                    width
                        .checked_mul(height)
                        .and_then(|v| v.checked_mul(depth))
                        .ok_or(c"texture size overflow")?,
                )
                .ok_or(c"texture size overflow")?;
        } else if [result.width[i], result.height[i], result.depth[i]] != [width, height, depth] {
            return Err(c"cube face dimensions differ");
        }
    }
    Ok(result)
}

pub fn parse(kind: Kind, w: &[u32], layers: u32) -> Result<Layout, &'static CStr> {
    if !(12..=WORDS).contains(&w.len()) || !(w.len() - 9).is_multiple_of(3) {
        return Err(kind.length_error());
    }
    let flags = surface_flags(w[2], w[1]).ok_or(c"unsupported surface bindings")?;
    if flags & 1 != 0 && flags & (1 << 15) != 0 {
        return Err(c"cube and volume flags are mutually exclusive");
    }
    if w[1] & (1 << 18) != 0 && (w[10] != 1 || w[11] != 1) {
        return Err(c"1D surfaces require unit height and depth");
    }
    if w[1] & (1 << 19) != 0 && w[11] != 1 {
        return Err(c"array textures require two-dimensional images");
    }
    let hints = (1 << 1) | (1 << 2) | (1 << 5) | (1 << 6);
    let texture = hints | 1 | (1 << 15) | AUTOGEN;
    let stride = match kind {
        Kind::PackedRgb
            if flags & !(texture & !((1 << 6) | AUTOGEN)) == 0 && matches!(w[2], 99 | 100) =>
        {
            4
        }
        Kind::Depth
            if flags & !((hints & !(1 << 6)) | 1 | (1 << 7)) == 0
                && w[11] == 1
                && crate::pixels::depth::planes::unit(w[2]) != 0 =>
        {
            crate::pixels::depth::planes::unit(w[2])
        }
        Kind::Byte if flags & !texture == 0 && matches!(w[2], 32 | 11) => 1,
        Kind::Color if flags & !texture == 0 && matches!(w[2], 1 | 2) => 4,
        Kind::Video if flags & !hints == 0 && matches!(w[2], 42..=44 | 121) && w.len() == 12 => 0,
        Kind::Compressed
            if flags & !(texture & !(1 << 6)) == 0
                && !(flags & (AUTOGEN | (1 << 18)) != 0
                    && crate::pixels::compressed::native(w[2]))
                && crate::pixels::compressed::unit(w[2]).is_some() =>
        {
            crate::pixels::compressed::unit(w[2]).unwrap()
        }
        Kind::Texel
            if flags & !texture == 0
                && crate::pixels::texel_unit(w[2]) != 0
                && (flags & (1 << 6) == 0 || crate::pixels::render_unit(w[2]) != 0) =>
        {
            crate::pixels::texel_unit(w[2])
        }
        Kind::Compressed => return Err(c"invalid compressed mip flags or format"),
        Kind::Byte => return Err(c"invalid byte mip flags or format"),
        Kind::Color => return Err(c"invalid color mip format"),
        Kind::Video => return Err(c"unsupported YUV flags, format or mip count"),
        Kind::Texel => return Err(c"invalid texel mip flags or format"),
        Kind::Depth => return Err(c"invalid depth mip flags or format"),
        Kind::PackedRgb => return Err(c"invalid packed RGB mip flags or format"),
    };
    let mut layout = byte_layout(w).map_err(|error| match kind {
        Kind::Byte => error,
        Kind::Color => c"invalid color mip layout",
        Kind::Video => c"invalid YUV image layout",
        Kind::Compressed => c"invalid compressed mip layout",
        Kind::Texel => c"invalid texel mip layout",
        Kind::Depth => c"invalid depth mip layout",
        Kind::PackedRgb => c"invalid packed RGB mip layout",
    })?;
    if !(1..=ARRAY_LAYERS).contains(&layers)
        || layers > 1
            && (layout.faces != 1
                || layout.depth[0] != 1
                || flags & (1 << 15) != 0
                || matches!(kind, Kind::Video) && !matches!(w[2], 43 | 44 | 121))
    {
        return Err(c"invalid texture array dimensions");
    }
    layout.faces *= layers;
    if flags & AUTOGEN != 0 && layout.levels == 1 {
        for i in 1..LEVELS {
            let previous = [
                layout.width[i - 1],
                layout.height[i - 1],
                layout.depth[i - 1],
            ];
            if previous == [1; 3] {
                break;
            }
            let [width, height, depth] = previous.map(|v| (v / 2).max(1));
            layout.width[i] = width;
            layout.height[i] = height;
            layout.depth[i] = depth;
            layout.offset[i] = layout.bytes;
            layout.bytes = layout
                .bytes
                .checked_add(
                    width
                        .checked_mul(height)
                        .and_then(|v| v.checked_mul(depth))
                        .ok_or(c"texture size overflow")?,
                )
                .ok_or(c"texture size overflow")?;
            layout.levels += 1;
        }
    }
    if matches!(kind, Kind::Video) && layout.depth[0] != 1 {
        return Err(c"format does not support volume textures");
    }
    if matches!(kind, Kind::Video) {
        layout.bytes = (layout.width[0].div_ceil(2)
            * if matches!(w[2], 44 | 121) {
                layout.height[0].div_ceil(2) * 6
            } else {
                layout.height[0] * 4
            })
        .checked_mul(layout.faces)
        .ok_or(c"YUV array size overflow")?;
        return Ok(layout);
    }
    if matches!(kind, Kind::Compressed | Kind::PackedRgb) {
        let (columns, rows) = if matches!(kind, Kind::PackedRgb) {
            (2, 1)
        } else {
            (4, 4)
        };
        layout.bytes = 0;
        for i in 0..layout.levels as usize {
            layout.offset[i] = layout.bytes;
            layout.bytes = layout
                .bytes
                .checked_add(
                    layout.width[i].div_ceil(columns)
                        * layout.height[i].div_ceil(rows)
                        * layout.depth[i]
                        * stride,
                )
                .ok_or(c"texture size overflow")?;
        }
        layout.bytes = layout
            .bytes
            .checked_mul(layout.faces)
            .ok_or(c"texture size overflow")?;
        return Ok(layout);
    }
    let bytes = layout
        .bytes
        .checked_mul(stride)
        .and_then(|b| b.checked_mul(layout.faces))
        .ok_or(c"texture size overflow")?;
    for offset in &mut layout.offset {
        *offset *= stride;
    }
    layout.bytes = bytes;
    let texture = texture_kind(w[1], layout.depth[0], layout.faces);
    let depth = if texture == TextureKind::Array {
        layout.faces
    } else {
        layout.depth[0]
    };
    let storage = match kind {
        Kind::Depth => depth_texture_size(
            layout.width[0],
            layout.height[0],
            depth,
            texture,
            w[2],
            layout.levels,
        ),
        Kind::Color | Kind::Texel => texture_size(
            layout.width[0],
            layout.height[0],
            depth,
            texture,
            layout.levels,
            if matches!(kind, Kind::Color) {
                4
            } else {
                crate::pixels::texel_unit(w[2])
            },
        ),
        _ => Some(0),
    };
    if storage.is_none() {
        return Err(c"unsupported native mip shape");
    }
    Ok(layout)
}

#[cfg(test)]
mod tests {

    #[test]
    fn buffer_images_follow_m4_instead_of_the_texture_image_bound() {
        let bytes = 512 << 20;
        let image = super::image([bytes, 1, 1], 1, 0, 1, 1, [6, 0], false).unwrap();
        assert_eq!((image.offset, image.bytes), (0, bytes));
    }
}
