//! The copy engine: copies and fills within the segment, and readbacks of
//! the surfaces it pages out, recorded on the render queue in the order the
//! device submits them.
use super::{INVALID, RENDERER, Vulkan, submission::Node};
use crate::backend::*;
use ash::vk;
use std::ptr::NonNull;
use thufur_svga::transfer;

/// The copy engine's node behind a handle `Completion::node` made.
fn copy_node<'a>(node: Handle) -> Option<&'a mut Node> {
    // SAFETY: The device passes a node it holds and uses no other reference
    // to it during the call.
    unsafe { node.cast::<Node>().as_mut() }.filter(|node| node.engine == THUFUR_COPY_ENGINE)
}

/// Whether `bytes` from `offset` are whole words inside `size` bytes.
fn words(offset: u64, bytes: u64, size: u64) -> bool {
    bytes != 0
        && (offset | bytes).is_multiple_of(4)
        && offset.checked_add(bytes).is_some_and(|end| end <= size)
}

/// Each engine keeps its readback until the device asks for the next.
pub(super) fn pixels(held: &mut Vec<u8>, bytes: usize) -> Option<NonNull<u8>> {
    if held.len() < bytes {
        held.try_reserve_exact(bytes - held.len()).ok()?;
        held.resize(bytes, 0);
    }
    NonNull::new(held.as_mut_ptr())
}

impl Copies for Vulkan {
    fn copy(&self, node: Handle, segment: Handle, source: u64, target: u64, bytes: u64) -> i32 {
        let Some((node, (buffer, size))) = copy_node(node).zip(self.segment_buffer(segment)) else {
            return INVALID;
        };
        if !words(source, bytes, size)
            || !words(target, bytes, size)
            || (source < target + bytes && target < source + bytes)
        {
            return INVALID;
        }
        let region = vk::BufferCopy {
            src_offset: source,
            dst_offset: target,
            size: bytes,
        };
        self.record(|device, commands| {
            // SAFETY: The buffer is recording and the segment outlives it.
            unsafe { device.cmd_copy_buffer(commands, buffer, buffer, &[region]) };
        });
        node.last = self.commands.borrow().recorded();
        0
    }

    fn poll(&self, node: Handle) -> i32 {
        let Some(node) = copy_node(node) else {
            return INVALID;
        };
        if self.submit() {
            self.progress(node.last)
        } else {
            RENDERER
        }
    }

    fn fill_segment(
        &self,
        node: Handle,
        segment: Handle,
        offset: u64,
        bytes: u64,
        value: u32,
    ) -> i32 {
        let Some((node, (buffer, size))) = copy_node(node).zip(self.segment_buffer(segment)) else {
            return INVALID;
        };
        if !words(offset, bytes, size) {
            return INVALID;
        }
        self.record(|device, commands| {
            // SAFETY: As in `copy`.
            unsafe { device.cmd_fill_buffer(commands, buffer, offset, bytes, value) };
        });
        node.last = self.commands.borrow().recorded();
        0
    }

    fn fill(&self, buffer: Handle) -> Option<u64> {
        Stream::fill(self, buffer)
    }

    fn read_buffer(&self, completion: Handle, bytes: usize) -> Option<NonNull<u8>> {
        pixels(&mut copy_node(completion)?.pixels, bytes)
    }

    /// Reads after the work recorded before, which includes the source's
    /// copy, into the staging that `read_buffer` lent.
    fn read_begin(
        &self,
        completion: Handle,
        slot: u32,
        face: u32,
        level: u32,
        plans: &[transfer::Plan],
        count: u32,
        data: &mut [u8],
    ) -> Status {
        let lent = data.as_ptr();
        let Some(node) = copy_node(completion)
            .filter(|node| node.read.is_none() && node.pixels.as_ptr() == lent)
        else {
            return Status::Failed(INVALID);
        };
        node.bytes = data.len();
        match self.start_read(slot, face, level, plans, count, data) {
            Ok(read) => {
                node.read = Some(read);
                Status::Done
            }
            Err(failure) => Status::Failed(failure),
        }
    }

    fn read_poll(&self, completion: Handle) -> Status {
        let Some(node) = copy_node(completion) else {
            return Status::Failed(INVALID);
        };
        let pixels = &mut node.pixels[..node.bytes];
        self.finish_read(&mut node.read, pixels)
    }
}
