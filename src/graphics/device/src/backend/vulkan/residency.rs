//! What the device asks of the backend's memory and display: images are
//! never evicted or pinned here, and each scanout pass completes
//! before it returns, so there is nothing to wait for.
use super::{INVALID, Vulkan, copies};
use crate::backend::*;
use std::{ffi::c_void, ptr::NonNull};
use thufur_svga::transfer;

impl Residency for Vulkan {
    fn pin(&self, _id: u32, _pinned: bool) {}

    fn scanout_wait(&self) {}

    fn scanout_read(&self, lease: Handle, pixels: &mut [u8]) -> bool {
        Self::scanout_pixels(lease, pixels)
    }

    fn display_prepare(&self) -> bool {
        true
    }

    fn update(&self, _id: u32, _cpu_bytes: u64) -> i32 {
        0
    }

    fn remove(&self, _id: u32) -> i32 {
        0
    }

    fn command(&self, _begin: bool) -> bool {
        true
    }

    fn touch(&self, _id: u32) {}

    fn cpu(&self, _old_bytes: u64, _new_bytes: u64) -> bool {
        true
    }

    fn cpu_finish(&self, _commit: bool) {}

    fn scanout_begin(
        &self,
        slot: u32,
        lease: Handle,
        alpha: bool,
        _ordered: bool,
        done: extern "C" fn(*mut c_void, bool),
        data: *mut c_void,
    ) -> bool {
        let shown = self.scanout(slot, lease, alpha).is_ok();
        if shown {
            done(data, true);
        }
        shown
    }

    fn configure(
        &self,
        _evict: extern "C" fn(*mut c_void, u32) -> i32,
        _device: *mut c_void,
    ) -> i32 {
        0
    }

    fn buffer(&self, _id: u32, bytes: u32, initial: Option<&[u8]>) -> Option<Buffer> {
        Stream::buffer(self, bytes, initial.unwrap_or_default())
    }

    fn read_buffer(&self, bytes: usize) -> Option<NonNull<u8>> {
        copies::pixels(&mut self.display_pixels.borrow_mut(), bytes)
    }

    fn read(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plans: &[transfer::Plan],
        count: u32,
        mut data: &mut [u8],
    ) -> i32 {
        for plan in plans {
            let Some((plane, rest)) = data.split_at_mut_checked(plan.total as usize) else {
                return INVALID;
            };
            let result = self.packed_regions(slot, face, level, plan, count, plane, false);
            if result != 0 {
                return result;
            }
            data = rest;
        }
        if data.is_empty() { 0 } else { INVALID }
    }
}
