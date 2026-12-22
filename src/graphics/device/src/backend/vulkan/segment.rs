//! The shared graphics segment: host memory the guest maps through the
//! extension's BAR and the GPU uses in place, imported whole, or memory
//! the device allocates and maps where D3D12 windows need it. Placed
//! buffers are buffers over its pages; stores and loads copy between it and
//! images on the GPU, in order with the work recorded around them.
use super::{
    INVALID, Vulkan,
    commands::Staging,
    error,
    images::{Image, Shape, block},
};
use crate::backend::*;
use ash::vk;
use std::{alloc::Layout, collections::HashMap};
use zerocopy::FromZeros;

/// The device places buffers at page offsets, and the guest maps the
/// segment in pages: no host page is larger.
const PAGE: u64 = 65536;

/// What a store or load leaves to the device's CPU copy.
const ON_CPU: i32 = 1;

pub(super) struct Segment {
    /// The memory and its type.
    pub(super) memory: (vk::DeviceMemory, u32),
    /// A buffer over all of it, for stores.
    pub(super) whole: Staging,
    /// The host allocation imported, or none for mapped device memory.
    layout: Option<Layout>,
}

#[derive(Default)]
pub struct Held {
    held: HashMap<usize, Segment>,
    last: usize,
    /// Segments are device memory mapped rather than imported host
    /// memory, which some drivers' sparse binding cannot alias.
    pub(super) mapped: bool,
}

impl Held {
    pub fn destroy(&mut self, device: &ash::Device) {
        for (_, segment) in self.held.drain() {
            segment.free(device);
        }
    }
}

impl Segment {
    pub(super) fn free(self, device: &ash::Device) {
        let host = self.whole.data;
        self.whole.free(device);
        // SAFETY: The GPU is done with the memory, which nothing uses any
        // more, and a host allocation was made with `layout`.
        unsafe {
            device.free_memory(self.memory.0, None);
            if let Some(layout) = self.layout {
                std::alloc::dealloc(host, layout);
            }
        }
    }
}

impl Vulkan {
    /// A segment's memory and its type.
    pub(super) fn segment_memory(&self, segment: Handle) -> Option<(vk::DeviceMemory, u32)> {
        let segments = self.segments.borrow();
        Some(segments.held.get(&(segment as usize))?.memory)
    }

    /// The handle type objects bound to segment memory declare.
    pub(super) fn segment_handles(&self) -> Option<vk::ExternalMemoryHandleTypeFlags> {
        (!self.segments.borrow().mapped)
            .then_some(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT)
    }

    /// `bytes` of new memory the host and the GPU see coherently, page
    /// aligned, as segments take it.
    pub(super) fn segment(&self, bytes: u64) -> Option<Segment> {
        if self.segments.borrow().mapped {
            self.allocate(bytes)
        } else {
            self.import(bytes)
        }
    }

    /// Device memory the host maps.
    fn allocate(&self, bytes: u64) -> Option<Segment> {
        let host = self.context.host_memory.as_ref()?;
        if bytes == 0 || !bytes.is_multiple_of(PAGE) || bytes > host.limit {
            return None;
        }
        let device = self.device();
        let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        let info = vk::BufferCreateInfo::default().size(bytes).usage(usage);
        // SAFETY: The device and the create info are live.
        let buffer = unsafe { device.create_buffer(&info, None) }.ok()?;
        // SAFETY: The buffer is live.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        let coherent =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let flags = if self.context.features.spaces {
            vk::MemoryAllocateFlags::DEVICE_ADDRESS
        } else {
            vk::MemoryAllocateFlags::empty()
        };
        let types =
            &self.context.memory.memory_types[..self.context.memory.memory_type_count as usize];
        let index = types.iter().enumerate().position(|(index, t)| {
            requirements.memory_type_bits & 1 << index != 0 && t.property_flags.contains(coherent)
        });
        let made = index.and_then(|index| {
            let memory = self.context.bind_with(requirements, coherent, flags).ok()?;
            // SAFETY: The memory is new, host visible and fits the buffer.
            let data = unsafe {
                device
                    .bind_buffer_memory(buffer, memory, 0)
                    .and_then(|()| device.map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty()))
            };
            // The BAR maps host pages, to which Vulkan does not promise to
            // align a mapping.
            let page = host_page();
            match data {
                Ok(data) if (data as usize).is_multiple_of(page) => {
                    Some((memory, index as u32, data.cast::<u8>()))
                }
                _ => {
                    // SAFETY: Nothing uses the memory.
                    unsafe { device.free_memory(memory, None) };
                    None
                }
            }
        });
        let Some((memory, index, data)) = made else {
            // SAFETY: The buffer was never used.
            unsafe { device.destroy_buffer(buffer, None) };
            return None;
        };
        Some(Segment {
            memory: (memory, index),
            whole: Staging::over(buffer, data, bytes as usize),
            layout: None,
        })
    }

    /// Imports `bytes` of new host memory, page aligned, into memory the
    /// host and the GPU see coherently.
    fn import(&self, bytes: u64) -> Option<Segment> {
        let host = self.context.host_memory.as_ref()?;
        let alignment = host.alignment.max(PAGE);
        if bytes == 0 || !bytes.is_multiple_of(alignment) || bytes > host.limit {
            return None;
        }
        let layout = Layout::from_size_align(bytes.try_into().ok()?, alignment as usize).ok()?;
        // SAFETY: The layout's size is not zero.
        let data = unsafe { std::alloc::alloc(layout) };
        if data.is_null() {
            return None;
        }
        let kind = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
        let mut properties = vk::MemoryHostPointerPropertiesEXT::default();
        // SAFETY: The allocation is live and aligned as the device asks.
        let found = unsafe {
            (host.commands.fp().get_memory_host_pointer_properties_ext)(
                self.device().handle(),
                kind,
                data.cast(),
                &mut properties,
            )
        }
        .result();
        let coherent =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let types =
            &self.context.memory.memory_types[..self.context.memory.memory_type_count as usize];
        let index = found.ok().and_then(|()| {
            types.iter().enumerate().position(|(index, t)| {
                properties.memory_type_bits & 1 << index != 0 && t.property_flags.contains(coherent)
            })
        });
        let memory = index.and_then(|index| {
            let mut import = vk::ImportMemoryHostPointerInfoEXT::default()
                .handle_type(kind)
                .host_pointer(data.cast());
            // Windows of D3D12 address spaces bind its pages, and shaders
            // read them by device address.
            let mut flags = vk::MemoryAllocateFlagsInfo::default();
            if self.context.features.spaces {
                flags = flags.flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
            }
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(bytes)
                .memory_type_index(index as u32)
                .push_next(&mut import)
                .push_next(&mut flags);
            // SAFETY: The allocation outlives the memory, which `free`
            // releases first.
            let memory = unsafe { self.device().allocate_memory(&info, None) }.ok()?;
            Some((memory, index as u32))
        });
        let whole = memory.and_then(|memory| {
            let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
            let whole = Staging::placed(
                &self.context,
                memory,
                0,
                data,
                bytes as usize,
                usage,
                self.segment_handles(),
            );
            // SAFETY: Nothing uses the memory yet.
            whole
                .inspect_err(|_| unsafe { self.device().free_memory(memory.0, None) })
                .ok()
        });
        let Some(whole) = whole else {
            // SAFETY: Nothing imported the allocation, made with `layout`.
            unsafe { std::alloc::dealloc(data, layout) };
            return None;
        };
        Some(Segment {
            memory: memory?,
            whole,
            layout: Some(layout),
        })
    }
}

impl Vulkan {
    /// A segment's buffer over all of it, and its bytes.
    pub(super) fn segment_buffer(&self, segment: Handle) -> Option<(vk::Buffer, u64)> {
        let segments = self.segments.borrow();
        let segment = segments.held.get(&(segment as usize))?;
        Some((segment.whole.buffer, segment.whole.bytes as u64))
    }
}

impl Segments for Vulkan {
    fn limit(&self) -> u64 {
        self.context
            .host_memory
            .as_ref()
            .map_or(0, |host| host.limit)
    }

    fn destroy(&self, segment: Handle) {
        let Some(segment) = self.segments.borrow_mut().held.remove(&(segment as usize)) else {
            return;
        };
        self.flush();
        segment.free(self.device());
    }

    fn create(&self, bytes: u64) -> Option<(Handle, *mut u8)> {
        // Probing spaces picks the kind of memory segments take.
        self.window_bits();
        let segment = self.segment(bytes)?;
        let data = segment.whole.data;
        let mut segments = self.segments.borrow_mut();
        segments.last += 1;
        let handle = segments.last;
        segments.held.insert(handle, segment);
        Some((handle as Handle, data))
    }

    fn store(
        &self,
        segment: Handle,
        sid: u32,
        from: &ThufurBlitRect,
        to: &ThufurBlitRect,
        part: &ThufurBlitRect,
        offset: u64,
        pitch: u32,
    ) -> i32 {
        let segments = self.segments.borrow();
        let images = self.images.borrow();
        let (Some(segment), Some(image)) =
            (segments.held.get(&(segment as usize)), images.get(&sid))
        else {
            return INVALID;
        };
        let extent = image.level_extent(0);
        let rows = u64::from(pitch) * u64::from(part.height);
        let inside = |r: &ThufurBlitRect, width: u32, height: u32| {
            u64::from(r.x) + u64::from(r.width) <= u64::from(width)
                && u64::from(r.y) + u64::from(r.height) <= u64::from(height)
        };
        if image.samples != vk::SampleCountFlags::TYPE_1
            || image.extent.depth != 1
            || block(image.svga) != Some((1, 4))
            || !image.aspect.contains(vk::ImageAspectFlags::COLOR)
            || !inside(from, extent.width, extent.height)
            || part.width == 0
            || part.height == 0
            || part.x < to.x
            || part.y < to.y
            || u64::from(part.x) + u64::from(part.width) > u64::from(to.x) + u64::from(to.width)
            || u64::from(part.y) + u64::from(part.height) > u64::from(to.y) + u64::from(to.height)
            || !(offset | u64::from(pitch)).is_multiple_of(4)
            || pitch / 4 < part.width
            || offset + rows > segment.whole.bytes as u64
        {
            return INVALID;
        }
        let Some(layers) = image.layers_of(0, 0) else {
            return INVALID;
        };
        // A stretch draws `from` filtered into a scratch image as large as
        // `to`, sampling only inside `from`, and stores the part from it.
        let scaled = if (from.width, from.height) == (to.width, to.height) {
            None
        } else {
            let shape = Shape::flat(
                image.svga,
                image.format,
                vk::ImageAspectFlags::COLOR,
                to.width,
                to.height,
            );
            let scratch = match Image::new(&self.context, &mut self.commands.borrow_mut(), shape) {
                Ok(scratch) => scratch,
                Err(failure) => return error(failure),
            };
            let blit = ThufurBlit {
                dst: ThufurBlitRect {
                    x: 0,
                    y: 0,
                    width: to.width,
                    height: to.height,
                },
                filter: 1,
                ..ThufurBlit::new_zeroed()
            };
            let drawn = self.draw_blit(image, 0, 0, *from, &scratch, &blit, [image.format; 2]);
            let image = scratch.image;
            self.commands.borrow_mut().retire(scratch);
            if let Err(failure) = drawn {
                return failure;
            }
            Some(image)
        };
        let origin = if scaled.is_some() {
            (0, 0)
        } else {
            (from.x, from.y)
        };
        let copy = vk::BufferImageCopy::default()
            .buffer_offset(offset)
            .buffer_row_length(pitch / 4)
            .image_subresource(layers)
            .image_offset(vk::Offset3D {
                x: (origin.0 + part.x - to.x) as i32,
                y: (origin.1 + part.y - to.y) as i32,
                z: 0,
            })
            .image_extent(vk::Extent3D {
                width: part.width,
                height: part.height,
                depth: 1,
            });
        let (image, buffer) = (scaled.unwrap_or(image.image), segment.whole.buffer);
        drop((images, segments));
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the image and the segment
            // outlive the copy, a scratch image retired only after it.
            unsafe {
                device.cmd_copy_image_to_buffer(
                    commands,
                    image,
                    vk::ImageLayout::GENERAL,
                    buffer,
                    &[copy],
                );
            }
        });
        0
    }

    fn load(
        &self,
        buffer: Handle,
        offset: u32,
        pitch: u32,
        slice: u32,
        sid: u32,
        face: u32,
        level: u32,
        box_: &[u32; 6],
    ) -> i32 {
        let Some((rows, size)) = self.native_buffer(buffer) else {
            return INVALID;
        };
        let images = self.images.borrow();
        let Some(image) = images.get(&sid) else {
            return INVALID;
        };
        let [x, y, z, width, height, depth] = *box_;
        let bytes = u64::from(slice) * u64::from(depth);
        let Some((side, unit)) = block(image.svga) else {
            return ON_CPU;
        };
        let layers = image.layers_of(face, level);
        if image.samples != vk::SampleCountFlags::TYPE_1
            || !image.aspect.contains(vk::ImageAspectFlags::COLOR)
            || layers.is_none()
            || pitch == 0
            || !pitch.is_multiple_of(unit)
            || !slice.is_multiple_of(pitch)
            || bytes == 0
            || u64::from(offset) + bytes > size
        {
            return INVALID;
        }
        let copy = vk::BufferImageCopy::default()
            .buffer_offset(offset.into())
            .buffer_row_length(pitch / unit * side)
            .buffer_image_height(slice / pitch * side)
            .image_subresource(layers.unwrap_or_default())
            .image_offset(vk::Offset3D {
                x: x as i32,
                y: y as i32,
                z: z as i32,
            })
            .image_extent(vk::Extent3D {
                width,
                height,
                depth,
            });
        let image = image.image;
        drop(images);
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the rows and the image outlive
            // the copy.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    commands,
                    rows,
                    image,
                    vk::ImageLayout::GENERAL,
                    &[copy],
                );
            }
        });
        0
    }

    /// Every recording follows those before it, and draws share a rendering
    /// only when they write no buffer the device tracks, so each buffer's
    /// GPU writes come before its readers, tracked or not.
    fn buffer(&self, segment: Handle, offset: u64, bytes: u32, _tracked: bool) -> Option<Buffer> {
        let segments = self.segments.borrow();
        let segment = segments.held.get(&(segment as usize))?;
        if bytes == 0
            || !offset.is_multiple_of(PAGE)
            || offset + u64::from(bytes) > segment.whole.bytes as u64
        {
            return None;
        }
        // SAFETY: The range is inside the segment's allocation.
        let data = unsafe { segment.whole.data.add(offset as usize) };
        let staging = Staging::placed(
            &self.context,
            segment.memory,
            offset,
            data,
            bytes as usize,
            self.native_usage(),
            self.segment_handles(),
        )
        .ok()?;
        drop(segments);
        Some(self.hold(staging))
    }
}

#[cfg(unix)]
fn host_page() -> usize {
    // SAFETY: `sysconf` has no preconditions.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

#[cfg(windows)]
fn host_page() -> usize {
    use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
    // SAFETY: SYSTEM_INFO is plain data, which GetSystemInfo fills.
    unsafe {
        let mut info: SYSTEM_INFO = std::mem::zeroed();
        GetSystemInfo(&mut info);
        info.dwPageSize as usize
    }
}
