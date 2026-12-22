//! Native buffers: host-visible memory the device writes through its own
//! mapping and DX draws read as vertices, indices and views or capture
//! into. The device orders its writes against the GPU's reads through
//! `Stream::sync`.
use super::{INVALID, Vulkan, capture, commands::Staging, error, unsupported};
use crate::backend::*;
use ash::vk;
use std::{collections::HashMap, ptr::NonNull};
use thufur_svga::queries;

pub(super) const USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::VERTEX_BUFFER.as_raw()
        | vk::BufferUsageFlags::INDEX_BUFFER.as_raw()
        | vk::BufferUsageFlags::INDIRECT_BUFFER.as_raw()
        | vk::BufferUsageFlags::STORAGE_BUFFER.as_raw()
        | vk::BufferUsageFlags::STORAGE_TEXEL_BUFFER.as_raw()
        | vk::BufferUsageFlags::TRANSFER_SRC.as_raw()
        | vk::BufferUsageFlags::TRANSFER_DST.as_raw(),
);

const TEXEL_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::UNIFORM_TEXEL_BUFFER.as_raw()
        | vk::BufferUsageFlags::TRANSFER_DST.as_raw(),
);

struct Native {
    /// The host-visible buffer, or `None` for an address space's window,
    /// which the space owns.
    staging: Option<Staging>,
    buffer: vk::Buffer,
    /// Where it starts in `buffer`, and its bytes from there.
    start: u64,
    bytes: u64,
    /// The bytes stream output has written, kept for the device until a
    /// capture needs them in a counter.
    filled: u64,
    counter: Option<Staging>,
    /// A D3D12 stream-output target's counter, in the guest's own memory.
    counted: Option<(vk::Buffer, u64)>,
}

/// The native buffers, by the handles the device holds: numbers from one.
#[derive(Default)]
pub struct Buffers {
    held: HashMap<usize, Native>,
    last: usize,
}

impl Native {
    fn new(staging: Option<Staging>, buffer: vk::Buffer, bytes: u64) -> Self {
        Self {
            staging,
            buffer,
            start: 0,
            bytes,
            filled: 0,
            counter: None,
            counted: None,
        }
    }
}

impl Buffers {
    pub fn destroy(&mut self, device: &ash::Device) {
        for (_, native) in self.held.drain() {
            if let Some(staging) = native.staging {
                staging.free(device);
            }
            if let Some(counter) = native.counter {
                counter.free(device);
            }
        }
    }
}

impl Vulkan {
    /// A native buffer and its size.
    pub(super) fn native_buffer(&self, handle: Handle) -> Option<(vk::Buffer, u64)> {
        let buffers = self.buffers.borrow();
        let native = buffers.held.get(&(handle as usize))?;
        Some((native.buffer, native.bytes))
    }

    /// What a native buffer may be used for.
    pub(super) fn native_usage(&self) -> vk::BufferUsageFlags {
        if self.context.features.transform_feedback {
            USAGE | vk::BufferUsageFlags::TRANSFORM_FEEDBACK_BUFFER_EXT
        } else {
            USAGE
        }
    }

    /// Holds `staging` as a native buffer, for the device's handle.
    pub(super) fn hold(&self, staging: Staging) -> Buffer {
        let data = NonNull::new(staging.data).expect("a staging buffer is mapped");
        let (buffer, bytes) = (staging.buffer, staging.bytes as u64);
        let handle = self.hold_buffer(Some(staging), buffer, bytes);
        Buffer::Native { handle, data }
    }

    /// Holds a window of an address space as a native buffer the device
    /// names by its handle, until `release_buffer`.
    pub(super) fn hold_window(&self, buffer: vk::Buffer, bytes: u64) -> Handle {
        self.hold_native(Native::new(None, buffer, bytes))
    }

    /// Holds a D3D12 stream-output target: `bytes` of a window from
    /// `start`, with its counter at `counted` in a window.
    pub(super) fn hold_stream_target(
        &self,
        buffer: vk::Buffer,
        start: u64,
        bytes: u64,
        counted: (vk::Buffer, u64),
    ) -> Handle {
        self.hold_native(Native {
            start,
            counted: Some(counted),
            ..Native::new(None, buffer, bytes)
        })
    }

    fn hold_buffer(&self, staging: Option<Staging>, buffer: vk::Buffer, bytes: u64) -> Handle {
        self.hold_native(Native::new(staging, buffer, bytes))
    }

    fn hold_native(&self, native: Native) -> Handle {
        let mut buffers = self.buffers.borrow_mut();
        buffers.last += 1;
        let handle = buffers.last;
        buffers.held.insert(handle, native);
        handle as Handle
    }

    /// A native buffer's buffer and where it starts there.
    pub(super) fn buffer_start(&self, handle: Handle) -> Option<(vk::Buffer, u64)> {
        let buffers = self.buffers.borrow();
        let native = buffers.held.get(&(handle as usize))?;
        Some((native.buffer, native.start))
    }

    /// The counter of a native buffer's filled bytes and its offset, made
    /// on first use.
    pub(super) fn counter(&self, handle: Handle) -> Result<(vk::Buffer, u64), i32> {
        let mut buffers = self.buffers.borrow_mut();
        let native = buffers.held.get_mut(&(handle as usize)).ok_or(INVALID)?;
        if let Some(counted) = native.counted {
            return Ok(counted);
        }
        if native.counter.is_none() {
            native.counter = Some(capture::counter(&self.context, native.filled).map_err(error)?);
        }
        Ok((
            native
                .counter
                .as_ref()
                .map_or(vk::Buffer::null(), |c| c.buffer),
            0,
        ))
    }
}

impl Stream for Vulkan {
    fn filled(&self, buffer: Handle, bytes: &mut u64, write: bool) -> bool {
        // A capture recorded before moves the counter when it runs.
        let counted = (self.buffers.borrow().held.get(&(buffer as usize)))
            .is_some_and(|native| native.counter.is_some());
        if counted && !write && !self.flush() {
            return false;
        }
        let mut buffers = self.buffers.borrow_mut();
        let Some(native) = buffers.held.get_mut(&(buffer as usize)) else {
            return false;
        };
        if write {
            // Later captures start from a counter of their own.
            native.filled = *bytes;
            if let Some(counter) = native.counter.take() {
                self.commands.borrow_mut().retire(counter);
            }
            return true;
        }
        if let Some(counter) = &native.counter {
            let filled = counter.bytes()[..4].try_into().unwrap();
            native.filled = u32::from_le_bytes(filled).into();
        }
        *bytes = native.filled;
        true
    }

    fn release_buffer(&self, buffer: Handle) {
        self.release_row(buffer);
        if let Some(native) = self.buffers.borrow_mut().held.remove(&(buffer as usize)) {
            let mut commands = self.commands.borrow_mut();
            if let Some(staging) = native.staging {
                commands.retire(staging);
            }
            if let Some(counter) = native.counter {
                commands.retire(counter);
            }
        }
    }

    fn release_context(&self, context: Handle) {
        self.release_cursor(context);
    }

    fn state(&self, context: Handle, state: &mut queries::StreamState) -> bool {
        self.cursor_state(context).map(|s| *state = s).is_some()
    }

    fn bind(&self, context: Handle, targets: &ThufurStreamTargets, buffers: &mut [Handle]) -> bool {
        self.bind_cursor(context, targets, buffers)
    }

    fn sync(&self) -> bool {
        self.flush()
    }

    /// The handle stays and names the new storage from here on.
    fn replace_buffer(&self, buffer: Handle, handle: &mut Handle, data: &mut Handle) -> bool {
        let mut buffers = self.buffers.borrow_mut();
        let Some(native) = buffers.held.get_mut(&(buffer as usize)) else {
            return false;
        };
        let Some(old) = &mut native.staging else {
            return false;
        };
        let Ok(staging) = Staging::with_usage(&self.context, old.bytes, self.native_usage()) else {
            return false;
        };
        native.buffer = staging.buffer;
        (*handle, *data) = (buffer, staging.data.cast());
        let old = std::mem::replace(old, staging);
        self.commands.borrow_mut().retire(old);
        true
    }

    /// Copies a typed range of a buffer into the texel buffer of the view
    /// image `slot`, which DX shaders read in its place.
    fn copy_view(
        &self,
        buffer: Handle,
        offset: u64,
        slot: u32,
        _width: u32,
        count: u32,
        unit: u32,
    ) -> bool {
        let Some((source, size)) = self.native_buffer(buffer) else {
            return false;
        };
        let bytes = u64::from(count) * u64::from(unit);
        if bytes == 0 || offset.checked_add(bytes).is_none_or(|end| end > size) {
            return false;
        }
        let mut images = self.images.borrow_mut();
        let Some(image) = images.get_mut(&slot) else {
            return false;
        };
        if image.texel.as_ref().is_none_or(|t| t.bytes as u64 != bytes) {
            let Ok(texel) = Staging::with_usage(&self.context, bytes as usize, TEXEL_USAGE) else {
                return false;
            };
            if let Some(old) = image.texel.replace(texel) {
                self.commands.borrow_mut().retire(old);
            }
        }
        let target = image
            .texel
            .as_ref()
            .map_or(vk::Buffer::null(), |t| t.buffer);
        drop(images);
        let region = vk::BufferCopy {
            src_offset: offset,
            dst_offset: 0,
            size: bytes,
        };
        self.record(|device, commands| {
            // SAFETY: Both buffers live until the commands ran, and the
            // region lies inside each.
            unsafe { device.cmd_copy_buffer(commands, source, target, &[region]) }
        });
        true
    }

    fn buffer(&self, bytes: u32, initial: &[u8]) -> Option<Buffer> {
        let mut staging =
            Staging::with_usage(&self.context, bytes as usize, self.native_usage()).ok()?;
        let length = initial.len().min(staging.bytes);
        staging.bytes_mut()[..length].copy_from_slice(&initial[..length]);
        staging.bytes_mut()[length..].fill(0);
        Some(self.hold(staging))
    }

    fn context(&self, state: &queries::StreamState) -> Option<Handle> {
        if !self.context.features.transform_feedback {
            return unsupported("stream output", None);
        }
        self.cursor(state)
    }
}
