use super::super::raw::*;
use super::device::Device;
use crate::protocol::svga3d::{
    SVGA_3D_CMD_SET_SHADER, SVGA_3D_CMD_SET_SHADER_CONST, SVGA_3D_CMD_SHADER_DEFINE,
    SVGA_3D_CMD_SHADER_DESTROY,
};

const VERTEX: u32 = 1;
const PIXEL: u32 = 2;
const IDS: u32 = 5000;
const FLOAT: u32 = 0;
const INTEGER: u32 = 1;
const BOOLEAN: u32 = 2;

#[derive(Default)]
pub(super) struct Ids {
    next: [u32; 2],
    free: [Vec<u32>; 2],
}

impl Ids {
    fn take(&mut self, stage: u32) -> Option<u32> {
        let s = stage as usize - 1;
        self.free[s].pop().or_else(|| {
            let id = self.next[s];
            (id < IDS).then(|| {
                self.next[s] += 1;
                id
            })
        })
    }
}

struct Shader {
    id: u32,
    stage: u32,
}

/// # Safety
/// The runtime retains the device and `bytes` bytes of bytecode at `code`.
unsafe fn create(
    device: HANDLE,
    stage: u32,
    code: *const UINT,
    bytes: u32,
) -> Result<HANDLE, HRESULT> {
    // SAFETY: The runtime lends the device and code. Only whole words enter the slice.
    unsafe {
        let d = Device::of(device)?;
        if code.is_null() || bytes < 4 || !bytes.is_multiple_of(4) {
            return Err(THUFUR_INVALIDARG);
        }
        let id = d.shaders.take(stage).ok_or(THUFUR_OUTOFMEMORY)?;
        let mut words = vec![d.context, id, stage];
        words.extend_from_slice(core::slice::from_raw_parts(code, bytes as usize / 4));
        if let Err(error) = d.emit(&[(SVGA_3D_CMD_SHADER_DEFINE, &words)], &[]) {
            d.shaders.free[stage as usize - 1].push(id);
            return Err(error);
        }
        Ok(Box::into_raw(Box::new(Shader { id, stage })).cast())
    }
}

/// # Safety
/// The runtime deletes a shader once, after unbinding it.
unsafe fn delete(device: HANDLE, handle: HANDLE) -> Result<(), HRESULT> {
    // SAFETY: The non-null handle returns the box created on this device exactly once.
    unsafe {
        let d = Device::of(device)?;
        if handle.is_null() {
            return Err(THUFUR_INVALIDARG);
        }
        let shader = Box::from_raw(handle.cast::<Shader>());
        d.emit(
            &[(
                SVGA_3D_CMD_SHADER_DESTROY,
                &[d.context, shader.id, shader.stage],
            )],
            &[],
        )?;
        d.shaders.free[shader.stage as usize - 1].push(shader.id);
        Ok(())
    }
}

/// # Safety
/// The runtime retains the device and the shader while it is set.
unsafe fn set(device: HANDLE, stage: u32, handle: HANDLE) -> Result<(), HRESULT> {
    // SAFETY: A null handle unbinds the stage. Otherwise the device retains the shader.
    unsafe {
        let d = Device::of(device)?;
        let id = handle.cast::<Shader>().as_ref().map_or(u32::MAX, |s| s.id);
        d.emit(&[(SVGA_3D_CMD_SET_SHADER, &[d.context, stage, id])], &[])
    }
}

/// # Safety
/// `values` holds four words per register for floats and integers, one per
/// register for Booleans.
unsafe fn constants(
    device: HANDLE,
    stage: u32,
    kind: u32,
    first: u32,
    count: u32,
    values: *const u32,
) -> Result<(), HRESULT> {
    // SAFETY: The runtime lends the device and one word per Boolean register, four otherwise.
    unsafe {
        let d = Device::of(device)?;
        if count == 0 {
            return Ok(());
        }
        if values.is_null() {
            return Err(THUFUR_INVALIDARG);
        }
        let mut words = vec![d.context, first, stage, kind];
        if kind == BOOLEAN {
            for &value in core::slice::from_raw_parts(values, count as usize) {
                words.extend([u32::from(value != 0), 0, 0, 0]);
            }
        } else {
            words.extend_from_slice(core::slice::from_raw_parts(values, count as usize * 4));
        }
        d.emit(&[(SVGA_3D_CMD_SET_SHADER_CONST, &words)], &[])
    }
}

pub(super) unsafe extern "system" fn create_vertex(
    device: HANDLE,
    args: *mut D3DDDIARG_CREATEVERTEXSHADERFUNC,
    code: *const UINT,
) -> HRESULT {
    // SAFETY: The runtime retains its arguments and bytecode.
    unsafe {
        ddi!((|| {
            let a = args.as_mut().ok_or(THUFUR_INVALIDARG)?;
            a.ShaderHandle = create(device, VERTEX, code, a.Size)?;
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn create_pixel(
    device: HANDLE,
    args: *mut D3DDDIARG_CREATEPIXELSHADER,
    code: *const UINT,
) -> HRESULT {
    // SAFETY: As for CreateVertexShaderFunc.
    unsafe {
        ddi!((|| {
            let a = args.as_mut().ok_or(THUFUR_INVALIDARG)?;
            a.ShaderHandle = create(device, PIXEL, code, a.CodeSize)?;
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn delete_vertex(device: HANDLE, handle: HANDLE) -> HRESULT {
    // SAFETY: See delete.
    unsafe { ddi!(delete(device, handle)) }
}

pub(super) unsafe extern "system" fn delete_pixel(device: HANDLE, handle: HANDLE) -> HRESULT {
    // SAFETY: See delete.
    unsafe { ddi!(delete(device, handle)) }
}

pub(super) unsafe extern "system" fn set_vertex(device: HANDLE, handle: HANDLE) -> HRESULT {
    // SAFETY: See set.
    unsafe { ddi!(set(device, VERTEX, handle)) }
}

pub(super) unsafe extern "system" fn set_pixel(device: HANDLE, handle: HANDLE) -> HRESULT {
    // SAFETY: See set.
    unsafe { ddi!(set(device, PIXEL, handle)) }
}

pub(super) unsafe extern "system" fn vertex_constants(
    device: HANDLE,
    args: *const D3DDDIARG_SETVERTEXSHADERCONST,
    values: *const core::ffi::c_void,
) -> HRESULT {
    // SAFETY: The runtime passes Count float4 registers.
    unsafe {
        ddi!((|| {
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            constants(device, VERTEX, FLOAT, a.Register, a.Count, values.cast())
        })())
    }
}

pub(super) unsafe extern "system" fn pixel_constants(
    device: HANDLE,
    args: *const D3DDDIARG_SETPIXELSHADERCONST,
    values: *const FLOAT,
) -> HRESULT {
    // SAFETY: As for SetVertexShaderConst.
    unsafe {
        ddi!((|| {
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            constants(device, PIXEL, FLOAT, a.Register, a.Count, values.cast())
        })())
    }
}

pub(super) unsafe extern "system" fn vertex_integers(
    device: HANDLE,
    args: *const D3DDDIARG_SETVERTEXSHADERCONSTI,
    values: *const INT,
) -> HRESULT {
    // SAFETY: The runtime passes Count int4 registers.
    unsafe {
        ddi!((|| {
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            constants(device, VERTEX, INTEGER, a.Register, a.Count, values.cast())
        })())
    }
}

pub(super) unsafe extern "system" fn pixel_integers(
    device: HANDLE,
    args: *const D3DDDIARG_SETPIXELSHADERCONSTI,
    values: *const INT,
) -> HRESULT {
    // SAFETY: As for SetVertexShaderConstI.
    unsafe {
        ddi!((|| {
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            constants(device, PIXEL, INTEGER, a.Register, a.Count, values.cast())
        })())
    }
}

pub(super) unsafe extern "system" fn vertex_booleans(
    device: HANDLE,
    args: *const D3DDDIARG_SETVERTEXSHADERCONSTB,
    values: *const BOOL,
) -> HRESULT {
    // SAFETY: The runtime passes Count Booleans.
    unsafe {
        ddi!((|| {
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            constants(device, VERTEX, BOOLEAN, a.Register, a.Count, values.cast())
        })())
    }
}

pub(super) unsafe extern "system" fn pixel_booleans(
    device: HANDLE,
    args: *const D3DDDIARG_SETPIXELSHADERCONSTB,
    values: *const BOOL,
) -> HRESULT {
    // SAFETY: As for SetVertexShaderConstB.
    unsafe {
        ddi!((|| {
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            constants(device, PIXEL, BOOLEAN, a.Register, a.Count, values.cast())
        })())
    }
}
