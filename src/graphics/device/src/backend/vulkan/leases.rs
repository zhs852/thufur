//! Scanout leases the GPU writes itself, in linear memory of its own that
//! the VMM, the window and the window's GPU read where it is, as a dma-buf.
use super::{
    Vulkan,
    commands::Staging,
    context::{Context, SHARED},
};
use ash::vk;
use std::{
    os::fd::{FromRawFd, OwnedFd},
    sync::{Arc, Weak},
};
use thufur_platform::Mapping;
use thufur_vmm_protocol::display::Image;

const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

#[derive(Default)]
pub struct Leases {
    /// The buffer over each lease's memory, which goes after the lease.
    held: Vec<(Weak<Mapping>, Staging)>,
    /// The device cannot share its memory, whatever it says.
    refused: bool,
}

impl Leases {
    fn collect(&mut self, device: &ash::Device) {
        for (_, buffer) in (self.held).extract_if(.., |(lease, _)| lease.strong_count() == 0) {
            buffer.free(device);
        }
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        for (_, buffer) in self.held.drain(..) {
            buffer.free(device);
        }
    }
}

impl Vulkan {
    /// The buffer over the lease's memory, which the first pass gives it.
    pub(super) fn lease_buffer(&self, lease: &Image) -> Option<vk::Buffer> {
        let mut leases = self.leases.borrow_mut();
        leases.collect(self.device());
        if let Some(memory) = lease.gpu.get() {
            let holds = |held: &&(Weak<Mapping>, _)| held.0.as_ptr() == Arc::as_ptr(memory);
            return Some(leases.held.iter().find(holds)?.1.buffer);
        }
        if leases.refused || !self.context.dmabufs {
            return None;
        }
        let bytes = lease.stride as usize * lease.height as usize;
        let Some((buffer, memory)) = share(&self.context, bytes) else {
            leases.refused = true;
            return None;
        };
        let (memory, name) = (Arc::new(memory), buffer.buffer);
        leases.held.push((Arc::downgrade(&memory), buffer));
        lease.gpu.set(memory).ok()?;
        Some(name)
    }
}

/// A buffer of `bytes` bytes and its memory as others map it.
fn share(context: &Context, bytes: usize) -> Option<(Staging, Mapping)> {
    let device = &context.device;
    let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(DMA_BUF);
    let info = vk::BufferCreateInfo::default()
        .size(bytes as u64)
        .usage(vk::BufferUsageFlags::TRANSFER_DST)
        .push_next(&mut external);
    // SAFETY: The device and the create info are live.
    let buffer = unsafe { device.create_buffer(&info, None) }.ok()?;
    let mut staging = Staging::over(buffer, std::ptr::null_mut(), bytes);
    let Some(mapping) = memory(context, &mut staging) else {
        staging.free(device);
        return None;
    };
    Some((staging, mapping))
}

/// Backs `staging`'s buffer with memory of its own, and maps that.
fn memory(context: &Context, staging: &mut Staging) -> Option<Mapping> {
    let (device, buffer) = (&context.device, staging.buffer);
    // SAFETY: The buffer is live.
    let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
    let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA_BUF);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(context.memory_type(requirements, SHARED).ok()?)
        .push_next(&mut export)
        .push_next(&mut dedicated);
    // SAFETY: The device, the allocate info and its chain are live.
    staging.memory = unsafe { device.allocate_memory(&info, None) }.ok()?;
    let name = vk::MemoryGetFdInfoKHR::default()
        .memory(staging.memory)
        .handle_type(DMA_BUF);
    let commands = ash::khr::external_memory_fd::Device::new(&context.instance, device);
    // SAFETY: The memory is new, covers the buffer and exports dma-bufs, each
    // a descriptor that is ours to close.
    let file = unsafe {
        device
            .bind_buffer_memory(buffer, staging.memory, 0)
            .and_then(|()| commands.get_memory_fd(&name))
            .map(|file| OwnedFd::from_raw_fd(file))
    };
    Mapping::open(file.ok()?, true).filter(|mapping| mapping.bytes() >= staging.bytes)
}
