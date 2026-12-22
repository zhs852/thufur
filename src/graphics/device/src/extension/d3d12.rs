//! D3D12's address spaces: VA windows over the segment, the view and sampler
//! tables its descriptors index, surfaces placed by VA, and the root block each
//! draw carries. Everything else a D3D12 queue does is the DX pipeline's.
use crate::{
    backend::{Handle, Spaces},
    base::*,
    guest::{
        sm5::sampler,
        wire::{DxSampler, VertexBuffer, Wire},
    },
};
use std::collections::BTreeMap;
use thufur_driver_protocol::{
    dx12::{
        DESCRIPTOR_BYTES, Placement, ROOT_WORDS, SURFACE_TILED, Tile, Tiling, UAV_MAPPING,
        VIEW_TABLE, view_class,
    },
    registers as ext,
};

/// Surface IDs the guest names in a space, above the kernel's and shared with
/// no other process.
pub const PLACED_IDS: u32 = 0x4000_0000;
/// A surface standing for a whole window, for commands that name a buffer.
const WINDOW_IDS: u32 = 0x7000_0000;

/// Whether a surface ID names a surface D3D12 placed, which its views may
/// read as any color format of the same size, as relaxed format casting lets
/// a resource list.
pub fn placed(id: u32) -> bool {
    (PLACED_IDS..WINDOW_IDS).contains(&id)
}

mod state;

const GRAPHICS: usize = 0;
const COMPUTE: usize = 1;

/// A surface placed at a VA, which a mapping change moves.
#[derive(Clone, Copy)]
struct Placed {
    va: u64,
    bytes: u64,
    /// The segment offset its textures sit at.
    offset: u64,
    words: [u32; 7],
    /// A reserved texture: its tiles follow the mappings of its VA range.
    tiling: Option<Tiling>,
}

#[derive(Default)]
pub struct Space {
    handle: Option<Handle>,
    views: BTreeMap<u32, ThufurSpaceView>,
    samplers: BTreeMap<u32, ThufurSM5Sampler>,
    placed: BTreeMap<u32, Placed>,
    windows: BTreeMap<u32, u32>,
}

#[derive(Default)]
pub struct D3d12 {
    spaces: BTreeMap<u32, Space>,
    /// Each context's graphics and compute root blocks.
    roots: BTreeMap<u32, Box<[ThufurRootBlock; 2]>>,
    predicated: std::collections::BTreeSet<u32>,
    streams: BTreeMap<u32, Streams>,
}

/// Stream-output targets, whose fill counters live in guest memory.
#[derive(Clone, Copy)]
struct Streams {
    /// Each target's address, bytes and fill counter's address.
    runs: [[u64; 3]; 4],
    targets: ThufurStreamTargets,
    buffers: [Handle; 4],
}

/// A placed surface's volume kind, as its definition's words carry it.
const VOLUME_KIND: u32 = thufur_svga::mips::TextureKind::Volume as u32;

/// A placed surface's extents; its bytes have no layout the device can read.
fn layout(width: u32, height: u32, depth: u32, kind: u32, mips: u32) -> thufur_svga::mips::Layout {
    let mut layout = Surface::zeroed().mip_layout;
    layout.levels = mips;
    layout.faces = match kind {
        3 => 6,
        5 => depth,
        _ => 1,
    };
    for level in 0..(mips as usize).min(layout.width.len()) {
        layout.width[level] = (width >> level).max(1);
        layout.height[level] = (height >> level).max(1);
        layout.depth[level] = if kind == VOLUME_KIND {
            (depth >> level).max(1)
        } else {
            1
        };
    }
    layout
}

fn word64(low: u32, high: u32) -> u64 {
    u64::from(low) | u64::from(high) << 32
}

fn set_heaps(root: &mut ThufurRootBlock, heaps: [u64; 2]) -> R {
    // A shader translates the start of a descriptor once for all its words.
    // Record alignment keeps the whole descriptor in that window.
    for va in heaps {
        if !va.is_multiple_of(u64::from(DESCRIPTOR_BYTES))
            || va >> root.window_bits >= u64::from(root.window_count)
        {
            return Err(c"invalid D3D12 descriptor heap address");
        }
    }
    root.heaps = heaps;
    Ok(())
}

impl State {
    /// The running submission's context and its address space.
    fn d3d12_context(&self) -> Option<(u32, u32)> {
        let context = self.command_context()?;
        let space = self.ext().contexts.get(context as usize)?.space;
        Some((context, space))
    }

    /// A space's tables, created at its first D3D12 command with the mappings
    /// it already has.
    fn d3d12_space(&mut self, space: u32) -> R<Handle> {
        if let Some(handle) = self.ext().d3d12.spaces.get(&space).and_then(|s| s.handle) {
            return Ok(handle);
        }
        let segment = self.ext().segment;
        let handle = self
            .spaces()
            .create(segment)
            .ok_or(c"D3D12 needs placement sparse buffers")?;
        self.ext_mut().d3d12.spaces.entry(space).or_default().handle = Some(handle);
        let bound: Vec<_> = self
            .ext()
            .mappings
            .iter()
            .filter(|m| m.space == space)
            .map(|m| (m.va, m.offset))
            .collect();
        for (va, offset) in bound {
            self.spaces().map(handle, va, offset, ext::PAGE_BYTES)?;
        }
        Ok(handle)
    }

    /// Follows a page table update in a space D3D12 uses: the windows, and the
    /// surfaces placed in the range.
    pub fn d3d12_mappings(&mut self, space: u32, va: u64, bytes: u64, offsets: &[u64]) -> R {
        let Some(handle) = self.ext().d3d12.spaces.get(&space).and_then(|s| s.handle) else {
            return Ok(());
        };
        if offsets.is_empty() {
            let window = 1u64 << self.d3d12_window_bits();
            let mut at = va;
            while at < va + bytes {
                let end = (va + bytes).min((at | (window - 1)) + 1);
                let spare = self.d3d12_spare_page(space, at, end);
                self.spaces().unmap(handle, at, end - at, spare)?;
                at = end;
            }
        } else {
            let mut start = 0;
            for end in 1..=offsets.len() {
                if end == offsets.len()
                    || offsets[end] != offsets[end - 1] + ext::PAGE_BYTES
                    || (va + end as u64 * ext::PAGE_BYTES) >> self.d3d12_window_bits()
                        != (va + start as u64 * ext::PAGE_BYTES) >> self.d3d12_window_bits()
                {
                    self.spaces().map(
                        handle,
                        va + start as u64 * ext::PAGE_BYTES,
                        offsets[start],
                        (end - start) as u64 * ext::PAGE_BYTES,
                    )?;
                    start = end;
                }
            }
        }
        let moved: Vec<_> = self.ext().d3d12.spaces[&space]
            .placed
            .iter()
            .filter(|(_, p)| p.va < va + bytes && va < p.va + p.bytes)
            .map(|(&id, &p)| (id, p))
            .collect();
        for (id, placed) in moved {
            if placed.tiling.is_some() {
                self.d3d12_tiles(space, id, placed, va, bytes)?;
                continue;
            }
            // An evicted surface keeps its textures: no work may reach it
            // until paging maps it again, wherever that is.
            if let Some(offset) = self.d3d12_segment_offset(space, placed.va, placed.bytes)
                && offset != placed.offset
            {
                self.d3d12_place(space, id, placed, offset)?;
            }
        }
        Ok(())
    }

    /// What a texture takes in the segment; zero if it cannot be placed.
    pub fn d3d12_placed_bytes(&self, query: u64) -> u64 {
        let p = thufur_driver_protocol::dx12::Placement::decode(query);
        if p.tiling {
            return self.spaces().tiling(
                p.format, p.width, p.height, p.depth, p.kind, p.mips, p.samples,
            );
        }
        self.spaces()
            .placed_size(
                p.format, p.width, p.height, p.depth, p.kind, p.mips, p.samples,
            )
            .map_or(0, |(bytes, _)| bytes)
    }

    pub fn d3d12_window_bits(&self) -> u32 {
        self.spaces().window_bits()
    }

    /// Where a VA run sits in the segment, if it is one run.
    fn d3d12_segment_offset(&self, space: u32, va: u64, bytes: u64) -> Option<u64> {
        let mappings = &self.ext().mappings;
        let within = va % ext::PAGE_BYTES;
        let at = mappings
            .binary_search_by_key(&(space, va - within), |m| (m.space, m.va))
            .ok()?;
        let pages = within.checked_add(bytes)?.div_ceil(ext::PAGE_BYTES);
        let run = mappings[at..].get(..usize::try_from(pages).ok()?)?;
        let first = run.first()?;
        for (n, page) in (1..).zip(&run[1..]) {
            if page.space != space
                || page.va != first.va + n * ext::PAGE_BYTES
                || page.offset != first.offset + n * ext::PAGE_BYTES
            {
                return None;
            }
        }
        Some(first.offset + within)
    }

    /// A page of a VA range's window with nothing mapped, outside the range,
    /// from the top down since VidMm fills from the bottom; `u64::MAX` if none.
    fn d3d12_spare_page(&self, space: u32, start: u64, end: u64) -> u64 {
        let window = 1u64 << self.d3d12_window_bits();
        let base = start & !(window - 1);
        let mappings = &self.ext().mappings;
        (0..window / ext::PAGE_BYTES)
            .rev()
            .map(|page| base + page * ext::PAGE_BYTES)
            .find(|&va| {
                !(start..end).contains(&va)
                    && mappings
                        .binary_search_by_key(&(space, va), |m| (m.space, m.va))
                        .is_err()
            })
            .unwrap_or(u64::MAX)
    }

    /// Brings a reserved texture's tiles in a VA range up to its mappings.
    fn d3d12_tiles(&mut self, space: u32, id: u32, placed: Placed, va: u64, bytes: u64) -> R {
        let Some(tiling) = placed.tiling else {
            return Ok(());
        };
        let slot = self
            .surface_lookup(id)
            .ok_or(c"placed surface is unknown")?;
        let handle = self.d3d12_space(space)?;
        let mapped = |state: &Self, page: u64| {
            let at = placed.va + page * ext::PAGE_BYTES;
            let mappings = &state.ext().mappings;
            mappings
                .binary_search_by_key(&(space, at), |m| (m.space, m.va))
                .ok()
                .map(|index| mappings[index].offset)
        };
        let operation = |tile: Tile, mode: u32, offset: u64| ThufurTileOp {
            level: tile.level,
            slice: tile.slice,
            x: tile.x,
            y: tile.y,
            mode,
            reserved: 0,
            offset,
        };
        let first = va.max(placed.va).saturating_sub(placed.va) / ext::PAGE_BYTES;
        let end = ((va + bytes).min(placed.va + placed.bytes) - placed.va) / ext::PAGE_BYTES;
        let mut operations = Vec::new();
        let mut unmapped = false;
        for page in first..end {
            let Some(tile) = tiling.tile(page) else {
                continue;
            };
            match mapped(self, page) {
                Some(offset) => operations.push(operation(tile, THUFUR_TILE_MAP, offset)),
                None => {
                    unmapped = true;
                    operations.push(operation(tile, THUFUR_TILE_UNMAP, 0));
                }
            }
        }
        // A lingering unmapped tile goes once the texture maps something: a
        // tile with nothing mapped, or failing that a mapped one again.
        if unmapped && self.spaces().unmapped_tiles_linger() {
            let pages = tiling.pages();
            let outside = |page: &u64| !(first..end).contains(page);
            let free = (0..pages)
                .filter(outside)
                .find(|&page| mapped(self, page).is_none());
            if let Some(tile) = free.and_then(|page| tiling.tile(page)) {
                operations.push(operation(tile, THUFUR_TILE_SPARE, 0));
            } else if let Some((tile, offset)) = (0..pages)
                .filter(outside)
                .find_map(|page| Some((tiling.tile(page)?, mapped(self, page)?)))
            {
                operations.push(operation(tile, THUFUR_TILE_MAP, offset));
            }
        }
        self.spaces().tiles(handle, slot, &operations)
    }

    fn d3d12_place(&mut self, space: u32, id: u32, mut placed: Placed, offset: u64) -> R {
        let slot = self
            .surface_lookup(id)
            .ok_or(c"placed surface is unknown")?;
        let [format, width, height, depth, kind, mips, samples] = placed.words;
        if placed.tiling.is_some() {
            let handle = self.d3d12_space(space)?;
            self.spaces().place_tiled(
                handle, slot, format, width, height, depth, kind, mips, samples,
            )?;
            self.ext_mut()
                .d3d12
                .spaces
                .entry(space)
                .or_default()
                .placed
                .insert(id, placed);
            return self.d3d12_tiles(space, id, placed, placed.va, placed.bytes);
        }
        let segment = self.ext().segment;
        self.spaces().place(
            segment, slot, offset, format, width, height, depth, kind, mips, samples,
        )?;
        placed.offset = offset;
        let s = self.ext_mut().d3d12.spaces.entry(space).or_default();
        s.placed.insert(id, placed);
        let views: Vec<_> = s
            .views
            .iter()
            .filter(|(_, view)| view.slot == slot)
            .map(|(&index, &view)| (index, view))
            .collect();
        let handle = s.handle;
        if let Some(handle) = handle {
            for (index, view) in views {
                self.spaces().view(handle, index, &view)?;
            }
        }
        Ok(())
    }

    /// A surface placed at a VA in the running context's space.
    fn d3d12_surface(&mut self, w: &[u32]) -> R {
        let &[
            id,
            va_low,
            va_high,
            format,
            flags,
            width,
            height,
            depth,
            kind,
            mips,
            samples,
        ] = w
        else {
            return Err(c"invalid D3D12 surface definition");
        };
        let (_, space) = self.d3d12_context().ok_or(c"D3D12 needs a context")?;
        self.d3d12_space(space)?;
        if !(PLACED_IDS..WINDOW_IDS).contains(&id) || self.surface_named(id) {
            return Err(c"invalid D3D12 surface ID");
        }
        let words = [format, width, height, depth, kind, mips, samples];
        let va = word64(va_low, va_high);
        let tiling = self.d3d12_tiling(flags, words)?;
        let (bytes, offset) = if let Some(tiling) = tiling {
            (tiling.pages() * ext::PAGE_BYTES, u64::MAX)
        } else {
            let (bytes, _) = self
                .spaces()
                .placed_size(format, width, height, depth, kind, mips, samples)
                .ok_or(c"D3D12 surface format cannot be placed")?;
            let offset = self
                .d3d12_segment_offset(space, va, bytes)
                .ok_or(c"D3D12 surface is not one mapped run")?;
            (bytes, offset)
        };
        let slot = (0..self.image_capacity)
            .find(|&slot| self.defined(slot).is_none())
            .filter(|&slot| self.surface_reserve(slot))
            .ok_or(c"no free D3D12 surface")?;
        self.d3d12_surface_make(
            space,
            id,
            slot,
            flags,
            Placed {
                va,
                bytes,
                offset: u64::MAX,
                words,
                tiling,
            },
            offset,
        )
    }

    fn d3d12_tiling(&self, flags: u32, words: [u32; 7]) -> R<Option<Tiling>> {
        if flags & SURFACE_TILED == 0 {
            return Ok(None);
        }
        let [format, width, height, depth, kind, mips, samples] = words;
        let word = self
            .spaces()
            .tiling(format, width, height, depth, kind, mips, samples);
        if word == 0 {
            return Err(c"unsupported D3D12 reserved texture");
        }
        Ok(Some(Tiling::decode(
            word,
            Placement {
                format,
                width,
                height,
                depth,
                kind,
                mips,
                samples,
                tiling: true,
            },
        )))
    }

    /// Kernel surfaces can have views in more than one space. A later
    /// occupant of the same slot must never inherit those descriptors.
    pub(crate) fn d3d12_forget_views(&mut self, slot: u32) {
        if self
            .extension
            .as_ref()
            .is_none_or(|e| e.d3d12.spaces.is_empty())
        {
            return;
        }
        let backend = self.shared_backend();
        for s in self.ext_mut().d3d12.spaces.values_mut() {
            let Some(handle) = s.handle else { continue };
            s.views.retain(|&index, view| {
                if view.slot != slot {
                    return true;
                }
                backend.clear_view(handle, index);
                false
            });
        }
    }

    /// Names a surface at a slot and places its textures.
    fn d3d12_surface_make(
        &mut self,
        space: u32,
        id: u32,
        slot: u32,
        flags: u32,
        placed: Placed,
        offset: u64,
    ) -> R {
        let [format, width, height, depth, kind, mips, samples] = placed.words;
        let mut surface = Surface::zeroed();
        surface.guest_id = id;
        surface.defined = true;
        // A volume of one slice is a volume still, which its flags say.
        surface.flags = flags | if kind == VOLUME_KIND { 1 << 15 } else { 0 };
        surface.format = format;
        surface.width = width;
        surface.height = height;
        surface.depth = if kind == VOLUME_KIND { depth } else { 1 };
        surface.samples = samples.max(1);
        surface.render_mips = true;
        surface.mip_layout = layout(width, height, depth, kind, mips);
        *self.surface_mut(slot) = surface;
        self.surface_name(id, slot);
        let process = self.command_process().unwrap_or(0);
        self.ext_mut().objects.table_mut(1).insert(
            id,
            super::Object {
                owner: process,
                grants: Vec::new(),
            },
        );
        self.d3d12_place(space, id, placed, offset)
    }

    /// Forgets a placed surface; descriptors naming it read as unbound once
    /// the guest stops using them.
    fn d3d12_surface_destroy(&mut self, id: u32) -> R {
        let (_, space) = self.d3d12_context().ok_or(c"D3D12 needs a context")?;
        let slot = self
            .surface_lookup(id)
            .filter(|_| {
                placed(id)
                    && self
                        .ext()
                        .d3d12
                        .spaces
                        .get(&space)
                        .is_some_and(|s| s.placed.contains_key(&id))
            })
            .ok_or(c"unknown D3D12 surface")?;
        self.d3d12_forget_views(slot);
        self.spaces().forget(slot);
        *self.surface_mut(slot) = Surface::zeroed();
        self.surface_forget(id);
        let e = self.ext_mut();
        e.objects.table_mut(1).remove(&id);
        if let Some(s) = e.d3d12.spaces.get_mut(&space) {
            s.placed.remove(&id);
        }
        Ok(())
    }

    /// The surface standing for the window holding `va`, and the VA's offset
    /// in it.
    fn d3d12_window(&mut self, space: u32, va: u64) -> R<(u32, u32)> {
        let handle = self.d3d12_space(space)?;
        let bits = self.d3d12_window_bits();
        let index = (va >> bits) as u32;
        let offset = (va & ((1 << bits) - 1)) as u32;
        let id = WINDOW_IDS | space << 16 | index;
        if self.surface_named(id) {
            return Ok((id, offset));
        }
        let slot = (self.image_capacity..self.buffer_capacity)
            .chain(0..self.image_capacity)
            .find(|&slot| self.defined(slot).is_none())
            .filter(|&slot| self.surface_reserve(slot))
            .ok_or(c"no free surface for a VA window")?;
        self.d3d12_window_make(handle, space, index, slot)?;
        Ok((id, offset))
    }

    /// Names a surface at a slot for a whole window.
    fn d3d12_window_make(&mut self, handle: Handle, space: u32, index: u32, slot: u32) -> R {
        let bits = self.d3d12_window_bits();
        let id = WINDOW_IDS | space << 16 | index;
        let stream = self
            .spaces()
            .window(handle, u64::from(index) << bits)
            .ok_or(c"VA is outside the address space")?;
        let mut surface = Surface::zeroed();
        surface.guest_id = id;
        surface.defined = true;
        surface.format = SVGA3D_BUFFER;
        surface.width = 1 << bits;
        surface.height = 1;
        surface.depth = 1;
        surface.samples = 1;
        surface.gpu_only = true;
        // The window's buffer is its space's, which outlives the surface.
        self.surfaces[slot as usize] = Slot {
            surface,
            storage: Storage {
                buffer: Buffer::Window(stream),
                mips: None,
            },
        };
        self.surface_name(id, slot);
        let process = self.command_process().unwrap_or(0);
        self.ext_mut().objects.table_mut(1).insert(
            id,
            super::Object {
                owner: process,
                grants: Vec::new(),
            },
        );
        self.ext_mut()
            .d3d12
            .spaces
            .entry(space)
            .or_default()
            .windows
            .insert(index, slot);
        Ok(())
    }

    /// A context's root block for `which`, with its space's tables.
    fn d3d12_root(&mut self, context: u32, space: u32, which: usize) -> R<&mut ThufurRootBlock> {
        let handle = self.d3d12_space(space)?;
        let backend = self.shared_backend();
        let spaces: &dyn Spaces = &*backend;
        let roots = self
            .ext_mut()
            .d3d12
            .roots
            .entry(context)
            .or_insert_with(|| Box::new([ThufurRootBlock::zeroed(); 2]));
        let root = &mut roots[which];
        spaces.root(handle, root);
        Ok(root)
    }

    /// The root block a draw or dispatch of a context binds, if it has one.
    pub fn d3d12_block(&self, context: u32, compute: bool) -> *const ThufurRootBlock {
        self.extension.as_ref().map_or(std::ptr::null(), |e| {
            e.d3d12
                .roots
                .get(&context)
                .map_or(std::ptr::null(), |roots| {
                    &raw const roots[if compute { COMPUTE } else { GRAPHICS }]
                })
        })
    }

    /// The render target array and viewport offsets of the view a context's
    /// view-instanced draw draws, from the view words of its graphics root.
    pub fn d3d12_view_offsets(&self, context: u32) -> (u32, u32) {
        let root = self.d3d12_block(context, false);
        // SAFETY: A block of this device's own map, which nothing changes
        // while the device reads it.
        let Some(root) = (unsafe { root.as_ref() }) else {
            return (0, 0);
        };
        (root.words[ROOT_WORDS + 1], root.words[ROOT_WORDS + 2])
    }

    fn d3d12_set_view(&mut self, space: u32, index: u32, view: ThufurSpaceView) -> R {
        use thufur_svga::mips::{TextureKind, texture_kind};
        let surface = self
            .defined(view.slot)
            .ok_or(c"unknown D3D12 view surface")?;
        let volume = texture_kind(surface.flags, surface.depth, surface.mip_layout.faces)
            == TextureKind::Volume;
        let ms = matches!(
            view.dimension,
            view_class::MULTISAMPLE | view_class::MULTISAMPLE_ARRAY
        );
        let layers = if volume {
            surface
                .depth
                .checked_shr(view.first_mip)
                .unwrap_or(0)
                .max(1)
        } else {
            surface.mip_layout.faces.max(1)
        };
        let count = if volume {
            view.params[1].max(1)
        } else {
            view.layers
        };
        let valid_layers = match view.dimension {
            view_class::ARRAY | view_class::MULTISAMPLE_ARRAY => true,
            view_class::CUBE_ARRAY => {
                surface.width == surface.height
                    && view.layers.is_multiple_of(6)
                    && self.spaces().features() & ext::D3D12_ARRAY_VIEWS != 0
            }
            view_class::PLANE | view_class::MULTISAMPLE | view_class::VOLUME => view.layers == 1,
            _ => false,
        };
        let valid_mapping = if view.mapping == UAV_MAPPING {
            self.spaces().features() & ext::D3D12_VIEW_ACCESS != 0
                && !ms
                && view.dimension != view_class::CUBE_ARRAY
                && view.mips == 1
                && view.plane == 0
        } else {
            view.mapping >> 13 == 0 && (0..4).all(|i| (view.mapping >> (3 * i)) & 7 <= 5)
        };
        if index >= VIEW_TABLE
            || placed(surface.guest_id)
                && !self
                    .ext()
                    .d3d12
                    .spaces
                    .get(&space)
                    .is_some_and(|s| s.placed.contains_key(&surface.guest_id))
            || !valid_layers
            || volume != (view.dimension == view_class::VOLUME)
            || ms != (surface.samples > 1)
            || view.plane > 1
            || view.plane == 1 && !thufur_svga::format::stencil(surface.format)
            || view.params[0] != view.first_layer
            || view.params[2..] != [0, 0]
            || !volume && view.params[1] != 0
            || volume && view.params[1] == 0 && view.first_layer != 0
            || view.mips == 0
            || view
                .first_mip
                .checked_add(view.mips)
                .is_none_or(|end| end > surface.mip_layout.levels.max(1))
            || view.layers == 0
            || view
                .first_layer
                .checked_add(count)
                .is_none_or(|end| end > layers)
            || !valid_mapping
        {
            return Err(c"invalid D3D12 view range or mapping");
        }
        let handle = self.d3d12_space(space)?;
        self.spaces().view(handle, index, &view)?;
        self.ext_mut()
            .d3d12
            .spaces
            .get_mut(&space)
            .unwrap()
            .views
            .insert(index, view);
        Ok(())
    }

    /// Defines descriptor `index` of the space's heap as a view of a surface.
    fn d3d12_view(&mut self, space: u32, w: &[u32]) -> R {
        let &[
            index,
            sid,
            format,
            dimension,
            first_mip,
            mips,
            first_layer,
            layers,
            plane,
            elements,
            mapping,
        ] = w
        else {
            return Err(c"invalid D3D12 view");
        };
        let slot = self
            .surface_slot(sid)
            .ok_or(c"D3D12 view of an unknown surface")?;
        let view = ThufurSpaceView {
            slot,
            format,
            dimension,
            first_mip,
            mips,
            first_layer,
            layers,
            plane,
            params: [first_layer, elements, 0, 0],
            mapping,
        };
        self.d3d12_set_view(space, index, view)?;
        // The view table may have grown into new storage, which root blocks
        // set before must read through.
        let contexts: Vec<u32> = self
            .ext()
            .d3d12
            .roots
            .keys()
            .copied()
            .filter(|&c| {
                self.ext()
                    .contexts
                    .get(c as usize)
                    .is_some_and(|c| c.space == space)
            })
            .collect();
        for context in contexts {
            for which in [GRAPHICS, COMPUTE] {
                self.d3d12_root(context, space, which)?;
            }
        }
        Ok(())
    }

    /// Defines sampler descriptor `index` of the space's heap.
    fn d3d12_sampler(&mut self, space: u32, w: &[u32]) -> R {
        // The index, the words of a DX sampler definition, then D3D12's
        // sampler flags where the driver sends them.
        let (w, flags) = match w {
            [head @ .., flags] if head.len() == 11 => (head, *flags),
            _ => (w, 0),
        };
        let &[
            index,
            filter,
            address,
            bias,
            limits,
            r,
            g,
            b,
            a,
            min_lod,
            max_lod,
        ] = w
        else {
            return Err(c"invalid D3D12 sampler");
        };
        let handle = self.d3d12_space(space)?;
        let address = address.to_le_bytes();
        let limits = limits.to_le_bytes();
        let mut state = DxSampler::empty();
        state.filter = filter;
        state.address = [address[0], address[1], address[2]];
        state.lod_bias = bias;
        // D3D12 takes any count, as Mesa's null sampler's 0, and the
        // hardware clamps it.
        state.anisotropy = limits[0].clamp(1, 16);
        state.comparison = limits[1];
        state.border = [r, g, b, a];
        // An infinite clamp, which D3D12 passes, clamps nothing.
        let [min_lod, max_lod] =
            [min_lod, max_lod].map(|v| f32::from_bits(v).clamp(-f32::MAX, f32::MAX).to_bits());
        state.min_lod = min_lod;
        state.max_lod = max_lod;
        let mut sampler =
            sampler(Some(&state), filter >> 7 == 1, false).map_err(|_| c"invalid D3D12 sampler")?;
        // Non-normalized coordinates take one point-mip filter for both
        // minification and magnification, clamp or border addressing, no
        // comparison or anisotropy, and level zero alone.
        let unnormalized = flags == 1
            && matches!(filter & 0x7f, 0 | 0x14)
            && filter >> 7 != 1
            && address[..2].iter().all(|&mode| matches!(mode, 3 | 4))
            && sampler.min_lod == 0.0
            && sampler.max_lod == 0.0;
        if flags != 0 && !unnormalized {
            return Err(c"invalid D3D12 sampler flags");
        }
        sampler.flags = flags;
        self.spaces().sampler(handle, index, &sampler)?;
        self.ext_mut()
            .d3d12
            .spaces
            .entry(space)
            .or_default()
            .samplers
            .insert(index, sampler);
        Ok(())
    }

    /// Copies between a surface's image and a GPU virtual address range.
    fn d3d12_copy_image(&mut self, space: u32, w: &[u32]) -> R {
        let &[
            sid,
            plane,
            face,
            mip,
            x,
            y,
            z,
            width,
            height,
            depth,
            low,
            high,
            row,
            image,
            to_image,
        ] = w
        else {
            return Err(c"invalid D3D12 image copy");
        };
        if plane > 1 || to_image > 1 {
            return Err(c"invalid D3D12 image copy flags");
        }
        let handle = self.d3d12_space(space)?;
        let slot = self
            .surface_slot(sid)
            .ok_or(c"D3D12 copy of an unknown surface")?;
        self.spaces().copy_image(
            handle,
            slot,
            plane,
            face,
            mip,
            &[x, y, z, width, height, depth],
            word64(low, high),
            row,
            image,
            to_image,
        )
    }

    /// A D3D12 command of a user submission.
    pub fn d3d12_command(&mut self, command: u32, w: &[u32]) -> R {
        let (context, space) = self.d3d12_context().ok_or(c"D3D12 needs a context")?;
        match command {
            ext::D12_SURFACE => self.d3d12_surface(w),
            ext::D12_SURFACE_DESTROY => match w {
                &[id] => self.d3d12_surface_destroy(id),
                _ => Err(c"invalid D3D12 surface destruction"),
            },
            ext::D12_VIEW => self.d3d12_view(space, w),
            ext::D12_SAMPLER => self.d3d12_sampler(space, w),
            ext::D12_ROOT => {
                let [which, first, words @ ..] = w else {
                    return Err(c"invalid D3D12 root arguments");
                };
                let root = self.d3d12_root(context, space, *which as usize & 1)?;
                root.words
                    .get_mut(*first as usize..*first as usize + words.len())
                    .ok_or(c"D3D12 root arguments exceed the block")?
                    .copy_from_slice(words);
                Ok(())
            }
            ext::D12_HEAPS => {
                let &[views_low, views_high, samplers_low, samplers_high] = w else {
                    return Err(c"invalid D3D12 descriptor heaps");
                };
                let heaps = [
                    word64(views_low, views_high),
                    word64(samplers_low, samplers_high),
                ];
                for which in [GRAPHICS, COMPUTE] {
                    set_heaps(self.d3d12_root(context, space, which)?, heaps)?;
                }
                Ok(())
            }
            ext::D12_VERTEX_BUFFERS => {
                let [first, buffers @ ..] = w else {
                    return Err(c"invalid D3D12 vertex buffers");
                };
                if !buffers.len().is_multiple_of(3) || *first as usize + buffers.len() / 3 > 32 {
                    return Err(c"invalid D3D12 vertex buffers");
                }
                for (slot, buffer) in (*first as usize..).zip(buffers.as_chunks::<3>().0) {
                    let binding = if buffer[0] == 0 && buffer[1] == 0 {
                        VertexBuffer {
                            buffer: u32::MAX,
                            stride: 0,
                            offset: 0,
                        }
                    } else {
                        let (id, offset) =
                            self.d3d12_window(space, word64(buffer[0], buffer[1]))?;
                        VertexBuffer {
                            buffer: id,
                            stride: buffer[2],
                            offset,
                        }
                    };
                    self.dx_mut(context).state.vertex_buffers[slot] = binding;
                }
                Ok(())
            }
            ext::D12_INDEX_BUFFER => {
                let &[low, high, format] = w else {
                    return Err(c"invalid D3D12 index buffer");
                };
                let (id, offset) = if low == 0 && high == 0 {
                    (u32::MAX, 0)
                } else {
                    self.d3d12_window(space, word64(low, high))?
                };
                let state = &mut self.dx_mut(context).state;
                (state.index_buffer, state.index_offset, state.index_format) = (id, offset, format);
                Ok(())
            }
            ext::D12_DYNAMIC => {
                let &[stencil, bias, clamp, slope, cut] = w else {
                    return Err(c"invalid D3D12 dynamic state");
                };
                if stencil >> 24 != 0
                    || cut > 1
                    || [bias, clamp, slope]
                        .iter()
                        .any(|&v| !f32::from_bits(v).is_finite())
                {
                    return Err(c"invalid D3D12 dynamic state");
                }
                self.dx_mut(context).state.d12_dynamic = [1, stencil, bias, clamp, slope, cut];
                Ok(())
            }
            ext::D12_COPY_BUFFER => {
                let &[to_low, to_high, from_low, from_high, bytes_low, bytes_high] = w else {
                    return Err(c"invalid D3D12 buffer copy");
                };
                let handle = self.d3d12_space(space)?;
                self.spaces().copy_buffer(
                    handle,
                    word64(to_low, to_high),
                    word64(from_low, from_high),
                    word64(bytes_low, bytes_high),
                )
            }
            ext::D12_COPY_IMAGE => self.d3d12_copy_image(space, w),
            ext::D12_BARRIER => self.spaces().barrier(),
            ext::D12_FILL => {
                let &[low, high, bytes_low, bytes_high, unit, ref pattern @ ..] = w else {
                    return Err(c"invalid D3D12 fill");
                };
                let handle = self.d3d12_space(space)?;
                let pattern: Vec<u8> = pattern.iter().flat_map(|p| p.to_le_bytes()).collect();
                self.spaces().fill(
                    handle,
                    word64(low, high),
                    word64(bytes_low, bytes_high),
                    &pattern,
                    unit,
                )
            }
            ext::D12_INDIRECT => self.d3d12_indirect(space, w),
            ext::D12_RESOLVE => self.d3d12_resolve(context, space, w),
            ext::D12_STREAM => {
                let (targets, []) = w.as_chunks::<6>() else {
                    return Err(c"invalid D3D12 stream-output targets");
                };
                let &[a, b, c, d] = targets else {
                    return Err(c"invalid D3D12 stream-output targets");
                };
                let runs = [a, b, c, d].map(|[va0, va1, n0, n1, f0, f1]| {
                    [word64(va0, va1), word64(n0, n1), word64(f0, f1)]
                });
                let streams = self.d3d12_streams(space, runs)?;
                self.dx_exists(context)
                    .then_some(())
                    .ok_or(c"D3D12 stream output needs a context")?;
                self.dx_stream_cursor_bind(context, &streams.targets, streams.buffers)?;
                self.ext_mut().d3d12.streams.insert(context, streams);
                Ok(())
            }
            ext::D12_PREDICATE => {
                let &[low, high, skip_if_zero] = w else {
                    return Err(c"invalid D3D12 predicate");
                };
                let va = word64(low, high);
                let hidden = if va == 0 {
                    false
                } else {
                    self.spaces().finish()?;
                    let words = [self.d3d12_word(space, va), self.d3d12_word(space, va + 4)];
                    let [Some(a), Some(b)] = words else {
                        return Err(c"D3D12 predicate is not mapped");
                    };
                    ((a | b) == 0) == (skip_if_zero != 0)
                };
                if hidden {
                    self.ext_mut().d3d12.predicated.insert(context);
                } else {
                    self.ext_mut().d3d12.predicated.remove(&context);
                }
                Ok(())
            }
            _ => Err(c"unknown D3D12 command"),
        }
    }

    /// The targets for runs; each appends where its counter says.
    fn d3d12_streams(&mut self, space: u32, runs: [[u64; 3]; 4]) -> R<Streams> {
        let handle = self.d3d12_space(space)?;
        let mut targets = ThufurStreamTargets::zeroed();
        let mut buffers = [std::ptr::null_mut(); 4];
        for (i, &[va, bytes, filled]) in runs.iter().enumerate() {
            if va == 0 || bytes == 0 {
                continue;
            }
            targets.mask |= 1 << i;
            targets.lengths[i] = u32::try_from(bytes).unwrap_or(u32::MAX);
            targets.offsets[i] = u32::MAX;
            buffers[i] = self
                .spaces()
                .stream_target(handle, va, filled)
                .ok_or(c"D3D12 stream-output target is outside the address space")?;
        }
        Ok(Streams {
            runs,
            targets,
            buffers,
        })
    }

    pub fn d3d12_stream_targets(&self, context: u32) -> Option<(ThufurStreamTargets, [Handle; 4])> {
        let streams = self.extension.as_deref()?.d3d12.streams.get(&context)?;
        Some((streams.targets, streams.buffers))
    }

    pub fn d3d12_predicated(&self, context: u32) -> bool {
        self.extension
            .as_deref()
            .is_some_and(|e| e.d3d12.predicated.contains(&context))
    }

    /// Writes finished queries' results into a buffer, in order with the work
    /// around them: `[kind, va low, va high, ids...]`, a kind of 1 reducing a
    /// count to whether it is zero.
    fn d3d12_resolve(&mut self, context: u32, space: u32, w: &[u32]) -> R {
        let &[kind, low, high, ref ids @ ..] = w else {
            return Err(c"invalid D3D12 query resolve");
        };
        let mut at = word64(low, high);
        for &id in ids {
            let record = self.dx_query_record(context, id);
            if self.command_waiting {
                return Ok(());
            }
            // The state word leads the record; a query never ended reads as zero.
            let value = record.map_or_else(Vec::new, |record| record[4..].to_vec());
            let bytes = match kind {
                3 => 88,
                4 => 16,
                _ => 8,
            };
            let mut out = vec![0; bytes];
            let copied = value.len().min(bytes);
            out[..copied].copy_from_slice(&value[..copied]);
            if kind == 1 {
                let any = out.iter().any(|&b| b != 0);
                out.fill(0);
                out[0] = any.into();
            }
            self.d3d12_write(space, at, &out)?;
            at += bytes as u64;
        }
        Ok(())
    }

    fn d3d12_write(&mut self, space: u32, va: u64, bytes: &[u8]) -> R {
        let mut done = 0;
        while done < bytes.len() {
            let at = va + done as u64;
            let run = ((ext::PAGE_BYTES - at % ext::PAGE_BYTES) as usize).min(bytes.len() - done);
            let offset = self
                .d3d12_segment_offset(space, at, run as u64)
                .ok_or(c"D3D12 query resolve is not mapped")?;
            let address = self.segment_address() + offset;
            if !self.extension_write_bytes(address, &bytes[done..done + run]) {
                return Err(c"D3D12 query resolve failed");
            }
            done += run;
        }
        Ok(())
    }

    /// What a surface table entry would hold for a placed surface, which any
    /// shader may use as a UAV.
    pub fn d3d12_surface_head(&self, id: u32) -> Option<[u8; 64]> {
        use thufur_driver_protocol::allocation::resource::{BIND_UAV, VOLUME};
        let (_, space) = self.d3d12_context()?;
        let placed = self.ext().d3d12.spaces.get(&space)?.placed.get(&id)?;
        let [format, width, height, depth, kind, mips, samples] = placed.words;
        let (flags, volume, layers) = if kind == VOLUME_KIND {
            (BIND_UAV | VOLUME, depth, 1)
        } else {
            (BIND_UAV, 1, depth)
        };
        let words = [
            format,
            flags as u32,
            mips,
            samples,
            0,
            width,
            height,
            volume,
            0,
            layers,
            0,
            (flags >> 32) as u32,
            0,
            0,
            0,
            0,
        ];
        let mut head = [0; 64];
        for (out, word) in head.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *out = word.to_le_bytes();
        }
        Some(head)
    }

    fn d3d12_word(&self, space: u32, va: u64) -> Option<u32> {
        let address = self.segment_address() + self.d3d12_segment_offset(space, va, 4)?;
        let mut word = [0; 4];
        self.dma_read(address, &mut word)
            .then(|| u32::from_le_bytes(word))
    }

    /// ExecuteIndirect. One that waits goes on from the draw or dispatch
    /// that has to, so none before it runs twice.
    fn d3d12_indirect(&mut self, space: u32, w: &[u32]) -> R {
        let from = self.decoding_mut().map_or(0, |cb| cb.indirect);
        let next = self.d3d12_indirect_from(space, w, from)?;
        if let Some(cb) = self.decoding_mut() {
            cb.indirect = next;
        }
        Ok(())
    }

    /// Runs an indirect command from iteration `from`, returning the one that
    /// waits, or 0 once done. A plain dispatch signature leaves its arguments
    /// and count on the GPU. Draws, and signatures that change state, read what
    /// earlier work wrote once that work is done: an indirect draw waits for
    /// the GPU to admit it, so one wait for them all beats one each.
    fn d3d12_indirect_from(&mut self, space: u32, w: &[u32], from: u32) -> R<u32> {
        use thufur_driver_protocol::dx12::indirect;
        let &[
            stride,
            max,
            low,
            high,
            count_low,
            count_high,
            ref arguments @ ..,
        ] = w
        else {
            return Err(c"invalid D3D12 indirect command");
        };
        let (arguments, []) = arguments.as_chunks::<4>() else {
            return Err(c"invalid D3D12 indirect arguments");
        };
        let va = word64(low, high);
        let count_va = word64(count_low, count_high);
        let stride = u64::from(stride);
        if let [[indirect::DISPATCH, ..]] = arguments {
            let count = match count_va {
                0 => None,
                va => Some(self.d3d12_window(space, va)?),
            };
            for i in from..max {
                let (id, offset) = self.d3d12_window(space, va + u64::from(i) * stride)?;
                self.dx_dispatch_counted(
                    SVGA_3D_CMD_DX_DISPATCH_INDIRECT,
                    &[id, offset],
                    count.map(|(id, offset)| [id, offset, i]),
                )?;
                if self.command_waiting {
                    return Ok(i);
                }
            }
            return Ok(0);
        }
        self.spaces().finish()?;
        let count = if count_va == 0 {
            max
        } else {
            self.d3d12_word(space, count_va)
                .ok_or(c"D3D12 indirect count is not mapped")?
                .min(max)
        };
        for i in from..count {
            let mut at = va + u64::from(i) * stride;
            for &[kind, a, b, c] in arguments {
                let words = match kind {
                    indirect::DRAW => 4,
                    indirect::DRAW_INDEXED => 5,
                    indirect::DISPATCH => 3,
                    indirect::VERTEX_BUFFER | indirect::INDEX_BUFFER => 4,
                    indirect::CONSTANTS => c,
                    indirect::DESCRIPTOR => 2,
                    _ => return Err(c"invalid D3D12 indirect argument"),
                };
                let values = (0..u64::from(words))
                    .map(|n| self.d3d12_word(space, at + n * 4))
                    .collect::<Option<Vec<_>>>()
                    .ok_or(c"D3D12 indirect arguments are not mapped")?;
                at += u64::from(words) * 4;
                let empty = |n: usize| values[..n].contains(&0);
                match kind {
                    indirect::DRAW if !empty(2) => {
                        self.dx_draw_command(SVGA_3D_CMD_DX_DRAW_INSTANCED, &values)?
                    }
                    indirect::DRAW_INDEXED if !empty(2) => {
                        self.dx_draw_command(SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED, &values)?
                    }
                    indirect::DISPATCH if !empty(3) => {
                        self.dx_dispatch(SVGA_3D_CMD_DX_DISPATCH, &values)?
                    }
                    indirect::VERTEX_BUFFER => self.d3d12_command(
                        ext::D12_VERTEX_BUFFERS,
                        &[a, values[0], values[1], values[3]],
                    )?,
                    indirect::INDEX_BUFFER => {
                        // DXGI's R16_UINT and R32_UINT, as the wire names them.
                        let format = if values[3] == 57 { 89 } else { 77 };
                        self.d3d12_command(ext::D12_INDEX_BUFFER, &[values[0], values[1], format])?
                    }
                    indirect::CONSTANTS | indirect::DESCRIPTOR => {
                        let mut root = vec![a, b];
                        root.extend(values);
                        self.d3d12_command(ext::D12_ROOT, &root)?
                    }
                    _ => {}
                }
                if self.command_waiting {
                    return Ok(i);
                }
            }
        }
        Ok(0)
    }

    /// Releases what a destroyed context held, with its space once no context
    /// uses it.
    pub fn d3d12_context_destroyed(&mut self, context: u32, space: u32) {
        let Some(e) = self.extension.as_deref_mut() else {
            return;
        };
        e.d3d12.roots.remove(&context);
        e.d3d12.predicated.remove(&context);
        e.d3d12.streams.remove(&context);
        if e.contexts.iter().any(|c| c.defined && c.space == space) {
            return;
        }
        if let Some(gone) = e.d3d12.spaces.remove(&space) {
            self.d3d12_space_release(space, gone);
        }
    }

    /// Releases every address space, as when its last context goes. The
    /// surfaces a space placed are its own: the device neither charged them
    /// nor holds their storage, so they go before it releases the others.
    pub fn d3d12_clear(&mut self) {
        let Some(e) = self.extension.as_deref_mut() else {
            return;
        };
        let d3d12 = std::mem::take(&mut e.d3d12);
        for (space, gone) in d3d12.spaces {
            self.d3d12_space_release(space, gone);
        }
    }

    fn d3d12_space_release(&mut self, space: u32, gone: Space) {
        for &id in gone.placed.keys() {
            if let Some(slot) = self.surface_ids.get(&id).copied() {
                self.spaces().forget(slot);
                *self.surface_mut(slot) = Surface::zeroed();
                self.surface_forget(id);
                self.ext_mut().objects.table_mut(1).remove(&id);
            }
        }
        for (&index, &slot) in &gone.windows {
            let id = WINDOW_IDS | space << 16 | index;
            self.surfaces[slot as usize] = Slot::default();
            self.surface_forget(id);
            self.ext_mut().objects.table_mut(1).remove(&id);
        }
        if let Some(handle) = gone.handle {
            self.spaces().destroy(handle);
        }
    }
}
