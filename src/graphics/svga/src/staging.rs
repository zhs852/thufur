//! Safe wrappers over the uninitialized-staging kernels, which only ever write initialized bytes.
use crate::{
    memory::{self, Range},
    mips::DIMENSION,
    pixels,
    transfer::{self, CopyStorage, Layout, Plan, ScreenPlan, Stretch},
    vertex::{self, Batch, Report},
};
use std::{ffi::CStr, mem::MaybeUninit};

fn output(bytes: &mut [u8]) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `MaybeUninit<u8>` has the layout of `u8`, and the kernels here
    // write only initialized bytes, so the buffer stays initialized.
    unsafe { &mut *(std::ptr::from_mut(bytes) as *mut [MaybeUninit<u8>]) }
}

fn input(bytes: &[u8]) -> &[MaybeUninit<u8>] {
    // SAFETY: Initialized bytes are valid `MaybeUninit<u8>`, which reading
    // through a shared reference cannot change.
    unsafe { &*(std::ptr::from_ref(bytes) as *const [MaybeUninit<u8>]) }
}

pub fn copy_rows(
    source: &[u8],
    target: &mut [u8],
    plan: &Plan,
    count: usize,
    storage: CopyStorage,
    opaque: bool,
) -> Result<(), &'static CStr> {
    transfer::copy_rows(input(source), output(target), plan, count, storage, opaque)
}

pub fn screen_blit(
    source: &[u8],
    target: &mut [u8],
    layout: &Layout,
    plan: &ScreenPlan,
) -> Result<(), &'static CStr> {
    transfer::screen_blit(source, output(target), layout, plan)
}

pub fn opaque(pixels: &mut [u8]) {
    pixels::opaque(output(pixels));
}

pub fn stretch_raw(
    source: &[u8],
    target: &mut [u8],
    from: &Layout,
    to: &Layout,
    blit: &Stretch,
) -> Result<(), &'static CStr> {
    transfer::stretch_raw(source, output(target), from, to, blit)
}

fn extent(width: u32, height: u32) -> bool {
    (1..=DIMENSION).contains(&width) && (1..=DIMENSION).contains(&height)
}

pub fn depth16_unpack(pixels: &[u8], width: u32, height: u32) -> Option<Vec<u32>> {
    let (width, height) = (width as usize, height as usize);
    let texels = width * height;
    let rows = pixels
        .get(..texels * 2)
        .filter(|_| extent(width as u32, height as u32))?;
    let mut words = Vec::new();
    words.try_reserve_exact(texels).ok()?;
    let staging = &mut words.spare_capacity_mut()[..texels];
    for (row, output) in rows
        .chunks_exact(width * 2)
        .zip(staging.chunks_exact_mut(width))
    {
        pixels::depth_unpack(row, output, 16);
    }
    // SAFETY: Each of the `height` rows filled `width` words.
    unsafe { words.set_len(texels) };
    Some(words)
}

pub fn depth16_pack(words: &[u32], pixels: &mut [u8], width: u32, height: u32) -> bool {
    let (width, height) = (width as usize, height as usize);
    let (Some(words), Some(pixels)) = (
        words.get(..width * height),
        pixels.get_mut(..width * height * 2),
    ) else {
        return false;
    };
    extent(width as u32, height as u32)
        && pixels::depth_pack(words, output(pixels), width, width * 2, 16)
}

pub(crate) fn mip_extent(size: [u32; 3], format: u32, filter: u32) -> Option<(usize, usize)> {
    let compressed = pixels::compressed::unit(format);
    let unit = compressed.unwrap_or_else(|| pixels::color_unit(format));
    let [width, height, depth] = size;
    let valid = unit != 0
        && matches!(filter, 1 | 2)
        && (1..=DIMENSION).contains(&width)
        && (1..=DIMENSION).contains(&height)
        && (1..=256).contains(&depth)
        && (depth == 1 || width <= 256 && height <= 256);
    let block = if compressed.is_some() { 4 } else { 1 };
    let bytes = |[w, h, d]: [usize; 3]| w.div_ceil(block) * h.div_ceil(block) * d * unit as usize;
    let size = size.map(|v| v as usize);
    valid.then(|| (bytes(size), bytes(size.map(|v| (v / 2).max(1)))))
}

pub fn texel_mip(source: &[u8], mip: &mut [u8], size: [u32; 3], format: u32, filter: u32) -> bool {
    let Some((input, bytes)) = mip_extent(size, format, filter) else {
        return false;
    };
    let (Some(source), Some(mip)) = (source.get(..input), mip.get_mut(..bytes)) else {
        return false;
    };
    transfer::mip(
        source,
        output(mip),
        size.map(|v| v as usize),
        format,
        filter == 2,
    )
    .is_ok()
}

pub fn copy_convert(
    words: &[u32],
    source: &[u8],
    target: &mut [u8],
    from: &Layout,
    to: &Layout,
) -> Result<(), &'static CStr> {
    transfer::copy_convert(words, source, output(target), from, to)
}

fn vectors(data: &mut [[f32; 4]]) -> &mut [MaybeUninit<[f32; 4]>] {
    // SAFETY: As for `output`: the vertex kernels write only initialized
    // vectors.
    unsafe { &mut *(std::ptr::from_mut(data) as *mut [MaybeUninit<[f32; 4]>]) }
}

pub fn expand_vertices(
    batch: &Batch<'_>,
    attributes: &mut [[f32; 4]],
    points: &mut [[f32; 4]],
    report: &mut Report,
) -> Result<(), &'static CStr> {
    vertex::expand(batch, vectors(attributes), vectors(points), report)
}

pub fn gmr_ranges(
    base: u32,
    capacity: usize,
    read: impl FnMut(u64, &mut [u8]) -> bool,
) -> Result<(Vec<Range>, u64), &'static CStr> {
    let mut ranges = Vec::with_capacity(capacity);
    let (count, bytes) = memory::gmr(base, &mut ranges.spare_capacity_mut()[..capacity], read)?;
    // SAFETY: The walk initialized the first `count` ranges.
    unsafe { ranges.set_len(count) };
    Ok((ranges, bytes))
}

pub fn mob_ranges(
    base: u64,
    bytes: u32,
    format: u32,
    capacity: usize,
    read: impl FnMut(u64, &mut [u8]) -> bool,
) -> Option<Vec<Range>> {
    let mut ranges = Vec::new();
    ranges.try_reserve_exact(capacity).ok()?;
    let (count, _) = memory::mob(
        base,
        bytes,
        format,
        &mut ranges.spare_capacity_mut()[..capacity],
        read,
    )?;
    // SAFETY: The walk initialized the first `count` ranges.
    unsafe { ranges.set_len(count) };
    Some(ranges)
}

pub fn remap_ranges(
    words: &[u32],
    stride: usize,
    single: bool,
    pages: usize,
) -> Option<Vec<Range>> {
    let mut ranges = Vec::new();
    ranges.try_reserve_exact(pages).ok()?;
    if !memory::remap(
        words,
        stride,
        single,
        &mut ranges.spare_capacity_mut()[..pages],
    ) {
        return None;
    }
    // SAFETY: A successful remap initializes every page's range.
    unsafe { ranges.set_len(pages) };
    Some(ranges)
}

pub fn gmrfb_pixels(source: &[u8], target: &mut [u8], format: u32, readback: bool) -> bool {
    let unit = match format {
        0x1820 => 4,
        0x1818 => 3,
        0x1010 | 0x0f10 => 2,
        _ => return false,
    };
    let (from, to) = if readback { (4, unit) } else { (unit, 4) };
    let texels = source.len() / from;
    if texels > (crate::screen::DIMENSION * crate::screen::DIMENSION) as usize
        || target.len() < texels * to
    {
        return false;
    }
    pixels::gmrfb(
        &source[..texels * from],
        output(&mut target[..texels * to]),
        format,
        readback,
    );
    true
}
