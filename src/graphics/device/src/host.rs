use crate::{CursorImage, MemoryRange, Mmio, Scanout, SegmentSpan, TimerHandle, Timers, base::*};
use std::{
    ffi::{CStr, c_void},
    ptr::NonNull,
    slice,
    sync::Arc,
};

pub enum Access<'a> {
    Check { bytes: u64, write: bool },
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl<'a> Access<'a> {
    /// Reads into, or writes from, `data`; without it, only checks `bytes`.
    pub fn new(data: Option<&'a mut [u8]>, bytes: u64, write: bool) -> Self {
        match data {
            None => Self::Check { bytes, write },
            Some(data) if write => Self::Write(data),
            Some(data) => Self::Read(data),
        }
    }

    pub fn bytes(&self) -> u64 {
        match self {
            Self::Check { bytes, .. } => *bytes,
            Self::Read(data) => data.len() as u64,
            Self::Write(data) => data.len() as u64,
        }
    }

    pub fn write(&self) -> bool {
        matches!(self, Self::Check { write: true, .. } | Self::Write(_))
    }

    pub fn part(&mut self, at: u64, bytes: u64) -> Access<'_> {
        let range = at as usize..(at + bytes) as usize;
        match self {
            Self::Check { write, .. } => Access::Check {
                bytes,
                write: *write,
            },
            Self::Read(data) => Access::Read(&mut data[range]),
            Self::Write(data) => Access::Write(&data[range]),
        }
    }
}

pub trait DirtySnapshot {
    fn changed(&self, offset: u64, bytes: u64) -> bool;
}

/// Called on the host's device thread under the device lock.
pub trait Host {
    fn timers(&self) -> &Arc<Timers>;
    fn memory_enabled(&self) -> bool;
    fn state_transfer_active(&self) -> bool;
    fn restoring(&self) -> bool;
    fn memory_access(&self, address: u64, access: Access<'_>, work: Option<&mut u32>) -> bool;
    fn dma_access(&self, address: u64, access: Access<'_>) -> bool;
    fn publish_fence(&self, address: u64, value: u64) -> bool;
    fn aperture_map(&self, pages: &[u64]) -> Result<(), &'static CStr>;
    fn segment_span(&self, address: u64, bytes: u64) -> SegmentSpan;
    fn segment_dirty(&self, offset: u64, bytes: u64);
    fn extension_attach(&self, bytes: u64, io: Mmio);
    fn segment_attach(&self, cpu: *mut u8, bytes: u64) -> bool;
    fn extension_detach(&self);
    /// The identity of the guest page at `address`, which aliases share.
    fn page_identity(&self, address: u64, write: bool) -> Option<u64>;
    fn segment_log(&self, enable: bool);
    fn segment_dirty_range(&self, offset: u64, bytes: u64) -> MemoryRange;
    fn segment_snapshot(&self, offset: u64, bytes: u64) -> Option<Box<dyn DirtySnapshot + '_>>;
    fn interrupt(&self, active: bool);
    fn bar_address(&self, bar: u32) -> u64;
    fn vram_dirty(&self, offset: u64, bytes: u64);
    fn vram_written(&self, offset: u64, bytes: u64) -> bool;
    fn vga_active(&self, active: bool, invalidate: bool);
    fn vga_update(&self);
    fn scanout(&self, head: u32, scanout: &Scanout);
    fn scanout_update(&self, head: u32, x: u32, y: u32, width: u32, height: u32);
    fn shown(&self, head: u32) -> Scanout;
    fn lease_acquire(&self, head: u32, width: u32, height: u32) -> Option<NonNull<c_void>>;
    fn lease_publish(&self, head: u32, lease: NonNull<c_void>);
    fn lease_release(&self, head: u32, lease: NonNull<c_void>);
    fn cursor_shape(&self, head: u32, image: &CursorImage);
    fn cursor_position(&self, head: u32, x: i32, y: i32, visible: bool);
}

pub struct HostLink {
    services: NonNull<dyn Host>,
    pub ram_bytes: u64,
    pub vram_bytes: u64,
    pub vram: *mut u8,
}

impl HostLink {
    /// # Safety
    /// The host outlives the device.
    pub unsafe fn new(host: &dyn Host, ram_bytes: u64, vram_bytes: u64, vram: *mut u8) -> Self {
        // SAFETY: The caller keeps the host for the device's lifetime.
        let services: NonNull<dyn Host + 'static> =
            unsafe { std::mem::transmute(NonNull::from(host)) };
        Self {
            services,
            ram_bytes,
            vram_bytes,
            vram,
        }
    }

    pub fn vram_ref(&self) -> &[u8] {
        // SAFETY: The host lends the VRAM for the device's lifetime, and the
        // device writes it only through `State::vram`, which this shared
        // borrow of its link excludes.
        unsafe { slice::from_raw_parts(self.vram, self.vram_bytes as usize) }
    }
}

impl State {
    pub fn services(&self) -> &dyn Host {
        // SAFETY: The host outlives the device.
        unsafe { self.host.services.as_ref() }
    }

    pub fn now(&self) -> i64 {
        self.services().timers().now()
    }

    pub fn timer_new(&mut self, callback: fn(&mut State)) -> TimerHandle {
        let device = std::ptr::from_mut(self);
        TimerHandle::new(self.services().timers(), callback, device)
    }

    pub fn memory_enabled(&self) -> bool {
        self.services().memory_enabled()
    }

    pub fn memory_access(&self, address: u64, access: Access, work: Option<&mut u32>) -> bool {
        self.services().memory_access(address, access, work)
    }

    pub fn dma_read(&self, address: u64, data: &mut [u8]) -> bool {
        self.services().dma_access(address, Access::Read(data))
    }

    pub fn dma_write(&self, address: u64, data: &[u8]) -> bool {
        self.services().dma_access(address, Access::Write(data))
    }

    pub fn interrupt(&self, raised: bool) {
        self.services().interrupt(raised);
    }

    pub fn bar_address(&self, bar: u32) -> u64 {
        self.services().bar_address(bar)
    }

    pub fn vga_active(&self, active: bool, invalidate: bool) {
        self.services().vga_active(active, invalidate);
    }

    pub fn vga_update(&self) {
        self.services().vga_update();
    }

    pub fn vram(&mut self) -> &mut [u8] {
        // SAFETY: The host lends the VRAM for the device's lifetime, and this
        // borrows the device exclusively.
        unsafe { slice::from_raw_parts_mut(self.host.vram, self.host.vram_bytes as usize) }
    }

    pub fn vram_dirty(&self, offset: u64, bytes: u64) {
        self.services().vram_dirty(offset, bytes);
    }

    pub fn vram_written(&self, offset: u64, bytes: u64) -> bool {
        self.services().vram_written(offset, bytes)
    }

    pub fn scanout(&self, head: u32, scanout: &Scanout) {
        let Scanout {
            enabled,
            off,
            width,
            height,
            ..
        } = *scanout;
        trace_vmware_scanout_head(head, enabled, off, width, height);
        self.services().scanout(head, scanout);
    }

    pub fn scanout_disable(&self, head: u32) {
        self.scanout(head, &Scanout::default());
    }

    pub fn scanout_update(&self, head: u32, x: u32, y: u32, width: u32, height: u32) {
        self.services().scanout_update(head, x, y, width, height);
    }

    pub fn shown(&self, head: u32) -> Scanout {
        self.services().shown(head)
    }

    pub fn restoring(&self) -> bool {
        self.services().restoring()
    }

    pub fn state_transfer_active(&self) -> bool {
        self.services().state_transfer_active()
    }

    pub fn publish_fence(&self, address: u64, serial: u64) -> bool {
        self.services().publish_fence(address, serial)
    }

    pub fn page_identity(&self, address: u64, write: bool) -> Option<u64> {
        self.services().page_identity(address, write)
    }

    pub fn extension_attach(&mut self, bytes: u64) {
        let io = Mmio::new(std::ptr::from_mut(self));
        self.services().extension_attach(bytes, io);
    }

    pub fn extension_detach(&self) {
        self.services().extension_detach();
    }

    pub fn segment_attach(&self, cpu: *mut u8, bytes: u64) -> bool {
        self.services().segment_attach(cpu, bytes)
    }

    pub fn segment_address(&self) -> u64 {
        self.bar_address(4)
    }

    pub fn segment_log(&self, enable: bool) {
        self.services().segment_log(enable);
    }

    pub fn segment_dirty(&self, offset: u64, bytes: u64) {
        self.services().segment_dirty(offset, bytes);
    }

    pub fn segment_span(&self, address: u64, bytes: u64) -> SegmentSpan {
        self.services().segment_span(address, bytes)
    }

    pub fn segment_dirty_range(&self, offset: u64, bytes: u64) -> MemoryRange {
        self.services().segment_dirty_range(offset, bytes)
    }

    pub fn segment_snapshot(&self, offset: u64, bytes: u64) -> Option<Box<dyn DirtySnapshot + '_>> {
        self.services().segment_snapshot(offset, bytes)
    }

    pub fn aperture_map(&self, pages: &[u64]) -> R {
        self.services().aperture_map(pages)
    }

    pub fn lease_acquire(&self, head: u32, width: u32, height: u32) -> Option<NonNull<c_void>> {
        self.services().lease_acquire(head, width, height)
    }

    pub fn lease_publish(&self, head: u32, lease: NonNull<c_void>) {
        self.services().lease_publish(head, lease);
    }

    pub fn lease_release(&self, head: u32, lease: NonNull<c_void>) {
        self.services().lease_release(head, lease);
    }

    pub fn cursor_shape(&self, head: u32, image: &CursorImage) {
        self.services().cursor_shape(head, image);
    }

    pub fn cursor_position(&self, head: u32, x: i32, y: i32, visible: bool) {
        self.services().cursor_position(head, x, y, visible);
    }
}
