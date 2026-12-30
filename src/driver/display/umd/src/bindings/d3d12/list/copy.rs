use super::super::super::{format, raw::*};
use super::super::resource::Resource;
use super::{List, list, resource_of, split};
use crate::protocol::{
    registers as ext,
    svga3d::{SVGA_3D_CMD_DX_PRED_COPY_REGION, SVGA_3D_CMD_DX_RESOLVE_COPY},
};

impl List {
    fn copy_bytes(&mut self, to: u64, from: u64, bytes: u64) {
        let [a, b] = split(to);
        let [c, d] = split(from);
        let [e, f] = split(bytes);
        self.add(ext::D12_COPY_BUFFER, &[a, b, c, d, e, f]);
    }
}

pub(in super::super) unsafe extern "system" fn copy_buffer(
    t: D3D12DDI_HCOMMANDLIST,
    to: D3D12DDIARG_BUFFER_PLACEMENT,
    from: D3D12DDIARG_BUFFER_PLACEMENT,
    bytes: u64,
) {
    let (to, to_offset) = resource_of(&to);
    let (from, from_offset) = resource_of(&from);
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.copy_bytes(to.va + to_offset, from.va + from_offset, bytes);
}

type Pitched = D3D12DDIARG_PHYSICAL_SUBRESOURCE_PITCHED_LAYOUT;

unsafe fn pitched(layout: &D3D12DDIARG_PLACED_RESOURCE) -> &Pitched {
    // SAFETY: The caller checked the layout's kind; the runtime owns it.
    unsafe { &*layout.pLayout.cast::<Pitched>() }
}

fn address(base: u64, p: &Pitched, [x, y, z]: [u32; 3]) -> [u32; 2] {
    let block = format::block_extent(p.Format);
    let offset = u64::from(z) * u64::from(p.SlicePitch)
        + u64::from(y / block) * u64::from(p.Pitch)
        + u64::from(x / block) * u64::from(format::block_bytes(p.Format).unwrap_or(4));
    split(base + offset)
}

fn mip_extent(r: &Resource, mip: u32) -> [u32; 3] {
    let extent = |size: u32| (size >> mip).max(1);
    let depth = if r.kind == 4 { extent(r.depth) } else { 1 };
    [extent(r.width), extent(r.height), depth]
}

pub(in super::super) unsafe extern "system" fn copy_texture(
    t: D3D12DDI_HCOMMANDLIST,
    to: *const D3D12DDIARG_BUFFER_PLACEMENT,
    to_layout: D3D12DDIARG_PLACED_RESOURCE,
    x: u32,
    y: u32,
    z: u32,
    from: *const D3D12DDIARG_BUFFER_PLACEMENT,
    from_layout: D3D12DDIARG_PLACED_RESOURCE,
    source_box: *const D3D12DDI_BOX,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(t) };
    let subresource = D3D12DDI_RESOURCE_LAYOUT_D3D12DDI_RL_SELECT_SUBRESOURCE;
    // SAFETY: The runtime owns the placements, layouts and box.
    unsafe {
        let (to, to_offset) = resource_of(&*to);
        let (from, from_offset) = resource_of(&*from);
        let region = |extent| match source_box.as_ref() {
            Some(b) => (
                [b.Left as u32, b.Top as u32, b.Front as u32],
                [
                    (b.Right - b.Left) as u32,
                    (b.Bottom - b.Top) as u32,
                    (b.Back - b.Front) as u32,
                ],
            ),
            None => ([0; 3], extent),
        };
        match (
            to_layout.Layout == subresource,
            from_layout.Layout == subresource,
        ) {
            (true, true) => {
                let (mip, ..) = from.subresource(from_offset as u32);
                // The device numbers a texture's subresources without planes
                // and copies a depth-stencil texel whole, as a whole resource
                // copies, so either plane's copy moves both.
                let texel = |r: &Resource, index: u32| {
                    let (mip, layer, _) = r.subresource(index);
                    mip + layer * r.mips
                };
                let ([left, top, front], [width, height, depth]) = region(mip_extent(from, mip));
                l.add(
                    SVGA_3D_CMD_DX_PRED_COPY_REGION,
                    &[
                        to.surface,
                        texel(to, to_offset as u32),
                        from.surface,
                        texel(from, from_offset as u32),
                        x,
                        y,
                        z,
                        width,
                        height,
                        depth,
                        left,
                        top,
                        front,
                    ],
                );
            }
            (true, false) => {
                let p = pitched(&from_layout);
                let block = format::block_extent(p.Format);
                let (origin, [width, height, depth]) = region([
                    p.PhysicalWidth * block,
                    p.PhysicalHeight * block,
                    p.PhysicalDepth,
                ]);
                let (mip, layer, plane) = to.subresource(to_offset as u32);
                let [low, high] = address(from.va + from_offset, p, origin);
                l.add(
                    ext::D12_COPY_IMAGE,
                    &[
                        to.surface,
                        plane,
                        layer,
                        mip,
                        x,
                        y,
                        z,
                        width,
                        height,
                        depth,
                        low,
                        high,
                        p.Pitch,
                        p.SlicePitch,
                        1,
                    ],
                );
            }
            (false, true) => {
                let p = pitched(&to_layout);
                let (mip, layer, plane) = from.subresource(from_offset as u32);
                let ([left, top, front], [width, height, depth]) = region(mip_extent(from, mip));
                let [low, high] = address(to.va + to_offset, p, [x, y, z]);
                l.add(
                    ext::D12_COPY_IMAGE,
                    &[
                        from.surface,
                        plane,
                        layer,
                        mip,
                        left,
                        top,
                        front,
                        width,
                        height,
                        depth,
                        low,
                        high,
                        p.Pitch,
                        p.SlicePitch,
                        0,
                    ],
                );
            }
            (false, false) => {}
        }
    }
}

/// Packed levels lie one after another under their first tile, the only one
/// that holds anything here.
pub(in super::super) unsafe extern "system" fn copy_tiles(
    t: D3D12DDI_HCOMMANDLIST,
    resource: D3D12DDI_HRESOURCE,
    start: *const D3D12DDI_TILED_RESOURCE_COORDINATE,
    size: *const D3D12DDI_TILE_REGION_SIZE,
    buffer: D3D12DDI_HRESOURCE,
    offset: u64,
    flags: D3D12DDI_TILE_COPY_FLAGS,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(t) };
    let to_tiles = flags
        & D3D12DDI_TILE_COPY_FLAGS_D3D12DDI_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE
        != 0;
    // SAFETY: The runtime retains what this names.
    unsafe {
        let r = &*resource.pDrvPrivate.cast::<Resource>();
        let linear = (*buffer.pDrvPrivate.cast::<Resource>()).va + offset;
        let pages = super::super::queue::region_pages(r, 1, start, size);
        for (at, &page) in pages.iter().enumerate() {
            let there = linear + at as u64 * ext::PAGE_BYTES;
            if r.is_buffer() {
                let here = r.va + page * ext::PAGE_BYTES;
                let (to, from) = if to_tiles {
                    (here, there)
                } else {
                    (there, here)
                };
                l.copy_bytes(to, from, ext::PAGE_BYTES);
                continue;
            }
            let Some(tile) = r.tiling.tile(page) else {
                continue;
            };
            let bytes = format::block_bytes(r.dxgi).unwrap_or(4);
            let block = format::block_extent(r.dxgi);
            let mut copy = |level: u32, x: u32, y: u32, w: u32, h: u32, at: u64, row: u32| {
                let [low, high] = split(at);
                l.add(
                    ext::D12_COPY_IMAGE,
                    &[
                        r.surface,
                        0,
                        tile.slice,
                        level,
                        x,
                        y,
                        0,
                        w,
                        h,
                        1,
                        low,
                        high,
                        row,
                        row * h.div_ceil(block),
                        u32::from(to_tiles),
                    ],
                );
            };
            if tile.level < r.tiling.first_packed {
                let (x, y) = (tile.x * r.tiling.tile_width, tile.y * r.tiling.tile_height);
                let [width, height, _] = mip_extent(r, tile.level);
                let row = r.tiling.tile_width.div_ceil(block) * bytes;
                copy(
                    tile.level,
                    x,
                    y,
                    r.tiling.tile_width.min(width - x),
                    r.tiling.tile_height.min(height - y),
                    there,
                    row,
                );
            } else if tile.x == 0 {
                let mut at = there;
                for level in r.tiling.first_packed..r.mips {
                    let [w, h, _] = mip_extent(r, level);
                    let row = w.div_ceil(block) * bytes;
                    copy(level, 0, 0, w, h, at, row);
                    at += u64::from(row) * u64::from(h.div_ceil(block));
                }
            }
        }
    }
}

pub(in super::super) unsafe extern "system" fn copy_resource(
    t: D3D12DDI_HCOMMANDLIST,
    to: D3D12DDI_HRESOURCE,
    from: D3D12DDI_HRESOURCE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(t) };
    // SAFETY: The runtime retains what a copy names.
    let (to, from) = unsafe {
        (
            &*to.pDrvPrivate.cast::<Resource>(),
            &*from.pDrvPrivate.cast::<Resource>(),
        )
    };
    if to.is_buffer() {
        l.copy_bytes(to.va, from.va, to.bytes.min(from.bytes));
    } else {
        let layers = if to.kind == 4 { 1 } else { to.depth };
        for mip in 0..to.mips {
            let [width, height, depth] = mip_extent(to, mip);
            for layer in 0..layers {
                let index = mip + layer * to.mips;
                l.add(
                    SVGA_3D_CMD_DX_PRED_COPY_REGION,
                    &[
                        to.surface,
                        index,
                        from.surface,
                        index,
                        0,
                        0,
                        0,
                        width,
                        height,
                        depth,
                        0,
                        0,
                        0,
                    ],
                );
            }
        }
    }
}

pub(in super::super) unsafe extern "system" fn resolve(
    t: D3D12DDI_HCOMMANDLIST,
    to: D3D12DDI_HRESOURCE,
    to_subresource: u32,
    from: D3D12DDI_HRESOURCE,
    from_subresource: u32,
    resolved: DXGI_FORMAT,
) {
    // SAFETY: The runtime retains what a resolve names.
    let (to, from) = unsafe {
        (
            &*to.pDrvPrivate.cast::<Resource>(),
            &*from.pDrvPrivate.cast::<Resource>(),
        )
    };
    if let Ok(native) = format::native(resolved) {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(t) }.add(
            SVGA_3D_CMD_DX_RESOLVE_COPY,
            &[
                to.surface,
                to_subresource,
                from.surface,
                from_subresource,
                native,
            ],
        );
    }
}
