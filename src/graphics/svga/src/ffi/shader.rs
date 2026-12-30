use thufur_shader::{metal, program, reflection, traditional, validate::validate};

use std::{mem::MaybeUninit, slice};

/// # Safety
/// Both pointers borrow aligned interface metadata from successful compilation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_link(
    vertex: *const thufur_shader::linkage::Interface,
    pixel: *const thufur_shader::linkage::Interface,
    comparisons: u32,
) -> bool {
    if vertex.is_null() || pixel.is_null() {
        return false;
    }
    // SAFETY: Initialized compiler metadata borrowed for this call.
    unsafe { (&*vertex).links(&*pixel, comparisons) }
}

/// # Safety
/// Both pointers borrow aligned interface metadata from successful compilation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_link_control_points(
    producer: *const thufur_shader::linkage::Interface,
    input: *const thufur_shader::linkage::Interface,
) -> bool {
    if producer.is_null() || input.is_null() {
        return false;
    }
    // SAFETY: Initialized compiler metadata borrowed for this call.
    unsafe { (&*producer).links_control_points(&*input) }
}

pub(crate) fn input(data: *const u8, bytes: usize) -> Option<*const [u8]> {
    if data.is_null() || bytes < 8 || bytes > isize::MAX as usize || !bytes.is_multiple_of(4) {
        return None;
    }
    Some(std::ptr::slice_from_raw_parts(data, bytes))
}

/// # Safety
/// data borrows bytes readable shader bytes. Metadata never establishes validity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_pixel_profile(data: *const u8, bytes: usize) -> u32 {
    // SAFETY: Checked borrowed input extent.
    input(data, bytes).map_or(0, |p| traditional::pixel_profile(unsafe { &*p }))
}

/// # Safety
/// source borrows mappings aligned initialized u32s; values borrows count
/// aligned float4s (may be null when count=0). literals is null or borrows
/// mappings float4s. output is writable aligned storage for mappings float4s,
/// disjoint from the inputs. Rejection preserves output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_pack_constants(
    source: *const u32,
    mappings: u32,
    values: *const [f32; 4],
    count: u32,
    literals: *const [f32; 4],
    output: *mut [f32; 4],
) -> bool {
    if source.is_null()
        || output.is_null()
        || mappings > 256
        || count > 256
        || (count != 0 && values.is_null())
    {
        return false;
    }
    // SAFETY: Bounded disjoint allocations; output may be uninitialized.
    let (source, values, literals, output) = unsafe {
        (
            slice::from_raw_parts(source, mappings as usize),
            if count == 0 {
                &[]
            } else {
                slice::from_raw_parts(values, count as usize)
            },
            if literals.is_null() {
                &[]
            } else {
                slice::from_raw_parts(literals, mappings as usize)
            },
            slice::from_raw_parts_mut(output.cast::<MaybeUninit<[f32; 4]>>(), mappings as usize),
        )
    };
    program::pack_constants(source, values, literals, output);
    true
}

/// # Safety
/// data borrows bytes shader bytes; output borrows capacity writable bytes,
/// disjoint from input. Failure preserves output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_samplers(
    data: *const u8,
    bytes: usize,
    stage: u32,
    sampler_types: u32,
    output: *mut u8,
    capacity: usize,
) -> usize {
    let Some(p) = input(data, bytes).filter(|_| !output.is_null()) else {
        return 0;
    };
    // SM4 declares resource dimensions independently of sampler state.
    // Runtime bindings must match those declarations; no bytecode rewriting is needed.
    // SAFETY: Checked borrowed input extent.
    let source = unsafe { &*p };
    if thufur_shader::dx::is_program(source) {
        if bytes > capacity
            || sampler_types != u32::MAX
            || thufur_shader::dx::parse(source, stage).is_err()
        {
            return 0;
        }
        // SAFETY: Bounded borrowed input and disjoint writable output.
        unsafe {
            std::ptr::copy_nonoverlapping(data, output, bytes);
        }
        return bytes;
    }
    // SAFETY: The caller supplies the checked borrowed input allocation.
    let Ok(tokens) = thufur_shader::legacy::sampling(unsafe { &*p }, stage, sampler_types) else {
        return 0;
    };
    if tokens.len() > capacity || validate(&tokens, stage).is_err() {
        return 0;
    }
    // SAFETY: Bounded disjoint output, which may be uninitialized.
    unsafe { std::ptr::copy_nonoverlapping(tokens.as_ptr(), output, tokens.len()) };
    tokens.len()
}

/// Generate owned, NUL-terminated MSL for the selected GS raster stream.
/// # Safety
/// Input borrows readable shader bytes; info is aligned, writable and disjoint.
/// Release the returned source with thufur_shader_metal_release.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_metal_stream(
    data: *const u8,
    bytes: usize,
    stage: u32,
    stream: u32,
    info: *mut reflection::Info,
) -> *mut std::ffi::c_char {
    if info.is_null() || !info.is_aligned() {
        return std::ptr::null_mut();
    }
    let Some(p) = input(data, bytes) else {
        return std::ptr::null_mut();
    };
    // SAFETY: The caller supplies the checked input span and disjoint metadata.
    let (text, metadata) = match metal::translate_stream(unsafe { &*p }, stage, stream) {
        Ok(result) => result,
        // The backend reports the rejection.
        Err(_) => return std::ptr::null_mut(),
    };
    let Ok(source) = std::ffi::CString::new(text) else {
        return std::ptr::null_mut();
    };
    // SAFETY: The metadata output is aligned, writable and disjoint.
    unsafe { info.write(metadata) };
    source.into_raw()
}

/// One entry point of generated MSL with what it reaches, owned and
/// NUL-terminated.
/// # Safety
/// Both arguments are NUL-terminated strings. Release the returned source
/// with thufur_shader_metal_release.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_metal_entry(
    source: *const std::ffi::c_char,
    entry: *const std::ffi::c_char,
) -> *mut std::ffi::c_char {
    if source.is_null() || entry.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: The caller supplies two NUL-terminated strings.
    let (source, entry) = unsafe {
        (
            std::ffi::CStr::from_ptr(source),
            std::ffi::CStr::from_ptr(entry),
        )
    };
    let (Ok(source), Ok(entry)) = (source.to_str(), entry.to_str()) else {
        return std::ptr::null_mut();
    };
    std::ffi::CString::new(metal::entry(source, entry))
        .map_or(std::ptr::null_mut(), std::ffi::CString::into_raw)
}

/// Release source returned by thufur_shader_metal_stream or
/// thufur_shader_metal_entry.
/// # Safety
/// source must be an unmodified live pointer returned by one of them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_shader_metal_release(source: *mut std::ffi::c_char) {
    if !source.is_null() {
        // SAFETY: Ownership is returned exactly once to the allocating Rust code.
        drop(unsafe { std::ffi::CString::from_raw(source) });
    }
}
