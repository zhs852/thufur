use super::super::{execution::MappingAccess, raw::*};
use super::device::Device;
use super::resource::{self, Resource};
use super::state;
use crate::protocol::svga3d::{
    SVGA_3D_CMD_CLEAR, SVGA_3D_CMD_SETRENDERSTATE, SVGA_3D_CMD_SETVIEWPORT,
    SVGA_3D_CMD_SURFACE_COPY, SVGA_3D_CMD_SURFACE_STRETCHBLT,
};

const SCISSOR_TEST: u32 = 55;
const COLOR: u32 = 1;
const DEPTH: u32 = 2;
const LINEAR: u32 = 1 << 1;

fn rectangle(r: &RECT) -> Option<[u32; 4]> {
    let (left, top) = (r.left.max(0), r.top.max(0));
    (r.right > left && r.bottom > top).then(|| {
        [
            left as u32,
            top as u32,
            (r.right - left) as u32,
            (r.bottom - top) as u32,
        ]
    })
}

fn targets(d: &Device) -> Vec<*const Resource> {
    let b = &d.bound;
    b.targets
        .iter()
        .chain([&b.depth])
        .flatten()
        .copied()
        .collect()
}

pub(super) unsafe extern "system" fn clear(
    device: HANDLE,
    args: *const D3DDDIARG_CLEAR,
    count: UINT,
    rects: *const RECT,
) -> HRESULT {
    // SAFETY: The runtime retains the device, bound targets and rectangles.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let mut words = vec![
                d.context,
                a.Flags & 7,
                a.FillColor,
                a.FillDepth.to_bits(),
                a.FillStencil,
            ];
            if count != 0 {
                if rects.is_null() {
                    return Err(THUFUR_INVALIDARG);
                }
                let list = core::slice::from_raw_parts(rects, count as usize);
                let list: Vec<_> = list.iter().filter_map(rectangle).collect();
                if list.is_empty() {
                    return Ok(());
                }
                words.extend(list.iter().flatten());
            }
            let mut allocations = Vec::new();
            for target in targets(d) {
                (*target).written.set(true);
                allocations.push((*target).allocation);
            }
            d.emit(&[(SVGA_3D_CMD_CLEAR, &words)], &allocations)
        })())
    }
}

/// # Safety
/// The runtime retains the device, the resource and the bound objects.
unsafe fn fill(
    d: &Device,
    r: &mut Resource,
    subresource: u32,
    rect: &RECT,
    flags: u32,
    color: u32,
    depth: f32,
) -> Result<(), HRESULT> {
    let Some(rect) = rectangle(rect) else {
        return Ok(());
    };
    let [width, height, _] = r.extent(subresource).ok_or(THUFUR_INVALIDARG)?;
    let c = d.context;
    let b = &d.bound;
    // SAFETY: The runtime retains the device, resource and all bound objects.
    unsafe {
        let color_target = flags == COLOR;
        state::bind_target(d, 2, color_target.then_some(&*r), subresource)?;
        state::bind_target(d, 0, (!color_target).then_some(&*r), subresource)?;
        state::bind_target(d, 1, None, 0)?;
        let mut words = vec![c, flags, color, depth.to_bits(), 0];
        words.extend(rect);
        r.written.set(true);
        d.emit(
            &[
                (SVGA_3D_CMD_SETVIEWPORT, &[c, 0, 0, width, height]),
                (SVGA_3D_CMD_SETRENDERSTATE, &[c, SCISSOR_TEST, 0]),
                (SVGA_3D_CMD_CLEAR, &words),
            ],
            &[r.allocation],
        )?;
        state::bind_target(d, 2, b.targets[0].map(|t| &*t), 0)?;
        let depth = b.depth.map(|t| &*t);
        state::bind_target(d, 0, depth, 0)?;
        state::bind_target(
            d,
            1,
            depth.filter(|t| matches!(t.svga_format(), 9 | 10 | 120)),
            0,
        )?;
        let [x, y, w, h] = b.viewport;
        d.emit(
            &[
                (SVGA_3D_CMD_SETVIEWPORT, &[c, x, y, w, h]),
                (
                    SVGA_3D_CMD_SETRENDERSTATE,
                    &[c, SCISSOR_TEST, u32::from(b.scissor_test)],
                ),
            ],
            &[],
        )
    }
}

pub(super) unsafe extern "system" fn color_fill(
    device: HANDLE,
    args: *const D3DDDIARG_COLORFILL,
) -> HRESULT {
    // SAFETY: See fill.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let r = resource::of(a.hResource)?;
            if r.system() {
                return Err(THUFUR_NOTIMPL);
            }
            fill(d, r, a.SubResourceIndex, &a.DstRect, COLOR, a.Color, 0.0)
        })())
    }
}

pub(super) unsafe extern "system" fn depth_fill(
    device: HANDLE,
    args: *const D3DDDIARG_DEPTHFILL,
) -> HRESULT {
    // SAFETY: See fill.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let r = resource::of(a.hResource)?;
            if r.system() {
                return Err(THUFUR_NOTIMPL);
            }
            let bits = match r.svga_format() {
                8 => 16,
                _ => 24,
            };
            let depth = (a.Depth & ((1 << bits) - 1)) as f32 / ((1u32 << bits) - 1) as f32;
            fill(d, r, a.SubResourceIndex, &a.DstRect, DEPTH, 0, depth)
        })())
    }
}

fn image_box([x, y, w, h]: [u32; 4]) -> [u32; 6] {
    [x, y, 0, w, h, 1]
}

/// # Safety
/// The device retains both resources.
unsafe fn copy_image(
    d: &Device,
    source: &Resource,
    (sf, sl): (u32, u32),
    target: &Resource,
    (tf, tl): (u32, u32),
    from: [u32; 4],
    to: [u32; 4],
) -> Result<(), HRESULT> {
    let mut words = vec![source.surface(), sf, sl, target.surface(), tf, tl];
    words.extend(image_box(to));
    words.extend([from[0], from[1], 0]);
    // SAFETY: Both allocations remain live through submission.
    unsafe {
        d.emit(
            &[(SVGA_3D_CMD_SURFACE_COPY, &words)],
            &[source.allocation, target.allocation],
        )
    }
}

pub(super) unsafe extern "system" fn blt(device: HANDLE, args: *const D3DDDIARG_BLT) -> HRESULT {
    // SAFETY: The runtime retains both resources through the DDI.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let source = &mut *(resource::of(a.hSrcResource)? as *mut Resource);
            let target = resource::of(a.hDstResource)?;
            let (Some(from), Some(to)) = (rectangle(&a.SrcRect), rectangle(&a.DstRect)) else {
                return Ok(());
            };
            let flags = a.Flags.__bindgen_anon_1.Value;
            if !source.system() && !target.system() {
                let (sf, sl) = source.face_level(a.SrcSubResourceIndex)?;
                let (tf, tl) = target.face_level(a.DstSubResourceIndex)?;
                let images = [source.surface(), sf, sl, target.surface(), tf, tl];
                target.written.set(true);
                let allocations = [source.allocation, target.allocation];
                if from[2..] == to[2..] && source.svga_format() == target.svga_format() {
                    return copy_image(d, source, (sf, sl), target, (tf, tl), from, to);
                }
                let mut words = images.to_vec();
                words.extend(image_box(from));
                words.extend(image_box(to));
                words.push(u32::from(flags & LINEAR != 0));
                return d.emit(&[(SVGA_3D_CMD_SURFACE_STRETCHBLT, &words)], &allocations);
            }
            // Through CPU memory: same size and format only. A GPU-only side,
            // a shared resource, goes through a CPU-visible staging copy.
            if from[2..] != to[2..] || source.svga_format() != target.svga_format() {
                return Err(THUFUR_NOTIMPL);
            }
            let mut source_stage = None;
            if !source.mappable() {
                let stage = source.staging(d)?;
                let (f, l) = source.face_level(a.SrcSubResourceIndex)?;
                let copied = copy_image(d, source, (f, l), &stage, (f, l), from, from);
                stage.written.set(true);
                source_stage = Some(stage);
                copied?;
            }
            let mut target_stage = None;
            if !target.mappable() {
                target_stage = Some(target.staging(d)?);
            }
            let result = (|| {
                let from_resource = source_stage.as_mut().unwrap_or(&mut *source);
                from_resource.settle(d, true, true)?;
                let to_resource = target_stage.as_mut().unwrap_or(&mut *target);
                to_resource.settle(d, true, true)?;
                from_resource.copy_rows(
                    a.SrcSubResourceIndex,
                    [from[0], from[1]],
                    to_resource,
                    a.DstSubResourceIndex,
                    [to[0], to[1]],
                    [from[2], from[3], 1],
                )?;
                to_resource.updated(d)?;
                if let Some(stage) = &target_stage {
                    let (f, l) = target.face_level(a.DstSubResourceIndex)?;
                    target.written.set(true);
                    copy_image(d, stage, (f, l), target, (f, l), to, to)?;
                }
                Ok(())
            })();
            for stage in [source_stage, target_stage].into_iter().flatten() {
                stage.free(d)?;
            }
            result
        })())
    }
}

pub(super) unsafe extern "system" fn present(
    device: HANDLE,
    args: *const D3DDDIARG_PRESENT,
) -> HRESULT {
    // SAFETY: The runtime retains the device and resources through Present.
    // Only copied handles cross the runtime callback.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let callback = d.callbacks.pfnPresentCb.ok_or(THUFUR_NOTIMPL)?;
            let source = resource::of(a.hSrcResource)?;
            let flip = a.Flags.__bindgen_anon_1.Value & 4 != 0;
            let mut target = if a.hDstResource.is_null() {
                None
            } else {
                Some(resource::of(a.hDstResource)?)
            };
            if !flip {
                source.map_presentation(d, MappingAccess::Read)?;
                if let Some(target) = target.as_deref_mut() {
                    target.map_presentation(d, MappingAccess::Write)?;
                }
            }
            let allocations = [
                source.allocation,
                target.as_ref().map_or(0, |t| t.allocation),
            ];
            let used = if allocations[1] == 0 {
                &allocations[..1]
            } else {
                &allocations[..]
            };
            let slot = d.execute(|kernel, execution| execution.begin_present(kernel, used))?;
            let mut present: D3DDDICB_PRESENT = core::mem::zeroed();
            present.hSrcAllocation = allocations[0];
            present.hDstAllocation = allocations[1];
            present.hContext = d.wddm_context();
            let result = callback(d.runtime, &mut present);
            d.execute(|kernel, execution| execution.end_present(kernel, slot))?;
            Ok(result)
        })();
        result.unwrap_or_else(|error| error)
    }
}

pub(super) unsafe extern "system" fn display_mode(
    device: HANDLE,
    args: *const D3DDDIARG_SETDISPLAYMODE,
) -> HRESULT {
    // SAFETY: The runtime retains the primary through the DDI.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let r = resource::of(a.hResource)?;
            if !r.primary() {
                return Err(THUFUR_INVALIDARG);
            }
            let callback = d.callbacks.pfnSetDisplayModeCb.ok_or(THUFUR_NOTIMPL)?;
            let mut mode = D3DDDICB_SETDISPLAYMODE {
                hPrimaryAllocation: r.allocation,
                PrivateDriverFormatAttribute: 0,
            };
            Ok(callback(d.runtime, &mut mode))
        })();
        result.unwrap_or_else(|error| error)
    }
}

pub(super) unsafe extern "system" fn present1(
    device: HANDLE,
    args: *mut D3DDDIARG_PRESENT1,
) -> HRESULT {
    // SAFETY: The runtime retains the argument and its one-entry source list.
    unsafe {
        let Some(a) = args.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        if a.SrcResources != 1 || a.phSrcResources.is_null() {
            return THUFUR_NOTIMPL;
        }
        let source = *a.phSrcResources;
        (*args).BackBufferMultiplicity = 1;
        let single = D3DDDIARG_PRESENT {
            hSrcResource: source.hResource,
            SrcSubResourceIndex: source.SubResourceIndex,
            hDstResource: a.hDstResource,
            DstSubResourceIndex: a.DstSubResourceIndex,
            Flags: a.Flags,
            FlipInterval: a.FlipInterval,
        };
        present(device, &single)
    }
}

/// Passes a shared resource's sync token to the OS in command order: what
/// the device queued before it goes first. The DDI returns nothing, so a
/// failed callback has no one to report to.
///
/// # Safety
/// The runtime retains the device and the argument through the call.
unsafe fn sync_token(device: HANDLE, args: *const D3DDDIARG_SYNCTOKEN, release: bool) {
    // SAFETY: The runtime lends both inputs and the stack list outlives the callback.
    unsafe {
        let _ = (|| -> Result<(), HRESULT> {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let callback = if release {
                d.callbacks.pfnReleaseResourceCb
            } else {
                d.callbacks.pfnAcquireResourceCb
            }
            .ok_or(THUFUR_NOTIMPL)?;
            d.execute(|kernel, execution| execution.flush(kernel))?;
            let context = d.wddm_context();
            let token = D3DDDICB_SYNCTOKEN {
                hSyncToken: a.hSyncToken,
                BroadcastContextCount: 1,
                BroadcastContextArray: &context,
            };
            let result = callback(d.runtime, &token);
            if result < 0 { Err(result) } else { Ok(()) }
        })();
    }
}

pub(super) unsafe extern "system" fn acquire(device: HANDLE, args: *const D3DDDIARG_SYNCTOKEN) {
    // SAFETY: See sync_token.
    unsafe { sync_token(device, args, false) }
}

pub(super) unsafe extern "system" fn release(device: HANDLE, args: *const D3DDDIARG_SYNCTOKEN) {
    // SAFETY: See sync_token.
    unsafe { sync_token(device, args, true) }
}
