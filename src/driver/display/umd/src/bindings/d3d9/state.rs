use super::super::raw::*;
use super::caps::COMBINERS;
use super::device::Device;
use super::resource::Resource;
use crate::protocol::svga3d::{
    SVGA_3D_CMD_SETCLIPPLANE, SVGA_3D_CMD_SETLIGHTDATA, SVGA_3D_CMD_SETLIGHTENABLED,
    SVGA_3D_CMD_SETMATERIAL, SVGA_3D_CMD_SETRENDERSTATE, SVGA_3D_CMD_SETRENDERTARGET,
    SVGA_3D_CMD_SETSCISSORRECT, SVGA_3D_CMD_SETTEXTURESTATE, SVGA_3D_CMD_SETTRANSFORM,
    SVGA_3D_CMD_SETVIEWPORT, SVGA_3D_CMD_SETZRANGE,
};

const INVALID: u32 = u32::MAX;
const ONE: u32 = 0x3f80_0000;
/// Output and sampler gamma for sRGB, as VMware's driver sends it.
const SRGB_GAMMA: u32 = 0x400c_cccd;
const FRONT_BACK: u32 = 4;

#[derive(Clone, Copy, Default)]
pub(super) struct Fog {
    table: u32,
    vertex: u32,
    range: bool,
}

impl Fog {
    fn mode(self) -> u32 {
        let (function, kind) = match (self.table, self.vertex) {
            (1..=3, _) => (self.table, 2),
            (_, 1..=3) => (self.vertex, 1),
            _ => (4, 1),
        };
        // SVGA3dFogMode: the function in the low half, then type and base.
        function | kind << 16 | if self.range { 2 } else { 1 } << 24
    }
}

/// Both-alpha factors are split by the caller.
fn blend(value: u32) -> u32 {
    match value {
        1..=11 => value,
        14 => 12,
        15 => 13,
        16 => 14,
        17 => 15,
        _ => 2,
    }
}

fn argument(value: u32) -> Option<u32> {
    let source = match value & 15 {
        0 => 3, // DIFFUSE
        1 => 2, // CURRENT
        2 => 4, // TEXTURE
        3 => 1, // TFACTOR
        4 => 5, // SPECULAR
        6 => 6, // CONSTANT
        _ => return None,
    };
    Some(source | value & 0x30)
}

fn render(d: &mut Device, state: u32, value: u32) -> Vec<[u32; 2]> {
    let fog = &mut d.bound.fog;
    let single = |id: u32, value: u32| vec![[id, value]];
    let flag = u32::from(value != 0);
    match state {
        7 => single(1, flag),
        8 => single(29, value | FRONT_BACK << 16),
        9 => single(30, value),
        14 => single(2, flag),
        15 => single(3, flag),
        16 => single(67, flag),
        19 => match value {
            12 => vec![[32, 5], [33, 6]],
            13 => vec![[32, 6], [33, 5]],
            _ => single(32, blend(value)),
        },
        20 => single(33, blend(value)),
        22 => single(
            35,
            match value {
                2 => 2,
                3 => 3,
                _ => 1,
            },
        ),
        23 => single(36, value),
        24 => single(42, ((value & 0xff) as f32 / 255.0).to_bits()),
        25 => single(37, value),
        26 => single(4, flag),
        27 => single(5, flag),
        28 => single(6, flag),
        29 => single(7, flag),
        34 => single(25, value),
        35 => {
            fog.table = value;
            single(28, fog.mode())
        }
        36 => single(16, value),
        37 => single(17, value),
        38 => single(18, value),
        48 => {
            fog.range = value != 0;
            vec![[46, flag], [28, fog.mode()]]
        }
        52 => single(8, flag),
        53 => single(39, value),
        54 => single(40, value),
        55 => single(41, value),
        56 => single(38, value),
        57 => single(13, value),
        58 => single(14, value),
        59 => single(15, value),
        60 => single(53, value),
        128..=135 => single(69 + state - 128, value),
        198..=205 => single(77 + state - 198, value),
        136 => single(68, flag),
        137 => single(9, flag),
        139 => single(26, value),
        140 => {
            fog.vertex = value;
            single(28, fog.mode())
        }
        141 => single(48, flag),
        142 => single(54, flag),
        143 => single(10, flag),
        145 => single(49, value),
        146 => single(50, value),
        147 => single(51, value),
        148 => single(52, value),
        151 => single(62, if value <= 3 { value } else { 0 }),
        152 => single(27, value),
        154 => single(19, value),
        155 => single(20, value),
        156 => single(11, flag),
        157 => single(12, flag),
        158 => single(22, value),
        159 => single(23, value),
        160 => single(24, value),
        161 => single(85, flag),
        162 => single(86, value),
        166 => single(21, value),
        167 => single(87, flag),
        168 => single(47, value),
        170 => single(88, value),
        171 => single(34, value),
        174 => {
            d.bound.scissor_test = value != 0;
            single(55, flag)
        }
        175 => single(63, value),
        176 => single(89, flag),
        185 => single(57, flag),
        186 => single(59, value),
        187 => single(60, value),
        188 => single(61, value),
        189 => single(58, value),
        190 => single(90, value),
        191 => single(91, value),
        192 => single(92, value),
        193 => single(56, value),
        194 => single(65, if value != 0 { SRGB_GAMMA } else { ONE }),
        195 => single(64, value),
        206 => single(93, flag),
        207 => single(94, blend(value)),
        208 => single(95, blend(value)),
        209 => single(96, value),
        // Tessellation, debug and patch states have nothing to set while no
        // capability reaches them.
        _ => Vec::new(),
    }
}

fn texture_state(stage: u32, state: u32, value: u32) -> Result<Vec<[u32; 3]>, HRESULT> {
    let single = |id: u32, value: u32| Ok(vec![[stage, id, value]]);
    let combiner = |value: u32| {
        COMBINERS
            .get((value as usize).wrapping_sub(1))
            .copied()
            .ok_or(THUFUR_INVALIDARG)
    };
    match state {
        1 => single(2, combiner(value)?),
        4 => single(5, combiner(value)?),
        2 | 3 | 5 | 6 | 26 | 27 => {
            let id = match state {
                26 => 28,
                27 => 29,
                _ => state + 1,
            };
            single(id, argument(value).ok_or(THUFUR_NOTIMPL)?)
        }
        7..=10 => single(17 + state - 7, value),
        11 => {
            let generation = match value >> 16 {
                0 => 0,
                1 => 2,
                2 => 1,
                3 => 3,
                4 => 4,
                _ => return Err(THUFUR_INVALIDARG),
            };
            Ok(vec![[stage, 14, value & 0xffff], [stage, 16, generation]])
        }
        13 => single(8, value),
        14 => single(9, value),
        25 => single(24, value),
        15 => single(13, value),
        16 => single(11, value),
        17 => single(12, value),
        18 => single(10, value),
        19 => single(22, value),
        20 => single(21, value),
        21 => single(23, value),
        22 => single(26, value),
        23 => single(27, value),
        24 => {
            let components = match value & 0xff {
                0 => 0,
                1 => 1,
                2 => 3,
                3 => 7,
                4 => 15,
                _ => return Err(THUFUR_INVALIDARG),
            };
            single(15, components | if value & 0x100 != 0 { 0x8000 } else { 0 })
        }
        // Only the current result register exists.
        28 if value & 15 == 1 => Ok(Vec::new()),
        28 => Err(THUFUR_NOTIMPL),
        29 => single(25, if value != 0 { SRGB_GAMMA } else { ONE }),
        32 => single(30, value),
        _ => Ok(Vec::new()),
    }
}

pub(super) fn sampler(stage: u32) -> Option<u32> {
    match stage {
        0..=15 => Some(stage),
        257..=260 => Some(stage - 241),
        _ => None,
    }
}

pub(super) unsafe extern "system" fn render_state(
    device: HANDLE,
    args: *const D3DDDIARG_RENDERSTATE,
) -> HRESULT {
    // SAFETY: The runtime retains the device and argument through this DDI.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let states = render(d, args.State as u32, args.Value);
            if states.is_empty() {
                return Ok(());
            }
            let mut words = vec![d.context];
            words.extend(states.iter().flatten());
            d.emit(&[(SVGA_3D_CMD_SETRENDERSTATE, &words)], &[])
        })())
    }
}

pub(super) unsafe extern "system" fn texture_stage_state(
    device: HANDLE,
    args: *const D3DDDIARG_TEXTURESTAGESTATE,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let stage = sampler(args.Stage).ok_or(THUFUR_INVALIDARG)?;
            let states = texture_state(stage, args.State as u32, args.Value)?;
            if states.is_empty() {
                return Ok(());
            }
            let mut words = vec![d.context];
            words.extend(states.iter().flatten());
            d.emit(&[(SVGA_3D_CMD_SETTEXTURESTATE, &words)], &[])
        })())
    }
}

pub(super) unsafe extern "system" fn texture(
    device: HANDLE,
    stage: UINT,
    texture: HANDLE,
) -> HRESULT {
    // SAFETY: The runtime retains the device and bound texture.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let slot = sampler(stage).ok_or(THUFUR_INVALIDARG)?;
            let resource = texture.cast::<Resource>().cast_const();
            let id = resource.as_ref().map_or(INVALID, |r| r.surface());
            d.bound.textures[slot as usize] = (!resource.is_null()).then_some(resource);
            d.emit(
                &[(SVGA_3D_CMD_SETTEXTURESTATE, &[d.context, slot, 1, id])],
                &[],
            )
        })())
    }
}

pub(super) unsafe extern "system" fn transform(
    device: HANDLE,
    args: *const D3DDDIARG_SETTRANSFORM,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let args = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let kind = match args.TransformType as u32 {
                256 => 1,
                2 => 2,
                3 => 3,
                16..=23 => args.TransformType as u32 - 12,
                257..=259 => args.TransformType as u32 - 245,
                // Indexed palettes beyond WORLD3 are not reported.
                _ => return Ok(()),
            };
            let matrix: [u32; 16] = core::mem::transmute(args.Matrix);
            let mut words = vec![d.context, kind];
            words.extend(matrix);
            d.emit(&[(SVGA_3D_CMD_SETTRANSFORM, &words)], &[])
        })())
    }
}

pub(super) unsafe extern "system" fn viewport(
    device: HANDLE,
    args: *const D3DDDIARG_VIEWPORTINFO,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            d.bound.viewport = [a.X, a.Y, a.Width, a.Height];
            d.emit(
                &[(
                    SVGA_3D_CMD_SETVIEWPORT,
                    &[d.context, a.X, a.Y, a.Width, a.Height],
                )],
                &[],
            )
        })())
    }
}

pub(super) unsafe extern "system" fn depth_range(
    device: HANDLE,
    args: *const D3DDDIARG_ZRANGE,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            d.emit(
                &[(
                    SVGA_3D_CMD_SETZRANGE,
                    &[d.context, a.MinZ.to_bits(), a.MaxZ.to_bits()],
                )],
                &[],
            )
        })())
    }
}

fn color(c: D3DCOLORVALUE) -> [u32; 4] {
    [c.r, c.g, c.b, c.a].map(f32::to_bits)
}

pub(super) unsafe extern "system" fn material(
    device: HANDLE,
    args: *const D3DDDIARG_SETMATERIAL,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let m = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let mut words = vec![d.context, FRONT_BACK];
            for c in [m.Diffuse, m.Ambient, m.Specular, m.Emissive] {
                words.extend(color(c));
            }
            words.push(m.Power.to_bits());
            d.emit(&[(SVGA_3D_CMD_SETMATERIAL, &words)], &[])
        })())
    }
}

pub(super) unsafe extern "system" fn light(
    device: HANDLE,
    args: *const D3DDDIARG_SETLIGHT,
    data: *const D3DDDI_LIGHT,
) -> HRESULT {
    // SAFETY: As for SetRenderState; the light data accompanies data updates.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            match a.DataType as u32 {
                0 | 1 => d.emit(
                    &[(
                        SVGA_3D_CMD_SETLIGHTENABLED,
                        &[d.context, a.Index, u32::from(a.DataType == 0)],
                    )],
                    &[],
                ),
                2 => {
                    let l = data.as_ref().ok_or(THUFUR_INVALIDARG)?;
                    let kind = match l.Type as u32 {
                        1 => 1,
                        2 => 2,
                        3 => 4,
                        _ => return Err(THUFUR_INVALIDARG),
                    };
                    let mut words = vec![d.context, a.Index, kind, 1];
                    for c in [l.Diffuse, l.Specular, l.Ambient] {
                        words.extend(color(c));
                    }
                    let (p, v) = (l.Position, l.Direction);
                    words.extend([p.x, p.y, p.z, 1.0].map(f32::to_bits));
                    words.extend([v.x, v.y, v.z, 0.0].map(f32::to_bits));
                    words.extend(
                        [
                            l.Range,
                            l.Falloff,
                            l.Attenuation0,
                            l.Attenuation1,
                            l.Attenuation2,
                            l.Theta,
                            l.Phi,
                        ]
                        .map(f32::to_bits),
                    );
                    d.emit(&[(SVGA_3D_CMD_SETLIGHTDATA, &words)], &[])
                }
                _ => Err(THUFUR_INVALIDARG),
            }
        })())
    }
}

pub(super) extern "system" fn create_light(
    _device: HANDLE,
    _args: *const D3DDDIARG_CREATELIGHT,
) -> HRESULT {
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy_light(
    device: HANDLE,
    args: *const D3DDDIARG_DESTROYLIGHT,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            d.emit(
                &[(SVGA_3D_CMD_SETLIGHTENABLED, &[d.context, a.Index, 0])],
                &[],
            )
        })())
    }
}

pub(super) unsafe extern "system" fn clip_plane(
    device: HANDLE,
    args: *const D3DDDIARG_SETCLIPPLANE,
) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let mut words = vec![d.context, a.Index];
            words.extend(a.Plane.map(f32::to_bits));
            d.emit(&[(SVGA_3D_CMD_SETCLIPPLANE, &words)], &[])
        })())
    }
}

pub(super) unsafe extern "system" fn scissor(device: HANDLE, rect: *const RECT) -> HRESULT {
    // SAFETY: As for SetRenderState.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let r = rect.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let rect = [
                r.left.max(0) as u32,
                r.top.max(0) as u32,
                (r.right - r.left).max(0) as u32,
                (r.bottom - r.top).max(0) as u32,
            ];
            d.bound.scissor = rect;
            let mut words = vec![d.context];
            words.extend(rect);
            d.emit(&[(SVGA_3D_CMD_SETSCISSORRECT, &words)], &[])
        })())
    }
}

/// # Safety
/// The runtime retains the device and the resource while it is bound.
pub(super) unsafe fn bind_target(
    d: &Device,
    kind: u32,
    resource: Option<&Resource>,
    subresource: u32,
) -> Result<(), HRESULT> {
    let words = match resource {
        Some(r) => {
            let (face, level) = r.face_level(subresource)?;
            [d.context, kind, r.surface(), face, level]
        }
        None => [d.context, kind, INVALID, 0, 0],
    };
    // SAFETY: The bound allocation is the runtime's.
    unsafe { d.emit(&[(SVGA_3D_CMD_SETRENDERTARGET, &words)], &[]) }
}

pub(super) unsafe extern "system" fn render_target(
    device: HANDLE,
    args: *const D3DDDIARG_SETRENDERTARGET,
) -> HRESULT {
    // SAFETY: As for SetTexture.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let index = a.RenderTargetIndex as usize;
            if index >= d.bound.targets.len() {
                return Err(THUFUR_INVALIDARG);
            }
            let resource = a.hRenderTarget.cast::<Resource>().cast_const();
            bind_target(d, 2 + index as u32, resource.as_ref(), a.SubResourceIndex)?;
            d.bound.targets[index] = (!resource.is_null()).then_some(resource);
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn depth_stencil(
    device: HANDLE,
    args: *const D3DDDIARG_SETDEPTHSTENCIL,
) -> HRESULT {
    // SAFETY: As for SetTexture.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let resource = a.hZBuffer.cast::<Resource>().cast_const();
            let r = resource.as_ref();
            bind_target(d, 0, r, 0)?;
            // A depth format with stencil binds its stencil too.
            let stencil = r.filter(|r| matches!(r.svga_format(), 9 | 10 | 120));
            bind_target(d, 1, stencil, 0)?;
            d.bound.depth = (!resource.is_null()).then_some(resource);
            Ok(())
        })())
    }
}
