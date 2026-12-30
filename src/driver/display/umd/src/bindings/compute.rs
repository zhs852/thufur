use super::{device, raw::*, resource::Storage, stage, view};
use crate::protocol::allocation::resource::INDIRECT_ARGUMENTS;

pub(super) unsafe extern "system" fn dispatch(device: D3D10DDI_HDEVICE, x: UINT, y: UINT, z: UINT) {
    // SAFETY: The runtime retains the device, bound compute shader and views
    // through dispatch; residency references outlive asynchronous submission.
    unsafe {
        let result = (|| {
            if [x, y, z].iter().any(|&n| n > 65535) {
                return Err(THUFUR_INVALIDARG);
            }
            if [x, y, z].contains(&0) {
                return Ok(());
            }
            device::execute(device, |kernel, execution| {
                if execution.shaders[5] == 0 {
                    return Ok(());
                }
                let mut references = [0; 1 + 128 + 14 + view::UAV_SLOTS];
                references[0] = execution.shaders[5];
                let mut used = 1;
                stage::synchronize(kernel, execution, 5..6, &mut references, &mut used)?;
                view::synchronize_unordered(kernel, execution, false, &mut references, &mut used)?;
                execution.prepare_pipeline(kernel, crate::protocol::pipeline::Kind::Dispatch)?;
                execution.append(kernel, 1253, &[x, y, z], &references[..used])
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn indirect(
    device: D3D10DDI_HDEVICE,
    arguments: D3D10DDI_HRESOURCE,
    offset: UINT,
) {
    // SAFETY: The runtime retains the argument buffer and active compute bindings.
    unsafe {
        let result = (|| {
            let pointer = Storage::pointer(arguments.pDrvPrivate)?;
            let buffer = pointer.as_ref().ok_or(THUFUR_INVALIDARG)?.snapshot();
            if buffer.metadata.surface.flags & INDIRECT_ARGUMENTS == 0
                || buffer.mapped != 0
                || offset & 3 != 0
                || u64::from(offset) + 12 > buffer.metadata.description.bytes
            {
                return Err(THUFUR_INVALIDARG);
            }
            device::execute(device, |kernel, execution| {
                if execution.shaders[5] == 0 {
                    return Ok(());
                }
                let mut references = [0; 2 + 128 + 14 + view::UAV_SLOTS];
                references[..2].copy_from_slice(&[execution.shaders[5], buffer.allocation]);
                let mut used = 2;
                stage::synchronize(kernel, execution, 5..6, &mut references, &mut used)?;
                view::synchronize_unordered(kernel, execution, false, &mut references, &mut used)?;
                execution
                    .prepare_pipeline(kernel, crate::protocol::pipeline::Kind::DispatchIndirect)?;
                execution.append(
                    kernel,
                    1254,
                    &[buffer.metadata.id, offset],
                    &references[..used],
                )
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
