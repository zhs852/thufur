//! Filtered sampling: legacy texture units and DX resources through the
//! shared helpers, with depth comparison and tiled-resource feedback.
use super::failure;
use super::instructions::{source, write_status};
use crate::bytecode::*;
use crate::program::Program;
use std::fmt::Write;

pub(super) fn expression(
    p: &Program,
    i: Instruction,
    n: usize,
    text: &mut String,
) -> Result<String, Error> {
    use Opcode::*;
    let a = i.operands;
    let s1 = format!("s{n}_1");
    let s3 = format!("s{n}_3");
    let s4 = format!("s{n}_4");
    let sampler = a[2].index();
    let dx = p.dx.is_some();
    let resource_selected = if dx {
        Some(super::indexing::resource(p, i, n, text)?)
    } else {
        None
    };
    let selected = if dx {
        Some(super::bindings::sampler(
            p,
            i,
            n,
            text,
            resource_selected.as_ref().unwrap(),
        )?)
    } else {
        None
    };
    let unit = selected
        .as_ref()
        .map_or_else(|| sampler.to_string(), |s| s.unit.clone());
    let texture = if let Some(resource) = &resource_selected {
        resource.texture.clone()
    } else {
        format!("t{sampler}")
    };
    let sampling = if let Some(selected) = &selected {
        selected.sampling.clone()
    } else {
        format!("s{sampler}")
    };
    let coverage = if let Some(resource) = &resource_selected {
        resource.coverage.clone()
    } else {
        format!("coverage{sampler}")
    };
    let resource = resource_selected.as_ref().map_or_else(
        || super::bindings::resource_params(p, &sampler.to_string()),
        |r| r.params.clone(),
    );
    let params = super::bindings::sampler_state(p, &unit);
    let kind = resource_selected
        .as_ref()
        .map_or(p.sampler_types[sampler], |r| r.kind);
    let cube_layer = if kind == TEXTURE_CUBE_ARRAY {
        format!(", thufur_cube_base({s1}.w, {texture}.get_array_size())")
    } else {
        String::new()
    };
    let comparison = i.token & COMPARISON != 0;
    let lanes = if kind == 2 { "xy" } else { "xyz" };
    // 1D images are one texel high: V stays at the row center and
    // has no gradient; a 1D array layer moves from Y to Z.
    let one_dimensional = resource_selected
        .as_ref()
        .is_some_and(|r| r.one_dimensional);
    let axis = |value: &str| match (one_dimensional, kind) {
        (true, 5) if comparison => format!("float2(({value}).x, 0.0f)"),
        (true, 5) => format!("float3(({value}).x, 0.0f, 0.0f)"),
        (true, _) => format!("float2(({value}).x, 0.0f)"),
        _ if comparison && kind == 5 => format!("({value}).xy"),
        _ => format!("({value}).{lanes}"),
    };
    let coordinates = match (i.token >> 16) & 255 {
        _ if one_dimensional && kind == 5 => {
            format!("float3(({s1}).x, 0.5f, ({s1}).y)")
        }
        _ if one_dimensional => format!("float2(({s1}).x, 0.5f)"),
        0 | 2 => format!("({s1}).{lanes}"),
        1 => format!("(({s1}).{lanes} / ({s1}).w)"),
        _ => return Err(failure()),
    };
    let coordinates = if dx && kind == 2 && !comparison {
        format!("thufur_unnormalized({texture}, {coordinates}, {params}.shadow)")
    } else {
        coordinates
    };
    let level = if comparison {
        "0.0f".to_string()
    } else if i.count == 4 {
        format!("{s3}.x")
    } else {
        format!("({s1}).w")
    };
    let bias = if dx {
        format!("{params}.bias")
    } else {
        format!("thufur_params.lodBias[{}][{}]", sampler / 4, sampler % 4)
    };
    let state = if dx {
        format!("{params}.state")
    } else {
        format!("thufur_params.samplerState[{sampler}]")
    };
    let border = if let Some(selected) = &selected {
        selected.border.clone()
    } else {
        format!("thufur_params.borderColor[{sampler}]")
    };
    let minifying = if i.op == TexLdl {
        format!(", ({level} + {bias}) > 0.0f")
    } else {
        String::new()
    };
    // A level of detail clamp widens the gradients to reach it.
    let clamped = |dx: String, dy: String, text: &mut String| {
        let Some(low) = i.lod_clamp.filter(|_| matches!(kind, 2 | 5)) else {
            return Ok((dx, dy));
        };
        let low = source(p, low, false)?;
        writeln!(
            text,
            "float4 clamped{n} = thufur_lod_clamp({dx}, {dy}, float2({texture}.get_width(), {texture}.get_height()), ({low}).x);"
        )
        .unwrap();
        Ok((format!("clamped{n}.xy"), format!("clamped{n}.zw")))
    };
    let function;
    // An offset samples at an explicit level, from the gradients where the
    // instruction has them.
    let size = format!("float2({texture}.get_width(), {texture}.get_height())");
    let mut offset_level = format!("{level} + {bias}");
    let option = match i.op {
        TexLdl => {
            function = "thufur_sample_level";
            format!(", {level} + {bias}")
        }
        TexLdd => {
            function = "thufur_sample_gradient";
            let (dx, dy) = clamped(axis(&s3), axis(&s4), text)?;
            offset_level = format!("thufur_texture_lod(({dx}).xy, ({dy}).xy, {size}) + {bias}");
            format!(", {dx}, {dy}, {bias}")
        }
        _ => {
            let captured = super::gradients::read(p, i, 'x');
            // Implicit derivatives need one choice across the quad.
            function = if p.stage == Stage::Fragment
                && kind == 2
                && captured.is_none()
                && i.lod_clamp.is_none()
                && a[2].relative.is_none()
                && i.sampler_relative.is_none()
                && (i.token >> 16) & 255 != 2
            {
                "thufur_sample_implicit"
            } else {
                "thufur_sample_gradient"
            };
            let dx = captured.unwrap_or_else(|| super::derivative(p, &coordinates, 'x'));
            let dy = super::gradients::read(p, i, 'y')
                .unwrap_or_else(|| super::derivative(p, &coordinates, 'y'));
            let bias = if (i.token >> 16) & 255 == 2 {
                format!("{level} + {bias}")
            } else {
                bias.clone()
            };
            let (dx, dy) = clamped(axis(&dx), axis(&dy), text)?;
            offset_level = format!("thufur_texture_lod(({dx}).xy, ({dy}).xy, {size}) + {bias}");
            format!(", {dx}, {dy}, {bias}")
        }
    };
    let swizzle: String = (0..4)
        .map(|k| b"xyzw"[((a[2].swizzle() >> (2 * k)) & 3) as usize] as char)
        .collect();
    let (suffix, extra) = if kind == 5 {
        ("_array", String::new())
    } else if kind == 2 {
        ("", String::new())
    } else {
        (
            "_nd",
            if dx {
                format!(", {params}.addressW{cube_layer}")
            } else {
                format!(", thufur_params.addressW[{}][{}]", sampler / 4, sampler % 4)
            },
        )
    };
    let normal = if dx {
        format!("({resource}.flags & 4u) != 0u")
    } else {
        format!("(uint(thufur_params.sampling.w) & (1u << {sampler})) != 0")
    };
    if let Some(status) = i.status {
        // Comparison and one-dimensional sampling have no
        // sparse form, and reserved textures are 2D here.
        let at = match (kind, comparison || one_dimensional) {
            (2, false) => Some(coordinates.clone()),
            (5, false) => Some(format!("({coordinates}).xy, uint(rint(({coordinates}).z))")),
            _ => None,
        };
        let how = match i.op {
            TexLdl => format!(", level({level})"),
            TexLdd => format!(", gradient2d({}, {})", axis(&s3), axis(&s4)),
            _ if p.stage == Stage::Fragment => String::new(),
            _ if p.stage == Stage::Compute => format!(
                ", gradient2d({}, {})",
                super::derivative(p, &format!("({coordinates}).xy"), 'x'),
                super::derivative(p, &format!("({coordinates}).xy"), 'y')
            ),
            _ => ", level(0.0f)".to_string(),
        };
        write_status(
            status,
            at.map(|at| format!("{texture}.sparse_sample({sampling}, {at}{how}).resident()")),
            text,
        );
    }
    let value = if i.texel_offset != [0; 3] && !comparison {
        let [x, y, z] = i.texel_offset;
        format!(
            "thufur_reconstruct_normal(thufur_sample_level_offset<{x}, {y}, {z}>({texture}, {sampling}, {coverage}, {coordinates}, {offset_level}, {state}, {border}, {params}.shadow, float2({params}.minLod, {params}.maxLod), {params}.addressW), {normal})"
        )
    } else {
        format!(
            "thufur_reconstruct_normal({function}{suffix}({texture}, {sampling}, {coverage}, {coordinates}{option}, {state}, {border}{extra}), {normal})"
        )
    };
    let shadow = if dx {
        format!("({params}.shadow | {resource}.shadow)")
    } else {
        format!("thufur_params.shadow[{}][{}]", sampler / 4, sampler % 4)
    };
    let lod_clamp = if dx {
        format!("float2({params}.minLod, {params}.maxLod)")
    } else {
        format!("thufur_params.lodClamp[{sampler}]")
    };
    let filter = if i.op == TexLdl { "level" } else { "gradient" };
    let value = if comparison {
        // The DX sampler's function is in the shadow word.
        let (uv, mut layer) = if kind == 5 {
            (
                format!("({coordinates}).xy"),
                format!(
                    ", uint(clamp(isnan(({coordinates}).z) ? 0.0f : rint(({coordinates}).z), 0.0f, float({texture}.get_array_size() - 1)))"
                ),
            )
        } else {
            (coordinates.clone(), cube_layer)
        };
        let offset = if i.texel_offset != [0; 3] {
            if layer.is_empty() {
                layer = ", 0u".to_owned();
            }
            let [x, y, _] = i.texel_offset;
            format!(", int2({x}, {y})")
        } else {
            String::new()
        };
        if super::bindings::compares(p, &i, a[2].index())
            && super::bindings::compared(p, a[2].index())
        {
            format!(
                "thufur_shadow_compared(thufur_dx.compared{}, {sampling}, ({resource}.flags & 32u) != 0u && {params}.hardware != 0u, {texture}, {uv}{option}, {state}, {border}, {shadow}, ({s3}).x{minifying}, {lod_clamp})",
                a[2].index()
            )
        } else {
            format!(
                "thufur_shadow_{filter}({texture}, {uv}{option}, {state}, {border}, {shadow}, ({s3}).x{minifying}, {lod_clamp}{layer}{offset})"
            )
        }
    } else if dx {
        format!("thufur_sample_alpha({value}, ({resource}.flags & 2u) != 0u)")
    } else if p.raw_samplers & (1 << a[2].index()) != 0 {
        format!("float4(float3(({shadow} != 0u ? ({value}).g : ({value}).r)), 1.0f)")
    } else if kind == 2 {
        let reference = if (i.token >> 16) & 255 == 1 {
            format!("({s1}).z / ({s1}).w")
        } else {
            format!("({s1}).z")
        };
        format!(
            "({shadow} != 0u ? thufur_shadow_{filter}(t{sampler}, {coordinates}{option}, {state}, {border}, {shadow}, {reference}{minifying}, {lod_clamp}) : {value})"
        )
    } else {
        value
    };
    let unbound = if dx {
        "float4(0.0f)"
    } else {
        "float4(0.0f, 0.0f, 0.0f, 1.0f)"
    };
    let value = if dx {
        format!(
            "({} ? {value} : {unbound})",
            resource_selected.as_ref().unwrap().bound
        )
    } else if p.stage != Stage::Fragment {
        format!("(thufur_params.bound[{sampler}] ? {value} : {unbound})")
    } else {
        format!("((thufur_params.bound.x & (1u << {sampler})) != 0u ? {value} : {unbound})")
    };
    Ok(format!("{value}.{swizzle}"))
}
