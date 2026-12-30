use super::super::raw::*;
use super::{State, define, destroy, device};

pub(in crate::bindings) struct Depth {
    pub enable: bool,
    pub write: i32,
    pub function: i32,
    pub stencil: bool,
    pub front: bool,
    pub back: bool,
    pub read_mask: u8,
    pub write_mask: u8,
    /// Fail, depth fail, pass and function, front then back.
    pub faces: [[i32; 4]; 2],
}

pub(in crate::bindings) fn words(d: &Depth) -> Result<[u32; 5], HRESULT> {
    if d.write > 1 || d.enable && !(1..=8).contains(&d.function) {
        return Err(THUFUR_INVALIDARG);
    }
    let mut bytes = [0u8; 16];
    bytes[0] = u8::from(d.enable);
    bytes[1] = d.write as u8;
    bytes[2] = if d.enable { d.function as u8 } else { 8 };
    bytes[3] = u8::from(d.stencil);
    bytes[4] = u8::from(d.stencil && d.front);
    bytes[5] = u8::from(d.stencil && d.back);
    bytes[6] = d.read_mask;
    bytes[7] = d.write_mask;
    for (i, face) in d.faces.into_iter().enumerate() {
        let mut values = [1, 1, 1, 8];
        if bytes[4 + i] != 0 {
            values = face;
            if values.iter().any(|v| !(1..=8).contains(v)) {
                return Err(THUFUR_INVALIDARG);
            }
        }
        for (out, value) in bytes[8 + i * 4..][..4].iter_mut().zip(values) {
            *out = value as u8;
        }
    }
    let mut words = [0; 5];
    for (word, bytes) in words[1..].iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    Ok(words)
}

pub(in crate::bindings) unsafe extern "system" fn create_depth(
    device: D3D10DDI_HDEVICE,
    args: *const D3D10_DDI_DEPTH_STENCIL_DESC,
    output: D3D10DDI_HDEPTHSTENCILSTATE,
    _runtime: D3D10DDI_HRTDEPTHSTENCILSTATE,
) {
    // SAFETY: Descriptors and private output remain owned by the runtime. The
    // native state is published only after validating every enabled aspect.
    unsafe {
        let result = (|| {
            let d = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let face = |f: &D3D10_DDI_DEPTH_STENCILOP_DESC| {
                [
                    f.StencilFailOp,
                    f.StencilDepthFailOp,
                    f.StencilPassOp,
                    f.StencilFunc,
                ]
            };
            let mut words = words(&Depth {
                enable: d.DepthEnable != 0,
                write: d.DepthWriteMask,
                function: d.DepthFunc,
                stencil: d.StencilEnable != 0,
                front: d.FrontEnable != 0,
                back: d.BackEnable != 0,
                read_mask: d.StencilReadMask,
                write_mask: d.StencilWriteMask,
                faces: [face(&d.FrontFace), face(&d.BackFace)],
            })?;
            let storage = output.pDrvPrivate.cast::<State>();
            define(device, storage, 5, 1195, &mut words)?;
            Ok(())
        })();
        if let Err(error) = result {
            device::error(device, error);
        }
    }
}
pub(in crate::bindings) unsafe extern "system" fn destroy_depth(
    device: D3D10DDI_HDEVICE,
    state: D3D10DDI_HDEPTHSTENCILSTATE,
) {
    // SAFETY: The runtime retains this initialized state until destruction ends.
    unsafe {
        destroy(device, state.pDrvPrivate.cast(), 5, 1196);
    }
}
pub(in crate::bindings) unsafe extern "system" fn set_depth(
    device: D3D10DDI_HDEVICE,
    state: D3D10DDI_HDEPTHSTENCILSTATE,
    reference: UINT,
) {
    // SAFETY: Optional private state remains owned by the runtime. The stencil
    // reference is truncated to the defined eight-bit value before encoding.
    unsafe {
        let state = state.pDrvPrivate.cast::<State>().as_ref();
        if let Err(error) = device::execute(device, |kernel, execution| {
            execution.append(
                kernel,
                1163,
                &[state.map_or(u32::MAX, |s| s.id), reference & 255],
                &[],
            )?;
            Ok(())
        }) {
            device::error(device, error);
        }
    }
}
