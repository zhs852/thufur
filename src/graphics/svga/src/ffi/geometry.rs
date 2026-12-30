use crate::geometry;
use std::slice;

/// # Safety
/// vertices borrows 2*stride+4 aligned readable floats. Degenerate/nonfinite
/// geometry or invalid viewport/scale returns zero; no output is mutated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_polygon_depth_slope(
    vertices: *const f32,
    stride: u32,
    width: u32,
    height: u32,
    scale: f64,
) -> f32 {
    if vertices.is_null() || !(4..=256).contains(&stride) {
        return 0.;
    }
    let stride = stride as usize;
    // SAFETY: The caller owns the bounded strided triangle described above.
    let vertices = unsafe { slice::from_raw_parts(vertices, 2 * stride + 4) };
    geometry::depth_slope(
        std::array::from_fn(|i| vertices[i * stride..i * stride + 4].try_into().unwrap()),
        width,
        height,
        scale,
    )
}

/// # Safety
/// output borrows count*stride initialized writable floats. offsets/wrap borrow
/// 16 float component maps/masks; nonnull points borrows count/3 flags. All disjoint.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_geometry_wrap(
    output: *mut f32,
    count: u32,
    stride: u32,
    offsets: *const [[u32; 4]; 16],
    wrap: *const [u32; 16],
    points: *const u8,
) -> bool {
    if output.is_null()
        || offsets.is_null()
        || wrap.is_null()
        || !(3..=crate::draw::VERTICES).contains(&count)
        || !count.is_multiple_of(3)
        || !(4..=256).contains(&stride)
    {
        return false;
    }
    // SAFETY: Checked extents and disjoint initialized allocations borrowed for this call.
    let (output, offsets, wrap, points) = unsafe {
        (
            slice::from_raw_parts_mut(output, count as usize * stride as usize),
            &*offsets,
            &*wrap,
            if points.is_null() {
                &[]
            } else {
                slice::from_raw_parts(points, count as usize / 3)
            },
        )
    };
    geometry::wrap_coordinates(output, stride as usize, offsets, wrap, points)
}

#[repr(C)]
pub struct ExpansionResult {
    pub(super) reason: *const std::ffi::c_char,
    pub(super) plan: geometry::expansion::Plan,
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_geometry_expansion(input: geometry::expansion::Input) -> ExpansionResult {
    match geometry::expansion::plan(input) {
        Ok(plan) => ExpansionResult {
            reason: std::ptr::null(),
            plan,
        },
        Err(reason) => ExpansionResult {
            reason: reason.as_ptr(),
            plan: Default::default(),
        },
    }
}

#[repr(C)]
pub struct LegacyExpansionResult {
    pub(super) reason: *const std::ffi::c_char,
    pub(super) count: u32,
    pub(super) bytes: u64,
}
#[unsafe(no_mangle)]
pub extern "C" fn thufur_geometry_legacy(
    p: geometry::expansion::Plan,
    stride: u32,
) -> LegacyExpansionResult {
    match geometry::expansion::legacy(p, stride) {
        Ok((count, bytes)) => LegacyExpansionResult {
            reason: std::ptr::null(),
            count,
            bytes,
        },
        Err(reason) => LegacyExpansionResult {
            reason: reason.as_ptr(),
            count: 0,
            bytes: 0,
        },
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_patch_topology(topology: u32) -> geometry::tessellation::Patch {
    geometry::tessellation::patch(topology)
}
