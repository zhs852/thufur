//! Bounded regions and asynchronous uploads through fence-owned staging storage.
use super::super::execution::{Execution, Kernel};
use super::super::{format, raw::*};
use super::upload::staged_copy;
use super::{Resource, Storage, allocation, device, initialize, metadata};
use crate::protocol::svga3d::{
    SVGA_3D_CMD_DX_PRED_CONVERT_REGION, SVGA_3D_CMD_DX_PRED_COPY_REGION,
    SVGA_3D_CMD_DX_PRED_RESOLVE_COPY, SVGA_3D_CMD_DX_PRESENTBLT, SVGA_3D_CMD_DX_SET_PREDICATION,
    SVGA_3D_CMD_READBACK_GB_SURFACE, SVGA_3D_CMD_UPDATE_GB_SURFACE,
};
use core::ffi::c_void;

fn block_aligned(format: u32, size: [u32; 3], b: [u32; 6]) -> bool {
    let block = if metadata::compressed_bytes(format).is_some() {
        [4, 4]
    } else if matches!(format, 43 | 99 | 100) {
        [2, 1]
    } else if matches!(format, 44 | 121) {
        [2, 2]
    } else {
        [1, 1]
    };
    (0..2).all(|i| {
        b[i].is_multiple_of(block[i])
            && (b[i + 3].is_multiple_of(block[i])
                || u64::from(b[i]) + u64::from(b[i + 3]) == u64::from(size[i]))
    })
}

fn region(
    resource: Resource,
    subresource: u32,
    box_: Option<&D3D10_DDI_BOX>,
) -> Result<[u32; 6], HRESULT> {
    let size = resource.subresource(subresource)?.dimensions;
    let mut b = [0, 0, 0, size[0], size[1], size[2]];
    if let Some(box_) = box_ {
        for (out, value) in b.iter_mut().zip([
            box_.left,
            box_.top,
            box_.front,
            box_.right,
            box_.bottom,
            box_.back,
        ]) {
            *out = u32::try_from(value).map_err(|_| THUFUR_INVALIDARG)?;
        }
    }
    for i in 0..3 {
        if b[i] > b[i + 3] || b[i + 3] > size[i] {
            return Err(THUFUR_INVALIDARG);
        }
    }
    let b = [b[0], b[1], b[2], b[3] - b[0], b[4] - b[1], b[5] - b[2]];
    if !b[3..].contains(&0) && !block_aligned(resource.metadata.surface.format, size, b) {
        return Err(THUFUR_INVALIDARG);
    }
    Ok(b)
}

fn writable(resource: Resource) -> Result<(), HRESULT> {
    if resource.mapped != 0 || resource.usage == THUFUR_UMD_IMMUTABLE {
        Err(THUFUR_INVALIDARG)
    } else {
        Ok(())
    }
}

/// # Safety
/// The caller holds this device's execution; both resources remain live.
unsafe fn queue_copy(
    kernel: Kernel,
    execution: &mut Execution,
    copy: (u32, &[u32]),
    source: Resource,
    destination: Resource,
    predicated: bool,
) -> Result<(), HRESULT> {
    let readback = [destination.metadata.id];
    let staging = destination.usage == THUFUR_UMD_STAGING;
    // SAFETY: Admission finishes before queuing one copy; execution retains
    // both allocations and reports only the destination as a primary writer.
    unsafe {
        if !predicated && let Some(predicate) = execution.predication {
            let packets: &[(u32, &[u32])] = &[
                (SVGA_3D_CMD_DX_SET_PREDICATION, &[u32::MAX, 0]),
                copy,
                (
                    SVGA_3D_CMD_DX_SET_PREDICATION,
                    &[predicate.id, predicate.value],
                ),
                (SVGA_3D_CMD_READBACK_GB_SURFACE, &readback),
            ];
            return execution.append_many_written(
                kernel,
                &packets[..if staging { 4 } else { 3 }],
                &[
                    source.allocation,
                    destination.allocation,
                    predicate.allocation,
                ],
                destination.written_primary().as_slice(),
            );
        }
        let packets: &[(u32, &[u32])] = &[copy, (SVGA_3D_CMD_READBACK_GB_SURFACE, &readback)];
        execution.append_many_written(
            kernel,
            &packets[..if staging { 2 } else { 1 }],
            &[source.allocation, destination.allocation],
            destination.written_primary().as_slice(),
        )
    }
}

/// A present blit may convert color formats and scale; the device filters it
/// on the GPU in queue order, like any other copy.
///
/// # Safety
/// Both resource snapshots belong to this retained device and remain live.
pub(in crate::bindings) unsafe fn present_box(
    device: D3D10DDI_HDEVICE,
    destination: Resource,
    to: [u32; 4],
    source: Resource,
    from: [u32; 4],
) -> Result<(), HRESULT> {
    writable(destination)?;
    if source.mapped != 0 {
        return Err(THUFUR_INVALIDARG);
    }
    let blit = [
        source.metadata.id,
        0,
        destination.metadata.id,
        0,
        from[0],
        from[1],
        0,
        from[2],
        from[3],
        1,
        to[0],
        to[1],
        0,
        to[2],
        to[3],
        1,
        u32::from(from[2..] != to[2..]),
    ];
    // SAFETY: The caller retains both resources through this admission.
    unsafe {
        device::execute(device, |kernel, execution| {
            queue_copy(
                kernel,
                execution,
                (SVGA_3D_CMD_DX_PRESENTBLT, &blit),
                source,
                destination,
                false,
            )
        })
    }
}

/// # Safety
/// Both resource snapshots belong to this retained device and remain live.
pub(in crate::bindings) unsafe fn copy_box(
    device: D3D10DDI_HDEVICE,
    destination: (Resource, u32),
    offset: [u32; 3],
    source: (Resource, u32),
    b: [u32; 6],
    predicated: bool,
) -> Result<(), HRESULT> {
    let (destination, destination_subresource) = destination;
    let (source, source_subresource) = source;
    writable(destination)?;
    if source.mapped != 0 {
        return Err(THUFUR_INVALIDARG);
    }
    let conversion = metadata::conversion_blocks(
        source.metadata.surface.format,
        destination.metadata.surface.format,
    );
    if source.native_dimension() != destination.native_dimension()
        || source.metadata.surface.samples != destination.metadata.surface.samples
        || conversion.is_some() && source.metadata.surface.samples > 1
        || conversion.is_none()
            && !metadata::copy_compatible(
                source.metadata.surface.format,
                destination.metadata.surface.format,
            )
    {
        return Err(THUFUR_NOTIMPL);
    }
    let from = source.subresource(source_subresource)?;
    let to = destination.subresource(destination_subresource)?;
    let mut extent = [b[3], b[4], b[5]];
    for (i, offset) in offset.into_iter().enumerate() {
        let from_size = from.dimensions[i];
        let to_size = to.dimensions[i];
        if b[i] > from_size || b[i + 3] > from_size - b[i] || offset > to_size {
            return Err(THUFUR_INVALIDARG);
        }
        if i < 2
            && let Some([source_block, target_block]) = conversion
        {
            let elements = b[i + 3].div_ceil(source_block);
            extent[i] = (elements * target_block).min(to_size - offset);
            if extent[i].div_ceil(target_block) != elements {
                return Err(THUFUR_INVALIDARG);
            }
        }
        if extent[i] > to_size - offset {
            return Err(THUFUR_INVALIDARG);
        }
    }
    if b[3..].contains(&0) {
        return Ok(());
    }
    if [source, destination].iter().any(|resource| {
        resource.metadata.surface.flags & (1 << 25) != 0
            || format::depth(resource.metadata.surface.format)
            || resource.metadata.surface.samples > 1
    }) && (offset != [0; 3]
        || b[..3] != [0; 3]
        || b[3..] != from.dimensions
        || to.dimensions != from.dimensions)
    {
        return Err(THUFUR_INVALIDARG);
    }
    if !block_aligned(source.metadata.surface.format, from.dimensions, b)
        || !block_aligned(
            destination.metadata.surface.format,
            to.dimensions,
            [
                offset[0], offset[1], offset[2], extent[0], extent[1], extent[2],
            ],
        )
    {
        return Err(THUFUR_INVALIDARG);
    }
    // SAFETY: Admission finishes before queuing one copy; execution retains
    // both allocations and reports only the destination as a primary writer.
    unsafe {
        device::execute(device, |kernel, execution| {
            let copy = destination.copy_words(
                destination_subresource,
                [offset[0], offset[1], offset[2], b[3], b[4], b[5]],
                source.metadata.id,
                source_subresource,
                [source.base() + b[0], b[1], b[2]],
            );
            let convert = [
                destination.metadata.id,
                destination_subresource,
                offset[0],
                offset[1],
                offset[2],
                extent[0],
                extent[1],
                extent[2],
                source.metadata.id,
                source_subresource,
                b[0],
                b[1],
                b[2],
                b[3],
                b[4],
                b[5],
            ];
            let (command, packet) = if conversion.is_some() {
                (SVGA_3D_CMD_DX_PRED_CONVERT_REGION, convert.as_slice())
            } else {
                (SVGA_3D_CMD_DX_PRED_COPY_REGION, copy.as_slice())
            };
            queue_copy(
                kernel,
                execution,
                (command, packet),
                source,
                destination,
                predicated,
            )
        })
    }
}

pub(in crate::bindings) unsafe extern "system" fn resolve(
    device: D3D10DDI_HDEVICE,
    destination: D3D10DDI_HRESOURCE,
    destination_subresource: UINT,
    source: D3D10DDI_HRESOURCE,
    source_subresource: UINT,
    resolve_format: DXGI_FORMAT,
) {
    // SAFETY: The runtime retains both resources through this typed DDI. Only
    // copied metadata and retained allocation handles enter native execution.
    unsafe {
        let result = (|| {
            let source = Storage::snapshot_of(source)?;
            let destination = Storage::snapshot_of(destination)?;
            let format = format::native(resolve_format)?;
            if source.mapped != 0
                || destination.mapped != 0
                || destination.usage != 0
                || source.metadata.surface.samples <= 1
                || destination.metadata.surface.samples != 1
                || [source, destination].iter().any(|resource| {
                    resource.dimension() != D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_TEXTURE2D
                        || resource.metadata.surface.flags & (1 << 25) != 0
                })
            {
                return Err(THUFUR_INVALIDARG);
            }
            if metadata::typeless_format(format)
                || format::integer(format)
                || format::depth(format)
                || !matches!(
                    metadata::storage_format(format),
                    1..=6 | 24..=26 | 32..=36 | 40 | 41 | 55 | 66 | 68 | 84 | 88
                        | 90 | 93 | 95 | 126 | 127 | 130 | 132
                )
                || ![source, destination].iter().all(|resource| {
                    format::compatible(resource.metadata.surface.format, format, false)
                })
            {
                return Err(THUFUR_NOTIMPL);
            }
            let from = source.subresource(source_subresource)?;
            let to = destination.subresource(destination_subresource)?;
            if from.dimensions != to.dimensions {
                return Err(THUFUR_INVALIDARG);
            }
            device::execute(device, |kernel, execution| {
                execution.append_many_written(
                    kernel,
                    &[(
                        SVGA_3D_CMD_DX_PRED_RESOLVE_COPY,
                        &[
                            destination.metadata.id,
                            destination_subresource,
                            source.metadata.id,
                            source_subresource,
                            format,
                        ],
                    )],
                    &[source.allocation, destination.allocation],
                    destination.written_primary().as_slice(),
                )
            })
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}

/// # Safety
/// The runtime retains the source data; destination storage is initialized.
pub(super) unsafe fn upload(
    device: D3D10DDI_HDEVICE,
    destination: Resource,
    subresource: u32,
    box_: [u32; 6],
    data: &D3D10_DDIARG_SUBRESOURCE_UP,
) -> Result<(), HRESULT> {
    // SAFETY: The new staging surface has no prior GPU authority. Its allocation
    // transfers to execution only after its copy packet is queued successfully.
    unsafe {
        let image = super::upload::Image {
            subresource,
            box_,
            data,
        };
        if super::upload::stage(device, destination, &[image], true)? {
            return Ok(());
        }
        let [_, _, _, width, height, depth] = box_;
        let buffer = destination.metadata.surface.format == 37;
        let [bytes, rows] =
            metadata::row_layout(destination.metadata.surface.format, width, height)
                .ok_or(THUFUR_NOTIMPL)?;
        let pitch = bytes
            .checked_add(3)
            .map(|n| n & !3)
            .ok_or(THUFUR_INVALIDARG)?;
        let description = if buffer || destination.metadata.description.width == 0 {
            allocation::Description {
                flags: allocation::CPU_VISIBLE,
                bytes: if buffer {
                    u64::from(width)
                } else {
                    u64::from(pitch) * u64::from(rows) * u64::from(depth)
                },
                ..Default::default()
            }
        } else {
            allocation::Description::surface(
                width,
                height,
                destination.metadata.description.format,
                allocation::CPU_VISIBLE,
            )
            .ok_or(THUFUR_INVALIDARG)?
        };
        let requested = metadata::Resource {
            description,
            surface: metadata::Surface {
                flags: (1 << 12) | (destination.metadata.surface.flags & ((1 << 15) | (1 << 18))),
                format: destination.metadata.surface.format,
                levels: 1,
                dimensions: [width, height, depth],
                layers: 0,
                samples: 1,
                buffer_stride: 0,
                sample_pattern: 0,
                pitch: if buffer {
                    0
                } else {
                    description.pitch.max(pitch)
                },
            },
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
        };
        staged_copy(
            device,
            destination,
            requested,
            core::slice::from_ref(data),
            |source| {
                (
                    SVGA_3D_CMD_DX_PRED_COPY_REGION,
                    destination.copy_words(subresource, box_, source, 0, [0; 3]),
                )
            },
        )
    }
}

pub(in crate::bindings) unsafe extern "system" fn copy_region(
    device: D3D10DDI_HDEVICE,
    destination: D3D10DDI_HRESOURCE,
    destination_subresource: UINT,
    x: UINT,
    y: UINT,
    z: UINT,
    source: D3D10DDI_HRESOURCE,
    source_subresource: UINT,
    box_: *const D3D10_DDI_BOX,
    flags: UINT,
) {
    // SAFETY: Runtime-owned resource descriptions and the optional box remain
    // live through this DDI; no resource borrow crosses a runtime callback.
    unsafe {
        let result = (|| {
            super::ring::settle_handle(device, source)?;
            super::ring::settle_handle(device, destination)?;
            let source = Storage::snapshot_of(source)?;
            let destination = Storage::snapshot_of(destination)?;
            if ![0, THUFUR_UMD_COPY_NO_OVERWRITE, THUFUR_UMD_COPY_DISCARD]
                .contains(&(flags & !THUFUR_UMD_COPY_TILEABLE))
            {
                return Err(THUFUR_NOTIMPL);
            }
            // Ordered copies honor preservation hints and need no tile-local execution.
            let b = region(source, source_subresource, box_.as_ref())?;
            copy_box(
                device,
                (destination, destination_subresource),
                [x, y, z],
                (source, source_subresource),
                b,
                true,
            )
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(in crate::bindings) unsafe extern "system" fn update(
    device: D3D10DDI_HDEVICE,
    destination: D3D10DDI_HRESOURCE,
    subresource: UINT,
    box_: *const D3D10_DDI_BOX,
    data: *const c_void,
    pitch: UINT,
    depth_pitch: UINT,
    flags: UINT,
) {
    // SAFETY: The runtime retains the resource and source bytes through copying
    // into private staging. The GPU never retains the caller's source pointer.
    unsafe {
        let result = (|| {
            let storage = Storage::pointer(destination.pDrvPrivate)?
                .as_ref()
                .ok_or(THUFUR_INVALIDARG)?;
            let destination = storage.snapshot();
            writable(destination)?;
            if ![0, THUFUR_UMD_COPY_NO_OVERWRITE, THUFUR_UMD_COPY_DISCARD]
                .contains(&(flags & !THUFUR_UMD_COPY_TILEABLE))
            {
                return Err(THUFUR_NOTIMPL);
            }
            let b = region(destination, subresource, box_.as_ref())?;
            if b[3..].contains(&0) {
                return Ok(());
            }
            let data = D3D10_DDIARG_SUBRESOURCE_UP {
                pSysMem: data.cast_mut(),
                SysMemPitch: pitch,
                SysMemSlicePitch: depth_pitch,
            };
            let whole = b == [0, 0, 0, destination.metadata.surface.dimensions[0], 1, 1];
            if destination.usage == 0
                && whole
                && super::ring::eligible(destination)
                && let Some(slice) = super::ring::take(device, storage, b[3])?
            {
                core::ptr::copy_nonoverlapping(data.pSysMem.cast::<u8>(), slice, b[3] as usize);
                return super::ring::publish(device, storage, b[3]);
            }
            super::ring::settle(device, storage)?;
            if destination.usage == 0
                && destination.dimension() == D3D10DDIRESOURCE_TYPE_D3D10DDIRESOURCE_BUFFER
                && destination.metadata.surface.flags & (1 << 22) != 0
                && destination.metadata.description.flags & allocation::CPU_VISIBLE != 0
                && destination.slot.is_none()
                && whole
            {
                // Keep the CPU-write lease across callbacks. Draw bindings
                // refresh the published identity just as for WRITE_DISCARD.
                let mapping = storage.mapping.take().ok_or(THUFUR_FAIL)?;
                let result = (|| {
                    let version = super::rename::select(device, storage)?;
                    initialize(device, version, core::slice::from_ref(&data))?;
                    device::execute(device, |kernel, execution| {
                        execution.append(
                            kernel,
                            SVGA_3D_CMD_UPDATE_GB_SURFACE,
                            &[version.metadata.id],
                            &[version.allocation],
                        )
                    })?;
                    storage.info.set(version);
                    Ok(())
                })();
                storage.mapping.set(Some(mapping));
                return result;
            }
            upload(device, destination, subresource, b, &data)
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
