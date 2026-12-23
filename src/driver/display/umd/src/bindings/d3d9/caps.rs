//! D3D9 capabilities from the device's traditional capability record, as
//! VMware's driver derived them from DEV_CAP.
use super::super::raw::*;
use super::{Adapter, format};

/// Capability record entries.
const MAX_LIGHTS: usize = 1;
const MAX_TEXTURES: usize = 2;
const MAX_CLIP_PLANES: usize = 3;
const VERTEX_SHADER_VERSION: usize = 4;
const FRAGMENT_SHADER_VERSION: usize = 6;
const MAX_FIXED_VERTEXBLEND: usize = 11;
const MAX_POINT_SIZE: usize = 17;
const MAX_TEXTURE_WIDTH: usize = 19;
const MAX_TEXTURE_HEIGHT: usize = 20;
const MAX_VOLUME_EXTENT: usize = 21;
const MAX_TEXTURE_ANISOTROPY: usize = 24;
const MAX_PRIMITIVE_COUNT: usize = 25;
const MAX_VERTEX_SHADER_INSTRUCTIONS: usize = 27;
const MAX_FRAGMENT_SHADER_INSTRUCTIONS: usize = 28;
const MAX_VERTEX_SHADER_TEMPS: usize = 29;
const MAX_FRAGMENT_SHADER_TEMPS: usize = 30;
const TEXTURE_OPS: usize = 31;
const MAX_VERTEX_SHADER_TEXTURES: usize = 63;
const MAX_SIMULTANEOUS_RENDER_TARGETS: usize = 64;
const AUTOGENMIPMAPS: usize = 74;

/// The record's VS3 and PS3 versions.
const VS3: u32 = 7;
const PS3: u32 = 13;

/// Event queries need only the context's fence.
const QUERY_EVENT: u32 = 8;

/// SVGA texture combiners in D3DTOP order, D3DTOP_DISABLE first.
pub(super) const COMBINERS: [u32; 26] = [
    1, 2, 3, 4, 12, 13, 5, 6, 17, 7, 18, 9, 8, 11, 16, 10, 19, 20, 21, 22, 23, 14, 24, 15, 25, 26,
];

/// The D3DTEXOPCAPS bits of the combiners the record reports.
fn texture_operations(record: u32) -> u32 {
    COMBINERS
        .iter()
        .enumerate()
        .filter(|&(_, &svga)| record & 1 << (svga - 1) != 0)
        .fold(0, |bits, (d3d, _)| bits | 1 << d3d)
}

fn d3d9_caps(c: &[u32]) -> D3DCAPS9 {
    // SAFETY: D3DCAPS9 is plain data; zero is every field's absent value.
    let mut caps: D3DCAPS9 = unsafe { core::mem::zeroed() };
    let sm3 = c[VERTEX_SHADER_VERSION] >= VS3 && c[FRAGMENT_SHADER_VERSION] >= PS3;
    caps.DeviceType = 1;
    // The runtime reads DirectDraw's blit caps here: without a hardware Blt
    // it emulates the primary, and flip-model presentation then faults.
    // Blt, stretching, color and depth fills, and the scanline.
    caps.Caps = 0x40 | 0x200 | 0x400_0000 | 0x1000_0000 | 0x2_0000;
    caps.Caps2 = 0x2000_0000
        | if c[AUTOGENMIPMAPS] != 0 {
            0x4000_0000
        } else {
            0
        };
    caps.Caps3 = 0x20 | 0x100 | 0x200;
    caps.PresentationIntervals = 0x8000_0000 | 1;
    caps.DevCaps = 0x10
        | 0x20
        | 0x40
        | 0x80
        | 0x200
        | 0x400
        | 0x800
        | 0x1000
        | 0x2000
        | 0x8000
        | 0x1_0000
        | 0x2_0000
        | 0x8_0000
        | 0x10_0000
        // Driver-allocated vertex and index buffers, which the runtime
        // otherwise keeps in system memory and refuses hardware processing.
        | 0x200_0000
        | 0x400_0000;
    caps.PrimitiveMiscCaps = 0x2
        | 0x10
        | 0x20
        | 0x40
        | 0x80
        | 0x800
        | 0x2000
        | 0x4000
        | 0x8000
        | 0x1_0000
        | 0x2_0000
        | 0x8_0000;
    caps.RasterCaps = 0x1
        | 0x10
        | 0x80
        | 0x100
        | 0x2000
        | 0x1_0000
        | 0x2_0000
        | 0x10_0000
        | 0x40_0000
        | 0x100_0000
        | 0x200_0000
        | 0x400_0000;
    caps.ZCmpCaps = 0xff;
    caps.AlphaCmpCaps = 0xff;
    caps.SrcBlendCaps = 0x3fff;
    caps.DestBlendCaps = 0x3fff;
    caps.ShadeCaps = 0x8 | 0x200 | 0x4000 | 0x8_0000;
    caps.TextureCaps = 0x1 | 0x4 | 0x40 | 0x400 | 0x800 | 0x2000 | 0x4000 | 0x8000 | 0x1_0000;
    let filters =
        0x100 | 0x200 | 0x400 | 0x1_0000 | 0x2_0000 | 0x100_0000 | 0x200_0000 | 0x400_0000;
    caps.TextureFilterCaps = filters;
    caps.CubeTextureFilterCaps = filters;
    caps.VolumeTextureFilterCaps = filters;
    caps.TextureAddressCaps = 0x3f;
    caps.VolumeTextureAddressCaps = 0x3f;
    caps.LineCaps = 0x1f;
    caps.MaxTextureWidth = c[MAX_TEXTURE_WIDTH];
    caps.MaxTextureHeight = c[MAX_TEXTURE_HEIGHT];
    caps.MaxVolumeExtent = c[MAX_VOLUME_EXTENT];
    // The record leaves repeat and aspect ratio absent. Repeat is the value
    // VMware's drivers report; any shape up to the maximum size is allowed.
    caps.MaxTextureRepeat = 8192;
    caps.MaxTextureAspectRatio = caps.MaxTextureWidth.max(caps.MaxTextureHeight);
    caps.MaxAnisotropy = c[MAX_TEXTURE_ANISOTROPY];
    caps.MaxVertexW = 1e10;
    caps.StencilCaps = 0x1ff;
    caps.FVFCaps = 8 | 0x10_0000;
    caps.TextureOpCaps = texture_operations(c[TEXTURE_OPS]);
    caps.MaxTextureBlendStages = c[MAX_TEXTURES].min(8);
    caps.MaxSimultaneousTextures = c[MAX_TEXTURES].min(8);
    caps.VertexProcessingCaps = 0x1 | 0x2 | 0x8 | 0x10 | 0x20 | 0x40 | 0x100;
    caps.MaxActiveLights = c[MAX_LIGHTS];
    caps.MaxUserClipPlanes = c[MAX_CLIP_PLANES];
    caps.MaxVertexBlendMatrices = c[MAX_FIXED_VERTEXBLEND];
    caps.MaxPointSize = f32::from_bits(c[MAX_POINT_SIZE]);
    caps.MaxPrimitiveCount = c[MAX_PRIMITIVE_COUNT];
    caps.MaxVertexIndex = 0xf_ffff;
    caps.MaxStreams = 16;
    caps.MaxStreamStride = 255;
    caps.DeclTypes = 0x3ff;
    caps.NumSimultaneousRTs = c[MAX_SIMULTANEOUS_RENDER_TARGETS].clamp(1, 4);
    caps.StretchRectFilterCaps = 0x100 | 0x200 | 0x100_0000 | 0x200_0000;
    caps.DevCaps2 = 0x1 | 0x10 | 0x40;
    // The host clips any coordinate, so pretransformed vertices need no
    // clipping: the runtime requires a guard band for the HAL.
    caps.GuardBandLeft = -1e8;
    caps.GuardBandTop = -1e8;
    caps.GuardBandRight = 1e8;
    caps.GuardBandBottom = 1e8;
    if sm3 {
        caps.VertexShaderVersion = 0xfffe_0300;
        caps.PixelShaderVersion = 0xffff_0300;
        caps.MaxVertexShaderConst = 256;
        caps.PixelShader1xMaxValue = 8.0;
        caps.VS20Caps.Caps = 1;
        caps.VS20Caps.DynamicFlowControlDepth = 24;
        caps.VS20Caps.NumTemps = c[MAX_VERTEX_SHADER_TEMPS] as i32;
        caps.VS20Caps.StaticFlowControlDepth = 4;
        caps.PS20Caps.Caps = 0x1f;
        caps.PS20Caps.DynamicFlowControlDepth = 24;
        caps.PS20Caps.NumTemps = c[MAX_FRAGMENT_SHADER_TEMPS] as i32;
        caps.PS20Caps.StaticFlowControlDepth = 4;
        caps.PS20Caps.NumInstructionSlots = 512;
        caps.MaxVShaderInstructionsExecuted = 65535;
        caps.MaxPShaderInstructionsExecuted = 65535;
        caps.MaxVertexShader30InstructionSlots =
            c[MAX_VERTEX_SHADER_INSTRUCTIONS].clamp(512, 32768);
        caps.MaxPixelShader30InstructionSlots =
            c[MAX_FRAGMENT_SHADER_INSTRUCTIONS].clamp(512, 32768);
        if c[MAX_VERTEX_SHADER_TEXTURES] != 0 {
            caps.VertexTextureFilterCaps = 0x100 | 0x100_0000;
        }
    }
    caps
}

/// # Safety
/// `data` is writable storage of `size` bytes, which `words` fit.
unsafe fn fill(data: *mut core::ffi::c_void, size: u32, words: &[u32]) {
    // SAFETY: As this function's.
    unsafe {
        core::ptr::write_bytes(data.cast::<u8>(), 0, size as usize);
        core::ptr::copy_nonoverlapping(
            words.as_ptr().cast::<u8>(),
            data.cast(),
            size_of_val(words),
        );
    }
}

/// D3DHAL_GLOBALDRIVERDATA: the legacy hardware device description that
/// tells the runtime a HAL exists.
///
/// # Safety
/// `data` is runtime-owned writable storage of `size` bytes.
unsafe fn d3d3(data: *mut core::ffi::c_void, size: u32, c: &[u32]) -> HRESULT {
    const DESCRIPTION: usize = 172;
    if data.is_null() || (size as usize) < 4 + DESCRIPTION {
        return THUFUR_INVALIDARG;
    }
    let caps = d3d9_caps(c);
    let mut words = [0u32; 1 + DESCRIPTION / 4];
    words[0] = size;
    let d = &mut words[1..];
    d[0] = DESCRIPTION as u32;
    // Color model, device caps, transform, lighting, clipping, line and
    // triangle caps, render and depth bit depths.
    d[1] = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100;
    d[2] = 2;
    d[3] = 0x1 | caps.DevCaps;
    d[4] = 8;
    d[5] = 1;
    d[6] = 1;
    d[7] = 16;
    d[8] = 0x7;
    d[9] = 1;
    d[10] = caps.MaxActiveLights;
    for at in [11, 25] {
        d[at..at + 14].copy_from_slice(&[
            56,
            caps.PrimitiveMiscCaps,
            caps.RasterCaps,
            caps.ZCmpCaps,
            caps.SrcBlendCaps,
            caps.DestBlendCaps,
            caps.AlphaCmpCaps,
            caps.ShadeCaps,
            caps.TextureCaps,
            caps.TextureFilterCaps,
            0,
            caps.TextureAddressCaps,
            0,
            0,
        ]);
    }
    // 16 and 32 bits per pixel; 16, 24 and 32 bit depth.
    d[39] = 0x400 | 0x100;
    d[40] = 0x400 | 0x200 | 0x100;
    // SAFETY: Checked above.
    unsafe { fill(data, size, &words) };
    THUFUR_OK
}

/// D3DHAL_D3DEXTENDEDCAPS: texture limits and the stage counts.
///
/// # Safety
/// `data` is runtime-owned writable storage of `size` bytes.
unsafe fn d3d7(data: *mut core::ffi::c_void, size: u32, c: &[u32]) -> HRESULT {
    if data.is_null() || size < 44 {
        return THUFUR_INVALIDARG;
    }
    let caps = d3d9_caps(c);
    let words = [
        size,
        1,
        1,
        caps.MaxTextureWidth,
        caps.MaxTextureHeight,
        0,
        0,
        0,
        0,
        caps.MaxTextureRepeat,
        caps.MaxTextureAspectRatio,
    ];
    // SAFETY: Checked above.
    unsafe { fill(data, size, &words) };
    THUFUR_OK
}

/// The formats the device reports any operation for.
fn formats(c: &[u32]) -> impl Iterator<Item = FORMATOP> + '_ {
    format::FORMATS.iter().filter_map(|&f| {
        let operations = format::operations(c, f);
        (operations != 0).then_some(FORMATOP {
            Format: f.d3d as _,
            Operations: operations,
            FlipMsTypes: 0,
            BltMsTypes: 0,
            PrivateFormatBitCount: 0,
        })
    })
}

/// Copies `value` into the runtime's buffer, which must hold it.
///
/// # Safety
/// `data` is runtime-owned writable storage of `size` bytes.
unsafe fn write<T: Copy>(data: *mut core::ffi::c_void, size: u32, value: T) -> HRESULT {
    if data.is_null() || (size as usize) < size_of::<T>() {
        return THUFUR_INVALIDARG;
    }
    // SAFETY: Checked above; the runtime's buffer has no alignment promise.
    unsafe { data.cast::<T>().write_unaligned(value) };
    THUFUR_OK
}

pub(super) unsafe extern "system" fn query(
    adapter: HANDLE,
    args: *const D3DDDIARG_GETCAPS,
) -> HRESULT {
    // SAFETY: The runtime retains the adapter and its typed output buffer.
    unsafe {
        let (Some(adapter), Some(args)) = (adapter.cast::<Adapter>().as_ref(), args.as_ref())
        else {
            return THUFUR_INVALIDARG;
        };
        let c = &adapter.info.capabilities;
        let (data, size) = (args.pData, args.DataSize);
        match args.Type as u32 {
            // DDRAW: depth fills, dynamic textures and immediate flips.
            1 => write(
                data,
                size,
                DDRAW_CAPS {
                    Caps: 0x4,
                    Caps2: 0x10 | 0x8,
                    CKeyCaps: 0,
                    FxCaps: 0,
                    MaxVideoPorts: 0,
                },
            ),
            2 => {
                if data.is_null() || (size as usize) < size_of::<DDRAW_MODE_SPECIFIC_CAPS>() {
                    return THUFUR_INVALIDARG;
                }
                let head = args.pInfo.cast::<u32>().as_ref().copied().unwrap_or(0);
                let mut mode: DDRAW_MODE_SPECIFIC_CAPS = core::mem::zeroed();
                mode.Head = head;
                write(data, size, mode)
            }
            3 => write(data, size, formats(c).count() as u32),
            4 => {
                let count = size as usize / size_of::<FORMATOP>();
                if data.is_null() || count < formats(c).count() {
                    return THUFUR_INVALIDARG;
                }
                for (i, op) in formats(c).enumerate() {
                    data.cast::<FORMATOP>().add(i).write_unaligned(op);
                }
                THUFUR_OK
            }
            // No multisample quality levels yet.
            5 => {
                if data.is_null() || size < 12 {
                    return THUFUR_INVALIDARG;
                }
                data.cast::<u32>().add(2).write_unaligned(0);
                THUFUR_OK
            }
            6 => write(data, size, 1u32),
            7 => write(data, size, QUERY_EVENT),
            8 => d3d3(data, size, c),
            11 => d3d7(data, size, c),
            13 => write(data, size, d3d9_caps(c)),
            // Gamma ramps: only the default one.
            34 => write(data, size, 1u32),
            // Older caps, decoders, video processors, extensions and overlays:
            // zero is none of each.
            _ => {
                if !data.is_null() {
                    core::ptr::write_bytes(data.cast::<u8>(), 0, size as usize);
                }
                THUFUR_OK
            }
        }
    }
}
