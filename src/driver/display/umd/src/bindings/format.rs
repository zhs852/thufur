use super::{device, raw::*, vertex};
use crate::protocol::allocation::resource::{storage_format, typeless_format};

pub(super) fn native(format: DXGI_FORMAT) -> Result<u32, HRESULT> {
    match format {
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8A8_UNORM => Ok(2),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8X8_UNORM => Ok(1),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UNORM => Ok(68),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8A8_TYPELESS => Ok(114),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Ok(115),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8X8_TYPELESS => Ok(116),
        DXGI_FORMAT_DXGI_FORMAT_B8G8R8X8_UNORM_SRGB => Ok(117),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_TYPELESS => Ok(67),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Ok(69),
        DXGI_FORMAT_DXGI_FORMAT_A8_UNORM => Ok(135),
        DXGI_FORMAT_DXGI_FORMAT_B5G6R5_UNORM => Ok(3),
        DXGI_FORMAT_DXGI_FORMAT_B5G5R5A1_UNORM => Ok(5),
        // A4B4G4R4 is placed as B4G4R4A4, and its views swizzle it back.
        DXGI_FORMAT_DXGI_FORMAT_B4G4R4A4_UNORM | DXGI_FORMAT_DXGI_FORMAT_A4B4G4R4_UNORM => Ok(6),
        DXGI_FORMAT_DXGI_FORMAT_R8_UNORM => Ok(93),
        DXGI_FORMAT_DXGI_FORMAT_R8_TYPELESS => Ok(92),
        DXGI_FORMAT_DXGI_FORMAT_R8_SNORM => Ok(95),
        DXGI_FORMAT_DXGI_FORMAT_R8_UINT => Ok(94),
        DXGI_FORMAT_DXGI_FORMAT_R8_SINT => Ok(96),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_UNORM => Ok(84),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_TYPELESS => Ok(83),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_SNORM => Ok(132),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_UINT => Ok(85),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_SINT => Ok(86),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SNORM => Ok(127),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UINT => Ok(70),
        DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SINT => Ok(71),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_TYPELESS => Ok(46),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_FLOAT => Ok(122),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_UINT => Ok(47),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_SINT => Ok(48),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_TYPELESS => Ok(49),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_FLOAT => Ok(50),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_UINT => Ok(51),
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32_SINT => Ok(52),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_FLOAT => Ok(24),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_TYPELESS => Ok(53),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UNORM => Ok(124),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SNORM => Ok(55),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT => Ok(54),
        DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SINT => Ok(56),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_TYPELESS => Ok(57),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_FLOAT => Ok(125),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_UINT => Ok(58),
        DXGI_FORMAT_DXGI_FORMAT_R32G32_SINT => Ok(59),
        DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_TYPELESS => Ok(64),
        DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UNORM => Ok(126),
        DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UINT => Ok(65),
        DXGI_FORMAT_DXGI_FORMAT_R11G11B10_FLOAT => Ok(66),
        DXGI_FORMAT_DXGI_FORMAT_R9G9B9E5_SHAREDEXP => Ok(98),
        DXGI_FORMAT_DXGI_FORMAT_YUY2 => Ok(43),
        DXGI_FORMAT_DXGI_FORMAT_NV12 => Ok(44),
        DXGI_FORMAT_DXGI_FORMAT_420_OPAQUE => Ok(121),
        DXGI_FORMAT_DXGI_FORMAT_R8G8_B8G8_UNORM => Ok(99),
        DXGI_FORMAT_DXGI_FORMAT_G8R8_G8B8_UNORM => Ok(100),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_TYPELESS => Ok(72),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_FLOAT => Ok(128),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_UNORM => Ok(129),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_SNORM => Ok(130),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_UINT => Ok(73),
        DXGI_FORMAT_DXGI_FORMAT_R16G16_SINT => Ok(74),
        DXGI_FORMAT_DXGI_FORMAT_R32_TYPELESS => Ok(75),
        DXGI_FORMAT_DXGI_FORMAT_R32_FLOAT => Ok(131),
        DXGI_FORMAT_DXGI_FORMAT_R32_UINT => Ok(77),
        DXGI_FORMAT_DXGI_FORMAT_R32_SINT => Ok(78),
        DXGI_FORMAT_DXGI_FORMAT_R16_TYPELESS => Ok(87),
        DXGI_FORMAT_DXGI_FORMAT_R16_FLOAT => Ok(133),
        DXGI_FORMAT_DXGI_FORMAT_R16_UNORM => Ok(88),
        DXGI_FORMAT_DXGI_FORMAT_R16_SNORM => Ok(90),
        DXGI_FORMAT_DXGI_FORMAT_R16_UINT => Ok(89),
        DXGI_FORMAT_DXGI_FORMAT_R16_SINT => Ok(91),
        DXGI_FORMAT_DXGI_FORMAT_BC1_TYPELESS => Ok(101),
        DXGI_FORMAT_DXGI_FORMAT_BC1_UNORM => Ok(136),
        DXGI_FORMAT_DXGI_FORMAT_BC1_UNORM_SRGB => Ok(102),
        DXGI_FORMAT_DXGI_FORMAT_BC2_TYPELESS => Ok(103),
        DXGI_FORMAT_DXGI_FORMAT_BC2_UNORM => Ok(137),
        DXGI_FORMAT_DXGI_FORMAT_BC2_UNORM_SRGB => Ok(104),
        DXGI_FORMAT_DXGI_FORMAT_BC3_TYPELESS => Ok(105),
        DXGI_FORMAT_DXGI_FORMAT_BC3_UNORM => Ok(138),
        DXGI_FORMAT_DXGI_FORMAT_BC3_UNORM_SRGB => Ok(106),
        DXGI_FORMAT_DXGI_FORMAT_BC4_TYPELESS => Ok(107),
        DXGI_FORMAT_DXGI_FORMAT_BC4_UNORM => Ok(143),
        DXGI_FORMAT_DXGI_FORMAT_BC4_SNORM => Ok(109),
        DXGI_FORMAT_DXGI_FORMAT_BC5_TYPELESS => Ok(110),
        DXGI_FORMAT_DXGI_FORMAT_BC5_UNORM => Ok(144),
        DXGI_FORMAT_DXGI_FORMAT_BC5_SNORM => Ok(112),
        DXGI_FORMAT_DXGI_FORMAT_BC6H_TYPELESS => Ok(146),
        DXGI_FORMAT_DXGI_FORMAT_BC6H_UF16 => Ok(147),
        DXGI_FORMAT_DXGI_FORMAT_BC6H_SF16 => Ok(148),
        DXGI_FORMAT_DXGI_FORMAT_BC7_TYPELESS => Ok(149),
        DXGI_FORMAT_DXGI_FORMAT_BC7_UNORM => Ok(150),
        DXGI_FORMAT_DXGI_FORMAT_BC7_UNORM_SRGB => Ok(151),
        DXGI_FORMAT_DXGI_FORMAT_D32_FLOAT => Ok(76),
        DXGI_FORMAT_DXGI_FORMAT_R32G8X24_TYPELESS => Ok(60),
        DXGI_FORMAT_DXGI_FORMAT_D32_FLOAT_S8X24_UINT => Ok(61),
        DXGI_FORMAT_DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS => Ok(62),
        DXGI_FORMAT_DXGI_FORMAT_X32_TYPELESS_G8X24_UINT => Ok(63),
        DXGI_FORMAT_DXGI_FORMAT_D24_UNORM_S8_UINT => Ok(80),
        DXGI_FORMAT_DXGI_FORMAT_R24G8_TYPELESS => Ok(79),
        DXGI_FORMAT_DXGI_FORMAT_R24_UNORM_X8_TYPELESS => Ok(81),
        DXGI_FORMAT_DXGI_FORMAT_X24_TYPELESS_G8_UINT => Ok(82),
        DXGI_FORMAT_DXGI_FORMAT_D16_UNORM => Ok(134),
        _ => Err(THUFUR_NOTIMPL),
    }
}
pub(super) fn depth(format: u32) -> bool {
    matches!(format, 61 | 76 | 80 | 134)
}
pub(super) fn integer(format: u32) -> bool {
    matches!(
        format,
        47 | 48
            | 63
            | 82
            | 51
            | 52
            | 54
            | 56
            | 58
            | 59
            | 65
            | 70
            | 71
            | 73
            | 74
            | 77
            | 78
            | 85
            | 86
            | 89
            | 91
            | 94
            | 96
    )
}
pub(super) fn compatible(resource: u32, view: u32, depth_bound: bool) -> bool {
    if resource == 44 {
        return !depth_bound && crate::protocol::allocation::resource::nv12_plane(view).is_some();
    }
    if resource == 43 {
        return !depth_bound && matches!(view, 68 | 70 | 99);
    }
    if depth_bound && matches!(resource, 60 | 75 | 79 | 87) {
        return matches!(
            (resource, view),
            (60, 61..=63) | (75, 76 | 131) | (79, 80..=82) | (87, 88 | 134)
        );
    }
    !typeless_format(view)
        && (resource == view
            || typeless_format(resource)
                && (storage_format(resource) == storage_format(view)
                    || crate::protocol::allocation::resource::color_family(resource).is_some_and(
                        |family| {
                            crate::protocol::allocation::resource::color_family(view)
                                == Some(family)
                        },
                    )))
}

pub(super) fn buffer_unit(format: u32) -> Option<u32> {
    if depth(format)
        || typeless_format(format)
        || matches!(format, 1..=6 | 43 | 44 | 62 | 63 | 69 | 81 | 82 | 98..=100 | 114..=117 | 121 | 135)
    {
        return None;
    }
    crate::protocol::allocation::resource::texel_bytes(format)
}

/// # Safety
/// The runtime owns the output UINT through the query; no neighboring bytes
/// are written. These are optional DDI flags, not a feature-level declaration.
unsafe fn write(device: D3D10DDI_HDEVICE, output: *mut UINT, value: UINT) {
    // SAFETY: Validate the pointer before writing or notifying the runtime.
    unsafe {
        if output.is_null() || !output.is_aligned() {
            device::error(device, THUFUR_INVALIDARG);
        } else {
            output.write(value);
        }
    }
}
pub(super) unsafe extern "system" fn support(
    device: D3D10DDI_HDEVICE,
    format: DXGI_FORMAT,
    output: *mut UINT,
) {
    let mut flags = if native(format).is_ok_and(|n| {
        !depth(n)
            && !matches!(n, 43 | 49..=52 | 62 | 63 | 81 | 82 | 98..=100 | 121)
            && !typeless_format(n)
            && crate::protocol::allocation::resource::compressed_bytes(n).is_none()
    }) {
        if native(format).is_ok_and(integer) {
            THUFUR_UMD_FORMAT_INTEGER_RENDER
        } else {
            THUFUR_UMD_FORMAT_RENDER
        }
    } else {
        0
    };
    if vertex::format(format).is_ok() {
        flags |= THUFUR_UMD_FORMAT_VERTEX;
    }
    if native(format).is_ok_and(|format| {
        crate::protocol::allocation::resource::gather_format(format)
            || matches!(format, 147 | 148 | 150 | 151)
    }) {
        flags |= THUFUR_UMD_FORMAT_GATHER;
    }
    if let Ok(format) = native(format)
        // SAFETY: The runtime retains the device throughout this query.
        && unsafe { device::sample_counts(device, format) } != 0
        && !typeless_format(format)
    {
        flags |= if depth(format) {
            THUFUR_UMD_FORMAT_MULTISAMPLE_TARGET
        } else if matches!(format, 62 | 63 | 81 | 82) {
            THUFUR_UMD_FORMAT_MULTISAMPLE_LOAD
        } else {
            THUFUR_UMD_FORMAT_MULTISAMPLE
        };
    }
    // These optional formats have no storage implementation. Zero optional
    // features would still let the runtime infer texture support.
    if matches!(
        format,
        DXGI_FORMAT_DXGI_FORMAT_A8P8
            | DXGI_FORMAT_DXGI_FORMAT_AI44
            | DXGI_FORMAT_DXGI_FORMAT_AYUV
            | DXGI_FORMAT_DXGI_FORMAT_IA44
            | DXGI_FORMAT_DXGI_FORMAT_NV11
            | DXGI_FORMAT_DXGI_FORMAT_P010
            | DXGI_FORMAT_DXGI_FORMAT_P016
            | DXGI_FORMAT_DXGI_FORMAT_P8
            | DXGI_FORMAT_DXGI_FORMAT_R10G10B10_XR_BIAS_A2_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_Y210
            | DXGI_FORMAT_DXGI_FORMAT_Y216
            | DXGI_FORMAT_DXGI_FORMAT_Y410
            | DXGI_FORMAT_DXGI_FORMAT_Y416
    ) {
        flags = THUFUR_UMD_FORMAT_UNSUPPORTED;
    }
    // SAFETY: This DDI retains its caller-owned output for the checked write.
    unsafe {
        write(device, output, flags);
    }
}
pub(super) unsafe extern "system" fn quality(
    device: D3D10DDI_HDEVICE,
    format: DXGI_FORMAT,
    samples: UINT,
    output: *mut UINT,
) {
    // SAFETY: The DDI retains one output UINT. Each offered count's standard
    // pattern has one quality level; other optional counts stay unadvertised.
    unsafe {
        write(
            device,
            output,
            u32::from(native(format).is_ok_and(|format| {
                samples == 1
                    || (matches!(samples, 2 | 4 | 8)
                        && device::sample_counts(device, format) & samples != 0
                        && !matches!(format, 62 | 63 | 81 | 82))
            })),
        );
    }
}

#[cfg(target_pointer_width = "64")]
pub(super) fn block_extent(format: DXGI_FORMAT) -> u32 {
    let compressed = native(format)
        .ok()
        .and_then(crate::protocol::allocation::resource::compressed_bytes);
    if compressed.is_some() { 4 } else { 1 }
}

#[cfg(target_pointer_width = "64")]
pub(super) fn block_bytes(format: DXGI_FORMAT) -> Option<u32> {
    use crate::protocol::allocation::resource::{compressed_bytes, texel_bytes};
    let native = native(format).ok()?;
    compressed_bytes(native).or_else(|| texel_bytes(native))
}
