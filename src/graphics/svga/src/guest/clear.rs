//! UAV clears validate the whole view before the adapter submits a GPU fill.
use super::{buffer_view, device_storage_format, resources::words};
use std::ffi::CStr;
use thufur_driver_protocol::allocation::resource::{
    BIND_UAV, TypedUavFormat, UavComponent, VOLUME, copy_compatible, typed_uav_format, uav_cast,
};
use thufur_shader::dx::Counter;

#[repr(C)]
pub struct UavClear {
    pub level: u32,
    pub first: u32,
    pub count: u32,
    pub buffer: u32,
    pub pixel: [u8; 16],
    pub unit: u32,
}

pub fn uav_clear(
    surface: &[u8; 64],
    view: &[u8; 32],
    values: [u32; 4],
    floating: bool,
) -> Result<UavClear, &'static CStr> {
    let (s, v): ([u32; 16], [u32; 8]) = (words(surface), words(view));
    let flags = u64::from(s[1]) | u64::from(s[11]) << 32;
    let typed = typed_uav_format(v[1]);
    if flags & BIND_UAV == 0 || v[6..] != [0, 0] || floating && typed.is_none() {
        return Err(c"invalid UAV clear resource, flags or float format");
    }
    let mut plan = UavClear {
        level: 0,
        first: 0,
        count: 0,
        buffer: u32::from(v[2] == 1),
        pixel: [0; 16],
        unit: 4,
    };
    if let Some(format) = typed {
        plan.unit = format.bytes();
        plan.pixel = match (floating, format.component) {
            (true, UavComponent::Uint | UavComponent::Sint) => {
                format.clear_uint(integral(format, values.map(f32::from_bits)))
            }
            (true, _) => {
                crate::pixels::color_bits(values.map(f32::from_bits), device_storage_format(v[1]))
            }
            (false, _) => format.clear_uint(values),
        };
    } else {
        plan.pixel[..4].copy_from_slice(&values[0].to_le_bytes());
    }
    if v[2] == 1 {
        let (stride, typed, counter) = match v[1] {
            0 => (
                s[12] >> 16,
                0,
                match v[5] {
                    0 => Counter::None,
                    2 => Counter::Append,
                    4 => Counter::Ordered,
                    _ => return Err(c"invalid structured UAV clear flags"),
                },
            ),
            75 => (0, 0, Counter::None),
            _ if typed.is_some() => (0, typed.unwrap().shader_return(), Counter::None),
            _ => return Err(c"unsupported typed UAV clear format"),
        };
        let range = buffer_view(surface, view, stride, typed, counter, true)?;
        plan.first = range[0] / plan.unit;
        plan.count = range[1] / plan.unit;
    } else {
        let volume = u64::from(s[1]) & VOLUME != 0;
        if !(2..=4).contains(&v[2])
            || typed.is_none()
            || s[0] == 37
            || s[3] > 1
            || (v[2] == 4) != volume
            || !(copy_compatible(device_storage_format(s[0]), device_storage_format(v[1]))
                || uav_cast(s[0], v[1]))
            || v[3] >= s[2]
            || v[3] >= 32
            || (v[2] == 2 && (s[6] != 1 || s[7] != 1))
        {
            return Err(c"UAV clear image format, dimension or mip is unavailable");
        }
        let layers = if volume {
            (s[7] >> v[3]).max(1)
        } else {
            s[9].max(if s[1] & 1 != 0 { 6 } else { 1 })
        };
        if v[5] == 0 || v[4] >= layers || v[5] > layers - v[4] {
            return Err(c"UAV clear layer or W-slice range is outside its image");
        }
        plan.level = v[3];
        plan.first = v[4];
        plan.count = v[5];
    }
    Ok(plan)
}

/// D3D12's float clear of an integer view: each value rounds toward zero and
/// clamps to its component's range, NaN reading as zero.
fn integral(format: TypedUavFormat, values: [f32; 4]) -> [u32; 4] {
    let signed = format.component == UavComponent::Sint;
    std::array::from_fn(|i| {
        let bits = i32::from(format.bits[i]).clamp(1, 32);
        let (low, high) = if signed {
            (-(2f64.powi(bits - 1)), 2f64.powi(bits - 1) - 1.0)
        } else {
            (0.0, 2f64.powi(bits) - 1.0)
        };
        let value = f64::from(values[i]);
        let value = if value.is_nan() {
            0.0
        } else {
            value.trunc().clamp(low, high)
        };
        if signed {
            value as i32 as u32
        } else {
            value as u32
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A surface and view as the guest defines them: `format`'s 4x4 image
    /// with BIND_UAV and a 2D view of `view_format`'s first mip and layer.
    fn defined(format: u32, view_format: u32) -> ([u8; 64], [u8; 32]) {
        let mut surface = [0u32; 16];
        surface[0] = format;
        surface[1] = BIND_UAV as u32;
        surface[11] = (BIND_UAV >> 32) as u32;
        surface[2] = 1;
        surface[3] = 1;
        [surface[5], surface[6], surface[7]] = [4, 4, 1];
        let view = [0, view_format, 3, 0, 0, 1, 0, 0];
        let bytes = |w: &[u32]| w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
        (
            bytes(&surface).try_into().unwrap(),
            bytes(&view).try_into().unwrap(),
        )
    }

    /// Godot clears its R32_FLOAT images through an R32_UINT view with
    /// float values, which D3D12 converts to integers.
    #[test]
    fn float_clears_of_integer_views_convert() {
        let (surface, view) = defined(34, 77);
        let values = [7.9f32, 0.0, 0.0, 1.0].map(f32::to_bits);
        let plan = uav_clear(&surface, &view, values, true).unwrap();
        assert_eq!(plan.pixel[..4], 7u32.to_le_bytes());
        let sint8 = typed_uav_format(71).unwrap();
        let values = [-300.0, f32::NAN, 2.5, f32::INFINITY];
        assert_eq!(integral(sint8, values), [-128i32 as u32, 0, 2, 127]);
    }
}
