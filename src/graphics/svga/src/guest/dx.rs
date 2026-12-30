use std::ffi::CStr;

#[repr(C)]
pub struct BlendInput {
    /// Coverage and independence bytes, padding, then eight 12-byte targets.
    pub descriptor: [u8; 100],
    pub targets: u32,
}

/// Per-target THUFUR_BLEND_* states (the constant color stays in floats) and
/// whether alpha-to-coverage is enabled.
pub type BlendPlan = ([[u32; crate::state::BLEND_STATES]; 8], bool);

pub fn blend(input: BlendInput) -> Result<BlendPlan, &'static CStr> {
    let d = &input.descriptor;
    if input.targets > 255 || d[0] > 1 || d[1] > 1 {
        return Err(c"invalid DX blend target mask");
    }
    let mut states = [[0; crate::state::BLEND_STATES]; 8];
    for (i, state) in states.iter_mut().enumerate() {
        // Without independent blending every target follows the first.
        let rt = &d[4 + if d[1] != 0 { i * 12 } else { 0 }..][..12];
        if rt[8] != 0 && (rt[0] != 0 || rt[9] > 15) {
            return Err(c"invalid DX logic operation");
        }
        let logic = if rt[8] != 0 { u32::from(rt[9]) + 1 } else { 0 };
        *state = [0, 2, 1, 1, 0, 0, 2, 1, 1, u32::from(rt[7]), logic];
        if rt[0] != 0 {
            state[0] = 1;
            state[5] = 1;
            for (at, value) in [1, 2, 3, 6, 7, 8].into_iter().zip(&rt[1..7]) {
                state[at] = u32::from(*value);
            }
        }
        if input.targets & (1 << i) != 0
            && state
                .iter()
                .enumerate()
                .any(|(at, &v)| !crate::draw::blend_valid(at, v))
        {
            return Err(c"invalid DX blend state");
        }
    }
    Ok((states, d[0] != 0))
}

#[repr(C)]
pub struct Object {
    pub kind: u32,
    pub id: u32,
    pub bytes: u32,
    pub entry: [u8; 2048],
}

pub fn object(cmd: u32, w: &[u32]) -> Result<Object, &'static CStr> {
    let (kind, destroy, expected) = match cmd {
        1185..=1200 => {
            let kind = (cmd - 1185) / 2;
            let destroy = cmd.is_multiple_of(2);
            (kind, destroy, [8, 7, 8, 0, 26, 5, 8, 11][kind as usize])
        }
        1204 => (8, false, 263),
        1273 => (8, false, 8),
        1205 => (8, true, 1),
        1272 => (2, false, 8),
        1288 => (6, false, 9),
        1245 => (11, false, 9),
        1246 => (11, true, 1),
        _ => return Err(c"DX context object command is not implemented"),
    };
    // Wire commands order SRV/RTV/DSV; table types order RTV/DSV/SRV.
    let kind = if kind < 3 {
        [2, 0, 1][kind as usize]
    } else {
        kind
    };
    if w.is_empty()
        || w[0] == u32::MAX
        || (destroy && w.len() != 1)
        || (!destroy && expected != 0 && w.len() != expected)
        || (!destroy
            && kind == 3
            && (w.len() < 7 || !(w.len() - 1).is_multiple_of(6) || w.len() > 193))
    {
        return Err(c"invalid DX context object ID or command length");
    }
    let mut plan = Object {
        kind,
        id: w[0],
        bytes: 0,
        entry: [0; 2048],
    };
    if destroy {
        return Ok(plan);
    }
    if cmd == 1273 {
        if w[1] > 512
            || w[2] > 4
            || !(w[7] < 4 || w[7] == u32::MAX)
            || w[3..7].iter().any(|v| *v > 2048 || !v.is_multiple_of(4))
            || w[3 + w[2] as usize..7].iter().any(|v| *v != 0)
        {
            return Err(c"invalid MOB stream-output definition");
        }
        for (at, value) in [
            (0, w[1]),
            (1028, w[3]),
            (1032, w[4]),
            (1036, w[5]),
            (1040, w[6]),
            (1044, w[7]),
            (1048, w[2]),
            (1052, u32::MAX),
        ] {
            plan.entry[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        plan.entry[1060] = 1;
        plan.bytes = 2048;
        return Ok(plan);
    }
    let payload = &w[1..];
    let start = if kind == 3 { 8 } else { 0 };
    for (word, output) in payload
        .iter()
        .zip(plan.entry[start..].as_chunks_mut::<4>().0)
    {
        *output = word.to_le_bytes();
    }
    if kind == 3 {
        plan.entry[..4].copy_from_slice(&w[0].to_le_bytes());
        plan.entry[4..8].copy_from_slice(&((payload.len() / 6) as u32).to_le_bytes());
    }
    let d = &plan.entry;
    let enumeration = |v: u8, max| v >= 1 && v <= max;
    let valid =
        match kind {
            0..=2 => {
                payload[0] != u32::MAX
                    && (kind == 2
                        && payload[2] == 1
                        && (payload[1] == 0 && payload[5..] == [0, 0]
                            || payload[1] == 75 && payload[5..] == [1, 0])
                        || payload[1] != 0
                            && payload[1] < 152
                            && !super::typeless_format(payload[1]))
                    && (1..=5).contains(&payload[2])
                    // VMware's UMD leaves the padding beside the flags byte
                    // uninitialized.
                    && (kind != 1 || payload[6] as u8 & !3 == 0)
            }
            11 => {
                payload[0] != u32::MAX
                    && (1..=4).contains(&payload[2])
                    && payload[6..] == [0, 0]
                    && if payload[2] == 1 {
                        payload[4] != 0
                            && match payload[1] {
                                0 => matches!(payload[5], 0 | 2 | 4),
                                75 => payload[5] == 1,
                                format => payload[5] == 0
                                    && thufur_driver_protocol::allocation::resource::texel_bytes(
                                        format,
                                    )
                                    .is_some()
                                    && !super::typeless_format(format),
                            }
                    } else {
                        payload[1] != 0
                            && payload[1] < 152
                            && !super::typeless_format(payload[1])
                            && payload[5] != 0
                    }
            }
            3 => payload.as_chunks::<6>().0.iter().all(|e| {
                e[0] < 32
                    && e[1] <= 2048
                    && e[2] != 0
                    && e[2] < 152
                    && e[3] <= 1
                    && (e[3] != 0 || e[4] == 0)
                    && e[5] < 32
            }),
            4 => {
                d[0] <= 1
                    && d[1] <= 1
                    && d[4..100]
                        .as_chunks::<12>()
                        .0
                        .iter()
                        .enumerate()
                        .all(|(i, rt)| {
                            i != 0 && d[1] == 0
                                || rt[0] <= 1
                                    && rt[7] <= 15
                                    && rt[8] <= 1
                                    && (rt[0] == 0
                                        || (enumeration(rt[1], 19)
                                            && enumeration(rt[2], 19)
                                            && enumeration(rt[3], 5)
                                            && enumeration(rt[4], 19)
                                            && enumeration(rt[5], 19)
                                            && enumeration(rt[6], 5)))
                        })
            }
            5 => {
                d[0] <= 1
                    && d[1] <= 1
                    && enumeration(d[2], 8)
                    && d[3..6].iter().all(|&v| v <= 1)
                    && d[8..].iter().take(8).all(|&v| enumeration(v, 8))
            }
            6 => {
                enumeration(d[0], 3)
                    && enumeration(d[1], 3)
                    && d[2] <= 1
                    && d[3] <= 1
                    && d[16..20].iter().all(|&v| v <= 1)
                    && d[24] <= 1
                    && d[29..32] == [0; 3]
                    && [2, 3, 5]
                        .iter()
                        .all(|&i| f32::from_bits(payload[i]).is_finite())
            }
            7 => {
                payload[0] & !0xd5 == 0
                    && d[4..7].iter().all(|&v| enumeration(v, 5))
                    && (payload[0] & 64 == 0 || (1..=16).contains(&d[12]))
                    && enumeration(d[13], 8)
                    && [2, 4, 5, 6, 7, 8, 9]
                        .iter()
                        .all(|&i| f32::from_bits(payload[i]).is_finite())
            }
            8 => {
                let mut descriptor = crate::stream::Descriptor {
                    count: payload[0],
                    declarations: [crate::stream::Declaration::default(); 64],
                    strides: payload[257..261].try_into().unwrap(),
                    raster: payload[261],
                };
                if descriptor.count > 64 {
                    return Err(c"invalid SM4 stream-output declaration count");
                }
                for (declaration, entry) in descriptor
                    .declarations
                    .iter_mut()
                    .zip(payload[1..257].as_chunks::<4>().0)
                    .take(descriptor.count as usize)
                {
                    *declaration = crate::stream::Declaration {
                        slot: entry[0],
                        register: entry[1],
                        mask: entry[2],
                        stream: entry[3],
                    };
                }
                crate::stream::layout(descriptor)?;
                // Inline declarations have no MOB-backed declaration storage.
                plan.entry[1052..1056].copy_from_slice(&u32::MAX.to_le_bytes());
                true
            }
            _ => false,
        };
    if !valid {
        return Err(c"invalid DX context object descriptor");
    }
    if kind == 1 {
        plan.entry[25..28].fill(0);
    }
    plan.bytes = [32, 32, 32, 1024, 128, 16, 32, 64, 2048, 16, 32, 64][kind as usize];
    Ok(plan)
}
