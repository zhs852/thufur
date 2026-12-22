//! A DX stage's resources: the views and samplers the device binds, kept
//! for draws, and the descriptor set a draw writes from them. An unbound
//! view reads zero from an empty image or buffer of its shape.
use super::{
    INVALID, Vulkan,
    commands::{Shared, Staging},
    error, formats,
    images::{self, Image},
    pipelines,
    samplers::Comparison,
    shaders::Compiled,
    sm5::graphics_memory,
    unsupported,
};
use crate::backend::*;
use ash::vk;
use std::{collections::HashMap, slice};
use thufur_shader::spirv::dx::{self, Access, Numeric, Shape};
use thufur_svga::mips::TextureKind;

/// The words of a stage's integer registers its resources fill: their
/// bound bits, then how the shader computes comparisons.
pub type Bound = Vec<u32>;

/// What the device bound for one stage's shader: through `Geometry`, or
/// through `ShaderModel5` once the native extension is on.
pub struct Stage {
    resources: Vec<ThufurDXResourceView>,
    samplers: Samplers,
}

enum Samplers {
    Draw(Vec<draw::Sampler>),
    Native(Vec<ThufurSM5Sampler>),
}

impl Stage {
    pub(super) fn native(
        resources: &[ThufurDXResourceView],
        samplers: &[ThufurSM5Sampler],
    ) -> Self {
        Self {
            resources: resources.to_vec(),
            samplers: Samplers::Native(samplers.to_vec()),
        }
    }

    /// Whether a view bound here is of an image drawn into.
    pub(super) fn reads(&self, images: &HashMap<u32, Image>, shared: &Shared) -> bool {
        (self.resources.iter())
            .filter_map(|view| images.get(&view.texture))
            .any(|image| shared.holds(image))
    }
}

/// The views unbound arguments read: an image of each shape, numeric type
/// and access, and a texel buffer of each numeric type, sampled and stored.
#[derive(Default)]
pub struct Empty {
    images: Vec<(Shape, Numeric, Access, Image, vk::ImageView)>,
    /// Zeros that unbound texel and storage buffers read.
    zeros: Option<Staging>,
    texels: [Option<[vk::BufferView; 3]>; 2],
    /// The counter of a counted buffer bound without one, whose value
    /// D3D leaves undefined.
    counter: Option<Staging>,
}

impl Empty {
    pub fn destroy(&mut self, device: &ash::Device) {
        for (.., image, view) in self.images.drain(..) {
            // SAFETY: The GPU is idle and nothing else holds the view.
            unsafe { device.destroy_image_view(view, None) };
            image.free(device);
        }
        for view in self.texels.iter_mut().flat_map(Option::take).flatten() {
            // SAFETY: The GPU is idle and these are the last references to the buffer views.
            unsafe { device.destroy_buffer_view(view, None) };
        }
        for staging in [self.zeros.take(), self.counter.take()]
            .into_iter()
            .flatten()
        {
            staging.free(device);
        }
    }
}

/// The four-channel format of a numeric type.
fn wide(numeric: Numeric) -> vk::Format {
    match numeric {
        Numeric::Float => vk::Format::R8G8B8A8_UNORM,
        Numeric::Unsigned => vk::Format::R8G8B8A8_UINT,
        Numeric::Signed => vk::Format::R8G8B8A8_SINT,
    }
}

/// The format of a storage view for `access`, the bound one's unless
/// atomics update it.
fn storage_format(access: Access, format: vk::Format) -> Option<vk::Format> {
    match (access, format) {
        (Access::Atomic, vk::Format::R32_UINT | vk::Format::R32_SINT | vk::Format::R32_SFLOAT) => {
            Some(vk::Format::R32_UINT)
        }
        (Access::Atomic, _) => None,
        _ => Some(format),
    }
}

/// D3D permits a shader to skip an SRV whose type differs from the
/// declaration. Validate the view's range and bind a null view in that case.
fn matches_view(
    image: &Image,
    view: &ThufurDXResourceView,
    resource: &dx::Resource,
) -> Result<bool, i32> {
    if resource.access != Access::View {
        return Ok(true);
    }
    if image.texel.is_some() {
        return Ok(
            resource.shape == Shape::Buffer && formats::numeric(image.format) == resource.numeric
        );
    }
    let range = view.range;
    let layers = range.layers;
    if range.levels == 0
        || range.levels > image.levels.saturating_sub(range.first_level)
        || layers == 0
        || layers > image.layers.saturating_sub(range.first_layer)
    {
        return Err(INVALID);
    }
    let numeric = if thufur_svga::format::stencil_view(view.format) {
        Numeric::Unsigned
    } else if view.format == 0 || image.aspect != vk::ImageAspectFlags::COLOR {
        formats::numeric(image.format)
    } else {
        let format = formats::color(view.format);
        if format == vk::Format::UNDEFINED {
            return Err(INVALID);
        }
        formats::numeric(format)
    };
    let shape = resource.shape;
    let fits = match shape {
        Shape::Buffer => false,
        Shape::Cube | Shape::CubeArray => {
            image.extent.width == image.extent.height
                && range.first_layer.is_multiple_of(6)
                && layers.is_multiple_of(6)
                && (shape == Shape::CubeArray || layers == 6)
        }
        Shape::Texture2DArray | Shape::Texture2DMsArray => true,
        _ => layers == 1,
    };
    Ok(fits
        && numeric == resource.numeric
        && (shape == Shape::Texture3D) == (image.kind == TextureKind::Volume)
        && matches!(shape, Shape::Texture2DMs | Shape::Texture2DMsArray)
            == (image.samples != vk::SampleCountFlags::TYPE_1))
}

fn view_type(shape: Shape) -> vk::ImageViewType {
    match shape {
        Shape::Texture2DArray | Shape::Texture2DMsArray => vk::ImageViewType::TYPE_2D_ARRAY,
        Shape::Texture3D => vk::ImageViewType::TYPE_3D,
        Shape::Cube => vk::ImageViewType::CUBE,
        Shape::CubeArray => vk::ImageViewType::CUBE_ARRAY,
        _ => vk::ImageViewType::TYPE_2D,
    }
}

/// Static views share one bit per flag across the stage. Indexed views
/// need a type mask too, since one slot may have several declarations.
fn mark_view(
    bits: &mut [u32],
    argument: usize,
    resource: &dx::Resource,
    view: &ThufurDXResourceView,
    image: &Image,
) {
    let centered = view.flags & 4 != 0;
    let d16 = image.format == vk::Format::D16_UNORM;
    let alpha =
        resource.shape == Shape::Buffer && thufur_svga::pixels::texel_channels(image.svga) & 8 == 0;
    if resource.indexed {
        let at = dx::INDEXED_BASE + 4 * argument;
        bits[at] |= 1 << resource.shape.variant(resource.numeric);
        bits[at + 1] = 1
            | (u32::from(centered) * dx::VIEW_CENTERED)
            | (u32::from(d16) * dx::VIEW_D16)
            | (u32::from(alpha) * dx::VIEW_ALPHA);
    } else {
        for (base, set) in [
            (0, true),
            (dx::CENTERED, centered),
            (dx::COMPARE_D16, d16),
            (dx::BUFFER_DEFAULT_ALPHA, alpha),
        ] {
            bits[base as usize + argument / 32] |= u32::from(set) << (argument % 32);
        }
    }
}

/// A view's descriptor, as written into the set.
enum Written {
    Image(vk::DescriptorImageInfo),
    Storage(vk::DescriptorImageInfo),
    Texel(vk::BufferView),
}

impl Vulkan {
    /// The empty image an unbound view of `shape` reads.
    fn empty_image(
        &self,
        shape: Shape,
        numeric: Numeric,
        access: Access,
    ) -> Result<vk::ImageView, i32> {
        let empty = self.empty.borrow();
        let made = (empty.images.iter()).find(|m| (m.0, m.1, m.2) == (shape, numeric, access));
        if let Some((.., view)) = made {
            return Ok(*view);
        }
        drop(empty);
        let format = match access {
            Access::Atomic => vk::Format::R32_UINT,
            _ => wide(numeric),
        };
        let cube = matches!(shape, Shape::Cube | Shape::CubeArray);
        let mut made = images::Shape::flat(0, format, vk::ImageAspectFlags::COLOR, 1, 1);
        if cube {
            (made.kind, made.layers) = (TextureKind::Cube, 6);
        }
        if shape == Shape::Texture3D {
            made.kind = TextureKind::Volume;
        }
        if matches!(shape, Shape::Texture2DMs | Shape::Texture2DMsArray) {
            made.samples = vk::SampleCountFlags::TYPE_4;
        }
        let image =
            Image::new(&self.context, &mut self.commands.borrow_mut(), made).map_err(error)?;
        let info = vk::ImageViewCreateInfo::default()
            .image(image.image)
            .view_type(view_type(shape))
            .format(format)
            .subresource_range(image.range());
        // SAFETY: The image is live and the range is all of it.
        let view = match unsafe { self.device().create_image_view(&info, None) } {
            Ok(view) => view,
            Err(failure) => {
                self.commands.borrow_mut().retire(image);
                return Err(error(failure));
            }
        };
        let mut empty = self.empty.borrow_mut();
        empty.images.push((shape, numeric, access, image, view));
        Ok(view)
    }

    /// A buffer of one zero vector, for unbound texel and storage buffers.
    pub(super) fn zeros(&self) -> Result<vk::Buffer, i32> {
        if let Some(zeros) = &self.empty.borrow().zeros {
            return Ok(zeros.buffer);
        }
        let usage = vk::BufferUsageFlags::UNIFORM_TEXEL_BUFFER
            | vk::BufferUsageFlags::STORAGE_TEXEL_BUFFER
            | vk::BufferUsageFlags::STORAGE_BUFFER;
        let mut zeros = Staging::with_usage(&self.context, 16, usage).map_err(error)?;
        zeros.bytes_mut().fill(0);
        let buffer = zeros.buffer;
        self.empty.borrow_mut().zeros = Some(zeros);
        Ok(buffer)
    }

    /// The counter a counted buffer bound without one counts in.
    pub(super) fn spare_counter(&self) -> Result<vk::Buffer, i32> {
        if let Some(counter) = &self.empty.borrow().counter {
            return Ok(counter.buffer);
        }
        let counter = Staging::with_usage(&self.context, 4, vk::BufferUsageFlags::STORAGE_BUFFER)
            .map_err(error)?;
        let buffer = counter.buffer;
        self.empty.borrow_mut().counter = Some(counter);
        Ok(buffer)
    }

    /// The empty texel buffer an unbound buffer view reads, or a written
    /// typed UAV buffer stores to.
    pub(super) fn empty_texels(
        &self,
        numeric: Numeric,
        stored: bool,
    ) -> Result<vk::BufferView, i32> {
        let index = numeric as usize;
        if let Some(views) = &self.empty.borrow().texels[usize::from(stored)] {
            return Ok(views[index]);
        }
        let buffer = self.zeros()?;
        let mut views = [vk::BufferView::null(); 3];
        for (view, numeric) in
            views
                .iter_mut()
                .zip([Numeric::Float, Numeric::Unsigned, Numeric::Signed])
        {
            let info = vk::BufferViewCreateInfo::default()
                .buffer(buffer)
                .format(wide(numeric))
                .range(vk::WHOLE_SIZE);
            // SAFETY: The buffer is live and texel-usable.
            *view = unsafe { self.device().create_buffer_view(&info, None) }.map_err(error)?;
        }
        self.empty.borrow_mut().texels[usize::from(stored)] = Some(views);
        Ok(views[index])
    }

    /// The storage view of a UAV's image: in the UAV's format, or as
    /// `R32_UINT` for atomics, at one level.
    fn storage_view(
        &self,
        image: &Image,
        bound: &ThufurDXResourceView,
        resource: &dx::Resource,
    ) -> Result<vk::ImageView, i32> {
        let viewed = match bound.format {
            0 => image.format,
            view => formats::color(view),
        };
        let format = storage_format(resource.access, viewed).ok_or(INVALID)?;
        let shape = resource.shape;
        let range = bound.range;
        let layers = match shape {
            Shape::Texture2DArray => range.layers,
            _ => 1,
        };
        if image.aspect != vk::ImageAspectFlags::COLOR
            || format == vk::Format::UNDEFINED
            || (resource.access == Access::Storage && formats::numeric(format) != resource.numeric)
            || (shape == Shape::Texture3D) != (image.kind == TextureKind::Volume)
            || image.samples != vk::SampleCountFlags::TYPE_1
            || range.first_level >= image.levels
            || (shape != Shape::Texture3D
                && (layers == 0 || layers > image.layers.saturating_sub(range.first_layer)))
        {
            return Err(INVALID);
        }
        let depth = image.level_extent(range.first_level).depth;
        if shape == Shape::Texture3D
            && (range.layers == 0 || range.layers > depth.saturating_sub(range.first_layer))
        {
            return Err(INVALID);
        }
        if !image.storage
            || !self
                .format_features(format)
                .contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
        {
            return Err(unsupported("typed UAVs of this format", INVALID));
        }
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(image.image)
            .view_type(view_type(shape))
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: range.first_level,
                level_count: 1,
                base_array_layer: if shape == Shape::Texture3D {
                    0
                } else {
                    range.first_layer
                },
                layer_count: layers,
            });
        // SAFETY: The image is live and the range lies inside it.
        let view = unsafe { self.device().create_image_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    /// The view of a bound image as `resource` declares it.
    fn image_view(
        &self,
        image: &Image,
        bound: &ThufurDXResourceView,
        resource: &dx::Resource,
    ) -> Result<vk::ImageView, i32> {
        let depth = image.aspect != vk::ImageAspectFlags::COLOR;
        let stencil = thufur_svga::format::stencil_view(bound.format);
        let mut format = match bound.format {
            0 => image.format,
            _ if depth => image.format,
            view => formats::color(view),
        };
        if bound.flags & 1 != 0 && !depth {
            format = formats::srgb(format)
                .ok_or_else(|| unsupported("sRGB views of this format", INVALID))?;
        }
        let shape = resource.shape;
        let range = bound.range;
        let layers = range.layers;
        let opaque = formats::opaque(match bound.format {
            0 => image.svga,
            view => view,
        });
        let (aspect, components) = if depth {
            formats::depth_view(image.aspect, stencil).ok_or(INVALID)?
        } else if opaque {
            (
                image.aspect,
                vk::ComponentMapping {
                    a: vk::ComponentSwizzle::ONE,
                    ..Default::default()
                },
            )
        } else {
            (image.aspect, vk::ComponentMapping::default())
        };
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(image.image)
            .view_type(view_type(shape))
            .format(format)
            .components(components)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: range.first_level,
                level_count: range.levels,
                base_array_layer: range.first_layer,
                layer_count: layers,
            });
        // SAFETY: The image is live and the range lies inside it.
        let view = unsafe { self.device().create_image_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    /// The texel buffer view a buffer view's image carries.
    fn texel_view(&self, image: &Image) -> Result<vk::BufferView, i32> {
        let texel = image.texel.as_ref().ok_or(INVALID)?;
        // SAFETY: `physical` is the instance's device.
        let features = unsafe {
            self.context
                .instance
                .get_physical_device_format_properties(self.context.physical, image.format)
        }
        .buffer_features;
        if !features.contains(vk::FormatFeatureFlags::UNIFORM_TEXEL_BUFFER) {
            return Err(unsupported("buffer views of this format", INVALID));
        }
        let info = vk::BufferViewCreateInfo::default()
            .buffer(texel.buffer)
            .format(image.format)
            // Small allocations are rounded up to a word, not part of the view.
            .range(texel.bytes as u64);
        // SAFETY: The buffer is live and texel-usable.
        let view = unsafe { self.device().create_buffer_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    /// The texture arguments of `program` whose comparisons its shader
    /// computes, as the views bound there are color.
    pub(super) fn computed(&self, program: &Compiled, bound: Handle) -> u128 {
        // SAFETY: As in `stage_set`.
        let Some(bound) = (unsafe { bound.cast::<Stage>().as_ref() }) else {
            return 0;
        };
        let images = self.images.borrow();
        let color = |r: &&dx::Resource| {
            (bound.resources.get(r.argument))
                .and_then(|view| images.get(&view.texture))
                .is_some_and(|image| image.aspect == vk::ImageAspectFlags::COLOR)
        };
        (program.resources.iter())
            .filter(|r| r.compared != 0 && r.argument < 128)
            .filter(color)
            .fold(0, |mask, r| mask | 1 << r.argument)
    }

    /// A traditional stage's resource set for `program`, written from what
    /// the device bound, and its bound bits; its shader computes the
    /// comparisons of the arguments in `computed`.
    pub(super) fn stage_set(
        &self,
        program: &Compiled,
        stage: vk::ShaderStageFlags,
        bound: Handle,
        storage: Handle,
        computed: u128,
    ) -> Result<(vk::DescriptorSet, Bound), i32> {
        let memory = graphics_memory(program, storage)?;
        // SAFETY: A set handle is a stage the device holds until it
        // releases it.
        let bound = unsafe { bound.cast::<Stage>().as_ref() };
        self.bound_set(program, stage, bound, memory, computed)
    }

    /// A DX stage's resource set for `program`, from what the device bound
    /// for it.
    pub(super) fn bound_set(
        &self,
        program: &Compiled,
        stage: vk::ShaderStageFlags,
        bound: Option<&Stage>,
        memory: &[ThufurSM5Memory],
        computed: u128,
    ) -> Result<(vk::DescriptorSet, Bound), i32> {
        let layout = self.stage_layout(program, stage)?;
        let views = bound.map_or(&[][..], |b| &b.resources);
        let sampler = |slot: u32, computing: bool| {
            let slot = slot as usize;
            let state = match bound.map(|b| &b.samplers) {
                Some(Samplers::Native(states)) => {
                    let state = states.get(slot).ok_or(INVALID)?;
                    let comparison = Comparison::new(state.compare, state.mag);
                    return Ok((self.sm5_sampler(state, computing)?, comparison));
                }
                Some(Samplers::Draw(states)) => states.get(slot).copied(),
                None => None,
            };
            let state = state.unwrap_or_default();
            let compare = (state.compare != 0 && !computing)
                .then(|| vk::CompareOp::from_raw(state.compare as i32 - 1));
            let comparison = Comparison::new(state.compare, state.mag);
            Ok((self.sampler(&state, 1, false, compare)?, comparison))
        };
        self.resource_set(program, layout, views, sampler, memory, computed)
    }

    /// A DX stage's resource set for `program`, written from the views,
    /// samplers and buffers bound, and its bound words: the bits of the
    /// texture arguments in the first eight, then those of the buffers,
    /// then how the shader computes the comparisons of the arguments in
    /// `computed`, whose samplers leave them out.
    pub(super) fn resource_set(
        &self,
        program: &Compiled,
        layout: vk::DescriptorSetLayout,
        views: &[ThufurDXResourceView],
        sampler: impl Fn(u32, bool) -> Result<(vk::Sampler, Comparison), i32>,
        memory: &[ThufurSM5Memory],
        computed: u128,
    ) -> Result<(vk::DescriptorSet, Bound), i32> {
        if pipelines::rooted(program) {
            let set = self
                .commands
                .borrow_mut()
                .descriptors(self.device(), layout)
                .map_err(error)?;
            return Ok((set, Vec::new()));
        }
        let storage = self.storage(program, memory)?;
        let set = self
            .commands
            .borrow_mut()
            .descriptors(self.device(), layout)
            .map_err(error)?;
        let images = self.images.borrow();
        let extra = if dx::indexed_views(&program.program) {
            4 * dx::SRVS as usize
        } else {
            0
        };
        let mut bits = vec![0; dx::INDEXED_BASE + extra];
        for (binding, view) in program
            .storage
            .iter()
            .zip(memory)
            .filter(|(binding, _)| binding.indexed != 0)
        {
            let base = dx::INDEXED_BASE + 4 * binding.index as usize;
            let row = bits.get_mut(base..base + 4).ok_or(INVALID)?;
            row[2] = if view.kind == 3 {
                u32::MAX
            } else {
                view.stride
            };
            row[3] = if view.kind == 1 {
                view.bytes
            } else {
                view.elements
            };
        }
        bits[dx::STORAGE_BOUND as usize..dx::COMPARE_LINEAR as usize]
            .copy_from_slice(&storage.bound);
        let (mut computing, mut comparing) = (0u16, 0u16);
        let (mut unorm, mut float) = (0u16, 0u16);
        let mut written = Vec::new();
        for resource in &program.resources {
            for element in 0..resource.count() {
                let argument = resource.argument + element as usize;
                let view = views.get(argument).filter(|view| view.texture != u32::MAX);
                let matched = match view {
                    Some(view) => {
                        let image = images
                            .get(&view.texture)
                            .and_then(|i| i.plane(view.format))
                            .ok_or(INVALID)?;
                        matches_view(image, view, resource)?.then_some((view, image))
                    }
                    None => None,
                };
                if let Some((view, image)) = matched {
                    mark_view(&mut bits, argument, resource, view, image);
                    if image.aspect != vk::ImageAspectFlags::COLOR {
                        comparing |= resource.compared;
                    } else if resource.compared != 0 {
                        if argument >= u128::BITS as usize || computed & 1 << argument == 0 {
                            return Err(unsupported(
                                "depth comparison of color images in this stage",
                                INVALID,
                            ));
                        }
                        computing |= resource.compared;
                        let format = match view.format {
                            0 => image.format,
                            format => formats::color(format),
                        };
                        match format {
                            vk::Format::R16_UNORM => unorm |= resource.compared,
                            _ => float |= resource.compared,
                        }
                    }
                }
                let descriptor = if resource.shape == Shape::Buffer {
                    Written::Texel(match matched {
                        Some((_, image)) => self.texel_view(image)?,
                        None => self.empty_texels(resource.numeric, false)?,
                    })
                } else {
                    let image_view = match matched {
                        None => {
                            self.empty_image(resource.shape, resource.numeric, resource.access)?
                        }
                        Some((view, image)) if resource.access == Access::View => {
                            self.image_view(image, view, resource)?
                        }
                        Some((view, image)) => {
                            let handle = self.storage_view(image, view, resource)?;
                            if resource.shape == Shape::Texture3D {
                                let word =
                                    dx::volume_slices(&program.program, argument).ok_or(INVALID)?;
                                bits[word as usize] =
                                    view.range.first_layer | view.range.layers << 16;
                            }
                            handle
                        }
                    };
                    let info = vk::DescriptorImageInfo::default()
                        .image_view(image_view)
                        .image_layout(vk::ImageLayout::GENERAL);
                    match resource.access {
                        Access::View => Written::Image(info),
                        _ => Written::Storage(info),
                    }
                };
                written.push((resource.binding(), element, descriptor));
            }
        }
        if computing & comparing != 0 || unorm & float != 0 {
            return Err(unsupported(
                "a sampler comparing views of different formats",
                INVALID,
            ));
        }
        let mut samplers = Vec::new();
        for slot in (0..dx::SAMPLER_COUNT).filter(|s| program.samplers & 1 << s != 0) {
            let computes = computing & 1 << slot != 0;
            let (made, comparison) = sampler(slot, computes)?;
            if computes {
                let functions = &mut bits[dx::COMPARE_FUNCTIONS as usize + slot as usize / 8];
                let unorm = u32::from(unorm & 1 << slot != 0) << 3;
                *functions |= (comparison.function.as_raw() as u32 | unorm) << (4 * (slot % 8));
                bits[dx::COMPARE_LINEAR as usize] |= u32::from(comparison.linear) << slot;
            }
            let info = vk::DescriptorImageInfo {
                sampler: made,
                ..Default::default()
            };
            samplers.push((slot, info));
        }
        let mut writes = Vec::new();
        for &(binding, element, ref descriptor) in &written {
            let write = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .dst_array_element(element);
            writes.push(match descriptor {
                Written::Image(info) => write
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(slice::from_ref(info)),
                Written::Storage(info) => write
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(slice::from_ref(info)),
                Written::Texel(view) => write
                    .descriptor_type(vk::DescriptorType::UNIFORM_TEXEL_BUFFER)
                    .texel_buffer_view(slice::from_ref(view)),
            });
        }
        let indexed = dx::indexed_samplers(&program.program);
        for &(slot, ref info) in &samplers {
            let (binding, element) = if indexed {
                (dx::SAMPLERS, slot)
            } else {
                (dx::SAMPLERS + slot, 0)
            };
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .dst_array_element(element)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(slice::from_ref(info)),
            );
        }
        if !storage.buffers.is_empty() {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(dx::STORAGE)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&storage.buffers),
            );
        }
        for (k, info) in &storage.counters {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(dx::COUNTERS + k)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(slice::from_ref(info)),
            );
        }
        for (k, view) in &storage.texels {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(dx::TYPED + k)
                    .descriptor_type(vk::DescriptorType::STORAGE_TEXEL_BUFFER)
                    .texel_buffer_view(slice::from_ref(view)),
            );
        }
        // SAFETY: The set is unused and every write's infos are live.
        unsafe { self.device().update_descriptor_sets(&writes, &[]) };
        Ok((set, bits))
    }
}

impl Geometry for Vulkan {
    fn draw(&self, draw: &ThufurGeometryDraw) -> i32 {
        self.built(|| self.geometry(draw))
    }

    fn bindings(
        &self,
        _stage: u32,
        _shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[draw::Sampler],
    ) -> Option<Handle> {
        let stage = Box::new(Stage {
            resources: resources.to_vec(),
            samplers: Samplers::Draw(samplers.to_vec()),
        });
        Some(Box::into_raw(stage).cast())
    }

    fn release_bindings(&self, bindings: Handle) {
        if !bindings.is_null() {
            // SAFETY: The handle came from `bindings`, and the device
            // releases it once.
            drop(unsafe { Box::from_raw(bindings.cast::<Stage>()) });
        }
    }
}
