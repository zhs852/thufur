use crate::{GART_PAGE, pages::Pages, vram::Vram};
use std::{
    collections::BTreeMap,
    ffi::{CStr, c_void},
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use thufur_svga_device::{
    Access as GuestAccess, CursorImage, DirtySnapshot, Host as Services, MemoryRange, Mmio,
    Scanout, SegmentSpan, Timers,
};
use thufur_vmm::{
    device::{
        display::Native,
        pci::{Endpoint, Link},
        vga::{Frame as VgaFrame, Vga},
    },
    host::display::{self, Picture, Sender},
    memory::{GuestAddress, Memory},
    reclaim::Reclaim,
    report::{self, Source},
};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};

const REFRESH: Duration = Duration::from_millis(16);
/// Guest memory visits one transfer may take.
const WORK: u32 = 1 << 20;

struct Dirty {
    first: u64,
    page: u64,
    bits: Vec<u64>,
}

/// What the library's callbacks reach, starting with its timers.
#[repr(C)]
pub(crate) struct Host {
    pub(crate) timers: Arc<Timers>,
    pub(crate) vga: Option<Arc<Vga>>,
    pub(crate) frames: Mutex<(VgaFrame, VgaFrame)>,
    pub(crate) ram: Memory,
    pub(crate) link: Arc<Link>,
    pub(crate) endpoint: OnceLock<Weak<Endpoint>>,
    pub(crate) display: Mutex<Display>,
    pub(crate) leases: Arc<Sender>,
    pub(crate) native: Option<Native>,
    pub(crate) vram: Arc<Vram>,
    pub(crate) segment: Arc<Pages>,
    pub(crate) extension: Mutex<Option<(Mmio, u64)>>,
    /// Each shown head's nominal refresh in millihertz.
    pub(crate) rates: Mutex<BTreeMap<u32, u32>>,
    /// The memory the native driver returns, with the address of the pieces
    /// its next word is about.
    pub(crate) reclaim: Option<(Arc<Reclaim>, AtomicU64)>,
}

impl Host {
    /// Matches the fastest host display so guests drawing via framebuffer or
    /// un-rung FIFO keep pace with high-refresh (e.g. 120 Hz) displays.
    pub(crate) fn refresh_period(&self) -> Duration {
        let fastest = self.rates.lock().unwrap().values().copied().max();
        fastest.map_or(REFRESH, |mhz| {
            Duration::from_nanos(1_000_000_000_000 / u64::from(mhz))
        })
    }
}

#[derive(Default)]
pub(crate) struct Display {
    pub(crate) heads: Vec<Head>,
    pub(crate) host_pointer: bool,
}

#[derive(Default)]
pub(crate) struct Head {
    pub(crate) scanout: Scanout,
    pub(crate) cursor: Cursor,
}

#[derive(Default)]
pub(crate) struct Cursor {
    hot: (u32, u32),
    size: (u32, u32),
    xor: bool,
    pixels: Vec<u32>,
    position: (i32, i32),
    visible: bool,
    pub(crate) hidden: bool,
    /// Changes with each image the guest defines.
    shape: u64,
}

impl Cursor {
    fn shown(&self) -> Option<display::Cursor<'_>> {
        (self.visible && !self.hidden && !self.pixels.is_empty()).then(|| display::Cursor {
            pixels: &self.pixels,
            width: self.size.0,
            height: self.size.1,
            x: self.position.0.saturating_sub(self.hot.0 as i32),
            y: self.position.1.saturating_sub(self.hot.1 as i32),
            xor: self.xor,
        })
    }

    fn pointer(&self) -> display::Pointer<'_> {
        display::Pointer {
            pixels: &self.pixels,
            width: self.size.0,
            height: self.size.1,
            xor: self.xor,
            hot: self.hot,
            visible: self.visible,
            shape: self.shape,
        }
    }
}

// SAFETY: The scanouts' pixel pointers are only read under the device lock,
// which keeps them valid.
unsafe impl Send for Display {}

/// Returns host pointer only if one RAM region covers the range; adjacent
/// guest regions need not be contiguous on the host.
pub(crate) fn ram_host(ram: &Memory, address: u64, bytes: u64) -> Option<*mut u8> {
    let (region, offset) = ram.to_region_addr(GuestAddress(address))?;
    let end = offset.0.checked_add(bytes)?;
    (end <= region.len())
        .then(|| region.get_host_address(offset).ok())
        .flatten()
}

fn resolve(host: &Host, address: u64, bytes: u64) -> Option<*mut u8> {
    if let Some(at) = ram_host(&host.ram, address, bytes) {
        return Some(at);
    }
    let (base, size, pages) = host.segment.placed()?;
    let offset = address.checked_sub(base)?;
    // SAFETY: The offset lies within the segment's pages.
    (offset <= size && bytes <= size - offset).then(|| unsafe { pages.add(offset as usize) })
}

fn in_ram(host: &Host, address: u64, bytes: u64) -> bool {
    ram_host(&host.ram, address, bytes).is_some()
}

/// Zero size marks the whole head damaged.
pub(crate) fn damage(host: &Host, head: u32, x: i64, y: i64, width: u32, height: u32) {
    host.leases.damage(head, x, y, width, height);
    host.timers.wake();
}

fn damage_cursor(host: &Host, head: u32, cursor: &Cursor) {
    if let Some(shown) = cursor.shown() {
        let (x, y) = (i64::from(shown.x), i64::from(shown.y));
        damage(host, head, x, y, shown.width, shown.height);
    }
}

fn head(display: &mut Display, head: u32) -> &mut Head {
    while display.heads.len() <= head as usize {
        let mut new = Head::default();
        new.cursor.hidden = hides_cursor(display.host_pointer, display.heads.len() as u32);
        display.heads.push(new);
    }
    &mut display.heads[head as usize]
}

/// Window heads always hide the cursor (it belongs to displays), as do all
/// heads when the host draws its own pointer.
pub(crate) fn hides_cursor(host_pointer: bool, index: u32) -> bool {
    host_pointer || index >= thufur_svga_device::FIRST_WINDOW_HEAD
}

impl DirtySnapshot for Dirty {
    fn changed(&self, offset: u64, bytes: u64) -> bool {
        let Some(start) = offset.checked_sub(self.first) else {
            return false;
        };
        let pages = start / self.page..(start + bytes).div_ceil(self.page);
        pages.into_iter().any(|page| {
            self.bits
                .get((page / 64) as usize)
                .is_some_and(|word| word & 1 << (page % 64) != 0)
        })
    }
}

impl Services for Host {
    fn timers(&self) -> &Arc<Timers> {
        &self.timers
    }

    fn memory_enabled(&self) -> bool {
        self.link.master()
    }

    /// A save holds the device, so no transfer runs alongside it.
    fn state_transfer_active(&self) -> bool {
        false
    }

    /// A restore holds the device, so nothing sees state arriving.
    fn restoring(&self) -> bool {
        false
    }

    fn memory_access(&self, address: u64, access: GuestAccess<'_>, work: Option<&mut u32>) -> bool {
        if let Some(work) = work {
            *work += 1;
            if *work > WORK {
                return false;
            }
        }
        let bytes = access.bytes();
        let Some(at) = resolve(self, address, bytes) else {
            return false;
        };
        match access {
            GuestAccess::Check { .. } => {}
            // SAFETY: The resolved guest bytes outlive the call; guest
            // memory may change under the copy, as on hardware.
            GuestAccess::Read(data) => unsafe {
                ptr::copy_nonoverlapping(at, data.as_mut_ptr(), data.len())
            },
            GuestAccess::Write(data) => {
                // SAFETY: As for a read.
                unsafe { ptr::copy_nonoverlapping(data.as_ptr(), at, data.len()) };
                // The device's writes reach the segment without faulting into
                // its log.
                if let Some((base, ..)) = self.segment.placed()
                    && address >= base
                    && let Some(log) = self.segment.log()
                {
                    log.mark(address - base, bytes);
                }
            }
        }
        true
    }

    fn dma_access(&self, address: u64, access: GuestAccess<'_>) -> bool {
        self.link.master() && self.memory_access(address, access, None)
    }

    fn publish_fence(&self, address: u64, value: u64) -> bool {
        if !address.is_multiple_of(8) || !self.link.master() {
            return false;
        }
        let Some(at) = resolve(self, address, 8) else {
            return false;
        };
        // SAFETY: Eight aligned bytes of guest memory, which outlives the call.
        unsafe { AtomicU64::from_ptr(at.cast()) }.store(value, Ordering::Release);
        true
    }

    fn aperture_map(&self, pages: &[u64]) -> std::result::Result<(), &'static CStr> {
        let mut gart = Vec::new();
        for &page in pages {
            gart.push(match page {
                u64::MAX => None,
                page if !page.is_multiple_of(GART_PAGE) => {
                    return Err(c"invalid GART page address");
                }
                page if !in_ram(self, page, GART_PAGE) => {
                    return Err(c"GART pages must reference guest RAM");
                }
                page => Some(page),
            });
        }
        self.vram.set_gart(gart).map_err(|error| {
            report::error(
                Source::Graphics,
                format!("Mapping the GART failed: {error}"),
            );
            c"the GART could not be mapped"
        })
    }

    fn segment_span(&self, address: u64, bytes: u64) -> SegmentSpan {
        let span = |bytes, offset, segment| SegmentSpan {
            bytes,
            offset,
            segment,
        };
        match self.segment.placed() {
            Some((base, size, _)) if (base..base + size).contains(&address) => {
                span(bytes.min(base + size - address), address - base, true)
            }
            Some((base, ..)) if address < base => span(bytes.min(base - address), 0, false),
            _ => span(bytes, 0, false),
        }
    }

    fn segment_dirty(&self, offset: u64, bytes: u64) {
        if let Some(log) = self.segment.log() {
            log.mark(offset, bytes);
        }
    }

    fn extension_attach(&self, bytes: u64, io: Mmio) {
        *self.extension.lock().unwrap() = Some((io, bytes));
    }

    fn segment_attach(&self, pages: *mut u8, bytes: u64) -> bool {
        let attached = self.segment.attach(pages, bytes);
        attached
            .inspect_err(|error| {
                report::error(
                    Source::Graphics,
                    format!("Attaching the graphics segment failed: {error}"),
                )
            })
            .is_ok()
    }

    fn extension_detach(&self) {
        self.extension.lock().unwrap().take();
        self.segment.detach();
    }

    /// RAM's identity is its guest address, as RAM has no aliases.
    fn page_identity(&self, address: u64, _: bool) -> Option<u64> {
        (address.is_multiple_of(4096) && self.link.master() && in_ram(self, address, 4096))
            .then_some(address)
    }

    fn segment_log(&self, enable: bool) {
        let switched = self
            .segment
            .with_log(|log, protect| log.switch(enable, protect));
        if let Some(Err(error)) = switched {
            report::error(
                Source::Graphics,
                format!("Switching the graphics segment's dirty log failed: {error}"),
            );
        }
    }

    fn segment_dirty_range(&self, offset: u64, bytes: u64) -> MemoryRange {
        let page = self.segment.log().map_or(4096, |log| log.page());
        let size = self.extension.lock().unwrap().map_or(0, |(_, bytes)| bytes);
        let first = (offset / page * page).min(size);
        let last = offset
            .saturating_add(bytes)
            .next_multiple_of(page)
            .min(size);
        MemoryRange {
            address: first,
            length: last.saturating_sub(first),
        }
    }

    fn segment_snapshot(&self, offset: u64, bytes: u64) -> Option<Box<dyn DirtySnapshot + '_>> {
        let taken = self.segment.with_log(|log, protect| {
            log.take(offset, bytes, protect).map(|bits| Dirty {
                first: offset / log.page() * log.page(),
                page: log.page(),
                bits,
            })
        });
        match taken {
            Some(Ok(dirty)) if dirty.bits.iter().any(|&word| word != 0) => Some(Box::new(dirty)),
            Some(Err(error)) => {
                report::error(
                    Source::Graphics,
                    format!("Reading the graphics segment's dirty log failed: {error}"),
                );
                None
            }
            _ => None,
        }
    }

    fn interrupt(&self, active: bool) {
        self.link.interrupt(active);
    }

    fn bar_address(&self, bar: u32) -> u64 {
        let endpoint = self.endpoint.get().and_then(Weak::upgrade);
        endpoint.map_or(0, |endpoint| endpoint.address(bar as usize))
    }

    fn vram_dirty(&self, _: u64, _: u64) {}

    /// The guest maps VRAM directly and its writes are not logged.
    fn vram_written(&self, _: u64, _: u64) -> bool {
        true
    }

    /// The next frame is drawn whole, which comparing frames takes care of.
    fn vga_active(&self, _: bool, _: bool) {}

    fn vga_update(&self) {
        let host = self;
        let Some(vga) = &host.vga else { return };
        let mut frames = host.frames.lock().unwrap();
        let (shown, next) = &mut *frames;
        vga.render(next);
        let mut display = host.display.lock().unwrap();
        let scanout = &mut head(&mut display, 0).scanout;
        if shown == next && scanout.enabled && scanout.pixels == shown.pixels.as_ptr().cast() {
            return;
        }
        std::mem::swap(shown, next);
        if next.pixels.len() != shown.pixels.len() {
            (next.width, next.height) = (shown.width, shown.height);
            next.pixels.clone_from(&shown.pixels);
        }
        *scanout = Scanout {
            pixels: shown.pixels.as_ptr().cast(),
            width: shown.width,
            height: shown.height,
            stride: shown.width * 4,
            x: 0,
            y: 0,
            enabled: !shown.pixels.is_empty(),
            primary: true,
            off: false,
        };
        drop(display);
        host.leases.leave_lease(0);
        damage(host, 0, 0, 0, 0, 0);
    }

    fn scanout(&self, index: u32, scanout: &Scanout) {
        if index >= display::HEADS {
            return;
        }
        head(&mut self.display.lock().unwrap(), index).scanout = *scanout;
        // A window head has no pixels of its own: a new size waits for the
        // GPU's next picture rather than showing an empty one meanwhile.
        if scanout.enabled && index >= thufur_svga_device::FIRST_WINDOW_HEAD {
            return;
        }
        self.leases.leave_lease(index);
        damage(self, index, 0, 0, 0, 0);
    }

    fn scanout_update(&self, head: u32, x: u32, y: u32, width: u32, height: u32) {
        if width != 0 && height != 0 {
            self.leases.leave_lease(head);
            damage(self, head, x.into(), y.into(), width, height);
        }
    }

    fn shown(&self, head: u32) -> Scanout {
        let display = self.display.lock().unwrap();
        display
            .heads
            .get(head as usize)
            .map(|head| head.scanout)
            .unwrap_or_default()
    }

    fn lease_acquire(&self, head: u32, width: u32, height: u32) -> Option<NonNull<c_void>> {
        self.leases
            .lease(head, width, height)
            .and_then(|lease| NonNull::new(lease.cast_mut()))
    }

    fn lease_publish(&self, index: u32, lease: NonNull<c_void>) {
        let mut display = self.display.lock().unwrap();
        let head = head(&mut display, index);
        let picture = Picture {
            pixels: None,
            ..picture(head)
        };
        self.leases.lease_publish(index, lease.as_ptr(), &picture);
    }

    fn lease_release(&self, index: u32, lease: NonNull<c_void>) {
        self.leases.lease_return(index, lease.as_ptr());
    }

    fn cursor_shape(&self, index: u32, image: &CursorImage) {
        if index >= display::HEADS {
            return;
        }
        let mut display = self.display.lock().unwrap();
        let cursor = &mut head(&mut display, index).cursor;
        // A guest may define the same image again, as KWin does with each
        // move, which changes nothing.
        if cursor.size == (image.width, image.height)
            && cursor.hot == (image.hot_x, image.hot_y)
            && cursor.xor == image.xor
            && cursor.pixels.as_slice() == image.pixels()
        {
            return;
        }
        damage_cursor(self, index, cursor);
        cursor.size = (image.width, image.height);
        cursor.hot = (image.hot_x, image.hot_y);
        cursor.xor = image.xor;
        cursor.pixels = image.pixels().to_vec();
        cursor.shape += 1;
        damage_cursor(self, index, cursor);
        if cursor.shown().is_some() {
            self.leases.cover_changed(index);
        }
        // The host's own pointer takes the new image too.
        self.timers.wake();
    }

    fn cursor_position(&self, index: u32, x: i32, y: i32, visible: bool) {
        if index >= display::HEADS {
            return;
        }
        let mut display = self.display.lock().unwrap();
        let cursor = &mut head(&mut display, index).cursor;
        damage_cursor(self, index, cursor);
        let composed = cursor.shown().is_some();
        cursor.position = (x, y);
        let shown = std::mem::replace(&mut cursor.visible, visible);
        damage_cursor(self, index, cursor);
        if composed != cursor.shown().is_some() {
            self.leases.cover_changed(index);
        }
        if shown != visible {
            self.timers.wake();
        }
    }
}

/// Caller must hold the device lock so scanout pixels stay valid.
pub(crate) fn publish(host: &Host, leases: &Sender) {
    let display = host.display.lock().unwrap();
    for (index, head) in (0..display::HEADS).zip(&display.heads) {
        if index < thufur_svga_device::FIRST_WINDOW_HEAD {
            leases.pointer(index, &head.cursor.pointer());
        }
        if !head.scanout.enabled {
            leases.publish(index, None);
            continue;
        }
        leases.publish(index, Some(&picture(head)));
    }
}

fn picture(head: &Head) -> Picture<'_> {
    let scanout = &head.scanout;
    Picture {
        // SAFETY: The library keeps `height` rows of `stride` bytes valid
        // until the next scanout of the head, which the lock excludes.
        pixels: (!scanout.pixels.is_null()).then(|| unsafe {
            std::slice::from_raw_parts(
                scanout.pixels,
                scanout.stride as usize * scanout.height as usize,
            )
        }),
        width: scanout.width,
        height: scanout.height,
        stride: scanout.stride,
        x: scanout.x,
        y: scanout.y,
        primary: scanout.primary,
        off: scanout.off,
        cursor: head.cursor.shown(),
    }
}
