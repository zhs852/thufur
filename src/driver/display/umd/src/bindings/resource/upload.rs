use super::super::execution::{Owned, STAGE_BYTES};
use super::super::raw::*;
use super::{Resource, allocate, allocation, device, metadata, release};
use crate::protocol::svga3d::{
    SVGA_3D_CMD_DX_PRED_COPY_REGION, SVGA_3D_CMD_DX_PRED_TRANSFER_FROM_BUFFER,
    SVGA_3D_CMD_DX_SET_PREDICATION, SVGA_3D_CMD_DX_TRANSFER_FROM_BUFFER,
    SVGA_3D_CMD_UPDATE_GB_IMAGE, SVGA_3D_CMD_UPDATE_GB_SURFACE, SVGA_3D_CMD_WHOLE_SURFACE_COPY,
};
use core::ptr;

pub(super) struct Image<'a> {
    pub subresource: u32,
    pub box_: [u32; 6],
    pub data: &'a D3D10_DDIARG_SUBRESOURCE_UP,
}

/// Depth and video formats are rewritten or planar on the host, so they cannot
/// be filled by a buffer transfer.
fn staged(surface: metadata::Surface) -> bool {
    surface.samples == 1
        && surface.flags & (1 << 25) == 0
        && !matches!(
            surface.format,
            43 | 44 | 60 | 61 | 76 | 79 | 80 | 99 | 100 | 121 | 134
        )
}

/// # Safety
/// The runtime retains the device through this DDI.
unsafe fn ensure_stage(device: D3D10DDI_HDEVICE) -> Result<bool, HRESULT> {
    // SAFETY: The stage is internal storage that no runtime resource owns.
    unsafe {
        if device::execute(device, |_, execution| Ok(execution.stage().is_some()))? {
            return Ok(true);
        }
        let requested = metadata::Resource {
            description: allocation::Description {
                flags: allocation::CPU_VISIBLE,
                bytes: u64::from(STAGE_BYTES),
                ..Default::default()
            },
            surface: metadata::Surface {
                flags: 1 << 12 | metadata::DYNAMIC,
                format: 37,
                levels: 1,
                dimensions: [STAGE_BYTES, 1, 1],
                layers: 0,
                pitch: 0,
                samples: 1,
                buffer_stride: 0,
                sample_pattern: 0,
            },
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
        };
        let stage = match allocate(device, ptr::null_mut(), requested, None, false) {
            Ok(stage) => stage,
            Err(THUFUR_OUTOFMEMORY) => return Ok(false),
            Err(error) => return Err(error),
        };
        let opened = device::execute(device, |kernel, execution| {
            execution.open_stage(kernel, stage.allocation, stage.metadata.id)
        });
        if let Err(error) = opened {
            release(device, ptr::null_mut(), stage.allocation);
            return Err(error);
        }
        Ok(true)
    }
}

/// # Safety
/// The runtime retains every image's rows until this returns.
pub(super) unsafe fn stage(
    device: D3D10DDI_HDEVICE,
    destination: Resource,
    images: &[Image],
    predicated: bool,
) -> Result<bool, HRESULT> {
    let surface = destination.metadata.surface;
    let buffer = surface.format == 37;
    if !staged(surface) {
        return Ok(false);
    }
    let mut rows = Vec::new();
    rows.try_reserve_exact(images.len())
        .map_err(|_| THUFUR_OUTOFMEMORY)?;
    let mut total = 0u32;
    for image in images {
        let [.., width, height, depth] = image.box_;
        let [bytes, count] =
            metadata::row_layout(surface.format, width, height).ok_or(THUFUR_NOTIMPL)?;
        let data = image.data;
        if data.pSysMem.is_null()
            || count > 1 && data.SysMemPitch < bytes
            || depth > 1
                && u64::from(data.SysMemSlicePitch)
                    < u64::from(count - 1) * u64::from(data.SysMemPitch) + u64::from(bytes)
        {
            return Err(THUFUR_INVALIDARG);
        }
        let Some(pitch) = bytes.checked_next_multiple_of(4) else {
            return Ok(false);
        };
        let Some(end) = pitch
            .checked_mul(count)
            .and_then(|slice| slice.checked_mul(depth))
            .and_then(|size| total.checked_add(size))
            .filter(|&end| end <= STAGE_BYTES)
        else {
            return Ok(false);
        };
        rows.push((total, pitch, bytes, count));
        total = end;
    }
    // SAFETY: The stage's mapping holds the reserved run, and each source
    // row was bounded above.
    unsafe {
        if total == 0 || !ensure_stage(device)? {
            return Ok(false);
        }
        device::execute(device, |kernel, execution| {
            let Some((base, cpu)) = execution.reserve_stage(kernel, total)? else {
                return Ok(false);
            };
            let (allocation, id) = execution
                .stage()
                .map(|stage| (stage.allocation, stage.id))
                .ok_or(THUFUR_FAIL)?;
            for (image, &(at, pitch, bytes, count)) in images.iter().zip(&rows) {
                let data = image.data;
                for z in 0..image.box_[5] as usize {
                    for y in 0..count as usize {
                        ptr::copy_nonoverlapping(
                            data.pSysMem.cast::<u8>().add(
                                z * data.SysMemSlicePitch as usize + y * data.SysMemPitch as usize,
                            ),
                            cpu.add(at as usize + (z * count as usize + y) * pitch as usize),
                            bytes as usize,
                        );
                    }
                }
            }
            let allocations = [allocation, destination.allocation];
            let primaries = destination.written_primary();
            execution.append(
                kernel,
                SVGA_3D_CMD_UPDATE_GB_IMAGE,
                &[id, 0, 0, base, 0, 0, total, 1, 1],
                &[allocation],
            )?;
            for (image, &(at, pitch, _, count)) in images.iter().zip(&rows) {
                let [x, y, z, width, height, depth] = image.box_;
                let from = base + at;
                let target = destination.metadata.id;
                if buffer {
                    let copy =
                        destination.copy_words(image.subresource, image.box_, id, 0, [from, 0, 0]);
                    // A buffer copy obeys predication; initial data must not.
                    match execution.predication.filter(|_| !predicated) {
                        Some(predicate) => execution.append_many_written(
                            kernel,
                            &[
                                (SVGA_3D_CMD_DX_SET_PREDICATION, &[u32::MAX, 0]),
                                (SVGA_3D_CMD_DX_PRED_COPY_REGION, &copy),
                                (
                                    SVGA_3D_CMD_DX_SET_PREDICATION,
                                    &[predicate.id, predicate.value],
                                ),
                            ],
                            &[allocation, destination.allocation, predicate.allocation],
                            primaries.as_slice(),
                        )?,
                        None => execution.append_written(
                            kernel,
                            SVGA_3D_CMD_DX_PRED_COPY_REGION,
                            &copy,
                            &allocations,
                            primaries.as_slice(),
                        )?,
                    }
                } else {
                    let transfer = [
                        id,
                        from,
                        pitch,
                        pitch * count,
                        target,
                        image.subresource,
                        x,
                        y,
                        z,
                        width,
                        height,
                        depth,
                    ];
                    execution.append_written(
                        kernel,
                        if predicated {
                            SVGA_3D_CMD_DX_PRED_TRANSFER_FROM_BUFFER
                        } else {
                            SVGA_3D_CMD_DX_TRANSFER_FROM_BUFFER
                        },
                        &transfer,
                        &allocations,
                        primaries.as_slice(),
                    )?;
                }
            }
            execution.read_stage();
            Ok(true)
        })
    }
}

/// # Safety
/// The caller owns this CPU-write version with no outstanding GPU users.
/// The runtime retains the source rows and private allocation for this upload.
pub(super) unsafe fn initialize(
    device: D3D10DDI_HDEVICE,
    resource: Resource,
    data: &[D3D10_DDIARG_SUBRESOURCE_UP],
) -> Result<(), HRESULT> {
    // SAFETY: Copy runtime callbacks before calling them; the returned mapping
    // covers the allocation. Source row bounds were validated by the runtime.
    unsafe {
        let surface = resource.metadata.surface;
        if data.len() != (surface.levels * surface.layers.max(1)) as usize {
            return Err(THUFUR_INVALIDARG);
        }
        let mut layouts = Vec::new();
        layouts
            .try_reserve_exact(data.len())
            .map_err(|_| THUFUR_OUTOFMEMORY)?;
        for (index, data) in data.iter().enumerate() {
            let layout = resource.subresource(index as u32)?;
            let [bytes, rows] =
                metadata::row_layout(surface.format, layout.dimensions[0], layout.dimensions[1])
                    .ok_or(THUFUR_INVALIDARG)?;
            if data.pSysMem.is_null() || rows > 1 && data.SysMemPitch < bytes {
                return Err(THUFUR_INVALIDARG);
            }
            let row_span = u64::from(rows - 1) * u64::from(data.SysMemPitch) + u64::from(bytes);
            if layout.dimensions[2] > 1 && u64::from(data.SysMemSlicePitch) < row_span
                || u64::from(layout.dimensions[2] - 1) * u64::from(data.SysMemSlicePitch) + row_span
                    > isize::MAX as u64
            {
                return Err(THUFUR_INVALIDARG);
            }
            layouts.push((layout, [bytes, rows]));
        }
        let (handle, kernel) = device::kernel(device);
        let (Some(lock), Some(unlock)) = ((*kernel).pfnLock2Cb, (*kernel).pfnUnlock2Cb) else {
            return Err(THUFUR_NOTIMPL);
        };
        let mut mapping: D3DDDICB_LOCK2 = core::mem::zeroed();
        mapping.hAllocation = resource.allocation;
        let result = lock(handle, &mut mapping);
        if result < 0 {
            return Err(result);
        }
        if !mapping.pData.is_null() {
            for ((layout, [bytes, rows]), data) in layouts.into_iter().zip(data) {
                for z in 0..layout.dimensions[2] as usize {
                    for y in 0..rows as usize {
                        ptr::copy_nonoverlapping(
                            data.pSysMem.cast::<u8>().add(
                                z * data.SysMemSlicePitch as usize + y * data.SysMemPitch as usize,
                            ),
                            mapping.pData.cast::<u8>().add(
                                layout.offset as usize
                                    + z * layout.slice_pitch as usize
                                    + y * layout.row_pitch as usize,
                            ),
                            bytes as usize,
                        );
                    }
                }
            }
        }
        let result = unlock(
            handle,
            &D3DDDICB_UNLOCK2 {
                hAllocation: resource.allocation,
            },
        );
        if result < 0 {
            return Err(result);
        }
        if mapping.pData.is_null() {
            return Err(THUFUR_FAIL);
        }
        Ok(())
    }
}

/// # Safety
/// The runtime retains the device, the destination and all source rows.
pub(super) unsafe fn staged_copy<const N: usize>(
    device: D3D10DDI_HDEVICE,
    destination: Resource,
    requested: metadata::Resource,
    data: &[D3D10_DDIARG_SUBRESOURCE_UP],
    copy: impl FnOnce(u32) -> (u32, [u32; N]),
) -> Result<(), HRESULT> {
    // SAFETY: Taking the allocation out of the pool prevents reentry from
    // reusing it while initialize copies through the CPU mapping.
    unsafe {
        let source = match device::execute(device, |kernel, execution| {
            execution.take_upload(kernel, requested)
        })? {
            Some(resource) => resource,
            None => allocate(device, ptr::null_mut(), requested, None, false)?,
        };
        let result = initialize(device, source, data).and_then(|()| {
            device::execute(device, |kernel, execution| {
                let id = source.metadata.id;
                let (command, words) = copy(id);
                execution.append_many_owned(
                    kernel,
                    &[(SVGA_3D_CMD_UPDATE_GB_SURFACE, &[id]), (command, &words)],
                    &[source.allocation, destination.allocation],
                    Owned::Upload(source),
                    destination.written_primary().as_slice(),
                )
            })
        });
        if result.is_err() {
            let cleanup = release(device, source.runtime, source.allocation);
            if cleanup < 0 {
                return Err(cleanup);
            }
        }
        result
    }
}

/// # Safety
/// The destination is a newly allocated resource. All caller-owned initial
/// data remains readable until this function returns.
pub(super) unsafe fn initialize_shared(
    device: D3D10DDI_HDEVICE,
    destination: Resource,
    data: &[D3D10_DDIARG_SUBRESOURCE_UP],
) -> Result<(), HRESULT> {
    // SAFETY: The complete chain is copied before queuing its sole packet, so a
    // failed later mip never leaves queued work referring to a freed resource.
    unsafe {
        let surface = destination.metadata.surface;
        let mut images = Vec::new();
        images
            .try_reserve_exact(data.len())
            .map_err(|_| THUFUR_OUTOFMEMORY)?;
        for (index, data) in data.iter().enumerate() {
            let [width, height, depth] = destination.subresource(index as u32)?.dimensions;
            images.push(Image {
                subresource: index as u32,
                box_: [0, 0, 0, width, height, depth],
                data,
            });
        }
        if stage(device, destination, &images, false)? {
            return Ok(());
        }
        // Only a stage that could not be allocated leaves a housed buffer here,
        // and its own staging copy would replace the whole shared page.
        if destination.slot.is_some() {
            return Err(THUFUR_OUTOFMEMORY);
        }
        let requested = metadata::Resource {
            description: allocation::Description {
                flags: allocation::CPU_VISIBLE,
                ..destination.metadata.description
            },
            surface: metadata::Surface {
                flags: (1 << 12)
                    | (surface.flags & (1 | (1 << 15) | (1 << 17) | (1 << 18) | (1 << 19))),
                buffer_stride: 0,
                ..surface
            },
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
        };
        // Initial data is unconditional even when predication is active.
        staged_copy(device, destination, requested, data, |source| {
            (
                SVGA_3D_CMD_WHOLE_SURFACE_COPY,
                [source, destination.metadata.id],
            )
        })
    }
}
