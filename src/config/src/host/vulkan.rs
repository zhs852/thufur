use super::GraphicsMemory;
use ash::vk;
use thufur_platform::vulkan::{Instance, SHARED, shared_limit};

pub(super) const UNAVAILABLE: &str = "No Vulkan 1.3 graphics device is available. To run without a display, turn off the display adapter.";

pub fn graphics_memory() -> GraphicsMemory {
    let Ok(instance) = Instance::new() else {
        return GraphicsMemory::default();
    };
    let Ok((physical, _, _)) = instance.select() else {
        return GraphicsMemory::default();
    };
    let mut properties11 = vk::PhysicalDeviceVulkan11Properties::default();
    let mut properties13 = vk::PhysicalDeviceVulkan13Properties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default()
        .push_next(&mut properties11)
        .push_next(&mut properties13);
    // SAFETY: The live instance selected this device and the chain is live.
    let (memory, extensions) = unsafe {
        instance.get_physical_device_properties2(physical, &mut properties);
        (
            instance.get_physical_device_memory_properties(physical),
            instance
                .enumerate_device_extension_properties(physical)
                .unwrap_or_default(),
        )
    };
    let imports = extensions
        .iter()
        .any(|e| e.extension_name_as_c_str() == Ok(ash::ext::external_memory_host::NAME));
    // Integrated GPUs can reserve only a small part of shared RAM as device-local.
    let integrated = properties.properties.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU;
    let total = memory
        .memory_types_as_slice()
        .iter()
        .filter(|kind| {
            kind.property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                || integrated && kind.property_flags.contains(SHARED)
        })
        .map(|kind| memory.memory_heaps[kind.heap_index as usize].size)
        .max()
        .unwrap_or(0);
    GraphicsMemory {
        total: total >> 20,
        segment: shared_limit(&memory, imports, &properties11, &properties13) >> 20,
    }
}
