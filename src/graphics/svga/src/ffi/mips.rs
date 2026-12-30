use crate::mips::{self};

#[unsafe(no_mangle)]
pub extern "C" fn thufur_mip_transfer_tile(
    width: u32,
    height: u32,
    depth: u32,
    unit: u32,
    alignment: u32,
    index: u32,
) -> mips::tile::TransferTile {
    mips::tile::transfer_tile([width, height, depth], unit, alignment, index).unwrap_or_default()
}

/// # Safety
/// output borrows aligned writable tile storage; rejection preserves it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_mip_tile(
    width: u32,
    height: u32,
    unit: u32,
    filter: u32,
    y: u32,
    output: *mut mips::tile::Tile,
) -> bool {
    let Some(tile) = mips::tile::tile(width, height, unit, filter, y).filter(|_| !output.is_null())
    else {
        return false;
    };
    // SAFETY: The caller supplies disjoint aligned writable tile storage.
    unsafe { output.write(tile) };
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_texture_size(
    width: u32,
    height: u32,
    depth: u32,
    kind: u32,
    levels: u32,
    unit: u32,
) -> u64 {
    mips::TextureKind::try_from(kind)
        .ok()
        .and_then(|kind| mips::texture_size(width, height, depth, kind, levels, unit))
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_compressed_texture_size(
    width: u32,
    height: u32,
    depth: u32,
    kind: u32,
    levels: u32,
    format: u32,
) -> u64 {
    mips::TextureKind::try_from(kind)
        .ok()
        .and_then(|kind| mips::compressed_texture_size(width, height, depth, kind, levels, format))
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_depth_texture_size(
    width: u32,
    height: u32,
    depth: u32,
    kind: u32,
    format: u32,
    levels: u32,
) -> u64 {
    mips::TextureKind::try_from(kind)
        .ok()
        .and_then(|kind| mips::depth_texture_size(width, height, depth, kind, format, levels))
        .unwrap_or(0)
}

/// # Safety
/// output is aligned writable Image storage. Failure preserves it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_mip_image(
    width: u32,
    height: u32,
    depth: u32,
    levels: u32,
    subresource: u32,
    faces: u32,
    unit: u32,
    planar: u32,
    pitch: u32,
    align16: u32,
    output: *mut mips::Image,
) -> bool {
    if output.is_null() || align16 > 1 {
        return false;
    }
    let Some(image) = mips::image(
        [width, height, depth],
        levels,
        subresource,
        faces,
        unit,
        [planar, pitch],
        align16 != 0,
    ) else {
        return false;
    };
    // SAFETY: The caller supplies disjoint aligned writable output.
    unsafe { output.write(image) };
    true
}
