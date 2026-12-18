use ash::vk;
use thufur_platform::vulkan::Instance;

pub(super) const UNAVAILABLE: &str = "No Vulkan 1.3 graphics device is available. To run without a display, set graphics.enabled = false in config.toml.";

/// The largest device-local heap of the Vulkan device the render backend
/// takes, or zero without one.
pub fn graphics_memory() -> u64 {
    let Ok(instance) = Instance::new() else {
        return 0;
    };
    let Ok((physical, _, _)) = instance.select() else {
        return 0;
    };
    // SAFETY: The live instance selected this device.
    let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
    memory
        .memory_heaps_as_slice()
        .iter()
        .filter(|heap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
        .map(|heap| heap.size)
        .max()
        .unwrap_or(0)
}
