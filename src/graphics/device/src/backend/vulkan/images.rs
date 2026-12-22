//! A surface's image: made in the general layout, which it keeps, and
//! cleared to zero.
use super::{
    commands::{Commands, Staging},
    context::Context,
    formats,
};
use ash::vk;
use thufur_driver_protocol::allocation::resource::nv12_plane;
use thufur_svga::{mips::TextureKind, pixels};

pub struct Image {
    pub image: vk::Image,
    memory: vk::DeviceMemory,
    /// The SVGA3D format.
    pub svga: u32,
    pub format: vk::Format,
    pub aspect: vk::ImageAspectFlags,
    pub kind: TextureKind,
    /// The base level's size.
    pub extent: vk::Extent3D,
    pub levels: u32,
    pub layers: u32,
    pub samples: vk::SampleCountFlags,
    pub bytes: u64,
    /// Whether UAVs can view it as storage.
    pub storage: bool,
    /// How draws sample a depth image: 1 compares, as D3D9 samples a
    /// shadow map; 0 reads the depth into every channel; 2 is a DX view's,
    /// which a DX shader compares or reads as (D, 0, 0, 1) itself.
    pub compare: u32,
    /// The elements a DX buffer view copied for this image, which shaders
    /// read as a texel buffer rather than the image itself.
    pub texel: Option<Staging>,
    /// NV12 uses independently renderable R8 and RG8 planes. The luma
    /// image owns both and accounts for their combined allocation.
    pub chroma: Option<Box<Image>>,
    /// A reserved image's tiles, which bind one by one.
    pub sparse: Option<Sparse>,
}

/// D3D12's tile, which a reserved image's sparse block must be.
pub const TILE: u64 = 0x1_0000;

/// Where a reserved image's tiles sit: levels before `first_packed` in
/// blocks of `granularity`, the rest in each layer's tail of whole tiles.
#[derive(Clone, Copy)]
pub struct Sparse {
    pub granularity: vk::Extent3D,
    pub first_packed: u32,
    pub tail_offset: u64,
    pub tail_stride: u64,
    pub tail_bytes: u64,
}

/// What an image holds, before it exists.
#[derive(Clone, Copy)]
pub struct Shape {
    pub svga: u32,
    pub format: vk::Format,
    pub aspect: vk::ImageAspectFlags,
    pub kind: TextureKind,
    pub extent: vk::Extent3D,
    pub levels: u32,
    pub layers: u32,
    pub samples: vk::SampleCountFlags,
}

impl Shape {
    /// A single-level 2D image.
    pub fn flat(
        svga: u32,
        format: vk::Format,
        aspect: vk::ImageAspectFlags,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            svga,
            format,
            aspect,
            kind: TextureKind::Flat,
            extent: vk::Extent3D {
                width,
                height,
                depth: 1,
            },
            levels: 1,
            layers: 1,
            samples: vk::SampleCountFlags::TYPE_1,
        }
    }
}

impl Image {
    pub fn new(
        context: &Context,
        commands: &mut Commands,
        shape: Shape,
    ) -> Result<Self, vk::Result> {
        let device = &context.device;
        let (image, usage, requirements) = Self::create(context, &shape, None, false)?;
        let memory = context
            .bind(requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .and_then(|memory| {
                // SAFETY: The memory is new and fits the image.
                unsafe { device.bind_image_memory(image, memory, 0) }
                    .map(|()| memory)
                    .inspect_err(|_| unsafe { device.free_memory(memory, None) })
            })
            .inspect_err(|_| {
                // SAFETY: The image was never used.
                unsafe { device.destroy_image(image, None) }
            })?;
        let made = Self::made(image, memory, shape, usage, requirements.size);
        made.initialize(device, commands, true);
        Ok(made)
    }

    /// An image at `offset` of memory it does not own, keeping what the
    /// memory holds: a D3D12 placed resource may alias live contents.
    /// Imported memory names its `handles`.
    pub fn placed(
        context: &Context,
        commands: &mut Commands,
        shape: Shape,
        memory: (vk::DeviceMemory, u32),
        offset: u64,
        handles: Option<vk::ExternalMemoryHandleTypeFlags>,
    ) -> Result<Self, vk::Result> {
        let device = &context.device;
        let (image, usage, requirements) = Self::create(context, &shape, handles, false)?;
        let bound = if requirements.memory_type_bits & 1 << memory.1 == 0
            || !offset.is_multiple_of(requirements.alignment)
        {
            Err(vk::Result::ERROR_FEATURE_NOT_PRESENT)
        } else {
            // SAFETY: The caller's memory covers the image at `offset`.
            unsafe { device.bind_image_memory(image, memory.0, offset) }
        };
        if let Err(failure) = bound {
            // SAFETY: The image was never used.
            unsafe { device.destroy_image(image, None) };
            return Err(failure);
        }
        let made = Self::made(image, vk::DeviceMemory::null(), shape, usage, 0);
        made.initialize(device, commands, false);
        Ok(made)
    }

    /// The bytes and alignment a placed image of `shape` takes.
    pub fn requirements(
        context: &Context,
        shape: &Shape,
        handles: Option<vk::ExternalMemoryHandleTypeFlags>,
    ) -> Option<vk::MemoryRequirements> {
        let (image, _, requirements) = Self::create(context, shape, handles, false).ok()?;
        // SAFETY: The image was never used.
        unsafe { context.device.destroy_image(image, None) };
        Some(requirements)
    }

    /// A reserved image, none of its tiles bound, whose tiles bind memory
    /// of type `memory_type` where one is named.
    pub fn reserved(
        context: &Context,
        commands: &mut Commands,
        shape: Shape,
        handles: Option<vk::ExternalMemoryHandleTypeFlags>,
        memory_type: Option<u32>,
    ) -> Option<Self> {
        let (image, usage, requirements) = Self::create(context, &shape, handles, true).ok()?;
        let Some(sparse) = Self::sparse_layout(context, image, &shape, requirements, memory_type)
        else {
            // SAFETY: The image was never used.
            unsafe { context.device.destroy_image(image, None) };
            return None;
        };
        let mut made = Self::made(image, vk::DeviceMemory::null(), shape, usage, 0);
        made.sparse = Some(sparse);
        made.initialize(&context.device, commands, false);
        Some(made)
    }

    /// Where a reserved image of `shape` would have its tiles.
    pub fn reserved_layout(
        context: &Context,
        shape: &Shape,
        handles: Option<vk::ExternalMemoryHandleTypeFlags>,
        memory_type: Option<u32>,
    ) -> Option<Sparse> {
        let (image, _, requirements) = Self::create(context, shape, handles, true).ok()?;
        let sparse = Self::sparse_layout(context, image, shape, requirements, memory_type);
        // SAFETY: The image was never used.
        unsafe { context.device.destroy_image(image, None) };
        sparse
    }

    /// A sparse image's tiles, if they are D3D12's: one plane with all the
    /// image's aspects in 64 KiB blocks, a 2D block shape, and a tail per
    /// layer.
    fn sparse_layout(
        context: &Context,
        image: vk::Image,
        shape: &Shape,
        requirements: vk::MemoryRequirements,
        memory_type: Option<u32>,
    ) -> Option<Sparse> {
        if requirements.alignment != TILE
            || memory_type.is_some_and(|t| requirements.memory_type_bits & 1 << t == 0)
        {
            return None;
        }
        // SAFETY: The image is live.
        let sparse = unsafe { context.device.get_image_sparse_memory_requirements(image) };
        let [layout] = sparse[..] else {
            return None;
        };
        let properties = layout.format_properties;
        let first_packed = layout.image_mip_tail_first_lod.min(shape.levels);
        let tail_bytes = if first_packed < shape.levels {
            layout.image_mip_tail_size
        } else {
            0
        };
        let single = properties
            .flags
            .contains(vk::SparseImageFormatFlags::SINGLE_MIPTAIL);
        // lavapipe names a depth image's one plane COLOR.
        let plane = properties.aspect_mask;
        if (plane != shape.aspect && plane != vk::ImageAspectFlags::COLOR)
            || properties.image_granularity.depth != 1
            || !tail_bytes.is_multiple_of(TILE)
            || (single && tail_bytes != 0 && shape.layers > 1)
        {
            return None;
        }
        Some(Sparse {
            granularity: properties.image_granularity,
            first_packed,
            tail_offset: layout.image_mip_tail_offset,
            tail_stride: layout.image_mip_tail_stride,
            tail_bytes,
        })
    }

    /// An image of `shape` without memory, with its usage and what memory
    /// it needs; one for imported memory names its `handles`, and a
    /// `sparse` one binds its memory block by block.
    fn create(
        context: &Context,
        shape: &Shape,
        handles: Option<vk::ExternalMemoryHandleTypeFlags>,
        sparse: bool,
    ) -> Result<(vk::Image, vk::ImageUsageFlags, vk::MemoryRequirements), vk::Result> {
        let device = &context.device;
        // SAFETY: `physical` is the instance's device.
        let features = unsafe {
            context
                .instance
                .get_physical_device_format_properties(context.physical, shape.format)
        }
        .optimal_tiling_features;
        let color = shape.aspect == vk::ImageAspectFlags::COLOR;
        let mut usage = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
        if features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
            usage |= vk::ImageUsageFlags::SAMPLED;
        }
        if color && features.contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT) {
            usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
        }
        if !color && features.contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT) {
            usage |= vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT;
        }
        let transfers = vk::FormatFeatureFlags::TRANSFER_SRC | vk::FormatFeatureFlags::TRANSFER_DST;
        if !features.contains(transfers)
            || usage & !(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
                == vk::ImageUsageFlags::empty()
        {
            return Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED);
        }
        let (image_type, flags) = match shape.kind {
            // A draw renders into a volume's slices as a 2D array.
            TextureKind::Volume => (
                vk::ImageType::TYPE_3D,
                vk::ImageCreateFlags::TYPE_2D_ARRAY_COMPATIBLE,
            ),
            // SVGA stores a cube array as a 2D array of faces.
            TextureKind::Cube | TextureKind::Array
                if shape.layers >= 6
                    && shape.extent.width == shape.extent.height
                    && shape.samples == vk::SampleCountFlags::TYPE_1 =>
            {
                (
                    vk::ImageType::TYPE_2D,
                    vk::ImageCreateFlags::CUBE_COMPATIBLE,
                )
            }
            _ => (vk::ImageType::TYPE_2D, vk::ImageCreateFlags::empty()),
        };
        let mut flags = flags | vk::ImageCreateFlags::MUTABLE_FORMAT;
        if sparse {
            flags |= vk::ImageCreateFlags::SPARSE_BINDING
                | vk::ImageCreateFlags::SPARSE_RESIDENCY
                | vk::ImageCreateFlags::SPARSE_ALIASED;
        }
        // Any color image may be a UAV, whose view may take storage where
        // the image's own format cannot, as an sRGB image's linear one does.
        let extended = flags | vk::ImageCreateFlags::EXTENDED_USAGE;
        if color && shape.samples == vk::SampleCountFlags::TYPE_1 {
            // SAFETY: `physical` is the instance's device.
            let storable = unsafe {
                context
                    .instance
                    .get_physical_device_image_format_properties(
                        context.physical,
                        shape.format,
                        image_type,
                        vk::ImageTiling::OPTIMAL,
                        usage | vk::ImageUsageFlags::STORAGE,
                        extended,
                    )
            };
            if storable.is_ok() {
                usage |= vk::ImageUsageFlags::STORAGE;
                flags = extended;
            }
        }
        let mut external = vk::ExternalMemoryImageCreateInfo::default();
        let mut info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(image_type)
            .format(shape.format)
            .extent(shape.extent)
            .mip_levels(shape.levels)
            .array_layers(shape.layers)
            .samples(shape.samples)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        if let Some(handles) = handles {
            external = external.handle_types(handles);
            info = info.push_next(&mut external);
        }
        // SAFETY: The device and the create info are live.
        let image = unsafe { device.create_image(&info, None) }?;
        // SAFETY: The image is live.
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        Ok((image, usage, requirements))
    }

    fn made(
        image: vk::Image,
        memory: vk::DeviceMemory,
        shape: Shape,
        usage: vk::ImageUsageFlags,
        bytes: u64,
    ) -> Self {
        Self {
            image,
            memory,
            svga: shape.svga,
            format: shape.format,
            aspect: shape.aspect,
            kind: shape.kind,
            extent: shape.extent,
            levels: shape.levels,
            layers: shape.layers,
            samples: shape.samples,
            bytes,
            storage: usage.contains(vk::ImageUsageFlags::STORAGE),
            compare: 0,
            texel: None,
            chroma: None,
            sparse: None,
        }
    }

    /// Moves the new image to the general layout, clearing it if `clear`.
    fn initialize(&self, device: &ash::Device, commands: &mut Commands, clear: bool) {
        let buffer = commands.record(device);
        let range = self.range();
        let barrier = [vk::ImageMemoryBarrier2::default()
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::GENERAL)
            .image(self.image)
            .subresource_range(range)];
        // SAFETY: The buffer is recording and the image is live.
        unsafe {
            device.cmd_pipeline_barrier2(
                buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&barrier),
            );
            let color = self.aspect == vk::ImageAspectFlags::COLOR;
            if clear && color && !is_compressed(self.format) {
                device.cmd_clear_color_image(
                    buffer,
                    self.image,
                    vk::ImageLayout::GENERAL,
                    &vk::ClearColorValue::default(),
                    &[range],
                );
            } else if clear && !color {
                device.cmd_clear_depth_stencil_image(
                    buffer,
                    self.image,
                    vk::ImageLayout::GENERAL,
                    &vk::ClearDepthStencilValue::default(),
                    &[range],
                );
            }
        }
    }

    pub fn range(&self) -> vk::ImageSubresourceRange {
        vk::ImageSubresourceRange {
            aspect_mask: self.aspect,
            base_mip_level: 0,
            level_count: self.levels,
            base_array_layer: 0,
            // A volume viewed as an array of its slices counts them as its
            // layers under maintenance9, and its one layer before.
            layer_count: if self.kind == TextureKind::Volume {
                vk::REMAINING_ARRAY_LAYERS
            } else {
                self.layers
            },
        }
    }

    /// The usage of a view that draws into the image. A view states its
    /// usage, since it otherwise takes all of the image's, storage
    /// included, which its format, as an sRGB one, may not support.
    pub fn attachment(&self) -> vk::ImageUsageFlags {
        if self.aspect == vk::ImageAspectFlags::COLOR {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
        } else {
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
        }
    }

    pub fn level_extent(&self, level: u32) -> vk::Extent3D {
        vk::Extent3D {
            width: (self.extent.width >> level).max(1),
            height: (self.extent.height >> level).max(1),
            depth: (self.extent.depth >> level).max(1),
        }
    }

    /// One face's or layer's level, as copies name it.
    pub fn layers_of(&self, face: u32, level: u32) -> Option<vk::ImageSubresourceLayers> {
        (face < self.layers && level < self.levels).then_some(vk::ImageSubresourceLayers {
            aspect_mask: self.aspect,
            mip_level: level,
            base_array_layer: face,
            layer_count: 1,
        })
    }

    pub fn plane(&self, view: u32) -> Option<&Image> {
        match self.chroma.as_deref() {
            Some(chroma) if nv12_plane(view)? == 1 => Some(chroma),
            _ => Some(self),
        }
    }

    pub fn free(self, device: &ash::Device) {
        if let Some(chroma) = self.chroma {
            chroma.free(device);
        }
        if let Some(texel) = self.texel {
            texel.free(device);
        }
        // SAFETY: The GPU is done with the image, which goes with its memory
        // unless it was placed in memory it does not own, which is null.
        unsafe {
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

fn is_compressed(format: vk::Format) -> bool {
    (vk::Format::BC1_RGB_UNORM_BLOCK.as_raw()..=vk::Format::BC7_SRGB_BLOCK.as_raw())
        .contains(&format.as_raw())
}

/// The texels on a side of an SVGA3D format's block, and its bytes.
pub fn block(format: u32) -> Option<(u32, u32)> {
    let (side, unit) = if formats::compressed(format) {
        (
            4,
            if matches!(format, 15 | 108 | 109) {
                8
            } else {
                16
            },
        )
    } else if let Some((_, _, unit)) = formats::depth(format) {
        (1, unit)
    } else {
        let packed = pixels::color_unit(format);
        (
            1,
            if packed != 0 {
                packed
            } else {
                pixels::texel_unit(format)
            },
        )
    };
    (unit != 0).then_some((side, unit))
}

/// The bytes a level of an SVGA3D format takes, packed tightly.
pub fn level_bytes(format: u32, extent: vk::Extent3D) -> Option<usize> {
    let (side, unit) = block(format)?;
    let blocks = extent.width.div_ceil(side) as usize * extent.height.div_ceil(side) as usize;
    Some(blocks * extent.depth as usize * unit as usize)
}
