use crate::base::{SVGA3D_R8_UNORM, SVGA3D_R8G8_UNORM, THUFUR_VERTEX_TYPED};
use ash::vk;
use thufur_shader::spirv::dx::Numeric;

pub fn color(format: u32) -> vk::Format {
    match format {
        1 | 2 => vk::Format::B8G8R8A8_UNORM,
        3 => vk::Format::R5G6B5_UNORM_PACK16,
        4 | 5 => vk::Format::A1R5G5B5_UNORM_PACK16,
        6 => vk::Format::A4R4G4B4_UNORM_PACK16,
        13 | 88 => vk::Format::R16_UNORM,
        14 | SVGA3D_R8G8_UNORM => vk::Format::R8G8_UNORM,
        15 => vk::Format::BC1_RGBA_UNORM_BLOCK,
        16 | 17 => vk::Format::BC2_UNORM_BLOCK,
        18 | 19 => vk::Format::BC3_UNORM_BLOCK,
        20 | 27 | 29 | 132 => vk::Format::R8G8_SNORM,
        24 => vk::Format::R16G16B16A16_SFLOAT,
        25 => vk::Format::R32G32B32A32_SFLOAT,
        26 => vk::Format::A2R10G10B10_UNORM_PACK32,
        28 | 127 => vk::Format::R8G8B8A8_SNORM,
        32 => vk::Format::A8_UNORM_KHR,
        33 => vk::Format::R16_SFLOAT,
        34 => vk::Format::R32_SFLOAT,
        35 => vk::Format::R16G16_SFLOAT,
        36 => vk::Format::R32G32_SFLOAT,
        39 | 130 => vk::Format::R16G16_SNORM,
        40 => vk::Format::R16G16_UNORM,
        41 => vk::Format::R16G16B16A16_UNORM,
        47 => vk::Format::R32G32B32A32_UINT,
        48 => vk::Format::R32G32B32A32_SINT,
        50 => vk::Format::R32G32B32_SFLOAT,
        51 => vk::Format::R32G32B32_UINT,
        52 => vk::Format::R32G32B32_SINT,
        54 => vk::Format::R16G16B16A16_UINT,
        55 => vk::Format::R16G16B16A16_SNORM,
        56 => vk::Format::R16G16B16A16_SINT,
        58 => vk::Format::R32G32_UINT,
        59 => vk::Format::R32G32_SINT,
        65 => vk::Format::A2B10G10R10_UINT_PACK32,
        66 => vk::Format::B10G11R11_UFLOAT_PACK32,
        68 => vk::Format::R8G8B8A8_UNORM,
        70 => vk::Format::R8G8B8A8_UINT,
        71 => vk::Format::R8G8B8A8_SINT,
        73 => vk::Format::R16G16_UINT,
        74 => vk::Format::R16G16_SINT,
        77 => vk::Format::R32_UINT,
        78 => vk::Format::R32_SINT,
        85 => vk::Format::R8G8_UINT,
        86 => vk::Format::R8G8_SINT,
        89 => vk::Format::R16_UINT,
        90 => vk::Format::R16_SNORM,
        91 => vk::Format::R16_SINT,
        SVGA3D_R8_UNORM => vk::Format::R8_UNORM,
        94 => vk::Format::R8_UINT,
        95 => vk::Format::R8_SNORM,
        96 => vk::Format::R8_SINT,
        98 => vk::Format::E5B9G9R9_UFLOAT_PACK32,
        108 => vk::Format::BC4_UNORM_BLOCK,
        109 => vk::Format::BC4_SNORM_BLOCK,
        111 => vk::Format::BC5_UNORM_BLOCK,
        112 => vk::Format::BC5_SNORM_BLOCK,
        126 => vk::Format::A2B10G10R10_UNORM_PACK32,
        147 => vk::Format::BC6H_UFLOAT_BLOCK,
        148 => vk::Format::BC6H_SFLOAT_BLOCK,
        150 => vk::Format::BC7_UNORM_BLOCK,
        _ => vk::Format::UNDEFINED,
    }
}

pub fn srgb(format: vk::Format) -> Option<vk::Format> {
    Some(match format {
        vk::Format::B8G8R8A8_UNORM => vk::Format::B8G8R8A8_SRGB,
        vk::Format::R8G8B8A8_UNORM => vk::Format::R8G8B8A8_SRGB,
        vk::Format::BC1_RGBA_UNORM_BLOCK => vk::Format::BC1_RGBA_SRGB_BLOCK,
        vk::Format::BC2_UNORM_BLOCK => vk::Format::BC2_SRGB_BLOCK,
        vk::Format::BC3_UNORM_BLOCK => vk::Format::BC3_SRGB_BLOCK,
        vk::Format::BC7_UNORM_BLOCK => vk::Format::BC7_SRGB_BLOCK,
        _ => return None,
    })
}

pub fn numeric(format: vk::Format) -> Numeric {
    use vk::Format as F;
    match format {
        F::R32G32B32A32_UINT
        | F::R32G32B32_UINT
        | F::R16G16B16A16_UINT
        | F::R32G32_UINT
        | F::A2B10G10R10_UINT_PACK32
        | F::R8G8B8A8_UINT
        | F::R16G16_UINT
        | F::R32_UINT
        | F::R8G8_UINT
        | F::R16_UINT
        | F::R8_UINT => Numeric::Unsigned,
        F::R32G32B32A32_SINT
        | F::R32G32B32_SINT
        | F::R16G16B16A16_SINT
        | F::R32G32_SINT
        | F::R8G8B8A8_SINT
        | F::R16G16_SINT
        | F::R32_SINT
        | F::R8G8_SINT
        | F::R16_SINT
        | F::R8_SINT => Numeric::Signed,
        _ => Numeric::Float,
    }
}

pub fn normalized(format: vk::Format) -> bool {
    numeric(format) == Numeric::Float
        && !matches!(
            format,
            vk::Format::R16G16B16A16_SFLOAT
                | vk::Format::R32G32B32A32_SFLOAT
                | vk::Format::R32G32B32_SFLOAT
                | vk::Format::R16_SFLOAT
                | vk::Format::R32_SFLOAT
                | vk::Format::R16G16_SFLOAT
                | vk::Format::R32G32_SFLOAT
                | vk::Format::B10G11R11_UFLOAT_PACK32
                | vk::Format::E5B9G9R9_UFLOAT_PACK32
        )
}

pub fn vertex(kind: u32) -> vk::Format {
    use vk::Format as F;
    if kind & THUFUR_VERTEX_TYPED != 0 {
        return color(kind & !THUFUR_VERTEX_TYPED);
    }
    match kind {
        0 => F::R32_SFLOAT,
        1 => F::R32G32_SFLOAT,
        2 => F::R32G32B32_SFLOAT,
        3 => F::R32G32B32A32_SFLOAT,
        4 => F::B8G8R8A8_UNORM,
        8 => F::R8G8B8A8_UNORM,
        9 => F::R16G16_SNORM,
        10 => F::R16G16B16A16_SNORM,
        11 => F::R16G16_UNORM,
        12 => F::R16G16B16A16_UNORM,
        15 => F::R16G16_SFLOAT,
        16 => F::R16G16B16A16_SFLOAT,
        _ => F::UNDEFINED,
    }
}

pub fn opaque(format: u32) -> bool {
    matches!(format, 1 | 4)
}

/// Candidate Vulkan formats (best first), aspects, and saved-word texel size in bytes.
pub fn depth(format: u32) -> Option<(&'static [vk::Format], vk::ImageAspectFlags, u32)> {
    const DEPTH: vk::ImageAspectFlags = vk::ImageAspectFlags::DEPTH;
    let both = DEPTH | vk::ImageAspectFlags::STENCIL;
    let d24s8: &[_] = &[
        vk::Format::D24_UNORM_S8_UINT,
        vk::Format::D32_SFLOAT_S8_UINT,
    ];
    Some(match format {
        7 | 76 => (&[vk::Format::D32_SFLOAT], DEPTH, 4),
        8 | 10 | 118 => (&[vk::Format::D16_UNORM], DEPTH, 2),
        9 | 80 | 120 => (d24s8, both, 4),
        38 | 119 => (
            &[vk::Format::X8_D24_UNORM_PACK32, vk::Format::D32_SFLOAT],
            DEPTH,
            4,
        ),
        61 => (&[vk::Format::D32_SFLOAT_S8_UINT], both, 8),
        _ => return None,
    })
}

/// Vulkan reads both planes in R. D3D reads stencil in G.
pub fn depth_view(
    aspects: vk::ImageAspectFlags,
    stencil: bool,
) -> Option<(vk::ImageAspectFlags, vk::ComponentMapping)> {
    use vk::ComponentSwizzle as S;
    let (aspect, r, g) = if stencil {
        (vk::ImageAspectFlags::STENCIL, S::ZERO, S::R)
    } else {
        (vk::ImageAspectFlags::DEPTH, S::R, S::ZERO)
    };
    aspects.contains(aspect).then_some((
        aspect,
        vk::ComponentMapping {
            r,
            g,
            b: S::ZERO,
            a: S::ONE,
        },
    ))
}

pub fn compressed(format: u32) -> bool {
    matches!(
        color(format),
        vk::Format::BC1_RGBA_UNORM_BLOCK
            | vk::Format::BC2_UNORM_BLOCK
            | vk::Format::BC3_UNORM_BLOCK
            | vk::Format::BC4_UNORM_BLOCK
            | vk::Format::BC4_SNORM_BLOCK
            | vk::Format::BC5_UNORM_BLOCK
            | vk::Format::BC5_SNORM_BLOCK
            | vk::Format::BC6H_UFLOAT_BLOCK
            | vk::Format::BC6H_SFLOAT_BLOCK
            | vk::Format::BC7_UNORM_BLOCK
    )
}
