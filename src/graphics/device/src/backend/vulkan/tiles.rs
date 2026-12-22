//! D3D12 reserved textures: sparse images whose 64 KiB tiles bind to an
//! address space's segment one by one.
use super::{
    Vulkan,
    images::{Image, Shape, TILE},
};
use crate::backend::*;
use ash::vk;
use thufur_driver_protocol::dx12::Tiling;
use thufur_svga::mips::TextureKind;

impl Vulkan {
    /// The shape of a reserved texture: D3D12's tier 2 has neither
    /// volumes nor multisampling.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reserved_shape(
        &self,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> Option<Shape> {
        if !self.context.features.tiled {
            return None;
        }
        let shape = self.placed_shape(format, width, height, depth, kind, mips, samples)?;
        (shape.kind != TextureKind::Volume && shape.samples == vk::SampleCountFlags::TYPE_1)
            .then_some(shape)
    }

    /// The tile shape of a reserved image of `shape`, as `Tiling` encodes it.
    pub(super) fn tile_shape(&self, shape: &Shape) -> Option<u64> {
        let sparse = Image::reserved_layout(&self.context, shape, self.segment_handles(), None)?;
        Some(
            Tiling {
                tile_width: sparse.granularity.width,
                tile_height: sparse.granularity.height,
                first_packed: sparse.first_packed,
                packed_tiles: u32::try_from(sparse.tail_bytes / TILE).ok()?,
                width: 0,
                height: 0,
                slices: 0,
            }
            .encode(),
        )
    }

    pub(super) fn place_reserved(&self, space: Handle, slot: u32, shape: Shape) -> R {
        let (_, memory_type) = self.space_memory(space).ok_or(c"no space")?;
        let image = Image::reserved(
            &self.context,
            &mut self.commands.borrow_mut(),
            shape,
            self.segment_handles(),
            Some(memory_type),
        )
        .ok_or(c"no reserved image")?;
        self.store(slot, image);
        Ok(())
    }

    /// Binds tiles to the space's segment or to none, in one sparse binding.
    /// Unbound tiles read zero, so none lingers and a spare tile never comes.
    pub(super) fn bind_tiles(&self, space: Handle, slot: u32, operations: &[ThufurTileOp]) -> R {
        let (memory, _) = self.space_memory(space).ok_or(c"no space")?;
        let images = self.images.borrow();
        let image = images.get(&slot).ok_or(c"no tiled surface")?;
        let sparse = image.sparse.ok_or(c"surface is not tiled")?;
        let (mut tiles, mut packed) = (Vec::new(), Vec::new());
        for op in operations {
            let (memory, offset) = match op.mode {
                THUFUR_TILE_MAP => (memory, op.offset),
                THUFUR_TILE_UNMAP => (vk::DeviceMemory::null(), 0),
                _ => return Err(c"tile operation"),
            };
            if op.slice >= image.layers || op.level >= image.levels {
                return Err(c"tile outside the surface");
            }
            if op.level >= sparse.first_packed {
                let at = u64::from(op.x) * TILE;
                if at >= sparse.tail_bytes {
                    return Err(c"tile outside the surface");
                }
                packed.push(
                    vk::SparseMemoryBind::default()
                        .resource_offset(
                            sparse.tail_offset + u64::from(op.slice) * sparse.tail_stride + at,
                        )
                        .size(TILE)
                        .memory(memory)
                        .memory_offset(offset),
                );
                continue;
            }
            // A tile at the level's edge binds only what the level has.
            let block = sparse.granularity;
            let level = image.level_extent(op.level);
            let (x, y) = (op.x * block.width, op.y * block.height);
            if x >= level.width || y >= level.height {
                return Err(c"tile outside the surface");
            }
            tiles.push(
                vk::SparseImageMemoryBind::default()
                    .subresource(vk::ImageSubresource {
                        aspect_mask: image.aspect,
                        mip_level: op.level,
                        array_layer: op.slice,
                    })
                    .offset(vk::Offset3D {
                        x: x as i32,
                        y: y as i32,
                        z: 0,
                    })
                    .extent(vk::Extent3D {
                        width: block.width.min(level.width - x),
                        height: block.height.min(level.height - y),
                        depth: 1,
                    })
                    .memory(memory)
                    .memory_offset(offset),
            );
        }
        let images_bound = [vk::SparseImageMemoryBindInfo::default()
            .image(image.image)
            .binds(&tiles)];
        let opaque = [vk::SparseImageOpaqueMemoryBindInfo::default()
            .image(image.image)
            .binds(&packed)];
        let mut info = vk::BindSparseInfo::default();
        if !tiles.is_empty() {
            info = info.image_binds(&images_bound);
        }
        if !packed.is_empty() {
            info = info.image_opaque_binds(&opaque);
        }
        drop(images);
        self.bind_sparse(info)
    }
}
