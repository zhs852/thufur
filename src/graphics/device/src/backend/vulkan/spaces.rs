//! D3D12 address spaces. A space's windows are sparse buffers whose pages
//! bind its segment's memory, which shaders reach by device address
//! through the window table. Views and samplers fill descriptor arrays that
//! a D3D12 pipeline binds at `dx::HEAP_SETS`: a root block names the two
//! sets by their handles in `views` and `samplers`, and the view and
//! sampler parameters and the window table by device address; 64-bit
//! atomics are Vulkan's, so the block names no lock words. Each array starts
//! with a null descriptor for each image type it holds.
use super::{Vulkan, commands::Staging, formats, images::block};
use crate::backend::*;
use crate::report::{self, Severity};
use ash::vk;
use std::collections::HashMap;
use thufur_driver_protocol::{
    dx12::{SAMPLER_TABLE, UAV_MAPPING, VIEW_HEAP_SIZE, VIEW_TABLE, view_class},
    registers as ext,
};
use thufur_shader::spirv::dx;
use thufur_svga::mips::TextureKind;
use zerocopy::{FromZeros, Immutable, IntoBytes};

pub(super) const TILE: u64 = 1 << 16;
/// A window fits a 32-bit vertex and index offset.
const WINDOW_BITS_MAX: u32 = 31;
/// D3D12's per-process limit, in windows of the largest size.
const SPACE_BITS: u32 = 40;
const FIRST_VIEWS: u32 = 1024;
/// The image descriptors a pipeline's stage sets take beside the heap's.
const STAGE_IMAGES: u32 = 4096;

const TABLE_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::STORAGE_BUFFER.as_raw()
        | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS.as_raw(),
);

/// A view's parameters as shaders read them: `flags` bit 0 says the entry
/// is a view, bit 1 that it reads a missing alpha, bit 2 that it takes
/// a D16 comparison reference, bit 4 that it is
/// multisampled, bit 5 that a storage view sits beside the sampled one and
/// bit 6 that an R64_UINT one does in the storage array's second half;
/// bits 8 to 11 hold its `view_class` shape.
#[repr(C)]
#[derive(Clone, Copy, Default, IntoBytes, Immutable)]
struct ViewParams {
    flags: u32,
    slices: u32,
}

const _: () = assert!(size_of::<ViewParams>() == dx::VIEW_PARAM_BYTES as usize);

/// A sampler's parameters as shaders read them, laid out as the Metal
/// backend's: `shadow` bit 28 says its coordinates are not normalized.
#[repr(C)]
#[derive(Clone, Copy, Default, IntoBytes, Immutable)]
struct SamplerParams {
    state: [u32; 4],
    bias: f32,
    address_w: u32,
    shadow: u32,
    min_lod: f32,
    max_lod: f32,
    anisotropy: u32,
    reserved: [u32; 2],
    border: [f32; 4],
}

const _: () = assert!(size_of::<SamplerParams>() == 64);

struct Window {
    buffer: vk::Buffer,
    /// The native buffer the device names it by.
    handle: Handle,
}

#[derive(Default)]
struct Viewed {
    sampled: Option<vk::ImageView>,
    storage: Option<vk::ImageView>,
    wide: Option<vk::ImageView>,
}

impl Viewed {
    fn views(&self) -> impl Iterator<Item = vk::ImageView> {
        [self.sampled, self.storage, self.wide]
            .into_iter()
            .flatten()
    }
}

struct Space {
    memory: (vk::DeviceMemory, u32),
    bits: u32,
    windows: HashMap<u32, Window>,
    table: Staging,
    view_params: Staging,
    sampler_params: Staging,
    capacity: u32,
    pool: vk::DescriptorPool,
    sets: [vk::DescriptorSet; 2],
    views: HashMap<u32, Viewed>,
    samplers: HashMap<u32, vk::Sampler>,
    /// Stream-output targets by their address and their counter's.
    targets: HashMap<(u64, u64), Handle>,
}

/// Mutable descriptors let a million D3D12 views fit in a million Vulkan
/// slots. Separate arrays also support drivers without mutable descriptors.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Views {
    #[default]
    Separate,
    /// The second half of the storage array holds R64_UINT aliases.
    Wide,
    Mutable,
}

impl Views {
    fn counts(self, capacity: u32) -> [u32; 2] {
        match self {
            Self::Separate => [capacity + 1, capacity + 1],
            Self::Wide => [capacity + 1, 2 * capacity + 1],
            Self::Mutable => [capacity + 2, 0],
        }
    }

    fn first_type(self) -> vk::DescriptorType {
        match self {
            Self::Mutable => vk::DescriptorType::MUTABLE_EXT,
            _ => vk::DescriptorType::SAMPLED_IMAGE,
        }
    }
}

const IMAGE_TYPES: &[vk::DescriptorType] = &[
    vk::DescriptorType::SAMPLED_IMAGE,
    vk::DescriptorType::STORAGE_IMAGE,
];

/// The spaces, by the handles the device holds: numbers from one.
#[derive(Default)]
pub struct Held {
    held: HashMap<usize, Space>,
    last: usize,
    /// The window bits, once probed.
    bits: Option<u32>,
    /// The views a table grows to at most, which the device's descriptor
    /// limits allow.
    views: u32,
    layout: Views,
    /// The layouts of the views' and the samplers' sets.
    layouts: Option<[vk::DescriptorSetLayout; 2]>,
}

impl Held {
    pub fn destroy(&mut self, device: &ash::Device) {
        for (_, space) in self.held.drain() {
            space.free(device);
        }
        for layout in self.layouts.take().into_iter().flatten() {
            // SAFETY: The GPU is idle and no pipeline layout is made after.
            unsafe { device.destroy_descriptor_set_layout(layout, None) };
        }
    }
}

impl Space {
    fn free(self, device: &ash::Device) {
        // SAFETY: The GPU is done with the space, which nothing uses any more.
        unsafe {
            for window in self.windows.values() {
                device.destroy_buffer(window.buffer, None);
            }
            for view in self.views.values().flat_map(Viewed::views) {
                device.destroy_image_view(view, None);
            }
            device.destroy_descriptor_pool(self.pool, None);
        }
        for staging in [self.table, self.view_params, self.sampler_params] {
            staging.free(device);
        }
    }

    fn window_count(&self) -> u32 {
        1 << (SPACE_BITS - self.bits)
    }
}

/// What a view reads once D3D12's mapping picks from its channels: three
/// bits a channel, 0 to 3 picking `base`'s, 4 zero and 5 one.
fn mapped(base: vk::ComponentMapping, mapping: u32) -> vk::ComponentMapping {
    use vk::ComponentSwizzle as S;
    let own = |swizzle, channel| {
        if swizzle == S::IDENTITY {
            channel
        } else {
            swizzle
        }
    };
    let from = [
        own(base.r, S::R),
        own(base.g, S::G),
        own(base.b, S::B),
        own(base.a, S::A),
        S::ZERO,
        S::ONE,
    ];
    let pick = |shift: u32| from[(mapping >> shift & 7) as usize];
    vk::ComponentMapping {
        r: pick(0),
        g: pick(3),
        b: pick(6),
        a: pick(9),
    }
}

impl Vulkan {
    fn device_address(&self, buffer: vk::Buffer) -> u64 {
        let info = vk::BufferDeviceAddressInfo::default().buffer(buffer);
        // SAFETY: The buffer was made for device addresses and is bound.
        unsafe { self.device().get_buffer_device_address(&info) }
    }

    /// Several sparse windows must fit, binding 64 KiB pages, and the
    /// heap's descriptor sets go past the stages' own.
    fn probe_window_bits(&self) -> Result<u32, String> {
        let context = &self.context;
        let limits = &context.limits;
        let sets = dx::HEAP_SETS[1] + 1;
        if !context.features.spaces {
            return Err("missing sparse address space features".into());
        }
        let bound = limits.max_bound_descriptor_sets;
        if bound < sets {
            return Err(format!("{bound} bound descriptor sets, need {sets}"));
        }
        let mut indexing = vk::PhysicalDeviceDescriptorIndexingProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut indexing);
        // SAFETY: `physical` is the instance's device.
        unsafe {
            context
                .instance
                .get_physical_device_properties2(context.physical, &mut properties)
        };
        let samplers = indexing
            .max_per_stage_descriptor_update_after_bind_samplers
            .min(indexing.max_descriptor_set_update_after_bind_samplers);
        let storage = indexing
            .max_per_stage_descriptor_update_after_bind_storage_images
            .min(indexing.max_descriptor_set_update_after_bind_storage_images)
            .saturating_sub(STAGE_IMAGES + 1);
        // Both layouts reserve one null descriptor of each type.
        let total = indexing
            .max_per_stage_update_after_bind_resources
            .saturating_sub(STAGE_IMAGES)
            .min(
                indexing
                    .max_update_after_bind_descriptors_in_all_pools
                    .saturating_sub(SAMPLER_TABLE),
            )
            .saturating_sub(2);
        // A 64-bit atomic needs an R64_UINT alias for any heap entry.
        let wide = context.features.image_atomics64
            && storage >= 2 * VIEW_HEAP_SIZE
            && total >= 3 * VIEW_HEAP_SIZE;
        let images = [
            indexing.max_per_stage_descriptor_update_after_bind_sampled_images,
            indexing.max_descriptor_set_update_after_bind_sampled_images,
        ];
        let views = images.into_iter().fold(VIEW_TABLE, |views, limit| {
            views.min(limit.saturating_sub(STAGE_IMAGES + 1))
        });
        let (layout, views) = if wide {
            (Views::Wide, views.min(storage / 2).min(total / 3))
        } else if total < 2 * VIEW_HEAP_SIZE && context.features.mutable_views {
            // Both null entries count against each limit of a mutable binding.
            (
                Views::Mutable,
                views.min(storage).saturating_sub(1).min(total),
            )
        } else {
            (Views::Separate, views.min(storage).min(total / 2))
        };
        if samplers < SAMPLER_TABLE || views < VIEW_HEAP_SIZE {
            return Err(format!(
                "{views} usable views (need {VIEW_HEAP_SIZE}), {samplers} samplers \
                 (need {SAMPLER_TABLE}), per-stage update-after-bind limit {}",
                indexing.max_per_stage_update_after_bind_resources
            ));
        }
        let room = limits.sparse_address_space_size / 8;
        let mut bits = WINDOW_BITS_MAX;
        while bits > 24 && 1 << bits > room {
            bits -= 1;
        }
        let size = 1u64 << bits;
        if size > room {
            return Err(format!("{room} bytes per sparse window, need {size}"));
        }
        for mapped in [false, true] {
            self.segments.borrow_mut().mapped = mapped;
            if self.aliases(bits) {
                let mut spaces = self.spaces.borrow_mut();
                (spaces.views, spaces.layout) = (views, layout);
                return Ok(bits);
            }
        }
        self.segments.borrow_mut().mapped = false;
        Err("sparse buffer aliasing probe failed".into())
    }

    fn sparse_window(&self, bits: u32) -> Result<vk::Buffer, vk::Result> {
        let mut external = vk::ExternalMemoryBufferCreateInfo::default();
        let mut usage = self.native_usage()
            | vk::BufferUsageFlags::UNIFORM_BUFFER
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS;
        if self.context.features.transform_feedback {
            usage |= vk::BufferUsageFlags::TRANSFORM_FEEDBACK_COUNTER_BUFFER_EXT;
        }
        let mut info = vk::BufferCreateInfo::default()
            .flags(
                vk::BufferCreateFlags::SPARSE_BINDING
                    | vk::BufferCreateFlags::SPARSE_RESIDENCY
                    | vk::BufferCreateFlags::SPARSE_ALIASED,
            )
            .size(1 << bits)
            .usage(usage);
        if let Some(handles) = self.segment_handles() {
            external = external.handle_types(handles);
            info = info.push_next(&mut external);
        }
        // SAFETY: The device and the create info are live.
        unsafe { self.device().create_buffer(&info, None) }
    }

    /// Whether a window's page bound to a segment's reads and writes the
    /// segment's memory, as lavapipe's does only for memory it allocated.
    fn aliases(&self, bits: u32) -> bool {
        const MARK: u32 = 0x5448_5546;
        let Some(segment) = self.segment(TILE) else {
            return false;
        };
        let device = self.device();
        let window = self.sparse_window(bits).ok();
        let marked = window.is_some_and(|window| {
            // SAFETY: The buffer is live.
            let requirements = unsafe { device.get_buffer_memory_requirements(window) };
            if requirements.alignment > TILE
                || requirements.memory_type_bits & 1 << segment.memory.1 == 0
                || self
                    .bind_pages(window, 0, TILE, Some((segment.memory.0, 0)))
                    .is_err()
            {
                return false;
            }
            self.record(|device, commands| {
                // SAFETY: The buffer is recording and the window is live,
                // its first page bound.
                unsafe { device.cmd_fill_buffer(commands, window, 0, 4, MARK) };
            });
            // SAFETY: The segment maps at least a word, which the GPU wrote
            // once the flush returns.
            self.flush() && unsafe { segment.whole.data.cast::<u32>().read_volatile() } == MARK
        });
        // SAFETY: The GPU is done with both.
        unsafe {
            if let Some(window) = window {
                device.destroy_buffer(window, None);
            }
        }
        segment.free(device);
        marked
    }

    pub(super) fn wide_views(&self) -> bool {
        self.spaces.borrow().layout == Views::Wide
    }

    pub(super) fn mutable_views(&self) -> bool {
        self.spaces.borrow().layout == Views::Mutable
    }

    /// A pipeline may be compiled before the first command creates a space.
    pub(super) fn heap_layouts(&self) -> Result<[vk::DescriptorSetLayout; 2], vk::Result> {
        if let Some(layouts) = self.spaces.borrow().layouts {
            return Ok(layouts);
        }
        if self.window_bits() == 0 {
            return Err(vk::Result::ERROR_FEATURE_NOT_PRESENT);
        }
        let shared = vk::DescriptorBindingFlags::UPDATE_AFTER_BIND
            | vk::DescriptorBindingFlags::UPDATE_UNUSED_WHILE_PENDING
            | vk::DescriptorBindingFlags::PARTIALLY_BOUND;
        let growing = shared | vk::DescriptorBindingFlags::VARIABLE_DESCRIPTOR_COUNT;
        let layout = self.spaces.borrow().layout;
        let [entries, storage] = layout.counts(self.spaces.borrow().views);
        let stages = vk::ShaderStageFlags::ALL;
        let make = |bindings: &[vk::DescriptorSetLayoutBinding], flags: &[_]| {
            let mut flags =
                vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(flags);
            let types = [vk::MutableDescriptorTypeListEXT::default().descriptor_types(IMAGE_TYPES)];
            let mut mutable = vk::MutableDescriptorTypeCreateInfoEXT::default()
                .mutable_descriptor_type_lists(&types);
            let mut info = vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL)
                .bindings(bindings)
                .push_next(&mut flags);
            if bindings[0].descriptor_type == vk::DescriptorType::MUTABLE_EXT {
                info = info.push_next(&mut mutable);
            }
            // SAFETY: The device and the create info are live.
            unsafe { self.device().create_descriptor_set_layout(&info, None) }
        };
        let views = make(
            &[vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(layout.first_type())
                .descriptor_count(entries)
                .stage_flags(stages)],
            &[growing],
        )?;
        let count = 1 + usize::from(storage != 0);
        let samplers = make(
            &[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .descriptor_count(SAMPLER_TABLE)
                    .stage_flags(stages),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(dx::STORAGE_VIEWS)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(storage)
                    .stage_flags(stages),
            ][..count],
            &[shared, growing][..count],
        );
        let samplers = samplers.inspect_err(|_| {
            // SAFETY: The layout was never used.
            unsafe { self.device().destroy_descriptor_set_layout(views, None) }
        })?;
        self.spaces.borrow_mut().layouts = Some([views, samplers]);
        Ok([views, samplers])
    }

    /// The view parameters route missing entries to the null descriptors.
    /// The remaining slots can stay unpopulated under PARTIALLY_BOUND.
    fn heap_sets(
        &self,
        capacity: u32,
    ) -> Result<(vk::DescriptorPool, [vk::DescriptorSet; 2]), vk::Result> {
        let layouts = self.heap_layouts()?;
        let default = ThufurSM5Sampler {
            u: 1,
            v: 1,
            w: 1,
            ..FromZeros::new_zeroed()
        };
        let default = self
            .sm5_sampler(&default, false)
            .map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
        let layout = self.spaces.borrow().layout;
        let counts @ [entries, storage] = layout.counts(capacity);
        let sizes = [
            vk::DescriptorPoolSize::default()
                .ty(layout.first_type())
                .descriptor_count(entries),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLER)
                .descriptor_count(SAMPLER_TABLE),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(storage),
        ];
        let types = [vk::MutableDescriptorTypeListEXT::default().descriptor_types(IMAGE_TYPES)];
        let mut mutable =
            vk::MutableDescriptorTypeCreateInfoEXT::default().mutable_descriptor_type_lists(&types);
        let mut info = vk::DescriptorPoolCreateInfo::default()
            .flags(vk::DescriptorPoolCreateFlags::UPDATE_AFTER_BIND)
            .max_sets(2)
            .pool_sizes(&sizes[..2 + usize::from(storage != 0)]);
        if layout == Views::Mutable {
            info = info.push_next(&mut mutable);
        }
        // SAFETY: The device and the create info are live.
        let pool = unsafe { self.device().create_descriptor_pool(&info, None) }?;
        let mut variable = vk::DescriptorSetVariableDescriptorCountAllocateInfo::default()
            .descriptor_counts(&counts);
        let info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(pool)
            .set_layouts(&layouts)
            .push_next(&mut variable);
        // SAFETY: The pool has room for both sets.
        match unsafe { self.device().allocate_descriptor_sets(&info) } {
            Ok(sets) => {
                let sets = [sets[0], sets[1]];
                let null = [vk::DescriptorImageInfo::default()];
                let uav = if layout == Views::Mutable {
                    vk::WriteDescriptorSet::default()
                        .dst_set(sets[0])
                        .dst_array_element(1)
                } else {
                    vk::WriteDescriptorSet::default()
                        .dst_set(sets[1])
                        .dst_binding(dx::STORAGE_VIEWS)
                };
                let samplers = vec![
                    vk::DescriptorImageInfo::default().sampler(default);
                    SAMPLER_TABLE as usize
                ];
                let writes = [
                    vk::WriteDescriptorSet::default()
                        .dst_set(sets[0])
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .image_info(&null),
                    uav.descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(&null),
                    vk::WriteDescriptorSet::default()
                        .dst_set(sets[1])
                        .descriptor_type(vk::DescriptorType::SAMPLER)
                        .image_info(&samplers),
                ];
                // SAFETY: The sets are new; null descriptors are enabled.
                unsafe { self.device().update_descriptor_sets(&writes, &[]) };
                Ok((pool, sets))
            }
            Err(failure) => {
                // SAFETY: The pool was never used.
                unsafe { self.device().destroy_descriptor_pool(pool, None) };
                Err(failure)
            }
        }
    }

    fn table_buffer(&self, bytes: usize) -> Result<Staging, vk::Result> {
        let mut staging = Staging::with_usage(&self.context, bytes, TABLE_USAGE)?;
        staging.bytes_mut().fill(0);
        Ok(staging)
    }

    fn make_space(&self, memory: (vk::DeviceMemory, u32), bits: u32) -> Result<Space, vk::Result> {
        let windows = 1usize << (SPACE_BITS - bits);
        let mut made = Vec::new();
        for bytes in [
            windows * 8,
            FIRST_VIEWS as usize * size_of::<ViewParams>(),
            SAMPLER_TABLE as usize * size_of::<SamplerParams>(),
        ] {
            match self.table_buffer(bytes) {
                Ok(staging) => made.push(staging),
                Err(failure) => {
                    made.into_iter().for_each(|s| s.free(self.device()));
                    return Err(failure);
                }
            }
        }
        let (pool, sets) = match self.heap_sets(FIRST_VIEWS) {
            Ok(made) => made,
            Err(failure) => {
                made.into_iter().for_each(|s| s.free(self.device()));
                return Err(failure);
            }
        };
        let [table, view_params, sampler_params] =
            <[Staging; 3]>::try_from(made).ok().expect("three tables");
        Ok(Space {
            memory,
            bits,
            windows: HashMap::new(),
            table,
            view_params,
            sampler_params,
            capacity: FIRST_VIEWS,
            pool,
            sets,
            views: HashMap::new(),
            samplers: HashMap::new(),
            targets: HashMap::new(),
        })
    }

    /// The window at `index` of a space, made on first use.
    fn space_window(&self, space: Handle, index: u32) -> Option<(vk::Buffer, Handle)> {
        let mut spaces = self.spaces.borrow_mut();
        let held = spaces.held.get_mut(&(space as usize))?;
        if index >= held.window_count() {
            return None;
        }
        if let Some(window) = held.windows.get(&index) {
            return Some((window.buffer, window.handle));
        }
        let buffer = self.sparse_window(held.bits).ok()?;
        // SAFETY: The buffer is live.
        let requirements = unsafe { self.device().get_buffer_memory_requirements(buffer) };
        if requirements.memory_type_bits & 1 << held.memory.1 == 0 {
            // SAFETY: The buffer was never used.
            unsafe { self.device().destroy_buffer(buffer, None) };
            return None;
        }
        let handle = self.hold_window(buffer, 1 << held.bits);
        let address = self.device_address(buffer);
        held.table.bytes_mut()[index as usize * 8..][..8].copy_from_slice(&address.to_le_bytes());
        held.windows.insert(index, Window { buffer, handle });
        Some((buffer, handle))
    }

    /// The memory a space's segment pages are, and its type.
    pub(super) fn space_memory(&self, space: Handle) -> Option<(vk::DeviceMemory, u32)> {
        Some(self.spaces.borrow().held.get(&(space as usize))?.memory)
    }

    /// A window's buffer and the offset in it of `bytes` from `va`, which
    /// must lie in one window.
    pub(super) fn space_range(
        &self,
        space: Handle,
        va: u64,
        bytes: u64,
    ) -> Option<(vk::Buffer, u64)> {
        let bits = self.spaces.borrow().held.get(&(space as usize))?.bits;
        let last = va.checked_add(bytes.max(1) - 1)?;
        if va >> bits != last >> bits {
            return None;
        }
        let (buffer, _) = self.space_window(space, u32::try_from(va >> bits).ok()?)?;
        Some((buffer, va & ((1 << bits) - 1)))
    }

    /// Binds a window's pages to segment memory, or to none.
    fn bind_pages(
        &self,
        buffer: vk::Buffer,
        at: u64,
        bytes: u64,
        memory: Option<(vk::DeviceMemory, u64)>,
    ) -> R {
        let (memory, offset) = memory.unwrap_or_default();
        let binds = [vk::SparseMemoryBind::default()
            .resource_offset(at)
            .size(bytes)
            .memory(memory)
            .memory_offset(offset)];
        let buffers = [vk::SparseBufferMemoryBindInfo::default()
            .buffer(buffer)
            .binds(&binds)];
        self.bind_sparse(vk::BindSparseInfo::default().buffer_binds(&buffers))
    }

    /// Queues a sparse binding between the work recorded before and all
    /// after.
    pub(super) fn bind_sparse(&self, info: vk::BindSparseInfo) -> R {
        if !self.submit() {
            return Err(c"the GPU failed");
        }
        self.commands
            .borrow_mut()
            .bind_sparse(&self.context, info)
            .map_err(|_| c"sparse binding failed")
    }

    /// Grows a space's view table to hold `index`, keeping its entries.
    fn reserve_views(&self, space: Handle, index: u32) -> R {
        let capacity = {
            let spaces = self.spaces.borrow();
            let held = spaces.held.get(&(space as usize)).ok_or(c"no space")?;
            if index < held.capacity {
                return Ok(());
            }
            let mut capacity = held.capacity;
            while capacity <= index {
                capacity = (capacity * 2).min(spaces.views);
            }
            capacity
        };
        let (pool, sets) = self.heap_sets(capacity).map_err(|_| c"no descriptors")?;
        let params = self.table_buffer(capacity as usize * size_of::<ViewParams>());
        let Ok(mut params) = params else {
            // SAFETY: The pool was never used.
            unsafe { self.device().destroy_descriptor_pool(pool, None) };
            return Err(c"no memory");
        };
        let mut spaces = self.spaces.borrow_mut();
        let layout = spaces.layout;
        let held = spaces.held.get_mut(&(space as usize)).ok_or(c"no space")?;
        let old = held.view_params.bytes();
        params.bytes_mut()[..old.len()].copy_from_slice(old);
        let mut commands = self.commands.borrow_mut();
        commands.retire(std::mem::replace(&mut held.view_params, params));
        commands.retire(std::mem::replace(&mut held.pool, pool));
        held.sets = sets;
        held.capacity = capacity;
        for (&index, viewed) in &held.views {
            self.write_views(held, index, viewed, layout);
        }
        for (&index, &sampler) in &held.samplers {
            self.write_sampler(held.sets[1], index, sampler);
        }
        Ok(())
    }

    fn write_views(&self, space: &Space, index: u32, viewed: &Viewed, layout: Views) {
        let info = |view: Option<vk::ImageView>| {
            [vk::DescriptorImageInfo::default()
                .image_view(view.unwrap_or_default())
                .image_layout(vk::ImageLayout::GENERAL)]
        };
        let sampled = info(viewed.sampled);
        let storage = info(viewed.storage);
        let alias = info(viewed.wide);
        let write = vk::WriteDescriptorSet::default()
            .dst_set(space.sets[1])
            .dst_binding(dx::STORAGE_VIEWS)
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE);
        let mut writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(space.sets[0])
                .dst_array_element(index + 1)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&sampled),
            write.dst_array_element(index + 1).image_info(&storage),
            write
                .dst_array_element(space.capacity + index + 1)
                .image_info(&alias),
        ];
        let count = match layout {
            Views::Separate => 2,
            Views::Wide => 3,
            Views::Mutable => {
                let image = writes[usize::from(viewed.storage.is_some())];
                writes[0] = image
                    .dst_set(space.sets[0])
                    .dst_binding(0)
                    .dst_array_element(index + 2);
                1
            }
        };
        // SAFETY: The sets and views are live, null views are enabled, and
        // the bindings update after binding.
        unsafe { self.device().update_descriptor_sets(&writes[..count], &[]) };
    }

    fn write_sampler(&self, set: vk::DescriptorSet, index: u32, sampler: vk::Sampler) {
        let info = [vk::DescriptorImageInfo::default().sampler(sampler)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_array_element(index)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .image_info(&info)];
        // SAFETY: As in `write_views`.
        unsafe { self.device().update_descriptor_sets(&write, &[]) };
    }

    /// The sampled, storage and R64_UINT views of a surface `view`
    /// describes, with its parameters.
    fn space_views(&self, view: &ThufurSpaceView) -> R<(Viewed, ViewParams)> {
        use vk::ComponentSwizzle as S;
        let images = self.images.borrow();
        let image = images.get(&view.slot).ok_or(c"no surface")?;
        let shape = view.dimension;
        let multisampled = matches!(
            shape,
            view_class::MULTISAMPLE | view_class::MULTISAMPLE_ARRAY
        );
        // A single layer uses one descriptor even when shaders address
        // it both as a plane and as an array.
        let view_type = match shape {
            view_class::PLANE
            | view_class::MULTISAMPLE
            | view_class::ARRAY
            | view_class::MULTISAMPLE_ARRAY => vk::ImageViewType::TYPE_2D_ARRAY,
            view_class::CUBE_ARRAY => vk::ImageViewType::CUBE_ARRAY,
            view_class::VOLUME => vk::ImageViewType::TYPE_3D,
            _ => return Err(c"view shape"),
        };
        let volume = shape == view_class::VOLUME;
        if multisampled != (image.samples != vk::SampleCountFlags::TYPE_1)
            || volume != (image.kind == TextureKind::Volume)
            || view.first_mip + view.mips > image.levels
            || (!volume && view.first_layer + view.layers > image.layers)
        {
            return Err(c"view range");
        }
        let identity = vk::ComponentMapping::default();
        let storage_format = thufur_svga::guest::device_storage_format(view.format);
        let (format, aspect, base) = if image.aspect == vk::ImageAspectFlags::COLOR {
            let format = formats::color(storage_format);
            let compatible = format == image.format
                || block(storage_format).is_some_and(|b| Some(b) == block(image.svga))
                    && !formats::compressed(storage_format)
                    && !formats::compressed(image.svga);
            if format == vk::Format::UNDEFINED || !compatible {
                return Err(c"view format");
            }
            let format = if thufur_svga::format::srgb(view.format) {
                formats::srgb(format).ok_or(c"no sRGB view")?
            } else {
                format
            };
            let base = if formats::opaque(storage_format) {
                vk::ComponentMapping {
                    a: S::ONE,
                    ..identity
                }
            } else {
                identity
            };
            (format, vk::ImageAspectFlags::COLOR, base)
        } else {
            let (aspect, base) =
                formats::depth_view(image.aspect, view.plane != 0).ok_or(c"no stencil")?;
            (image.format, aspect, base)
        };
        let (first_layer, layers) = if volume {
            (0, 1)
        } else {
            (view.first_layer, view.layers)
        };
        let range = vk::ImageSubresourceRange {
            aspect_mask: aspect,
            base_mip_level: view.first_mip,
            level_count: view.mips,
            base_array_layer: first_layer,
            layer_count: layers,
        };
        let features = self.format_features(format);
        let make_as = |format, usage, components, range| {
            let mut usage = vk::ImageViewUsageCreateInfo::default().usage(usage);
            let info = vk::ImageViewCreateInfo::default()
                .push_next(&mut usage)
                .image(image.image)
                .view_type(view_type)
                .format(format)
                .components(components)
                .subresource_range(range);
            // SAFETY: The image is live and the range lies inside it.
            unsafe { self.device().create_image_view(&info, None) }.map_err(|_| c"no view")
        };
        let make = |usage, components, range| make_as(format, usage, components, range);
        let uav = view.mapping == UAV_MAPPING;
        let sampled = (!uav && features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE))
            .then(|| {
                make(
                    vk::ImageUsageFlags::SAMPLED,
                    mapped(base, view.mapping),
                    range,
                )
            })
            .transpose()?;
        let storable = aspect == vk::ImageAspectFlags::COLOR
            && (uav || !self.mutable_views())
            && image.storage
            && !multisampled
            && shape != view_class::CUBE_ARRAY
            && features.contains(vk::FormatFeatureFlags::STORAGE_IMAGE);
        if sampled.is_none() && !storable {
            return Err(c"unsupported image view access");
        }
        let storage = storable
            .then(|| {
                let range = vk::ImageSubresourceRange {
                    level_count: 1,
                    ..range
                };
                make(vk::ImageUsageFlags::STORAGE, identity, range)
            })
            .transpose();
        let storage = storage.inspect_err(|_| {
            // SAFETY: The view was never used.
            sampled.inspect(|&view| unsafe { self.device().destroy_image_view(view, None) });
        })?;
        // 64-bit atomics on D3D12 images take R32G32_UINT views, whose
        // texels an R64_UINT view of the same size class updates.
        let wide = (storage.is_some() && format == vk::Format::R32G32_UINT && self.wide_views())
            .then(|| {
                let range = vk::ImageSubresourceRange {
                    level_count: 1,
                    ..range
                };
                make_as(
                    vk::Format::R64_UINT,
                    vk::ImageUsageFlags::STORAGE,
                    identity,
                    range,
                )
            })
            .transpose();
        let wide = wide.inspect_err(|_| {
            for view in [sampled, storage].into_iter().flatten() {
                // SAFETY: The view was never used.
                unsafe { self.device().destroy_image_view(view, None) };
            }
        })?;
        let alpha_missing = formats::opaque(storage_format) && (view.mapping >> 9 & 7) == 3;
        let params = ViewParams {
            flags: 1
                | u32::from(alpha_missing) << 1
                | if format == vk::Format::D16_UNORM {
                    dx::VIEW_D16
                } else {
                    0
                }
                | u32::from(multisampled) << 4
                | u32::from(storage.is_some()) << 5
                | u32::from(wide.is_some()) << 6
                | shape << 8,
            slices: view.first_layer | view.params[1] << 16,
        };
        Ok((
            Viewed {
                sampled,
                storage,
                wide,
            },
            params,
        ))
    }

    /// A copy of a draw's or dispatch's root block that the GPU reads, its
    /// address, and the heap's sets it names, which the copy outlives.
    pub(super) fn root_copy(
        &self,
        block: &ThufurRootBlock,
    ) -> Result<(u64, [vk::DescriptorSet; 2]), i32> {
        let mut copy = self
            .table_buffer(size_of::<ThufurRootBlock>())
            .map_err(super::error)?;
        let address = self.device_address(copy.buffer);
        let written = ThufurRootBlock {
            self_: address,
            ..*block
        };
        Self::write_params(&mut copy, 0, &written);
        self.commands.borrow_mut().retire(copy);
        let sets = [block.views, block.samplers].map(vk::Handle::from_raw);
        Ok((address, sets))
    }

    fn write_params<T: IntoBytes + Immutable>(staging: &mut Staging, index: u32, value: &T) {
        let bytes = value.as_bytes();
        let start = index as usize * bytes.len();
        staging.bytes_mut()[start..start + bytes.len()].copy_from_slice(bytes);
    }
}

impl Spaces for Vulkan {
    fn destroy(&self, space: Handle) {
        let Some(space) = self.spaces.borrow_mut().held.remove(&(space as usize)) else {
            return;
        };
        self.flush();
        let targets = space.targets.values();
        for &handle in space.windows.values().map(|w| &w.handle).chain(targets) {
            self.release_buffer(handle);
        }
        space.free(self.device());
    }

    fn forget(&self, slot: u32) {
        if let Some(image) = self.images.borrow_mut().remove(&slot) {
            self.release(image);
        }
    }

    fn window_bits(&self) -> u32 {
        if let Some(bits) = self.spaces.borrow().bits {
            return bits;
        }
        let bits = self.probe_window_bits().unwrap_or_else(|reason| {
            let message = format!("Vulkan D3D12 VA windows unavailable: {reason}");
            report::backend(Severity::Warning, message);
            0
        });
        self.spaces.borrow_mut().bits = Some(bits);
        bits
    }

    /// Tier 3 with the heap read in place: CBVs and UAVs take the whole
    /// table and an unpopulated descriptor reads as unbound.
    fn binding_tier(&self) -> u32 {
        if self.window_bits() != 0 { 3 } else { 0 }
    }

    fn features(&self) -> u64 {
        if self.window_bits() == 0 {
            return 0;
        }
        let device = &self.context.features;
        let mut features = ext::D3D12_ARRAY_VIEWS;
        if self.mutable_views() {
            features |= ext::D3D12_VIEW_ACCESS;
        }
        if device
            .waves
            .contains(vk::ShaderStageFlags::ALL_GRAPHICS | vk::ShaderStageFlags::COMPUTE)
        {
            features |= ext::D3D12_WAVE_OPS;
        } else {
            features |= u64::from(device.subgroup_size) << ext::D3D12_LANES_SHIFT;
        }
        if device.compute_derivatives {
            features |= ext::D3D12_COMPUTE_DERIVATIVES;
        }
        // DDI 0102 also reports these sample counts for UAV-only draws.
        let samples = self.context.limits.framebuffer_no_attachments_sample_counts;
        if samples.contains(
            vk::SampleCountFlags::TYPE_4
                | vk::SampleCountFlags::TYPE_8
                | vk::SampleCountFlags::TYPE_16,
        ) {
            features |= ext::D3D12_VULKAN_COMPAT;
        }
        if self.wide_views() {
            features |= ext::D3D12_ATOMIC64_TYPED;
        }
        if device.minmax {
            features |= ext::D3D12_MIN_MAX_FILTERING;
        }
        features
    }

    fn unmapped_tiles_linger(&self) -> bool {
        false
    }

    fn format_features(&self, format: u32) -> u64 {
        let srgb = thufur_svga::format::srgb(format);
        let format = thufur_svga::guest::device_storage_format(format);
        let native = formats::color(format);
        let storage = !srgb
            && native != vk::Format::UNDEFINED
            && formats::depth(format).is_none()
            && self
                .format_features(native)
                .contains(vk::FormatFeatureFlags::STORAGE_IMAGE);
        let flat = TextureKind::Flat as u32;
        let sparse = self
            .reserved_shape(format, 64, 64, 1, flat, 1, 1)
            .and_then(|shape| self.tile_shape(&shape))
            .is_some();
        let mut features = 0;
        if storage {
            features |= ext::FORMAT_STORAGE;
        }
        if sparse {
            features |= ext::FORMAT_SPARSE;
        }
        features
    }

    fn create(&self, segment: Handle) -> Option<Handle> {
        let bits = self.window_bits();
        if bits == 0 {
            return None;
        }
        let memory = self.segment_memory(segment)?;
        let space = self.make_space(memory, bits).ok()?;
        let mut spaces = self.spaces.borrow_mut();
        spaces.last += 1;
        let handle = spaces.last;
        spaces.held.insert(handle, space);
        Some(handle as Handle)
    }

    fn map(&self, space: Handle, va: u64, offset: u64, bytes: u64) -> R {
        let memory = self
            .spaces
            .borrow()
            .held
            .get(&(space as usize))
            .ok_or(c"no space")?
            .memory;
        if !(va | offset | bytes).is_multiple_of(TILE) || bytes == 0 {
            return Err(c"unaligned mapping");
        }
        let (buffer, at) = self
            .space_range(space, va, bytes)
            .ok_or(c"mapping across windows")?;
        self.bind_pages(buffer, at, bytes, Some((memory.0, offset)))
    }

    fn unmap(&self, space: Handle, va: u64, bytes: u64, _spare: u64) -> R {
        if !(va | bytes).is_multiple_of(TILE) || bytes == 0 {
            return Err(c"unaligned mapping");
        }
        let held = {
            let spaces = self.spaces.borrow();
            let held = spaces.held.get(&(space as usize)).ok_or(c"no space")?;
            held.windows.contains_key(&((va >> held.bits) as u32))
        };
        // A window never made has nothing mapped.
        if !held {
            return Ok(());
        }
        let (buffer, at) = self
            .space_range(space, va, bytes)
            .ok_or(c"mapping across windows")?;
        self.bind_pages(buffer, at, bytes, None)
    }

    fn window(&self, space: Handle, va: u64) -> Option<Handle> {
        let bits = self.spaces.borrow().held.get(&(space as usize))?.bits;
        self.space_window(space, u32::try_from(va >> bits).ok()?)
            .map(|(_, handle)| handle)
    }

    /// A target reaches to the end of its window, its counter being where
    /// the guest keeps it.
    fn stream_target(&self, space: Handle, va: u64, filled: u64) -> Option<Handle> {
        if !self.context.features.transform_feedback {
            return super::unsupported("D3D12 stream output", None);
        }
        let key = (va, filled);
        if let Some(&handle) = self
            .spaces
            .borrow()
            .held
            .get(&(space as usize))?
            .targets
            .get(&key)
        {
            return Some(handle);
        }
        // Vulkan binds targets and counters at multiples of 4 bytes.
        if !va.is_multiple_of(4) || !filled.is_multiple_of(4) {
            return None;
        }
        let (buffer, start) = self.space_range(space, va, 1)?;
        let counter = self.space_range(space, filled, 4)?;
        let bits = self.spaces.borrow().held.get(&(space as usize))?.bits;
        let handle = self.hold_stream_target(buffer, start, (1 << bits) - start, counter);
        let mut spaces = self.spaces.borrow_mut();
        spaces
            .held
            .get_mut(&(space as usize))?
            .targets
            .insert(key, handle);
        Some(handle)
    }

    fn view(&self, space: Handle, index: u32, view: &ThufurSpaceView) -> R {
        if index >= self.spaces.borrow().views {
            return Err(c"view index");
        }
        self.reserve_views(space, index)?;
        let (viewed, params) = self.space_views(view)?;
        let mut spaces = self.spaces.borrow_mut();
        let layout = spaces.layout;
        let held = spaces.held.get_mut(&(space as usize)).ok_or(c"no space")?;
        Self::write_params(&mut held.view_params, index, &params);
        self.write_views(held, index, &viewed, layout);
        if let Some(old) = held.views.insert(index, viewed) {
            let mut commands = self.commands.borrow_mut();
            old.views().for_each(|view| commands.retire(view));
        }
        Ok(())
    }

    fn clear_view(&self, space: Handle, index: u32) {
        let mut spaces = self.spaces.borrow_mut();
        let layout = spaces.layout;
        let Some(held) = spaces.held.get_mut(&(space as usize)) else {
            return;
        };
        let Some(viewed) = held.views.remove(&index) else {
            return;
        };
        Self::write_params(&mut held.view_params, index, &ViewParams::default());
        self.write_views(held, index, &Viewed::default(), layout);
        let mut commands = self.commands.borrow_mut();
        viewed.views().for_each(|view| commands.retire(view));
    }

    fn sampler(&self, space: Handle, index: u32, sampler: &ThufurSM5Sampler) -> R {
        if index >= SAMPLER_TABLE {
            return Err(c"sampler index");
        }
        let state = ThufurSM5Sampler {
            flags: 0,
            ..*sampler
        };
        let made = self
            .sm5_sampler(&state, false)
            .map_err(|_| c"sampler state")?;
        let params = SamplerParams {
            state: [0, sampler.mag, sampler.u, sampler.v],
            bias: sampler.lod_bias,
            address_w: sampler.w,
            shadow: sampler.min
                | sampler.anisotropy << 8
                | sampler.mip << 17
                | sampler.compare << 20
                | (sampler.flags & 1) << 28,
            min_lod: sampler.min_lod,
            max_lod: sampler.max_lod,
            anisotropy: sampler.anisotropy,
            reserved: [0; 2],
            border: sampler.border,
        };
        let mut spaces = self.spaces.borrow_mut();
        let held = spaces.held.get_mut(&(space as usize)).ok_or(c"no space")?;
        Self::write_params(&mut held.sampler_params, index, &params);
        held.samplers.insert(index, made);
        let set = held.sets[1];
        drop(spaces);
        self.write_sampler(set, index, made);
        Ok(())
    }

    fn root(&self, space: Handle, block: &mut ThufurRootBlock) {
        let spaces = self.spaces.borrow();
        let Some(held) = spaces.held.get(&(space as usize)) else {
            return;
        };
        block.windows = self.device_address(held.table.buffer);
        block.views = vk::Handle::as_raw(held.sets[0]);
        block.view_params = self.device_address(held.view_params.buffer);
        block.samplers = vk::Handle::as_raw(held.sets[1]);
        block.sampler_params = self.device_address(held.sampler_params.buffer);
        block.window_bits = held.bits;
        block.window_count = held.window_count();
        block.view_count = held.capacity;
    }

    fn place(
        &self,
        segment: Handle,
        slot: u32,
        offset: u64,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> R {
        let shape = self
            .placed_shape(format, width, height, depth, kind, mips, samples)
            .ok_or(c"placed surface")?;
        let memory = self.segment_memory(segment).ok_or(c"no segment")?;
        self.place_image(slot, shape, memory, offset)
    }

    fn settle(
        &self,
        _segment: Handle,
        _slot: u32,
        _offset: u64,
        _room: u64,
        _size: [u32; 3],
        _kind: TextureKind,
        _format: u32,
        _levels: u32,
        _samples: u32,
        _atomic_views: bool,
    ) -> bool {
        false
    }

    fn placed_size(
        &self,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> Option<(u64, u32)> {
        let shape = self.placed_shape(format, width, height, depth, kind, mips, samples)?;
        let requirements =
            super::images::Image::requirements(&self.context, &shape, self.segment_handles())?;
        Some((
            requirements.size,
            u32::try_from(requirements.alignment).ok()?,
        ))
    }

    fn tiling(
        &self,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> u64 {
        self.reserved_shape(format, width, height, depth, kind, mips, samples)
            .and_then(|shape| self.tile_shape(&shape))
            .unwrap_or(0)
    }

    fn place_tiled(
        &self,
        space: Handle,
        slot: u32,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        kind: u32,
        mips: u32,
        samples: u32,
    ) -> R {
        let shape = self
            .reserved_shape(format, width, height, depth, kind, mips, samples)
            .ok_or(c"tiled surface")?;
        self.place_reserved(space, slot, shape)
    }

    fn tiles(&self, space: Handle, slot: u32, operations: &[ThufurTileOp]) -> R {
        self.bind_tiles(space, slot, operations)
    }

    fn barrier(&self) -> R {
        self.commands.borrow_mut().close(self.device());
        Ok(())
    }

    fn copy_buffer(&self, space: Handle, to: u64, from: u64, bytes: u64) -> R {
        self.space_copy_buffer(space, to, from, bytes)
    }

    fn fill(&self, space: Handle, va: u64, bytes: u64, pattern: &[u8], unit: u32) -> R {
        self.space_fill(space, va, bytes, pattern, unit)
    }

    fn finish(&self) -> R {
        if self.flush() {
            Ok(())
        } else {
            Err(c"the GPU failed")
        }
    }

    fn copy_image(
        &self,
        space: Handle,
        slot: u32,
        plane: u32,
        face: u32,
        mip: u32,
        region: &[u32; 6],
        va: u64,
        row: u32,
        image: u32,
        to_image: u32,
    ) -> R {
        self.space_copy_image(
            space,
            slot,
            plane,
            face,
            mip,
            region,
            va,
            row,
            image,
            to_image != 0,
        )
    }
}
