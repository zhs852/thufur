use crate::pixels;
use std::{mem::MaybeUninit, slice};

#[unsafe(no_mangle)]
pub extern "C" fn thufur_mip_native_unit(format: u32) -> u32 {
    pixels::mip_native_unit(format)
}

#[repr(C)]
pub struct ClearColor {
    pub rgba: [f32; 4],
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_clear_color(argb: u32, srgb: u32) -> ClearColor {
    ClearColor {
        rgba: pixels::clear_color(argb, srgb != 0),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_color_unit(format: u32) -> u32 {
    pixels::color_unit(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_texel_unit(format: u32) -> u32 {
    pixels::texel_unit(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_texel_type(format: u32) -> u32 {
    pixels::texel_type(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_texel_channels(format: u32) -> u32 {
    pixels::texel_channels(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_depth_unit(format: u32) -> u32 {
    pixels::depth::planes::unit(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_depth_storage_format(format: u32) -> u32 {
    pixels::depth::planes::storage_format(format)
}

/// # Safety
/// Source covers the tight raw image; output covers pitch*height writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_depth_native_pack(
    source: *const u8,
    output: *mut u8,
    pitch: usize,
    width: u32,
    height: u32,
    format: u32,
    stencil: u32,
) -> bool {
    let Some((raw, native)) =
        pixels::depth::planes::spans(width, height, format, pitch, stencil != 0)
            .filter(|_| !source.is_null() && !output.is_null() && stencil <= 1)
    else {
        return false;
    };
    // SAFETY: Validated extents cover disjoint borrowed spans.
    let (source, output) = unsafe {
        (
            slice::from_raw_parts(source, raw),
            slice::from_raw_parts_mut(output.cast::<MaybeUninit<u8>>(), native),
        )
    };
    pixels::depth::planes::pack(
        source,
        output,
        width as usize,
        height as usize,
        format,
        pitch,
        stencil != 0,
    );
    true
}

/// # Safety
/// Source covers initialized pitch*height bytes; output is an initialized raw image.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_depth_native_unpack(
    source: *const u8,
    output: *mut u8,
    pitch: usize,
    width: u32,
    height: u32,
    format: u32,
    stencil: u32,
) -> bool {
    let Some((raw, native)) =
        pixels::depth::planes::spans(width, height, format, pitch, stencil != 0)
            .filter(|_| !source.is_null() && !output.is_null() && stencil <= 1)
    else {
        return false;
    };
    // SAFETY: Validated extents cover disjoint initialized borrowed spans.
    let (source, output) = unsafe {
        (
            slice::from_raw_parts(source, native),
            slice::from_raw_parts_mut(output, raw),
        )
    };
    pixels::depth::planes::unpack(
        source,
        output,
        width as usize,
        height as usize,
        format,
        pitch,
        stencil != 0,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_texel_storage_unit(format: u32) -> u32 {
    pixels::texel_storage_unit(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_render_unit(format: u32) -> u32 {
    pixels::render_unit(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_render_scale(format: u32) -> u32 {
    pixels::render_scale(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_comparison_precision(format: u32) -> u32 {
    pixels::comparison_precision(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_srgb_unit(format: u32) -> u32 {
    pixels::srgb_unit(format)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_depth32_encode(word: u32) -> f32 {
    pixels::depth::encode(word)
}
#[unsafe(no_mangle)]
pub extern "C" fn thufur_depth32_quantize(value: f32, ceiling: u32) -> u32 {
    pixels::depth::quantize(value, ceiling != 0)
}

/// # Safety
/// Source rows contain width float32 codes; initialized words hold the original
/// raw depths. The bounded spans are disjoint; padding need not be initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_depth32_unpack(
    source: *const u8,
    stride: usize,
    width: u32,
    height: u32,
    words: *mut u32,
) -> bool {
    if source.is_null()
        || words.is_null()
        || !(1..=crate::mips::DIMENSION).contains(&width)
        || !(1..=crate::mips::DIMENSION).contains(&height)
        || stride < width as usize * 4
        || stride > isize::MAX as usize / height as usize
    {
        return false;
    }
    // SAFETY: The caller provides the initialized, aligned original words.
    let words = unsafe { slice::from_raw_parts_mut(words, width as usize * height as usize) };
    for commit in [false, true] {
        for (y, words) in words.chunks_exact_mut(width as usize).enumerate() {
            // SAFETY: Borrow only initialized codes, never row padding.
            let row = unsafe { slice::from_raw_parts(source.add(y * stride), width as usize * 4) };
            for (code, word) in row.as_chunks::<4>().0.iter().zip(words) {
                let Some(value) = pixels::depth::merge(u32::from_le_bytes(*code), *word) else {
                    return false;
                };
                if commit {
                    *word = value;
                }
            }
        }
    }
    true
}

/// # Safety
/// pixels covers bytes initialized, exclusively writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_pixels_native16(
    pixels: *mut u8,
    bytes: usize,
    format: u32,
    upload: u32,
) -> bool {
    if pixels.is_null()
        || !bytes.is_multiple_of(2)
        || bytes > 2 * crate::mips::DIMENSION as usize * crate::mips::DIMENSION as usize
        || !matches!(format, 4 | 6)
        || upload > 1
    {
        return false;
    }
    // SAFETY: The caller provides the checked writable span.
    pixels::native16(
        unsafe { slice::from_raw_parts_mut(pixels, bytes) },
        format,
        upload != 0,
    );
    true
}

/// # Safety
/// source covers texels*texel_unit(format) initialized bytes; output covers texels
/// disjoint writable aligned four-component records of 32-bit native values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_texel_expand(
    source: *const u8,
    texels: u32,
    format: u32,
    output: *mut std::ffi::c_void,
) -> bool {
    let unit = pixels::texel_unit(format);
    if source.is_null()
        || output.is_null()
        || unit == 0
        || !(1..=crate::mips::DIMENSION * crate::mips::DIMENSION).contains(&texels)
    {
        return false;
    }
    // SAFETY: The checked extents cover the disjoint borrowed spans.
    let (source, output) = unsafe {
        (
            slice::from_raw_parts(source, texels as usize * unit as usize),
            slice::from_raw_parts_mut(output.cast::<MaybeUninit<[u32; 4]>>(), texels as usize),
        )
    };
    pixels::texel_expand(source, format, output);
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_compressed_unit(format: u32) -> u32 {
    pixels::compressed::unit(format).unwrap_or(0)
}

/// # Safety
/// source covers stride*height bytes; only width*(bits == 16 ? 2 : 4) bytes need be
/// initialized. Output borrows width*height aligned writable u32 values,
/// disjoint from source. Source may be unaligned, output may be uninitialized.
/// Invalid dimensions/stride preserve output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_depth_unpack(
    source: *const u8,
    stride: usize,
    width: u32,
    height: u32,
    bits: u32,
    output: *mut u32,
) -> bool {
    if source.is_null()
        || output.is_null()
        || !(1..=crate::mips::DIMENSION).contains(&width)
        || !(1..=crate::mips::DIMENSION).contains(&height)
        || !matches!(bits, 15 | 16 | 24)
        || stride < width as usize * if bits == 16 { 2 } else { 4 }
        || stride > isize::MAX as usize / height as usize
    {
        return false;
    }
    // SAFETY: Bounded, disjoint output may be uninitialized. Each input borrow
    // covers only initialized depth pixels; padding is never read or referenced.
    unsafe {
        let output = slice::from_raw_parts_mut(
            output.cast::<MaybeUninit<u32>>(),
            width as usize * height as usize,
        );
        for (y, output) in output.chunks_exact_mut(width as usize).enumerate() {
            let row = slice::from_raw_parts(
                source.add(y * stride),
                width as usize * if bits == 16 { 2 } else { 4 },
            );
            pixels::depth_unpack(row, output, bits);
        }
    }
    true
}

/// # Safety
/// source borrows width*height aligned readable u32 values. Output borrows
/// stride*height writable bytes, disjoint from source; padding is untouched.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_depth_pack(
    source: *const u32,
    output: *mut u8,
    stride: usize,
    width: u32,
    height: u32,
    bits: u32,
) -> bool {
    if source.is_null()
        || output.is_null()
        || !(1..=crate::mips::DIMENSION).contains(&width)
        || !(1..=crate::mips::DIMENSION).contains(&height)
        || !matches!(bits, 15 | 16 | 24 | 32)
        || stride < width as usize * if bits == 16 { 2 } else { 4 }
        || stride > isize::MAX as usize / height as usize
    {
        return false;
    }
    // SAFETY: Checked extents bound disjoint input and potentially uninitialized output.
    let (source, output) = unsafe {
        (
            slice::from_raw_parts(source, width as usize * height as usize),
            slice::from_raw_parts_mut(output.cast::<MaybeUninit<u8>>(), stride * height as usize),
        )
    };
    pixels::depth_pack(source, output, width as usize, stride, bits)
}

/// # Safety
/// `pixels` borrows `bytes` writable, exclusively owned bytes for this call.
/// Invalid lengths and null pointers return zero without touching the buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_pixels_opaque(pixels: *mut u8, bytes: usize) -> bool {
    if pixels.is_null() || bytes > isize::MAX as usize || !bytes.is_multiple_of(4) {
        return false;
    }
    // SAFETY: The caller grants exclusive writable storage; RGB need not be
    // initialized because the safe kernel only writes alpha through MaybeUninit.
    let pixels = unsafe { slice::from_raw_parts_mut(pixels.cast::<MaybeUninit<u8>>(), bytes) };
    pixels::opaque(pixels);
    true
}

/// # Safety
/// Input and output each lend one complete float4; output is disjoint and writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_sampler_border(
    format: u32,
    input: *const [f32; 4],
    output: *mut [f32; 4],
) -> bool {
    // SAFETY: The caller lends one complete readable color.
    let Some(value) = (unsafe { input.as_ref() }).filter(|_| !output.is_null()) else {
        return false;
    };
    let Some(color) = pixels::sampler_border(*value, format) else {
        return false;
    };
    // SAFETY: The complete output is writable and disjoint.
    unsafe { output.write(color) };
    true
}
