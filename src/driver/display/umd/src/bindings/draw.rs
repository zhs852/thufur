use super::{
    device,
    raw::*,
    stage, vertex,
    view::{UAV_SLOTS, View},
};
use core::{ptr, slice};

pub(super) unsafe extern "system" fn targets(
    device: D3D10DDI_HDEVICE,
    views: *const D3D10DDI_HRENDERTARGETVIEW,
    count: UINT,
    clear: UINT,
    depth: D3D10DDI_HDEPTHSTENCILVIEW,
    uavs: *const D3D11DDI_HUNORDEREDACCESSVIEW,
    offsets: *const UINT,
    start: UINT,
    uav_count: UINT,
    _range_start: UINT,
    _range_size: UINT,
) {
    // SAFETY: Runtime-retained view handles own their resources while bound.
    unsafe {
        let result = (|| {
            if count > 8
                || clear > 8 - count
                || count != 0 && (views.is_null() || !views.is_aligned())
                || uav_count != 0 && start < count
                || start > UAV_SLOTS as u32
                || uav_count > UAV_SLOTS as u32 - start
                || uav_count != 0 && (uavs.is_null() || !uavs.is_aligned())
                || !offsets.is_null() && !offsets.is_aligned()
            {
                return Err(THUFUR_INVALIDARG);
            }
            let start = start.max(count);
            let mut targets = [ptr::null(); 8];
            let mut unordered = [ptr::null(); UAV_SLOTS];
            let depth = depth.pDrvPrivate.cast::<View>();
            for (i, target) in targets.iter_mut().enumerate().take(count as usize) {
                *target = views.add(i).read().pDrvPrivate.cast::<View>();
            }
            for i in 0..uav_count as usize {
                unordered[start as usize + i] = uavs.add(i).read().pDrvPrivate.cast::<View>();
            }
            device::execute(device, |kernel, execution| {
                let mut next = execution.targets;
                let end = (count + clear) as usize;
                next[..end].copy_from_slice(&targets[..end]);
                // Targets and unordered views share their slots.
                if uav_count != 0 {
                    next[(start as usize).min(8)..].fill(ptr::null());
                }
                let mut words = [u32::MAX; 9];
                if let Some(depth) = depth.as_ref() {
                    depth.refresh(1, kernel, execution)?;
                    words[0] = depth.id;
                }
                for (word, view) in words[1..].iter_mut().zip(next) {
                    if let Some(view) = view.as_ref() {
                        view.refresh(0, kernel, execution)?;
                        *word = view.id;
                    }
                }
                let mut ua_words = [u32::MAX; 1 + UAV_SLOTS];
                ua_words[0] = start;
                for (i, pointer) in unordered.iter().enumerate().skip(start as usize) {
                    if let Some(view) = pointer.as_ref() {
                        view.refresh(3, kernel, execution)?;
                        ua_words[1 + i - start as usize] = view.id;
                        if !offsets.is_null() && view.flags & 6 != 0 {
                            let value = offsets.add(i - start as usize).read();
                            if value != u32::MAX {
                                execution.append(kernel, 1258, &[view.id, value], &[])?;
                            }
                        }
                    }
                }
                execution.append(kernel, 1161, &words, &[])?;
                if unordered.iter().any(|v| !v.is_null()) || unordered != execution.pixel_uavs.0 {
                    execution.append(
                        kernel,
                        1250,
                        &ua_words[..1 + UAV_SLOTS - start as usize],
                        &[],
                    )?;
                }
                execution.targets = next;
                execution.depth = depth;
                execution.pixel_uavs.0 = unordered;
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

/// The wire's topology for a D3D one; `u32::MAX` for none.
pub(super) fn native_topology(topology: u32) -> u32 {
    match topology {
        0 => 0,
        1 => 2,
        2 => 3,
        3 => 4,
        4 => 1,
        5 => 5,
        10 => 7,
        11 => 8,
        12 => 9,
        13 => 10,
        33..=64 => topology - 22,
        _ => u32::MAX,
    }
}

pub(super) unsafe extern "system" fn topology(
    device: D3D10DDI_HDEVICE,
    topology: D3D10_DDI_PRIMITIVE_TOPOLOGY,
) {
    let native = native_topology(topology as u32);
    // SAFETY: The runtime retains device storage through the state callback.
    unsafe {
        let result = if native == u32::MAX {
            Err(THUFUR_NOTIMPL)
        } else {
            device::execute(device, |kernel, execution| {
                execution.append(kernel, 1160, &[native], &[])
            })
        };
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn viewports(
    device: D3D10DDI_HDEVICE,
    count: UINT,
    clear: UINT,
    viewports: *const D3D10_DDI_VIEWPORT,
) {
    // SAFETY: The runtime retains count typed viewports through this DDI.
    unsafe {
        let result = (|| {
            if count > 16
                || clear > 16 - count
                || count != 0 && (viewports.is_null() || !viewports.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [0; 97];
            let viewports = if count == 0 {
                &[]
            } else {
                slice::from_raw_parts(viewports, count as usize)
            };
            for (i, viewport) in viewports.iter().enumerate() {
                let values = [
                    viewport.TopLeftX,
                    viewport.TopLeftY,
                    viewport.Width,
                    viewport.Height,
                    viewport.MinDepth,
                    viewport.MaxDepth,
                ];
                if values.iter().any(|v| !v.is_finite())
                    || viewport.Width < 0.0
                    || viewport.Height < 0.0
                    || viewport.MinDepth < 0.0
                    || viewport.MaxDepth > 1.0
                    || viewport.MinDepth > viewport.MaxDepth
                {
                    return Err(THUFUR_INVALIDARG);
                }
                for (word, value) in words[1 + i * 6..][..6].iter_mut().zip(values) {
                    *word = value.to_bits();
                }
            }
            device::execute(device, |kernel, execution| {
                execution.append(kernel, 1174, &words[..1 + count as usize * 6], &[])
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

/// # Safety
/// The runtime retains all state and resources referenced by this draw.
unsafe fn issue(device: D3D10DDI_HDEVICE, opcode: u32, words: &[u32], arguments: u32) {
    // SAFETY: The runtime retains the bound resources; copied allocation handles
    // pin all shader and target inputs until this batch retires.
    unsafe {
        let result = device::execute(device, |kernel, execution| {
            // An absent pixel stage still rasterizes depth and stencil.
            if execution.shaders[0] == 0 {
                return Err(THUFUR_NOTIMPL);
            }
            let mut refs = [0; 8 + UAV_SLOTS + 1 + stage::COUNT * (1 + 128 + 14) + 32 + 1 + 4 + 1];
            let mut used = 0;
            if arguments != 0 {
                refs[used] = arguments;
                used += 1;
            }
            let mut primaries = [0; 8];
            let mut written = 0;
            if let Some(depth) = execution.depth.as_ref() {
                let depth = depth.refresh(1, kernel, execution)?;
                refs[used] = depth.allocation;
                used += 1;
            }
            for view in execution.targets {
                if let Some(view) = view.as_ref() {
                    let resource = view.refresh(0, kernel, execution)?;
                    if let Some(primary) = resource.written_primary() {
                        primaries[written] = primary;
                        written += 1;
                    }
                    refs[used] = resource.allocation;
                    used += 1;
                }
            }
            for shader in execution.shaders[..5].iter().copied() {
                if shader != 0 {
                    refs[used] = shader;
                    used += 1;
                }
            }
            if opcode == 1156 {
                vertex::automatic(execution)?;
            }
            for target in execution.stream_targets {
                if let Some(target) = target.as_ref() {
                    let target = target.snapshot();
                    if target.mapped != 0 {
                        return Err(THUFUR_INVALIDARG);
                    }
                    refs[used] = target.allocation;
                    used += 1;
                }
            }
            stage::synchronize(kernel, execution, 0..5, &mut refs, &mut used)?;
            super::view::synchronize_unordered(kernel, execution, true, &mut refs, &mut used)?;
            vertex::synchronize(kernel, execution, &mut refs, &mut used)?;
            let kind = match opcode {
                1251 | 1252 => crate::protocol::pipeline::Kind::DrawIndirect,
                1156 => crate::protocol::pipeline::Kind::DrawAuto,
                _ => crate::protocol::pipeline::Kind::Draw,
            };
            execution.prepare_pipeline(kernel, kind)?;
            execution.append_written(kernel, opcode, words, &refs[..used], &primaries[..written])
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn draw(device: D3D10DDI_HDEVICE, count: UINT, start: UINT) {
    if count != 0 {
        // SAFETY: Runtime-owned state is retained for this draw DDI.
        unsafe {
            issue(device, 1152, &[count, start], 0);
        }
    }
}
pub(super) unsafe extern "system" fn indexed(
    device: D3D10DDI_HDEVICE,
    count: UINT,
    start: UINT,
    base: INT,
) {
    if count != 0 {
        // SAFETY: Preserve signed base-vertex bits in the native DWORD field.
        unsafe {
            issue(device, 1153, &[count, start, base as u32], 0);
        }
    }
}
pub(super) unsafe extern "system" fn instanced(
    device: D3D10DDI_HDEVICE,
    count: UINT,
    instances: UINT,
    start: UINT,
    first: UINT,
) {
    if count != 0 && instances != 0 {
        // SAFETY: Runtime-owned state is retained for this draw DDI.
        unsafe {
            issue(device, 1154, &[count, instances, start, first], 0);
        }
    }
}
pub(super) unsafe extern "system" fn indexed_instanced(
    device: D3D10DDI_HDEVICE,
    count: UINT,
    instances: UINT,
    start: UINT,
    base: INT,
    first: UINT,
) {
    if count != 0 && instances != 0 {
        // SAFETY: Preserve signed base-vertex bits in the native DWORD field.
        unsafe {
            issue(
                device,
                1155,
                &[count, instances, start, base as u32, first],
                0,
            );
        }
    }
}

pub(super) unsafe extern "system" fn automatic(device: D3D10DDI_HDEVICE) {
    // SAFETY: DrawAuto shares the current draw state and residency tracking.
    unsafe {
        issue(device, 1156, &[0], 0);
    }
}

pub(super) unsafe extern "system" fn indirect<const INDEXED: bool>(
    device: D3D10DDI_HDEVICE,
    arguments: D3D10DDI_HRESOURCE,
    offset: UINT,
) {
    // SAFETY: The runtime retains arguments and all graphics bindings during this draw.
    unsafe {
        let result = (|| {
            let pointer = super::resource::Storage::pointer(arguments.pDrvPrivate)?;
            let buffer = pointer.as_ref().ok_or(THUFUR_INVALIDARG)?.snapshot();
            let bytes = if INDEXED { 20 } else { 16 };
            if buffer.metadata.surface.flags
                & crate::protocol::allocation::resource::INDIRECT_ARGUMENTS
                == 0
                || buffer.mapped != 0
                || offset & 3 != 0
                || u64::from(offset) + bytes > buffer.metadata.description.bytes
            {
                return Err(THUFUR_INVALIDARG);
            }
            issue(
                device,
                if INDEXED { 1251 } else { 1252 },
                &[buffer.metadata.id, offset],
                buffer.allocation,
            );
            Ok(())
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
