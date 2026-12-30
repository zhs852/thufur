//! MOB stream declarations share shader storage and lifetime; targets do not.
use super::{device, raw::*, resource::Storage, shader};
use core::ptr;

pub(super) struct Descriptor {
    pub definition: [u32; 8],
    pub declarations: Vec<u32>,
}

pub(super) unsafe fn describe(
    declarations: *const D3D11DDIARG_STREAM_OUTPUT_DECLARATION_ENTRY,
    entries: u32,
    strides: *const u32,
    stride_count: u32,
    rasterized: u32,
    coded: bool,
) -> Result<Descriptor, HRESULT> {
    // SAFETY: The runtime retains the declaration and strides it counts.
    unsafe {
        if entries > 512 || stride_count > 4 || !(rasterized < 4 || rasterized == u32::MAX) {
            return Err(THUFUR_NOTIMPL);
        }
        if entries != 0 && (declarations.is_null() || !declarations.is_aligned())
            || stride_count != 0 && (strides.is_null() || !strides.is_aligned())
        {
            return Err(THUFUR_INVALIDARG);
        }
        if !coded && entries == 0 {
            return Err(THUFUR_INVALIDARG);
        }
        let mut descriptor = Descriptor {
            definition: [0, entries, 4, 0, 0, 0, 0, rasterized],
            declarations: Vec::new(),
        };
        descriptor
            .declarations
            .try_reserve_exact(entries as usize * 4)
            .map_err(|_| THUFUR_OUTOFMEMORY)?;
        let mut components = [0u32; 4];
        let mut seen = [[0u32; 32]; 4];
        let mut scalars = [0u32; 4];
        let mut owners = [None; 4];
        for i in 0..entries as usize {
            let entry = &*declarations.add(i);
            let mask = u32::from(entry.RegisterMask);
            if entry.Stream >= 4
                || entry.OutputSlot >= 4
                || mask == 0
                || mask > 15
                || !coded && entry.Stream != 0
            {
                return Err(THUFUR_NOTIMPL);
            }
            let packed = mask >> mask.trailing_zeros();
            if packed & (packed + 1) != 0 || entry.RegisterIndex == u32::MAX && packed != mask {
                return Err(THUFUR_INVALIDARG);
            }
            let stream = entry.Stream as usize;
            if entry.RegisterIndex != u32::MAX {
                if entry.RegisterIndex >= 32
                    || seen[stream][entry.RegisterIndex as usize] & mask != 0
                {
                    return Err(THUFUR_INVALIDARG);
                }
                seen[stream][entry.RegisterIndex as usize] |= mask;
            }
            let slot = entry.OutputSlot as usize;
            if owners[slot].is_some_and(|owner| owner != stream) {
                return Err(THUFUR_INVALIDARG);
            }
            owners[slot] = Some(stream);
            scalars[stream] += mask.count_ones();
            components[slot] += mask.count_ones();
            descriptor.declarations.extend_from_slice(&[
                entry.OutputSlot,
                entry.RegisterIndex,
                mask,
                entry.Stream,
            ]);
        }
        if scalars.iter().any(|&n| n > 128) {
            return Err(THUFUR_NOTIMPL);
        }
        for (i, &components) in components.iter().enumerate() {
            let stride = if stride_count == 0 {
                components * 4
            } else if i < stride_count as usize {
                strides.add(i).read()
            } else {
                0
            };
            if stride > 2048 || !stride.is_multiple_of(4) || stride / 4 < components {
                return Err(THUFUR_INVALIDARG);
            }
            descriptor.definition[3 + i] = stride;
        }
        Ok(descriptor)
    }
}

/// Both shader forms use the same private layout.
pub(super) extern "system" fn private_size(
    device: D3D10DDI_HDEVICE,
    _args: *const D3D11DDIARG_CREATEGEOMETRYSHADERWITHSTREAMOUTPUT,
    signatures: *const D3D11_1DDIARG_STAGE_IO_SIGNATURES,
) -> SIZE_T {
    shader::private_size(device, ptr::null(), signatures)
}

pub(super) unsafe extern "system" fn create(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11DDIARG_CREATEGEOMETRYSHADERWITHSTREAMOUTPUT,
    output: D3D10DDI_HSHADER,
    _runtime: D3D10DDI_HRTSHADER,
    _signatures: *const D3D11_1DDIARG_STAGE_IO_SIGNATURES,
) {
    // SAFETY: The runtime retains the declaration, optional code and output.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let mut descriptor = describe(
                args.pOutputStreamDecl,
                args.NumEntries,
                args.BufferStridesInBytes,
                args.NumStrides,
                args.RasterizedStream,
                !args.pShaderCode.is_null(),
            )?;
            shader::create_inner(device, args.pShaderCode, output, 3, Some(&mut descriptor))
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn targets(
    device: D3D10DDI_HDEVICE,
    count: UINT,
    clear: UINT,
    buffers: *const D3D10DDI_HRESOURCE,
    offsets: *const UINT,
) {
    // SAFETY: Resources and count entries remain runtime-owned while bound.
    unsafe {
        let result = (|| {
            if count > 4
                || clear > 4 - count
                || count != 0
                    && (buffers.is_null()
                        || !buffers.is_aligned()
                        || offsets.is_null()
                        || !offsets.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [0; 13];
            let mut resources = [ptr::null(); 4];
            let mut refs = [0; 4];
            let mut used = 0;
            for i in 0..4 {
                words[1 + i * 3] = u32::MAX;
                if i >= count as usize {
                    continue;
                }
                let pointer = Storage::pointer(buffers.add(i).read().pDrvPrivate)?;
                if let Some(storage) = pointer.as_ref() {
                    let buffer = storage.snapshot();
                    let offset = offsets.add(i).read();
                    if buffer.metadata.surface.format != 37
                        || buffer.metadata.surface.flags & (1 << 26) == 0
                        || buffer.mapped != 0
                        || offset != u32::MAX
                            && (!offset.is_multiple_of(4)
                                || u64::from(offset) > buffer.metadata.description.bytes)
                        || resources[..i].contains(&pointer.cast_const())
                    {
                        return Err(THUFUR_INVALIDARG);
                    }
                    resources[i] = pointer;
                    words[1 + i * 3..][..3].copy_from_slice(&[
                        buffer.metadata.id,
                        offset,
                        if offset == u32::MAX {
                            0
                        } else {
                            buffer.metadata.surface.dimensions[0] - offset
                        },
                    ]);
                    refs[used] = buffer.allocation;
                    used += 1;
                }
            }
            device::execute(device, |kernel, execution| {
                execution.append(kernel, 1173, &words, &refs[..used])?;
                execution.stream_targets = resources;
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
