//! The Vulkan device the backend renders with and its one queue.
use ash::vk;
use thufur_platform::vulkan::Instance;

pub struct Context {
    pub instance: Instance,
    pub physical: vk::PhysicalDevice,
    pub device: ash::Device,
    pub family: u32,
    pub queue: vk::Queue,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    pub limits: vk::PhysicalDeviceLimits,
    /// The bits of a timestamp the queue writes, zero if it writes none.
    pub timestamp_bits: u32,
    pub features: Features,
    /// Stream output's commands, if the device captures vertices.
    pub transform_feedback: Option<ash::ext::transform_feedback::Device>,
    /// Imports of host memory, if the device takes them.
    pub host_memory: Option<HostMemory>,
    /// Whether other processes can take the device's memory as dma-bufs.
    #[cfg(target_os = "linux")]
    pub dmabufs: bool,
    /// The largest memory a buffer covers whole that the host and the GPU
    /// can share, zero for none.
    pub shared_limit: u64,
}

/// What importing host memory takes: the device's commands and the
/// alignment of an import's address and size.
pub struct HostMemory {
    pub commands: ash::ext::external_memory_host::Device,
    pub alignment: u64,
}

/// Memory that the host and the GPU share as the host maps its own.
pub const SHARED: vk::MemoryPropertyFlags = vk::MemoryPropertyFlags::from_raw(
    vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
        | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw()
        | vk::MemoryPropertyFlags::HOST_CACHED.as_raw(),
);

/// The optional features the device has and the backend enabled.
#[derive(Clone, Copy, Default)]
pub struct Features {
    pub anisotropy: bool,
    pub border_colors: bool,
    /// Lines rasterize by the diamond-exit rule.
    pub bresenham: bool,
    /// Lines may be antialiased, their coverage multiplying alpha.
    pub smooth_lines: bool,
    /// The widest line.
    pub line_width: f32,
    pub clip_distance: bool,
    pub cull_distance: bool,
    pub cube_arrays: bool,
    pub compute_derivatives: bool,
    pub depth_bias_clamp: bool,
    pub depth_clamp: bool,
    pub dual_source: bool,
    /// Pixel shaders may write storage buffers.
    pub fragment_stores: bool,
    /// Gathers may take offsets the shader computes.
    pub gather_offsets: bool,
    /// Pixel shaders may read their primitive's ID.
    pub geometry: bool,
    /// Indirect draws may start past instance zero, which vertex shaders
    /// subtract from instance IDs.
    pub indirect: bool,
    pub independent_blend: bool,
    pub logic: bool,
    /// Shaders may update R64_UINT storage images atomically, which 64-bit
    /// atomics on D3D12's R32G32_UINT images take.
    pub image_atomics64: bool,
    /// A8 images and a default point size of one.
    pub maintenance5: bool,
    /// Samplers may filter to the minimum or maximum of their texels.
    pub minmax: bool,
    pub mirror_once: bool,
    /// Vertex shaders may pick their primitive's layer and viewport.
    pub output_layer: bool,
    pub precise_occlusion: bool,
    pub sample_shading: bool,
    /// Queries count pipeline statistics.
    pub statistics: bool,
    /// The largest instance step rate above one a vertex input may take,
    /// zero if none.
    pub step_rates: u32,
    /// Those step rates hold in indirect draws, whose first instance the
    /// guest picks.
    pub stepped_indirect: bool,
    /// A vertex input may read one element for every instance.
    pub unstepped: bool,
    /// Shaders may read and write storage images and texel buffers in the
    /// format of the view bound, which typed UAVs take.
    pub storage_images: bool,
    /// Class instances can select buffers, textures and samplers at run time.
    pub indexed_bindings: bool,
    /// Byte alignment required in addition to the typed UAV's own texel size.
    pub storage_texel_alignment: u64,
    pub tessellation: bool,
    /// Shaders may use 64-bit integers.
    pub int64: bool,
    /// Geometry shaders may pick among 16 viewports.
    pub viewports: bool,
    /// Transform feedback to four buffers, with queries of what it wrote.
    pub transform_feedback: bool,
    /// Largest stride accepted by a draw from a transform feedback counter.
    pub draw_byte_stride: u32,
    /// Geometry shaders emit to four vertex streams, which transform
    /// feedback captures.
    pub streams: bool,
    /// D3D12 address spaces: sparse buffers bound on the render queue,
    /// device addresses and their 64-bit atomics, and descriptor arrays
    /// updated after binding, indexed by values the shader reads and
    /// holding null descriptors.
    pub spaces: bool,
    /// A heap entry can hold either a sampled image or a storage image.
    pub mutable_views: bool,
    /// D3D12 reserved textures: 2D images whose tiles bind one by one and
    /// may alias, and shaders that ask whether a fetch found its tiles and
    /// clamp the level they sample.
    pub tiled: bool,
    /// Vertex shaders may write storage buffers.
    pub vertex_stores: bool,
    /// Stages that run wave operations with the 32 lanes the guest driver reports.
    pub waves: vk::ShaderStageFlags,
    /// Native SIMD width when the guest cannot use 32-lane wave operations.
    pub subgroup_size: u32,
    /// The stages whose pipelines ask for 32-lane subgroups.
    pub wave_stages: vk::ShaderStageFlags,
    pub wireframe: bool,
}

impl Context {
    pub fn new() -> Result<Self, String> {
        let instance = Instance::new()?;
        let (physical, family, queue) = instance.select()?;
        let priorities = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        // SAFETY: `physical` is one of the instance's devices.
        let extensions =
            unsafe { instance.enumerate_device_extension_properties(physical) }.unwrap_or_default();
        let has = |name| {
            extensions
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(name))
        };
        let borders = has(ash::ext::custom_border_color::NAME);
        let lines = has(ash::ext::line_rasterization::NAME);
        let capture = has(ash::ext::transform_feedback::NAME);
        let host_memory = has(ash::ext::external_memory_host::NAME);
        let dmabufs =
            has(ash::khr::external_memory_fd::NAME) && has(ash::ext::external_memory_dma_buf::NAME);
        let robustness = has(ash::ext::robustness2::NAME);
        let mutable_views = has(ash::ext::mutable_descriptor_type::NAME);
        let image_atomics = has(ash::ext::shader_image_atomic_int64::NAME);
        let divisors = has(ash::khr::vertex_attribute_divisor::NAME);
        const DERIVATIVES: &std::ffi::CStr = c"VK_KHR_compute_shader_derivatives";
        // The promoted feature structure has the same layout and tag.
        let mut supported_derivatives =
            vk::PhysicalDeviceComputeShaderDerivativesFeaturesNV::default();
        let mut supported_capture = vk::PhysicalDeviceTransformFeedbackFeaturesEXT::default();
        let mut supported_borders = vk::PhysicalDeviceCustomBorderColorFeaturesEXT::default();
        let mut supported_lines = vk::PhysicalDeviceLineRasterizationFeaturesEXT::default();
        let mut supported_robustness = vk::PhysicalDeviceRobustness2FeaturesEXT::default();
        let mut supported_mutable = vk::PhysicalDeviceMutableDescriptorTypeFeaturesEXT::default();
        let mut supported_atomics = vk::PhysicalDeviceShaderImageAtomicInt64FeaturesEXT::default();
        let mut supported_divisors = vk::PhysicalDeviceVertexAttributeDivisorFeaturesKHR::default();
        let mut supported_maintenance5 = vk::PhysicalDeviceMaintenance5FeaturesKHR::default();
        let mut supported11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut supported12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut supported13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut supported = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut supported11)
            .push_next(&mut supported12)
            .push_next(&mut supported13);
        if has(DERIVATIVES) {
            supported = supported.push_next(&mut supported_derivatives);
        }
        if has(ash::khr::maintenance5::NAME) {
            supported = supported.push_next(&mut supported_maintenance5);
        }
        if borders {
            supported = supported.push_next(&mut supported_borders);
        }
        if lines {
            supported = supported.push_next(&mut supported_lines);
        }
        if capture {
            supported = supported.push_next(&mut supported_capture);
        }
        if robustness {
            supported = supported.push_next(&mut supported_robustness);
        }
        if mutable_views {
            supported = supported.push_next(&mut supported_mutable);
        }
        if image_atomics {
            supported = supported.push_next(&mut supported_atomics);
        }
        if divisors {
            supported = supported.push_next(&mut supported_divisors);
        }
        // SAFETY: `physical` is one of the instance's devices and the chain
        // is live.
        unsafe { instance.get_physical_device_features2(physical, &mut supported) };
        let core = supported.features;
        // SAFETY: `physical` is one of the instance's devices.
        let wide_texels = unsafe {
            instance.get_physical_device_format_properties(physical, vk::Format::R64_UINT)
        }
        .optimal_tiling_features;
        let mut capture_properties = vk::PhysicalDeviceTransformFeedbackPropertiesEXT::default();
        let mut host = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
        let mut properties11 = vk::PhysicalDeviceVulkan11Properties::default();
        let mut properties13 = vk::PhysicalDeviceVulkan13Properties::default();
        let mut divisor_limits = vk::PhysicalDeviceVertexAttributeDivisorPropertiesKHR::default();
        let mut properties = vk::PhysicalDeviceProperties2::default()
            .push_next(&mut properties11)
            .push_next(&mut properties13);
        if capture {
            properties = properties.push_next(&mut capture_properties);
        }
        if host_memory {
            properties = properties.push_next(&mut host);
        }
        if divisors {
            properties = properties.push_next(&mut divisor_limits);
        }
        // SAFETY: `physical` is one of the instance's devices and the chain
        // is live.
        unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
        let limits = properties.properties.limits;
        let strict = properties
            .properties
            .sparse_properties
            .residency_non_resident_strict
            != 0;
        let wave_stages = if properties11.subgroup_size != 32
            && supported13.subgroup_size_control != 0
            && (properties13.min_subgroup_size..=properties13.max_subgroup_size).contains(&32)
        {
            properties13.required_subgroup_size_stages
        } else {
            vk::ShaderStageFlags::empty()
        };
        let operations = vk::SubgroupFeatureFlags::BASIC
            | vk::SubgroupFeatureFlags::VOTE
            | vk::SubgroupFeatureFlags::ARITHMETIC
            | vk::SubgroupFeatureFlags::BALLOT
            | vk::SubgroupFeatureFlags::SHUFFLE
            | vk::SubgroupFeatureFlags::QUAD;
        // A stage with no required size runs at the device's own.
        let waves = if !properties11
            .subgroup_supported_operations
            .contains(operations)
        {
            vk::ShaderStageFlags::empty()
        } else if properties11.subgroup_size == 32 {
            properties11.subgroup_supported_stages
        } else {
            properties11.subgroup_supported_stages & wave_stages
        };
        let compute_derivatives = supported_derivatives.compute_derivative_group_quads != 0
            && supported_derivatives.compute_derivative_group_linear != 0;
        let addressing = [
            supported12.buffer_device_address,
            supported12.runtime_descriptor_array,
            supported12.descriptor_binding_partially_bound,
            supported12.descriptor_binding_variable_descriptor_count,
            supported12.descriptor_binding_sampled_image_update_after_bind,
            supported12.descriptor_binding_storage_image_update_after_bind,
            supported12.descriptor_binding_update_unused_while_pending,
            supported12.shader_sampled_image_array_non_uniform_indexing,
            supported12.shader_storage_image_array_non_uniform_indexing,
            supported12.shader_buffer_int64_atomics,
        ];
        let mut features = Features {
            anisotropy: core.sampler_anisotropy != 0,
            border_colors: borders
                && supported_borders.custom_border_colors != 0
                && supported_borders.custom_border_color_without_format != 0,
            bresenham: lines && supported_lines.bresenham_lines != 0,
            smooth_lines: lines && supported_lines.smooth_lines != 0,
            line_width: if core.wide_lines != 0 {
                limits.line_width_range[1]
            } else {
                1.
            },
            clip_distance: core.shader_clip_distance != 0,
            cull_distance: core.shader_cull_distance != 0,
            cube_arrays: core.image_cube_array != 0,
            maintenance5: supported_maintenance5.maintenance5 != 0,
            compute_derivatives,
            depth_bias_clamp: core.depth_bias_clamp != 0,
            depth_clamp: core.depth_clamp != 0,
            dual_source: core.dual_src_blend != 0,
            fragment_stores: core.fragment_stores_and_atomics != 0,
            gather_offsets: core.shader_image_gather_extended != 0,
            geometry: core.geometry_shader != 0,
            indirect: core.draw_indirect_first_instance != 0
                && supported11.shader_draw_parameters != 0,
            independent_blend: core.independent_blend != 0,
            int64: core.shader_int64 != 0,
            logic: core.logic_op != 0,
            image_atomics64: image_atomics
                && supported_atomics.shader_image_int64_atomics != 0
                && wide_texels.contains(vk::FormatFeatureFlags::STORAGE_IMAGE_ATOMIC),
            minmax: supported12.sampler_filter_minmax != 0,
            mirror_once: supported12.sampler_mirror_clamp_to_edge != 0,
            output_layer: supported12.shader_output_layer != 0
                && supported12.shader_output_viewport_index != 0,
            precise_occlusion: core.occlusion_query_precise != 0,
            sample_shading: core.sample_rate_shading != 0,
            statistics: core.pipeline_statistics_query != 0,
            step_rates: if supported_divisors.vertex_attribute_instance_rate_divisor != 0 {
                divisor_limits.max_vertex_attrib_divisor
            } else {
                0
            },
            stepped_indirect: divisor_limits.supports_non_zero_first_instance != 0,
            // Only indirect draws read one element for every instance.
            unstepped: supported_divisors.vertex_attribute_instance_rate_zero_divisor != 0
                && divisor_limits.supports_non_zero_first_instance != 0,
            // FL11 typed stores need the extended formats. On these
            // formats the same views also cover D3D12's typed loads.
            storage_images: core.shader_storage_image_extended_formats != 0
                && core.shader_storage_image_read_without_format != 0
                && core.shader_storage_image_write_without_format != 0,
            indexed_bindings: core.shader_storage_buffer_array_dynamic_indexing != 0
                && core.shader_sampled_image_array_dynamic_indexing != 0
                && supported12.shader_uniform_texel_buffer_array_dynamic_indexing != 0,
            storage_texel_alignment: if properties13
                .storage_texel_buffer_offset_single_texel_alignment
                != 0
            {
                1
            } else {
                properties13.storage_texel_buffer_offset_alignment_bytes
            },
            tessellation: core.tessellation_shader != 0,
            viewports: core.multi_viewport != 0,
            transform_feedback: capture
                && supported_capture.transform_feedback != 0
                && capture_properties.transform_feedback_queries != 0
                && capture_properties.max_transform_feedback_buffers >= 4,
            draw_byte_stride: if capture_properties.transform_feedback_draw != 0 {
                capture_properties.max_transform_feedback_buffer_data_stride
            } else {
                0
            },
            streams: capture
                && supported_capture.geometry_streams != 0
                && capture_properties.max_transform_feedback_streams >= 4,
            // Ordinary resources are backed before use. A physical page
            // can back several virtual addresses at once.
            spaces: queue.queue_flags.contains(vk::QueueFlags::SPARSE_BINDING)
                && core.image_cube_array != 0
                && supported_robustness.null_descriptor != 0
                && core.sparse_binding != 0
                && core.sparse_residency_buffer != 0
                && core.sparse_residency_aliased != 0
                && core.shader_int64 != 0
                && addressing.iter().all(|&feature| feature != 0),
            mutable_views: supported_mutable.mutable_descriptor_type != 0,
            // Only reserved resources support accesses to unmapped tiles.
            // Tier 2 requires zero reads and discarded writes, including buffers.
            tiled: strict
                && core.sparse_residency_image2_d != 0
                && core.shader_resource_residency != 0
                && core.shader_resource_min_lod != 0,
            vertex_stores: core.vertex_pipeline_stores_and_atomics != 0,
            waves,
            subgroup_size: properties11.subgroup_size,
            wave_stages,
            wireframe: core.fill_mode_non_solid != 0,
        };
        features.tiled &= features.spaces;
        // The same typed UAV can name a placed or a reserved texture.
        features.image_atomics64 &= features.spaces
            && (!features.tiled || supported_atomics.sparse_image_int64_atomics != 0);
        // D3D vertex fetches past a buffer's end read zero.
        let enabled = vk::PhysicalDeviceFeatures::default()
            .robust_buffer_access(core.robust_buffer_access != 0)
            .sampler_anisotropy(features.anisotropy)
            .shader_clip_distance(features.clip_distance)
            .shader_cull_distance(features.cull_distance)
            .image_cube_array(features.cube_arrays)
            .depth_bias_clamp(features.depth_bias_clamp)
            .depth_clamp(features.depth_clamp)
            .geometry_shader(features.geometry)
            .shader_image_gather_extended(features.gather_offsets)
            .shader_int64(features.int64)
            .draw_indirect_first_instance(features.indirect)
            .tessellation_shader(features.tessellation)
            .multi_viewport(features.viewports)
            .sample_rate_shading(features.sample_shading)
            .independent_blend(features.independent_blend)
            .dual_src_blend(features.dual_source)
            .fragment_stores_and_atomics(features.fragment_stores)
            .vertex_pipeline_stores_and_atomics(features.vertex_stores)
            .logic_op(features.logic)
            .occlusion_query_precise(features.precise_occlusion)
            .pipeline_statistics_query(features.statistics)
            .shader_storage_image_read_without_format(features.storage_images)
            .shader_storage_image_write_without_format(features.storage_images)
            .shader_storage_buffer_array_dynamic_indexing(features.indexed_bindings)
            .shader_sampled_image_array_dynamic_indexing(features.indexed_bindings)
            .shader_storage_image_extended_formats(core.shader_storage_image_extended_formats != 0)
            .fill_mode_non_solid(features.wireframe)
            .wide_lines(features.line_width > 1.)
            .sparse_binding(features.spaces)
            .sparse_residency_buffer(features.spaces)
            .sparse_residency_image2_d(features.tiled)
            .sparse_residency_aliased(features.spaces)
            .shader_resource_residency(features.tiled)
            .shader_resource_min_lod(features.tiled);
        let mut vulkan11 =
            vk::PhysicalDeviceVulkan11Features::default().shader_draw_parameters(features.indirect);
        let mut vulkan12 = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(true)
            .host_query_reset(true)
            .shader_uniform_texel_buffer_array_dynamic_indexing(features.indexed_bindings)
            .sampler_filter_minmax(features.minmax)
            .sampler_mirror_clamp_to_edge(features.mirror_once)
            .shader_output_layer(features.output_layer)
            .shader_output_viewport_index(features.output_layer)
            .buffer_device_address(features.spaces)
            .runtime_descriptor_array(features.spaces)
            .descriptor_binding_partially_bound(features.spaces)
            .descriptor_binding_variable_descriptor_count(features.spaces)
            .descriptor_binding_sampled_image_update_after_bind(features.spaces)
            .descriptor_binding_storage_image_update_after_bind(features.spaces)
            .descriptor_binding_update_unused_while_pending(features.spaces)
            .shader_sampled_image_array_non_uniform_indexing(features.spaces)
            .shader_storage_image_array_non_uniform_indexing(features.spaces)
            .shader_buffer_int64_atomics(features.spaces);
        let mut vulkan13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true)
            .shader_zero_initialize_workgroup_memory(true)
            .subgroup_size_control(!features.wave_stages.is_empty());
        let mut border_colors = vk::PhysicalDeviceCustomBorderColorFeaturesEXT::default()
            .custom_border_colors(true)
            .custom_border_color_without_format(true);
        let mut line_modes = vk::PhysicalDeviceLineRasterizationFeaturesEXT::default()
            .bresenham_lines(features.bresenham)
            .smooth_lines(features.smooth_lines);
        let mut transform_feedback = vk::PhysicalDeviceTransformFeedbackFeaturesEXT::default()
            .transform_feedback(true)
            .geometry_streams(features.streams);
        let mut image_atomics64 = vk::PhysicalDeviceShaderImageAtomicInt64FeaturesEXT::default()
            .shader_image_int64_atomics(true)
            .sparse_image_int64_atomics(features.tiled);
        let robust_indices = supported_robustness.robust_buffer_access2 != 0;
        let mut robustness = vk::PhysicalDeviceRobustness2FeaturesEXT::default()
            .robust_buffer_access2(robust_indices)
            .null_descriptor(features.spaces);
        let mut mutable = vk::PhysicalDeviceMutableDescriptorTypeFeaturesEXT::default()
            .mutable_descriptor_type(true);
        let mut step_rates = vk::PhysicalDeviceVertexAttributeDivisorFeaturesKHR::default()
            .vertex_attribute_instance_rate_divisor(features.step_rates != 0)
            .vertex_attribute_instance_rate_zero_divisor(features.unstepped);
        let mut names = Vec::new();
        let mut maintenance5 =
            vk::PhysicalDeviceMaintenance5FeaturesKHR::default().maintenance5(true);
        let mut derivatives = vk::PhysicalDeviceComputeShaderDerivativesFeaturesNV::default()
            .compute_derivative_group_quads(true)
            .compute_derivative_group_linear(true);
        let mut info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_features(&enabled)
            .push_next(&mut vulkan11)
            .push_next(&mut vulkan12)
            .push_next(&mut vulkan13);
        if features.compute_derivatives {
            names.push(DERIVATIVES.as_ptr());
            info = info.push_next(&mut derivatives);
        }
        if features.maintenance5 {
            names.push(ash::khr::maintenance5::NAME.as_ptr());
            info = info.push_next(&mut maintenance5);
        }
        if features.border_colors {
            names.push(ash::ext::custom_border_color::NAME.as_ptr());
            info = info.push_next(&mut border_colors);
        }
        if features.bresenham || features.smooth_lines {
            names.push(ash::ext::line_rasterization::NAME.as_ptr());
            info = info.push_next(&mut line_modes);
        }
        if features.transform_feedback {
            names.push(ash::ext::transform_feedback::NAME.as_ptr());
            info = info.push_next(&mut transform_feedback);
        }
        if host_memory {
            names.push(ash::ext::external_memory_host::NAME.as_ptr());
        }
        if dmabufs {
            names.push(ash::khr::external_memory_fd::NAME.as_ptr());
            names.push(ash::ext::external_memory_dma_buf::NAME.as_ptr());
        }
        if features.spaces || robust_indices {
            names.push(ash::ext::robustness2::NAME.as_ptr());
            info = info.push_next(&mut robustness);
        }
        if features.spaces && features.mutable_views {
            names.push(ash::ext::mutable_descriptor_type::NAME.as_ptr());
            info = info.push_next(&mut mutable);
        }
        if features.image_atomics64 {
            names.push(ash::ext::shader_image_atomic_int64::NAME.as_ptr());
            info = info.push_next(&mut image_atomics64);
        }
        if features.step_rates != 0 || features.unstepped {
            names.push(ash::khr::vertex_attribute_divisor::NAME.as_ptr());
            info = info.push_next(&mut step_rates);
        }
        let info = info.enabled_extension_names(&names);
        // SAFETY: The create info and its chain live through the call.
        let device = unsafe { instance.create_device(physical, &info, None) }
            .map_err(|error| format!("Cannot create a Vulkan device: {error}"))?;
        let host_memory = host_memory.then(|| HostMemory {
            commands: ash::ext::external_memory_host::Device::new(&instance, &device),
            alignment: host.min_imported_host_pointer_alignment,
        });
        // SAFETY: The device was created with one queue in this family.
        let render = unsafe { device.get_device_queue(family, 0) };
        // SAFETY: The instance selected this physical device.
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let types = &memory.memory_types[..memory.memory_type_count as usize];
        let shares = types
            .iter()
            .any(|kind| kind.property_flags.contains(SHARED));
        let shared_limit = if host_memory.is_some() || shares {
            (properties11.max_memory_allocation_size).min(properties13.max_buffer_size)
        } else {
            0
        };
        let transform_feedback = features
            .transform_feedback
            .then(|| ash::ext::transform_feedback::Device::new(&instance, &device));
        Ok(Self {
            instance,
            physical,
            device,
            family,
            queue: render,
            memory,
            transform_feedback,
            timestamp_bits: queue.timestamp_valid_bits,
            limits,
            features,
            host_memory,
            #[cfg(target_os = "linux")]
            dmabufs,
            shared_limit,
        })
    }
}

impl Context {
    /// The first type of memory an object with `requirements` takes that has
    /// `properties`.
    pub fn memory_type(
        &self,
        requirements: vk::MemoryRequirements,
        properties: vk::MemoryPropertyFlags,
    ) -> Result<u32, vk::Result> {
        let types = &self.memory.memory_types[..self.memory.memory_type_count as usize];
        types
            .iter()
            .enumerate()
            .position(|(index, kind)| {
                requirements.memory_type_bits & 1 << index != 0
                    && kind.property_flags.contains(properties)
            })
            .map(|index| index as u32)
            .ok_or(vk::Result::ERROR_FEATURE_NOT_PRESENT)
    }

    /// New memory for an object with `requirements`, of a type with
    /// `properties`.
    pub fn bind(
        &self,
        requirements: vk::MemoryRequirements,
        properties: vk::MemoryPropertyFlags,
    ) -> Result<vk::DeviceMemory, vk::Result> {
        self.bind_with(requirements, properties, vk::MemoryAllocateFlags::empty())
    }

    /// `bind`, allocating with `flags`, such as device addresses.
    pub fn bind_with(
        &self,
        requirements: vk::MemoryRequirements,
        properties: vk::MemoryPropertyFlags,
        flags: vk::MemoryAllocateFlags,
    ) -> Result<vk::DeviceMemory, vk::Result> {
        let index = self.memory_type(requirements, properties)?;
        let mut allocate = vk::MemoryAllocateFlagsInfo::default().flags(flags);
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(index)
            .push_next(&mut allocate);
        // SAFETY: The device and the allocate info are live.
        unsafe { self.device.allocate_memory(&info, None) }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: Everything made from the device and instance is gone by
        // now, and the queue is idle once the wait returns.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
        }
    }
}
