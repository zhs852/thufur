//! Scanout leases the GPU writes itself, in the shared memory they are.
use super::{Vulkan, segment::Segment};
use ash::vk;
use std::sync::Arc;
use thufur_platform::Mapping;
use thufur_vmm_protocol::display::Image;

#[derive(Default)]
pub struct Leases {
    /// What the device imported of each lease, which goes after the lease.
    held: Vec<(Arc<Mapping>, Segment)>,
    /// The device cannot import a lease, whatever it says.
    refused: bool,
}

impl Leases {
    fn collect(&mut self, device: &ash::Device) {
        for (_memory, import) in
            (self.held).extract_if(.., |(memory, _)| Arc::strong_count(memory) == 1)
        {
            import.free(device);
        }
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        for (_memory, import) in self.held.drain(..) {
            import.free(device);
        }
    }
}

impl Vulkan {
    /// The buffer over the lease's memory, which its first pass imports.
    pub(super) fn lease_buffer(&self, lease: &Image) -> Option<vk::Buffer> {
        let mut leases = self.leases.borrow_mut();
        leases.collect(self.device());
        let memory = &lease.memory;
        if let Some((_, import)) = (leases.held.iter()).find(|(held, _)| Arc::ptr_eq(held, memory))
        {
            return Some(import.whole.buffer);
        }
        if leases.refused {
            return None;
        }
        // SAFETY: The mapping is kept until its import is freed.
        let import = unsafe { self.import_at(memory.pixels(), memory.bytes as u64) };
        let Some(import) = import else {
            leases.refused = true;
            return None;
        };
        let buffer = import.whole.buffer;
        leases.held.push((Arc::clone(memory), import));
        Some(buffer)
    }
}
