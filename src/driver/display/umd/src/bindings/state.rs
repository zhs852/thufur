use super::{device, raw::*};
use core::mem::size_of;
mod depth;
#[cfg(target_pointer_width = "64")]
pub(super) use depth::{Depth, words as depth_words};
pub(super) use depth::{create_depth, destroy_depth, set_depth};
struct State {
    id: u32,
}

pub(super) extern "system" fn private_size<T>(
    _device: D3D10DDI_HDEVICE,
    _args: *const T,
) -> SIZE_T {
    size_of::<State>() as SIZE_T
}
/// # Safety
/// The runtime retains output storage and the validated native descriptor words.
unsafe fn define(
    device: D3D10DDI_HDEVICE,
    output: *mut State,
    kind: usize,
    opcode: u32,
    words: &mut [u32],
) -> Result<(), HRESULT> {
    if output.is_null() || !output.is_aligned() {
        return Err(THUFUR_INVALIDARG);
    }
    // SAFETY: Private state storage is published only after the native define.
    unsafe {
        let id = device::execute(device, |kernel, execution| {
            let id = execution.object_id(device, kernel, kind)?;
            words[0] = id;
            execution.append(kernel, opcode, words, &[])?;
            execution.publish_object(kind, id);
            Ok(id)
        })?;
        output.write(State { id });
        Ok(())
    }
}
pub(super) unsafe extern "system" fn create_raster(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11_1_DDI_RASTERIZER_DESC,
    output: D3D10DDI_HRASTERIZERSTATE,
    _runtime: D3D10DDI_HRTRASTERIZERSTATE,
) {
    // SAFETY: Runtime-owned SDK input and output storage remain live here.
    unsafe {
        let result = (|| {
            let d = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            if !(2..=3).contains(&d.FillMode)
                || !(1..=3).contains(&d.CullMode)
                || ![0, 1, 4, 8, 16].contains(&d.ForcedSampleCount)
                || d.ForcedSampleCount != 0 && d.MultisampleEnable != 0
            {
                return Err(THUFUR_NOTIMPL);
            }
            if !d.DepthBiasClamp.is_finite() || !d.SlopeScaledDepthBias.is_finite() {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [
                0,
                (d.FillMode as u32)
                    | (d.CullMode as u32) << 8
                    | u32::from(d.FrontCounterClockwise != 0) << 16,
                d.DepthBias as u32,
                d.DepthBiasClamp.to_bits(),
                d.SlopeScaledDepthBias.to_bits(),
                u32::from(d.DepthClipEnable != 0)
                    | u32::from(d.ScissorEnable != 0) << 8
                    | u32::from(d.MultisampleEnable != 0) << 16
                    | u32::from(d.AntialiasedLineEnable != 0) << 24,
                1.0f32.to_bits(),
                0,
                d.ForcedSampleCount,
            ];
            define(device, output.pDrvPrivate.cast(), 6, 1288, &mut words)
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
/// The wire's factor for a D3D one. SVGA has no gap at 12 and 13, so D3D's
/// blend factor and source-1 factors sit two lower there.
fn blend_factor(factor: i32) -> Option<i32> {
    match factor {
        1..=11 => Some(factor),
        14..=19 => Some(factor - 2),
        _ => None,
    }
}
pub(super) struct BlendTarget {
    pub enable: bool,
    pub logic: Option<u8>,
    pub factors: [i32; 6],
    pub mask: u8,
}

pub(super) fn blend_words(
    coverage: bool,
    independent: bool,
    targets: impl Iterator<Item = BlendTarget>,
) -> Result<[u32; 26], HRESULT> {
    let mut bytes = [0u8; 100];
    bytes[0] = u8::from(coverage);
    bytes[1] = u8::from(independent);
    for (i, target) in targets.enumerate().take(if independent { 8 } else { 1 }) {
        if target.mask & !15 != 0 {
            return Err(THUFUR_INVALIDARG);
        }
        let mut factors = [2, 1, 1, 2, 1, 1];
        if target.enable {
            factors = target.factors;
            if factors[1] == 11
                || factors[4] == 11
                || !(1..=5).contains(&factors[2])
                || !(1..=5).contains(&factors[5])
            {
                return Err(THUFUR_NOTIMPL);
            }
            for n in [0, 1, 3, 4] {
                factors[n] = blend_factor(factors[n]).ok_or(THUFUR_NOTIMPL)?;
            }
        }
        let out = &mut bytes[4 + i * 12..][..12];
        out[0] = u8::from(target.enable);
        for (out, value) in out[1..7].iter_mut().zip(factors) {
            *out = value as u8;
        }
        out[7] = target.mask;
        if let Some(op) = target.logic {
            out[8] = 1;
            out[9] = op;
        }
    }
    let mut words = [0; 26];
    for (word, bytes) in words[1..].iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    Ok(words)
}

pub(super) unsafe extern "system" fn create_blend(
    device: D3D10DDI_HDEVICE,
    args: *const D3D11_1_DDI_BLEND_DESC,
    output: D3D10DDI_HBLENDSTATE,
    _runtime: D3D10DDI_HRTBLENDSTATE,
) {
    // SAFETY: Encode the defined descriptor fields explicitly, without copying
    // SDK padding or relying on Windows/native structure layout equality.
    unsafe {
        let result = (|| {
            let d = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let mut words = blend_words(
                d.AlphaToCoverageEnable != 0,
                d.IndependentBlendEnable != 0,
                d.RenderTarget.iter().map(|target| BlendTarget {
                    enable: target.BlendEnable != 0,
                    logic: (target.LogicOpEnable != 0).then_some(target.LogicOp as u8),
                    factors: [
                        target.SrcBlend,
                        target.DestBlend,
                        target.BlendOp,
                        target.SrcBlendAlpha,
                        target.DestBlendAlpha,
                        target.BlendOpAlpha,
                    ],
                    mask: target.RenderTargetWriteMask,
                }),
            )?;
            define(device, output.pDrvPrivate.cast(), 4, 1193, &mut words)
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
/// # Safety
/// The runtime retains initialized private state for its one destruction call.
unsafe fn destroy(device: D3D10DDI_HDEVICE, storage: *const State, kind: usize, opcode: u32) {
    // SAFETY: Ordered native destruction permits later reuse of this ID.
    unsafe {
        let id = storage.read().id;
        let result = device::execute(device, |kernel, execution| {
            execution.append(kernel, opcode, &[id], &[])?;
            execution.release_object(kind, id);
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn destroy_raster(
    device: D3D10DDI_HDEVICE,
    state: D3D10DDI_HRASTERIZERSTATE,
) {
    // SAFETY: The runtime retains this initialized rasterizer state.
    unsafe {
        destroy(device, state.pDrvPrivate.cast(), 6, 1198);
    }
}
pub(super) unsafe extern "system" fn destroy_blend(
    device: D3D10DDI_HDEVICE,
    state: D3D10DDI_HBLENDSTATE,
) {
    // SAFETY: The runtime retains this initialized blend state.
    unsafe {
        destroy(device, state.pDrvPrivate.cast(), 4, 1194);
    }
}
pub(super) unsafe extern "system" fn set_raster(
    device: D3D10DDI_HDEVICE,
    state: D3D10DDI_HRASTERIZERSTATE,
) {
    // SAFETY: The runtime retains the optional state through this binding call.
    unsafe {
        let id = state
            .pDrvPrivate
            .cast::<State>()
            .as_ref()
            .map_or(u32::MAX, |s| s.id);
        if let Err(result) = device::execute(device, |kernel, execution| {
            execution.append(kernel, 1164, &[id], &[])
        }) {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn set_blend(
    device: D3D10DDI_HDEVICE,
    state: D3D10DDI_HBLENDSTATE,
    color: *const FLOAT,
    mask: UINT,
) {
    // SAFETY: The runtime retains the optional state and four blend factors.
    unsafe {
        let result = (|| {
            if !color.is_null() && !color.is_aligned() {
                return Err(THUFUR_INVALIDARG);
            }
            let color = if color.is_null() {
                [1.0; 4]
            } else {
                color.cast::<[f32; 4]>().read()
            };
            let id = state
                .pDrvPrivate
                .cast::<State>()
                .as_ref()
                .map_or(u32::MAX, |s| s.id);
            device::execute(device, |kernel, execution| {
                execution.append(
                    kernel,
                    1162,
                    &[
                        id,
                        color[0].to_bits(),
                        color[1].to_bits(),
                        color[2].to_bits(),
                        color[3].to_bits(),
                        mask,
                    ],
                    &[],
                )
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
pub(super) unsafe extern "system" fn scissors(
    device: D3D10DDI_HDEVICE,
    count: UINT,
    clear: UINT,
    rectangles: *const D3D10_DDI_RECT,
) {
    // SAFETY: Runtime-owned rectangles retain their signed native coordinates.
    unsafe {
        let result = (|| {
            if count > 16
                || clear > 16 - count
                || count != 0 && (rectangles.is_null() || !rectangles.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut words = [0; 65];
            for i in 0..count as usize {
                let rect = rectangles.add(i).read();
                if rect.left > rect.right || rect.top > rect.bottom {
                    return Err(THUFUR_INVALIDARG);
                }
                words[1 + i * 4..][..4].copy_from_slice(&[
                    rect.left as u32,
                    rect.top as u32,
                    rect.right as u32,
                    rect.bottom as u32,
                ]);
            }
            device::execute(device, |kernel, execution| {
                execution.append(kernel, 1175, &words[..1 + count as usize * 4], &[])
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
