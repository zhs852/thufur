use crate::mips;
use std::ffi::CStr;
use thufur_driver_protocol::allocation::resource::{
    BIND_UAV, INDIRECT_ARGUMENTS, MULTISAMPLE, RAW_VIEWS, STRUCTURED, typed_uav_format,
    typeless_format,
};

pub fn view_compatible(resource: u32, view: u32) -> bool {
    use thufur_driver_protocol::allocation::resource::{color_family, nv12_plane};
    if resource == 44 {
        return nv12_plane(view).is_some();
    }
    resource == view
        || resource == 43 && matches!(view, 68 | 70 | 99)
        || matches!((resource, view), (61, 63) | (80, 82))
        || color_family(resource).is_some_and(|f| color_family(view) == Some(f))
}

/// The format the device stores a surface of `format` in. It differs on
/// purpose from the driver protocol's `storage_format`, by which the guest
/// driver lays out, copies and casts resources.
pub fn device_storage_format(format: u32) -> u32 {
    match format {
        46 => 25,
        49 => 50,
        53 => 24,
        57 => 36,
        60 | 62 | 63 => 61,
        64 => 126,
        67 | 69 => 68,
        72 => 35,
        75 => 34,
        79 | 81 | 82 => 80,
        83 => 84,
        87 => 33,
        92 => 93,
        101 | 102 => 15,
        103 | 104 => 17,
        105 | 106 => 19,
        107 => 108,
        110 => 111,
        114 | 115 | 141 => 2,
        116 | 117 | 142 => 1,
        122 => 25,
        123 => 24,
        124 => 41,
        125 => 36,
        128 => 35,
        129 => 40,
        131 => 34,
        133 => 33,
        134 => 8,
        135 => 32,
        136 => 15,
        137 => 17,
        138 => 19,
        139 => 3,
        140 => 5,
        143 => 108,
        144 => 111,
        145 => 6,
        146 => 147,
        149 | 151 => 150,
        _ => format,
    }
}

#[repr(C)]
pub struct SurfaceDefinition {
    pub words: u32,
    pub definition: [u32; mips::WORDS],
    pub metadata: [u32; 16],
}
pub fn surface_definition(cmd: u32, w: &[u32]) -> Result<SurfaceDefinition, &'static CStr> {
    let expected = match cmd {
        1097 => 9,
        1134 => 11,
        1239 => 13,
        1267 => 14,
        _ => 0,
    };
    if expected == 0 || w.len() != expected {
        return Err(c"invalid guest-backed surface definition length");
    }
    let v3 = expected >= 13;
    let (format, levels, samples, filter, size) = if v3 {
        (w[3], w[4], w[5], w[8], 9)
    } else {
        (w[2], w[3], w[4], w[5], 6)
    };
    let array = if expected == 9 {
        0
    } else {
        w[if v3 { 12 } else { 9 }]
    };
    // SVGA3D_MS_QUALITY_FULL is 1, which VMware's drivers ask of every
    // multisample surface.
    let (pattern, quality) = if v3 { (w[6], w[7]) } else { (0, 0) };
    let flags = u64::from(w[1]) | if v3 { u64::from(w[2]) << 32 } else { 0 };
    let extended = flags & !u64::from(u32::MAX);
    let stride = if expected == 14 { w[13] } else { 0 };
    if !(1..=mips::LEVELS as u32).contains(&levels)
        || !matches!(samples, 0 | 1 | 2 | 4 | 8)
        || filter > 2
        || w[1] & mips::AUTOGEN != 0 && filter == 0
        || array > mips::ARRAY_LAYERS
        || pattern > 2
        || quality > 1
        || samples <= 1 && (pattern != 0 || quality != 0 || flags & MULTISAMPLE != 0)
        || extended & !(MULTISAMPLE | BIND_UAV | RAW_VIEWS | STRUCTURED | INDIRECT_ARGUMENTS) != 0
        || flags & (RAW_VIEWS | STRUCTURED | INDIRECT_ARGUMENTS) != 0 && format != 37
        || flags & (RAW_VIEWS | STRUCTURED) == (RAW_VIEWS | STRUCTURED)
        || flags & STRUCTURED == 0 && stride != 0
        || flags & STRUCTURED != 0
            && (stride == 0
                || stride > 2048
                || !stride.is_multiple_of(4)
                || !w[size].is_multiple_of(stride))
        || expected == 11 && w[10] != 0
    {
        return Err(c"invalid array size, multisampling or extended surface flags");
    }
    if w[size] == 0 || w[size + 1] == 0 || w[size + 2] == 0 {
        return Err(c"guest-backed surface dimensions are empty");
    }
    let cube = w[1] & 1 != 0;
    if cube && (array != 0 && !array.is_multiple_of(6) || w[size] != w[size + 1])
        || array > 1 && (w[size + 2] != 1 || w[1] & (1 << 15) != 0)
    {
        return Err(c"invalid cube faces or array of volume textures");
    }
    // Cube arrays use the ordinary array layout; their OTable retains the
    // original cube flag, while the backend addresses individual 2D faces.
    let faces = if cube && array <= 6 { 6 } else { 1 };
    let mut plan = SurfaceDefinition {
        words: 9 + 3 * levels * faces,
        definition: [0; mips::WORDS],
        metadata: [0; 16],
    };
    let storage = if w[1] & (1 << 25) != 0 && format == 75 {
        76
    } else if w[1] & (1 << 25) != 0 && format == 87 {
        8
    } else {
        device_storage_format(format)
    };
    if samples > 1
        && (levels != 1
            || w[size + 2] != 1
            || w[1] & (1 | mips::AUTOGEN | (1 << 15) | (1 << 16) | (1 << 18)) != 0
            || crate::pixels::render_unit(storage) == 0
                && !matches!(storage, 7..=10 | 38 | 61 | 76 | 80))
    {
        return Err(c"multisampling requires a single-level 2D renderable image");
    }
    if w[1] & (1 << 16) != 0
        && (!(matches!(storage, 1 | 2) || matches!(format, 68 | 69))
            || levels != 1
            || w[size + 2] != 1
            || array > 1
            || faces != 1)
    {
        return Err(c"screen targets require a single 2D color image");
    }
    plan.definition[..4].copy_from_slice(&[w[0], w[1] & !((1 << 12) | (1 << 16)), storage, levels]);
    if cube && faces == 1 {
        plan.definition[1] &= !1;
    }
    plan.definition[3..3 + faces as usize].fill(levels);
    for (level, mip) in plan.definition[9..plan.words as usize]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        let level = level % levels as usize;
        mip.copy_from_slice(&[
            (w[size] >> level).max(1),
            (w[size + 1] >> level).max(1),
            (w[size + 2] >> level).max(1),
        ]);
    }
    plan.metadata[..10].copy_from_slice(&[
        format,
        w[1],
        levels,
        samples,
        filter,
        w[size],
        w[size + 1],
        w[size + 2],
        u32::MAX,
        array,
    ]);
    plan.metadata[11] = if v3 { w[2] } else { 0 };
    plan.metadata[12] = pattern | quality << 8 | stride << 16;
    Ok(plan)
}

/// The little-endian words of a definition the guest wrote.
pub(super) fn words<const N: usize>(bytes: &[u8]) -> [u32; N] {
    let chunks = bytes.as_chunks::<4>().0;
    std::array::from_fn(|i| u32::from_le_bytes(chunks[i]))
}

pub fn buffer_view(
    surface: &[u8; 64],
    view: &[u8; 32],
    stride: u32,
    typed: u32,
    counter: thufur_shader::dx::Counter,
    write: bool,
) -> Result<[u32; 3], &'static CStr> {
    let (s, v): ([u32; 16], [u32; 8]) = (words(surface), words(view));
    let flags = u64::from(s[1]) | u64::from(s[11]) << 32;
    let resource_stride = s[12] >> 16;
    if s[0] != 37
        || v[2] != 1
        || write && flags & BIND_UAV == 0
        || if typed != 0 {
            !write
                || stride != 0
                || flags & STRUCTURED != 0
                || counter != thufur_shader::dx::Counter::None
                || v[5] != 0
                || matches!(v[1], 32 | 135)
                || typed_uav_format(v[1]).is_none_or(|f| f.shader_return() != typed)
        } else if stride == 0 {
            flags & RAW_VIEWS == 0
                || v[1] != 75
                || v[5] != 1
                || counter != thufur_shader::dx::Counter::None
        } else {
            flags & STRUCTURED == 0
                || resource_stride != stride
                || v[1] != 0
                || match counter {
                    thufur_shader::dx::Counter::None => v[5] != 0 && !(write && v[5] == 4),
                    thufur_shader::dx::Counter::Ordered => !write || v[5] != 4,
                    thufur_shader::dx::Counter::Append => !write || v[5] != 2,
                }
        }
    {
        return Err(c"buffer view does not match its resource and shader declaration");
    }
    let unit = if typed != 0 {
        typed_uav_format(v[1]).unwrap().bytes()
    } else if stride == 0 {
        4
    } else {
        stride
    };
    let offset = u64::from(v[3]) * u64::from(unit);
    let bytes = u64::from(v[4]) * u64::from(unit);
    if v[4] == 0 || offset + bytes > u64::from(s[5]) {
        return Err(c"buffer view range is outside its resource");
    }
    Ok([offset as u32, bytes as u32, v[4]])
}

/// Whether a buffer of indirect arguments holds `words` of them at `offset`.
pub fn indirect_arguments(surface: &[u8; 64], offset: u32, words: u32) -> bool {
    let (sw, _) = surface.as_chunks::<4>();
    let word = |i: usize| u32::from_le_bytes(sw[i]);
    let flags = u64::from(word(1)) | u64::from(word(11)) << 32;
    word(0) == 37
        && flags & INDIRECT_ARGUMENTS != 0
        && matches!(words, 3..=5)
        && offset.is_multiple_of(4)
        && u64::from(offset) + u64::from(words) * 4 <= u64::from(word(5))
}

pub fn indexed_buffer_view(surface: &[u8; 64], view: &[u8; 32]) -> Result<[u32; 5], &'static CStr> {
    let (s, v): ([u32; 16], [u32; 8]) = (words(surface), words(view));
    let format = v[1];
    if format == 0 || v[5] == 1 {
        let stride = if format == 0 { s[12] >> 16 } else { 0 };
        let range = buffer_view(
            surface,
            view,
            stride,
            0,
            thufur_shader::dx::Counter::None,
            false,
        )?;
        return Ok([
            range[0],
            range[1],
            range[2],
            stride,
            if stride == 0 { 1 } else { 2 },
        ]);
    }
    let storage = device_storage_format(format);
    let unit = crate::pixels::texel_unit(storage).max(crate::pixels::color_unit(storage));
    let flags = u64::from(s[1]) | u64::from(s[11]) << 32;
    if s[0] != 37
        || v[2] != 1
        || v[5] != 0
        || flags & STRUCTURED != 0
        || unit == 0
        || typeless_format(format)
        || v[4] == 0
        || u64::from(v[3]) + u64::from(v[4]) > u64::from(s[5] / unit.max(1))
    {
        return Err(c"indexed typed buffer view is outside its resource or format");
    }
    // Typed BUFINFO needs only the view count, not a data buffer or synchronization.
    Ok([0, 0, v[4], 0, 3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multisample_surfaces_take_vmwares_flag_and_quality() {
        // Mesa's render target of four samples: the flag, the standard
        // pattern and full quality.
        let mesa = [465, 0x0180_0060, 1, 93, 1, 4, 1, 1, 0, 512, 256, 1, 1];
        let plan = surface_definition(1239, &mesa).unwrap();
        assert_eq!(plan.metadata[3], 4);
        assert_eq!(plan.metadata[11..13], [1, 1 | 1 << 8]);
        let single = [465, 0x0180_0060, 1, 93, 1, 1, 0, 0, 0, 512, 256, 1, 1];
        assert!(surface_definition(1239, &single).is_err());
    }

    #[test]
    fn buffer_views_use_declared_stride_flags_and_resource_bounds() {
        use thufur_shader::dx::Counter;
        let plan = surface_definition(
            1267,
            &[31, 1 << 12, 34, 37, 1, 1, 0, 0, 0, 288, 1, 1, 0, 16],
        )
        .unwrap();
        let surface = plan
            .metadata
            .map(u32::to_le_bytes)
            .concat()
            .try_into()
            .unwrap();
        let view = |first, flags| {
            [31u32, 0, 1, first, 16, flags, 0, 0]
                .map(u32::to_le_bytes)
                .concat()
                .try_into()
                .unwrap()
        };
        let write = |view: &[u8; 32], stride, counter| {
            buffer_view(&surface, view, stride, 0, counter, true)
        };
        let plain = view(1, 0);
        let ordered = view(1, 4);
        let append = view(1, 2);
        let valid = Ok([16, 256, 16]);
        assert_eq!(write(&plain, 16, Counter::None), valid);
        assert!(write(&plain, 0, Counter::None).is_err());
        assert!(write(&plain, 32, Counter::None).is_err());
        assert_eq!(write(&ordered, 16, Counter::Ordered), valid);
        assert!(write(&ordered, 16, Counter::Append).is_err());
        assert_eq!(write(&append, 16, Counter::Append), valid);
        assert!(write(&append, 16, Counter::None).is_err());
        assert!(write(&view(3, 0), 16, Counter::None).is_err());

        let mut surface = surface;
        surface[44..48].copy_from_slice(&32u32.to_le_bytes());
        assert!(buffer_view(&surface, &plain, 16, 0, Counter::None, true).is_err());
        assert_eq!(
            buffer_view(&surface, &plain, 16, 0, Counter::None, false),
            valid
        );
    }
}

#[repr(C)]
#[derive(Default)]
pub struct SurfaceCommand {
    pub kind: u32,
    pub mob: u32,
    pub pitch: u32,
    pub flags: u32,
    pub level: u32,
    pub readback: u32,
    pub invalidate: u32,
    pub invert: u32,
    pub has_box: u32,
    pub box_: [u32; 6],
}
pub fn surface_command(
    cmd: u32,
    w: &[u32],
    entry: &[u32; 16],
    buffer: bool,
) -> Result<SurfaceCommand, &'static CStr> {
    let mut p = SurfaceCommand::default();
    if w.is_empty() {
        return Err(c"missing guest-backed surface ID");
    }
    if cmd == 1098 {
        if w.len() != 1 {
            return Err(c"invalid guest-backed surface destruction length");
        }
        p.kind = 1;
    } else if matches!(cmd, 1099 | 1100 | 1132) {
        let cond = cmd == 1100;
        let pitched = cmd == 1132;
        if w.len()
            != if cond {
                4
            } else if pitched {
                3
            } else {
                2
            }
            || cond && w[3] & !3 != 0
        {
            return Err(c"invalid guest-backed surface binding");
        }
        if cond && w[1] != entry[8] {
            return Ok(p);
        }
        p.kind = 2;
        p.mob = w[if cond { 2 } else { 1 }];
        p.pitch = entry[10];
        p.flags = if cond { w[3] } else { 0 };
        if pitched {
            if entry[1] & (1 << 12) == 0 || w[2] == 0 {
                return Err(c"pitched binding requires the MOB_PITCH surface flag");
            }
            p.pitch = w[2];
        }
    } else {
        p.kind = 3;
        if cmd == 1219 {
            if w.len() != 3 || !buffer {
                return Err(c"buffer update requires a buffer and byte range");
            }
            p.has_box = 1;
            p.box_ = [w[1], 0, 0, w[2], 1, 1];
            return Ok(p);
        }
        let whole = matches!(cmd, 1102 | 1104 | 1106);
        let dx = matches!(cmd, 1182..=1184);
        let partial = matches!(cmd, 1128 | 1129);
        let update = matches!(cmd, 1101 | 1182);
        let readback = matches!(cmd, 1103 | 1104 | 1128 | 1183);
        let expected = if whole {
            1
        } else if partial {
            10
        } else if dx {
            if update { 8 } else { 2 }
        } else if update {
            9
        } else {
            3
        };
        if !matches!(cmd,1101..=1106|1128|1129|1182..=1184)
            || w.len() != expected
            || !whole && !dx && w[2] >= entry[2]
            || partial && w[9] > 1
        {
            return Err(c"invalid guest-backed image command length, face or box");
        }
        p.kind = if whole { 4 } else { 3 };
        p.readback = readback.into();
        p.invalidate = (!readback && !update && cmd != 1102).into();
        if !whole {
            p.level = w[if dx { 1 } else { 2 }];
            if !dx {
                p.level = w[1]
                    .checked_mul(entry[2])
                    .and_then(|base| base.checked_add(p.level))
                    .ok_or(c"guest-backed image index overflow")?;
            }
        }
        if update || partial {
            p.has_box = 1;
            let at = if dx { 2 } else { 3 };
            p.box_.copy_from_slice(&w[at..at + 6]);
        }
        p.invert = (partial && w[9] != 0).into();
    }
    Ok(p)
}
#[repr(C)]
pub struct BufferTransfer {
    pub readback: u32,
    pub slice_pitch: u32,
    pub dma: [u32; 16],
}
pub fn buffer_transfer(cmd: u32, w: &[u32]) -> Result<BufferTransfer, &'static CStr> {
    let to = cmd == 1257;
    if !matches!(cmd, 1210 | 1215 | 1257)
        || w.len() != if to { 13 } else { 12 }
        || to && w[12] & !1 != 0
    {
        return Err(c"invalid buffer transfer length or flags");
    }
    let (buffer, image, offset, pitch, level, at) = if to {
        (w[8], w[0], w[9], w[10], w[1], 2)
    } else {
        (w[0], w[4], w[1], w[2], w[5], 6)
    };
    let mut plan = BufferTransfer {
        readback: u32::from(to && w[12] & 1 != 0),
        slice_pitch: w[if to { 11 } else { 3 }],
        dma: [0; 16],
    };
    plan.dma[..7].copy_from_slice(&[
        buffer,
        offset,
        pitch,
        image,
        0,
        level,
        if to { 2 } else { 1 },
    ]);
    plan.dma[7..13].copy_from_slice(&w[at..at + 6]);
    Ok(plan)
}
#[repr(C)]
pub struct ImageBoxes {
    pub count: u32,
    pub boxes: [[u32; 6]; 6],
}
pub fn image_boxes(
    width: u32,
    height: u32,
    depth: u32,
    box_: Option<&[u32; 6]>,
    invert: bool,
) -> Result<ImageBoxes, &'static CStr> {
    let b = box_.copied().unwrap_or([0, 0, 0, width, height, depth]);
    if b[0] > width
        || b[1] > height
        || b[2] > depth
        || b[3] > width - b[0]
        || b[4] > height - b[1]
        || b[5] > depth - b[2]
    {
        return Err(c"guest-backed image box exceeds its dimensions");
    }
    let mut p = ImageBoxes {
        count: 1,
        boxes: [[0; 6]; 6],
    };
    p.boxes[0] = b;
    if invert {
        let right = b[0] + b[3];
        let bottom = b[1] + b[4];
        let back = b[2] + b[5];
        p.count = 6;
        p.boxes = [
            [0, 0, 0, width, height, b[2]],
            [0, 0, back, width, height, depth - back],
            [0, 0, b[2], width, b[1], b[5]],
            [0, bottom, b[2], width, height - bottom, b[5]],
            [0, b[1], b[2], b[0], b[4], b[5]],
            [right, b[1], b[2], width - right, b[4], b[5]],
        ];
    }
    Ok(p)
}
