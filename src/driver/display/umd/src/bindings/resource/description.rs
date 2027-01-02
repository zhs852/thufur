use super::super::{format, raw::*};
use super::{SEGMENT_CEILING, allocation, metadata};
use core::slice;

/// # Safety
/// The runtime supplies the DDI resource description and its pointed-to input.
pub(in crate::bindings) unsafe fn describe(
    args: &D3D11DDIARG_CREATERESOURCE,
) -> Result<metadata::Resource, HRESULT> {
    // SAFETY: Only the D3D11.1 prefix is read, even with newer SDK bindings.
    unsafe {
        let buffer = args.ResourceDimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER;
        if !(1..=metadata::MIP_LEVELS).contains(&args.MipLevels)
            || !(1..=2048).contains(&args.ArraySize)
            || ![1, 2, 4, 8].contains(&args.SampleDesc.Count)
            || ![0, THUFUR_UMD_STANDARD_PATTERN, THUFUR_UMD_CENTER_PATTERN]
                .contains(&args.SampleDesc.Quality)
            || args.SampleDesc.Count == 1 && args.SampleDesc.Quality != 0
            || ![
                0,
                THUFUR_UMD_IMMUTABLE,
                THUFUR_UMD_STAGING,
                THUFUR_UMD_DYNAMIC,
            ]
            .contains(&args.Usage)
            || ![THUFUR_UMD_STAGING, THUFUR_UMD_DYNAMIC].contains(&args.Usage) && args.MapFlags != 0
            || args.MapFlags & !(THUFUR_UMD_CPU_READ | THUFUR_UMD_CPU_WRITE) != 0
            || args.Usage == THUFUR_UMD_STAGING
                && (args.BindFlags != 0
                    || args.MiscFlags != 0
                        && (!buffer || args.MiscFlags != THUFUR_UMD_STRUCTURED_BUFFER)
                    || !args.pPrimaryDesc.is_null())
            || args.MiscFlags & !THUFUR_UMD_MISC_FLAGS != 0
            || args.Usage == THUFUR_UMD_DYNAMIC
                && (args.MipLevels != 1
                    || args.ArraySize != 1
                    || args.MapFlags != THUFUR_UMD_CPU_WRITE
                    || args.MiscFlags != 0
                        && (!buffer || args.MiscFlags != THUFUR_UMD_STRUCTURED_BUFFER)
                    || !args.pPrimaryDesc.is_null()
                    || args.BindFlags & (THUFUR_UMD_BIND_PRESENT | THUFUR_UMD_BIND_UAV | 0x70) != 0)
            || args.Usage == THUFUR_UMD_IMMUTABLE
                && args.BindFlags & (THUFUR_UMD_BIND_PRESENT | THUFUR_UMD_BIND_UAV | 0x70) != 0
            || args.MiscFlags & THUFUR_UMD_MISC_SHARED != 0 && args.Usage != 0
        {
            return Err(THUFUR_NOTIMPL);
        }
        if args.pMipInfoList.is_null() || !args.pMipInfoList.is_aligned() {
            return Err(THUFUR_INVALIDARG);
        }
        let mips = slice::from_raw_parts(args.pMipInfoList, args.MipLevels as usize);
        let mip = &mips[0];
        let structured = args.MiscFlags & THUFUR_UMD_STRUCTURED_BUFFER != 0;
        if args.MiscFlags
            & (THUFUR_UMD_RAW_BUFFER | THUFUR_UMD_STRUCTURED_BUFFER | THUFUR_UMD_INDIRECT_ARGUMENTS)
            != 0
            && !buffer
            || structured
                && (args.ByteStride == 0
                    || args.ByteStride > 2048
                    || !args.ByteStride.is_multiple_of(4)
                    || !mip.TexelWidth.is_multiple_of(args.ByteStride)
                    || args.MiscFlags & THUFUR_UMD_RAW_BUFFER != 0)
            || !structured && args.ByteStride != 0
        {
            return Err(THUFUR_INVALIDARG);
        }
        let one_dimensional =
            args.ResourceDimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE1D;
        let volume = args.ResourceDimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE3D;
        let cube = args.ResourceDimension == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURECUBE;
        if cube && (!args.ArraySize.is_multiple_of(6) || mip.TexelWidth != mip.TexelHeight) {
            return Err(THUFUR_NOTIMPL);
        }
        let native = if buffer {
            37
        } else {
            format::native(args.Format)?
        };
        let present = args.BindFlags & THUFUR_UMD_BIND_PRESENT != 0;
        let display_format = metadata::display_format(native);
        if args.SampleDesc.Count > 1
            && (args.ResourceDimension != D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
                || metadata::sample_counts(native) & args.SampleDesc.Count == 0
                || args.MipLevels != 1
                || args.Usage != 0
                || args.MapFlags != 0
                || args.MiscFlags != 0
                || !args.pInitialDataUP.is_null()
                || !args.pPrimaryDesc.is_null())
        {
            return Err(THUFUR_NOTIMPL);
        }
        if matches!(native, 43 | 44 | 121)
            && (args.ResourceDimension != D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
                || args.MipLevels != 1
                || mip.TexelWidth % 2 != 0)
        {
            return Err(THUFUR_NOTIMPL);
        }
        if native == 44
            && (mip.TexelHeight % 2 != 0
                || args.BindFlags & !(THUFUR_UMD_BIND_SHADER_RESOURCE | 0x20) != 0
                || args.MiscFlags & THUFUR_UMD_GEN_MIPS != 0)
        {
            return Err(THUFUR_NOTIMPL);
        }
        if native == 121
            && (mip.TexelHeight % 2 != 0
                || args.BindFlags != 0
                || args.MapFlags != 0
                || matches!(args.Usage, THUFUR_UMD_STAGING | THUFUR_UMD_DYNAMIC))
        {
            return Err(THUFUR_NOTIMPL);
        }
        let depth_bound = args.BindFlags & 0x40 != 0;
        let depth = format::depth(native)
            || matches!(native, 60 | 79)
            || depth_bound && matches!(native, 75 | 87);
        if matches!(native, 62 | 63 | 81 | 82) || volume && (args.ArraySize != 1 || depth) {
            return Err(THUFUR_NOTIMPL);
        }
        let displayable =
            args.MiscFlags & THUFUR_UMD_DISPLAYABLE != 0 || !args.pPrimaryDesc.is_null();
        let compressed = metadata::compressed_bytes(native).is_some();
        if matches!(native, 43 | 49..=52 | 98..=100)
            && args.BindFlags & !THUFUR_UMD_BIND_SHADER_RESOURCE != 0
        {
            return Err(THUFUR_NOTIMPL);
        }
        if compressed && (one_dimensional || args.BindFlags & !THUFUR_UMD_BIND_SHADER_RESOURCE != 0)
        {
            return Err(THUFUR_NOTIMPL);
        }
        if args.MiscFlags & THUFUR_UMD_GEN_MIPS != 0
            && (buffer
                || format::integer(native)
                || args.Usage != 0
                || args.BindFlags & THUFUR_UMD_GEN_MIPS_BIND != THUFUR_UMD_GEN_MIPS_BIND
                || displayable
                || args.MiscFlags & THUFUR_UMD_MISC_SHARED != 0)
        {
            return Err(THUFUR_NOTIMPL);
        }
        if (displayable || present)
            && (buffer
                || one_dimensional
                || volume
                || display_format.is_none()
                    && (present || !matches!(metadata::storage_format(native), 1 | 2))
                || args.Usage != 0
                || args.MipLevels != 1
                || args.ArraySize != 1)
        {
            return Err(THUFUR_NOTIMPL);
        }
        let pitch = if buffer {
            0
        } else {
            metadata::row_layout(native, mip.TexelWidth, mip.TexelHeight).ok_or(THUFUR_NOTIMPL)?[0]
                .checked_add(3)
                .map(|n| n & !3)
                .ok_or(THUFUR_INVALIDARG)?
        };
        let cpu = if args.MiscFlags & THUFUR_UMD_MISC_SHARED == 0 {
            allocation::CPU_VISIBLE
        } else {
            0
        };
        for (level, mip) in mips.iter().enumerate() {
            if mip.TexelWidth != (mips[0].TexelWidth >> level).max(1)
                || mip.TexelHeight != (mips[0].TexelHeight >> level).max(1)
                || mip.TexelDepth != (mips[0].TexelDepth >> level).max(1)
                || if compressed {
                    mip.TexelWidth.checked_add(3).map(|n| n & !3) != Some(mip.PhysicalWidth)
                        || mip.TexelHeight.checked_add(3).map(|n| n & !3)
                            != Some(mip.PhysicalHeight)
                } else if matches!(native, 43 | 99 | 100) {
                    mip.TexelWidth.checked_add(1).map(|n| n & !1) != Some(mip.PhysicalWidth)
                        || mip.TexelHeight != mip.PhysicalHeight
                } else {
                    mip.TexelWidth != mip.PhysicalWidth || mip.TexelHeight != mip.PhysicalHeight
                }
                || mip.TexelDepth != mip.PhysicalDepth
            {
                return Err(THUFUR_NOTIMPL);
            }
        }
        let mut description = if buffer {
            if args.MipLevels != 1
                || args.ArraySize != 1
                || mip.TexelHeight != 1
                || mip.TexelDepth != 1
                || args.Format != DXGI_FORMAT_DXGI_FORMAT_UNKNOWN
                || args.BindFlags & !THUFUR_UMD_BUFFER_BIND != 0
                || !args.pPrimaryDesc.is_null()
                || args.BindFlags & 4 != 0 && (mip.TexelWidth & 15 != 0 || args.BindFlags != 4)
            {
                return Err(THUFUR_NOTIMPL);
            }
            allocation::Description {
                flags: cpu,
                bytes: u64::from(mip.TexelWidth),
                ..allocation::Description::default()
            }
        } else {
            if !one_dimensional
                && !volume
                && !cube
                && args.ResourceDimension != D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
                || one_dimensional && mip.TexelHeight != 1
                || !volume && mip.TexelDepth != 1
                || args.BindFlags & !THUFUR_UMD_IMAGE_BIND != 0
            {
                return Err(THUFUR_NOTIMPL);
            }
            if format::depth(native) && args.BindFlags & !0x40 != 0
                || depth_bound && !depth
                || depth && args.BindFlags & !(0x40 | 8) != 0
            {
                return Err(THUFUR_NOTIMPL);
            }
            // Only copies reach what the CPU cannot map and nothing presents.
            // The device decodes casts of compressed blocks into copies.
            let cast_blocks = [70, 73, 76, 79, 82, 94, 97].contains(&(args.Format as u32));
            let placeable = !cast_blocks
                && matches!(args.Usage, 0 | THUFUR_UMD_IMMUTABLE)
                && args.MapFlags == 0
                && args.MiscFlags & THUFUR_UMD_MISC_SHARED == 0
                && !present
                && !displayable;
            let flags = if placeable {
                allocation::PLACEABLE
            } else {
                cpu
            } | if args.pPrimaryDesc.is_null() {
                0
            } else {
                allocation::PRIMARY
            };
            if !placeable
                && !one_dimensional
                && !volume
                && args.SampleDesc.Count == 1
                && (matches!(native, 1 | 2) || displayable || present)
                && let Some(format) = display_format
                && args.MipLevels == 1
                && args.ArraySize == 1
            {
                allocation::Description::surface(mip.TexelWidth, mip.TexelHeight, format, flags)
                    .ok_or(THUFUR_INVALIDARG)?
            } else {
                allocation::Description {
                    flags,
                    bytes: u64::from(pitch) * u64::from(mip.TexelHeight),
                    ..Default::default()
                }
            }
        };
        if let Some(primary) = args.pPrimaryDesc.as_ref() {
            if !present
                || primary.Flags & !THUFUR_UMD_OPTIONAL_PRIMARY != 0
                || primary.ModeDesc.Width != description.width
                || primary.ModeDesc.Height != description.height
                || primary.ModeDesc.Format != args.Format
                    && format::native(primary.ModeDesc.Format)? != metadata::storage_format(native)
            {
                return Err(THUFUR_NOTIMPL);
            }
            description.refresh_numerator = primary.ModeDesc.RefreshRate.Numerator;
            description.refresh_denominator = primary.ModeDesc.RefreshRate.Denominator;
        }
        let mut flags = 1u64 << 12; // Pitched guest-backed surface.
        // A dynamic buffer is mapped only to discard, which renames it, or
        // not to overwrite, and the GPU never writes it.
        if buffer && args.Usage == THUFUR_UMD_DYNAMIC {
            flags |= metadata::DYNAMIC;
        }
        if args.BindFlags & THUFUR_UMD_BIND_UAV != 0 {
            flags |= metadata::BIND_UAV;
        }
        for (input, output) in [
            (THUFUR_UMD_RAW_BUFFER, metadata::RAW_VIEWS),
            (THUFUR_UMD_STRUCTURED_BUFFER, metadata::STRUCTURED),
            (THUFUR_UMD_INDIRECT_ARGUMENTS, metadata::INDIRECT_ARGUMENTS),
        ] {
            if args.MiscFlags & input != 0 {
                flags |= output;
            }
        }
        if args.MipLevels > 1 || args.ArraySize > 1 {
            // Each mapped mip must retain the FL10.0 sixteen-byte pointer alignment.
            flags |= 1 << 17;
        }
        if volume {
            flags |= 1 << 15;
        }
        if one_dimensional {
            flags |= 1 << 18;
        }
        if cube {
            flags |= 1;
        } else if args.ArraySize > 1 {
            flags |= 1 << 19;
        }
        if displayable {
            flags |= metadata::SCREEN_TARGET;
        }
        for (bind, native) in [
            (1, 20),
            (2, 21),
            (4, 22),
            // DXGI can rotate a present buffer into a shader-readable back buffer.
            (
                THUFUR_UMD_BIND_SHADER_RESOURCE | THUFUR_UMD_BIND_PRESENT,
                23,
            ),
            (0x10, 26),
            (0x20, 24),
            (0x40, 25),
        ] {
            if args.BindFlags & bind != 0 {
                flags |= 1 << native;
            }
        }
        let mut value = metadata::Resource {
            description,
            surface: metadata::Surface {
                flags,
                format: native,
                levels: args.MipLevels,
                dimensions: [mip.TexelWidth, mip.TexelHeight, mip.TexelDepth],
                layers: if args.ArraySize > 1 {
                    args.ArraySize
                } else {
                    0
                },
                pitch: description.pitch.max(pitch),
                samples: args.SampleDesc.Count,
                buffer_stride: args.ByteStride,
                sample_pattern: if args.SampleDesc.Quality == THUFUR_UMD_CENTER_PATTERN {
                    2
                } else if args.SampleDesc.Quality == THUFUR_UMD_STANDARD_PATTERN {
                    1
                } else {
                    0
                },
            },
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
        };
        value.description.bytes = value.surface.bytes().ok_or(THUFUR_INVALIDARG)?;
        value
            .valid(SEGMENT_CEILING)
            .then_some(value)
            .ok_or(THUFUR_INVALIDARG)
    }
}

/// # Safety
/// The runtime retains readable driver-private metadata for this call.
pub(in crate::bindings) unsafe fn decode(
    data: *const core::ffi::c_void,
    bytes: u32,
) -> Result<metadata::Resource, HRESULT> {
    if data.is_null() || bytes as usize != metadata::BYTES {
        return Err(THUFUR_INVALIDARG);
    }
    // SAFETY: The checked size matches the exact byte-encoded private layout.
    metadata::Resource::decode(
        unsafe { slice::from_raw_parts(data.cast(), metadata::BYTES) },
        SEGMENT_CEILING,
    )
    .ok_or(THUFUR_INVALIDARG)
}
