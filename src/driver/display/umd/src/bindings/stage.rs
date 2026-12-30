use super::{
    device,
    execution::{Execution, Kernel},
    raw::*,
    resource::Storage,
    view::View,
};
use core::ptr;
pub(super) const COUNT: usize = 6;
#[derive(Clone, Copy, Default)]
pub(super) struct Constant {
    resource: *const Storage,
    native: u32,
    base: u32,
    offset: u32,
    bytes: u32,
}

/// A window past a ring slice's resource reads zero, not the next slice.
fn window(storage: &Storage, native: u32, offset: u32, bytes: u32) -> u32 {
    let resource = storage.snapshot();
    if native == resource.metadata.id && resource.slot.is_none() {
        bytes
    } else {
        let size = resource.metadata.description.bytes;
        bytes.min(size.saturating_sub(u64::from(offset)) as u32) & !15
    }
}

pub(super) unsafe extern "system" fn resources<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    start: UINT,
    count: UINT,
    views: *const D3D10DDI_HSHADERRESOURCEVIEW,
) {
    // SAFETY: Runtime-owned view handles keep their resources live while bound.
    unsafe {
        let result = (|| {
            if start > 128
                || count > 128 - start
                || count != 0 && (views.is_null() || !views.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [u32::MAX; 130];
            let mut resources = [ptr::null(); 128];
            words[0] = start;
            words[1] = STAGE;
            for i in 0..count as usize {
                if let Some(view) = views.add(i).read().pDrvPrivate.cast::<View>().as_ref() {
                    words[i + 2] = view.id;
                    resources[i] = view as *const View;
                }
            }
            device::execute(device, |kernel, execution| {
                let bound = &mut execution.resources[(STAGE - 1) as usize];
                bound
                    .try_reserve(128 - bound.len())
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                bound.resize(128, ptr::null());
                for pointer in &resources[..count as usize] {
                    if let Some(view) = pointer.as_ref() {
                        view.refresh_shader(kernel, execution)?;
                    }
                }
                execution.append(kernel, 1149, &words[..2 + count as usize], &[])?;
                execution.resources[(STAGE - 1) as usize][start as usize..(start + count) as usize]
                    .copy_from_slice(&resources[..count as usize]);
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn constants<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    start: UINT,
    count: UINT,
    buffers: *const D3D10DDI_HRESOURCE,
    first: *const UINT,
    sizes: *const UINT,
) {
    // SAFETY: Runtime-retained handles and optional constant-window arrays have
    // count entries. Offsets and sizes are in 16-byte shader constants.
    unsafe {
        let result = (|| {
            if start > 14
                || count > 14 - start
                || count != 0 && (buffers.is_null() || !buffers.is_aligned())
                || !first.is_null() && !first.is_aligned()
                || !sizes.is_null() && !sizes.is_aligned()
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [[0; 5]; 14];
            let mut resources = [Constant::default(); 14];
            let mut allocations = [0; 14];
            let mut used = 0;
            for i in 0..count as usize {
                words[i] = [start + i as u32, STAGE, u32::MAX, 0, 0];
                let pointer = Storage::pointer(buffers.add(i).read().pDrvPrivate)?;
                if let Some(storage) = pointer.as_ref() {
                    let buffer = storage.snapshot();
                    if buffer.metadata.surface.format != 37
                        || buffer.metadata.surface.flags & (1 << 22) == 0
                    {
                        return Err(THUFUR_INVALIDARG);
                    }
                    let offset = if first.is_null() {
                        0
                    } else {
                        first
                            .add(i)
                            .read()
                            .checked_mul(16)
                            .ok_or(THUFUR_INVALIDARG)?
                    };
                    let bytes = if sizes.is_null() {
                        buffer.metadata.description.bytes.min(65536) as u32
                    } else {
                        sizes
                            .add(i)
                            .read()
                            .checked_mul(16)
                            .filter(|n| *n <= 65536)
                            .ok_or(THUFUR_INVALIDARG)?
                    };
                    // Native reads beyond the resource return zero as D3D11.1
                    // requires; the binding window itself stays at most 64 KiB.
                    let (allocation, native, base) = storage.constant();
                    words[i][2..].copy_from_slice(&[
                        native,
                        base + offset,
                        window(storage, native, offset, bytes),
                    ]);
                    resources[i] = Constant {
                        resource: pointer,
                        native,
                        base,
                        offset,
                        bytes,
                    };
                    allocations[used] = allocation;
                    used += 1;
                }
            }
            let packets: [(u32, &[u32]); 14] =
                core::array::from_fn(|i| (1148, words[i].as_slice()));
            device::execute(device, |kernel, execution| {
                let bound = &mut execution.constants[(STAGE - 1) as usize];
                bound
                    .try_reserve(14 - bound.len())
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                bound.resize(14, Constant::default());
                execution.append_many(kernel, &packets[..count as usize], &allocations[..used])?;
                execution.constants[(STAGE - 1) as usize][start as usize..(start + count) as usize]
                    .copy_from_slice(&resources[..count as usize]);
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

/// # Safety
/// Bound views and resources remain owned by the runtime during this draw.
pub(super) unsafe fn synchronize(
    kernel: Kernel,
    execution: &mut Execution,
    stages: core::ops::Range<usize>,
    refs: &mut [u32],
    used: &mut usize,
) -> Result<(), HRESULT> {
    // SAFETY: Copy each binding before callbacks; no vector borrow crosses them.
    unsafe {
        for stage in stages {
            for index in 0..execution.resources[stage].len() {
                let pointer = execution.resources[stage][index];
                if let Some(view) = pointer.as_ref() {
                    let resource = view.refresh_shader(kernel, execution)?;
                    refs[*used] = resource.allocation;
                    *used += 1;
                }
            }
            for index in 0..execution.constants[stage].len() {
                let mut binding = execution.constants[stage][index];
                if let Some(storage) = binding.resource.as_ref() {
                    let resource = storage.snapshot();
                    if resource.mapped != 0 {
                        return Err(THUFUR_INVALIDARG);
                    }
                    let (allocation, native, base) = storage.constant();
                    if binding.native != native || binding.base != base {
                        execution.append(
                            kernel,
                            1148,
                            &[
                                index as u32,
                                stage as u32 + 1,
                                native,
                                base + binding.offset,
                                window(storage, native, binding.offset, binding.bytes),
                            ],
                            &[allocation],
                        )?;
                        binding.native = native;
                        binding.base = base;
                        execution.constants[stage][index] = binding;
                    }
                    refs[*used] = allocation;
                    *used += 1;
                }
            }
        }
        Ok(())
    }
}
