use super::{device, raw::*};
use core::mem::size_of;
struct Sampler {
    id: u32,
}
pub(super) extern "system" fn private_size(
    _device: D3D10DDI_HDEVICE,
    _args: *const D3D10_DDI_SAMPLER_DESC,
) -> SIZE_T {
    size_of::<Sampler>() as SIZE_T
}
pub(super) unsafe extern "system" fn create(
    device: D3D10DDI_HDEVICE,
    args: *const D3D10_DDI_SAMPLER_DESC,
    output: D3D10DDI_HSAMPLER,
    _runtime: D3D10DDI_HRTSAMPLER,
) {
    // SAFETY: Runtime-owned typed input and output storage remain live here.
    unsafe {
        let result = (|| {
            let d = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let storage = output.pDrvPrivate.cast::<Sampler>();
            if storage.is_null() || !storage.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let anisotropic = d.Filter & THUFUR_UMD_ANISOTROPIC_FILTER as i32 != 0;
            if d.Filter & !0xd5 != 0
                || ![d.AddressU, d.AddressV, d.AddressW]
                    .iter()
                    .all(|a| (1..=5).contains(a))
                || anisotropic && !(1..=16).contains(&d.MaxAnisotropy)
                || !(1..=8).contains(&d.ComparisonFunc)
            {
                return Err(THUFUR_NOTIMPL);
            }
            if !d.MipLODBias.is_finite()
                || !d.MinLOD.is_finite()
                || !d.MaxLOD.is_finite()
                || d.MinLOD > d.MaxLOD
                || d.BorderColor.iter().any(|v| !v.is_finite())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let id = device::execute(device, |kernel, execution| {
                let id = execution.object_id(device, kernel, 7)?;
                execution.append(
                    kernel,
                    1199,
                    &[
                        id,
                        d.Filter as u32,
                        (d.AddressU | d.AddressV << 8 | d.AddressW << 16) as u32,
                        d.MipLODBias.to_bits(),
                        // The runtime's default linear sampler uses zero for
                        // this ignored field. Keep the native record canonical.
                        (if anisotropic { d.MaxAnisotropy } else { 1 })
                            | (d.ComparisonFunc as u32) << 8,
                        d.BorderColor[0].to_bits(),
                        d.BorderColor[1].to_bits(),
                        d.BorderColor[2].to_bits(),
                        d.BorderColor[3].to_bits(),
                        d.MinLOD.to_bits(),
                        d.MaxLOD.to_bits(),
                    ],
                    &[],
                )?;
                execution.publish_object(7, id);
                Ok(id)
            })?;
            storage.write(Sampler { id });
            Ok(())
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn destroy(device: D3D10DDI_HDEVICE, sampler: D3D10DDI_HSAMPLER) {
    // SAFETY: This initialized sampler is destroyed once by its runtime owner.
    unsafe {
        let id = sampler.pDrvPrivate.cast::<Sampler>().read().id;
        let result = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1200, &[id], &[])?;
            execution.release_object(7, id);
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn set<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    start: UINT,
    count: UINT,
    samplers: *const D3D10DDI_HSAMPLER,
) {
    // SAFETY: The runtime retains count sampler handles for this binding call.
    unsafe {
        let result = (|| {
            if start > 16
                || count > 16 - start
                || count != 0 && (samplers.is_null() || !samplers.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [u32::MAX; 18];
            words[0] = start;
            words[1] = STAGE;
            for i in 0..count as usize {
                if let Some(sampler) = samplers
                    .add(i)
                    .read()
                    .pDrvPrivate
                    .cast::<Sampler>()
                    .as_ref()
                {
                    words[i + 2] = sampler.id;
                }
            }
            device::execute(device, |kernel, execution| {
                execution.append(kernel, 1151, &words[..2 + count as usize], &[])
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
