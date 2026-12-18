//! The configuration and renderer must budget and draw on the same device.
use ash::vk;
use std::ops::Deref;

pub struct Instance {
    handle: ash::Instance,
    _entry: ash::Entry,
}

impl Instance {
    pub fn new() -> Result<Self, String> {
        // SAFETY: Loading runs the system Vulkan loader's initializers.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| format!("Cannot load Vulkan: {error}"))?;
        let application = vk::ApplicationInfo::default()
            .application_name(c"Thufur")
            .api_version(vk::API_VERSION_1_3);
        let info = vk::InstanceCreateInfo::default().application_info(&application);
        // SAFETY: The create info and its application live through the call.
        let handle = unsafe { entry.create_instance(&info, None) }
            .map_err(|error| format!("Cannot create a Vulkan instance: {error}"))?;
        Ok(Self {
            handle,
            _entry: entry,
        })
    }

    pub fn select(&self) -> Result<(vk::PhysicalDevice, u32, vk::QueueFamilyProperties), String> {
        // SAFETY: The instance keeps the loader alive.
        let devices = unsafe { self.enumerate_physical_devices() }
            .map_err(|error| format!("Cannot list Vulkan devices: {error}"))?;
        let required = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
        devices
            .into_iter()
            .filter_map(|physical| {
                // SAFETY: The instance enumerated this device.
                let properties = unsafe { self.get_physical_device_properties(physical) };
                if properties.api_version < vk::API_VERSION_1_3 {
                    return None;
                }
                let rank = match properties.device_type {
                    vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                    vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                    vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
                    _ => 3,
                };
                // SAFETY: The instance enumerated this device.
                let families =
                    unsafe { self.get_physical_device_queue_family_properties(physical) };
                let (family, queue) = families
                    .into_iter()
                    .enumerate()
                    .filter(|(_, q)| q.queue_flags.contains(required))
                    .max_by_key(|(_, q)| q.queue_flags.contains(vk::QueueFlags::SPARSE_BINDING))?;
                let sparse = queue.queue_flags.contains(vk::QueueFlags::SPARSE_BINDING);
                Some(((rank, !sparse), (physical, family as u32, queue)))
            })
            .min_by_key(|&(key, _)| key)
            .map(|(_, device)| device)
            .ok_or_else(|| "No Vulkan 1.3 device renders on this host".into())
    }
}

impl Deref for Instance {
    type Target = ash::Instance;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: The renderer destroys the device before dropping its instance.
        unsafe { self.handle.destroy_instance(None) };
    }
}
