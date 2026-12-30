use super::{DISPLAYS, ENGINES, RENDER, scanout::Start};
use crate::Scanout;
use crate::{
    base::*,
    guest::residency::{Cohere, cache_id},
};
use std::ffi::CStr;
use std::{ffi::c_void, ptr::NonNull};
use thufur_driver_protocol::{display::Mode, registers as ext};
use thufur_svga::guest::device_storage_format;

/// A display's offset bits; the low 16 bits of a flip hold its sequence.
const OFFSET: u64 = !0xffff;
/// How often a display publishes while the host shows no display's picture:
/// the host then needs a display's size and an occasional picture, as for a
/// preview, and each picture is a copy of the whole display.
const PACED: i64 = 250_000_000;
const RESIZE_RETRY: i64 = 5_000_000_000;

#[derive(Default)]
pub struct Display {
    pub preferred: u64,
    pub mode: u64,
    pub pitch: u64,
    pub pending: u64,
    pub effective: u64,
    pub epoch: i64,
    pub ticks: u64,
    pub visible: bool,
    pub frozen: bool,
    pub blanked: bool,
    pub dirty: bool,
    pub pixels: Vec<u8>,
    pub black: Vec<u8>,
    /// The newest published lease, which `pixels` trails until it is
    /// synchronized.
    pub shown: Option<NonNull<c_void>>,
    pub bound: bool,
    pub published: i64,
    pub retry: i64,
}

fn size(mode: u64) -> (u32, u32) {
    ((mode & 0xffff) as u32, ((mode >> 16) & 0xffff) as u32)
}

fn mode_bytes(mode: u64) -> u64 {
    let (width, height) = size(mode);
    u64::from(width) * u64::from(height) * 4
}

fn zeroed(bytes: u64) -> Option<Vec<u8>> {
    crate::svga3d::transfers::zeroed_bytes(bytes)
}

impl Display {
    pub fn width(&self) -> u32 {
        size(self.mode).0
    }

    pub fn height(&self) -> u32 {
        size(self.mode).1
    }

    fn held(&self) -> u64 {
        mode_bytes(self.mode) * (1 + u64::from(self.blanked))
    }

    fn primary_bytes(&self) -> u64 {
        self.pitch * u64::from(self.height())
    }
}

#[derive(PartialEq, Eq)]
enum Present {
    Invalid,
    Unchanged,
    Changed,
    Busy,
    Started,
    Deferred,
}

impl State {
    pub fn extension_display_bytes(&self) -> u64 {
        self.extension.as_ref().map_or(0, |e| {
            e.displays[..self.display_count as usize]
                .iter()
                .map(Display::held)
                .sum()
        })
    }

    fn primary_surface(&mut self, head: usize, offset: u64) -> Option<u32> {
        let d = &self.ext().displays[head];
        let (mode, pitch, width, height) = (d.mode, d.pitch, d.width(), d.height());
        let segment = self.ext().bytes;
        if !Mode::decode(mode).is_some_and(|m| m.primary(pitch, offset, segment)) {
            return None;
        }
        let bytes = mode_bytes(mode);
        self.segment_surfaces(offset, bytes)
            .into_iter()
            .find(|&slot| {
                let surface = *self.surface(slot);
                let shaped = surface.depth == 1
                    && thufur_svga::mips::texture_kind(
                        surface.flags,
                        surface.depth,
                        surface.mip_layout.faces,
                    ) == thufur_svga::mips::TextureKind::Flat
                    && surface.samples <= 1
                    && (surface.width, surface.height) == (width, height)
                    && matches!(
                        device_storage_format(surface.format),
                        SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8 | SVGA3D_R8G8B8A8_UNORM
                    );
                shaped
                    && self
                        .resident_surface_mob(surface.guest_id)
                        .is_some_and(|mob| {
                            self.gb_image(slot, 0).is_some_and(|image| {
                                self.mob_linear(mob, offset, image.bytes.into())
                            })
                        })
            })
    }

    pub fn display_scans(&mut self, slot: u32) -> bool {
        (0..self.display_count as usize).any(|head| {
            let d = &self.ext().displays[head];
            let (mode, primaries) = (d.mode, [d.pending, d.effective]);
            mode != 0
                && primaries.into_iter().any(|address| {
                    address != 0 && self.primary_surface(head, address & OFFSET) == Some(slot)
                })
        })
    }

    pub fn display_shows(&self, offset: u64, bytes: u64) -> bool {
        self.ext().displays[..self.display_count as usize]
            .iter()
            .any(|d| {
                d.mode != 0
                    && [d.pending, d.effective].into_iter().any(|address| {
                        address != 0 && (offset..offset + bytes).contains(&(address & OFFSET))
                    })
            })
    }

    /// Pin new primaries before unpinning old ones so retained primaries never
    /// become eviction candidates between flips.
    pub fn display_pins(&mut self) {
        let enabled = self.extension_display_enabled();
        if self.extension.is_none() || !enabled && self.ext().display_pins.is_empty() {
            return;
        }
        let mut pins = Vec::new();
        for head in 0..self.display_count as usize {
            let d = &self.ext().displays[head];
            if !enabled || d.mode == 0 {
                continue;
            }
            let flips = [
                (d.pending, d.pending != 0),
                (d.effective, d.visible && !d.frozen),
            ];
            for (address, _) in flips.into_iter().filter(|&(_, shown)| shown) {
                let Some(slot) = self.primary_surface(head, address & OFFSET) else {
                    continue;
                };
                let surface = self.surface(slot);
                if surface.cache {
                    let id = cache_id(slot, surface.format);
                    self.residency().pin(id, true);
                    pins.push(id);
                }
            }
        }
        let previous = std::mem::replace(&mut self.ext_mut().display_pins, pins);
        for id in previous {
            if !self.ext().display_pins.contains(&id) {
                self.residency().pin(id, false);
            }
        }
    }

    /// Offers once more, a millihertz slower, each preferred mode a guest that
    /// follows the host has not taken by its retry: the driver reconnects a
    /// monitor only for a mode it has not reported, and after the first
    /// reconnection since boot Windows sometimes keeps the old mode list.
    fn display_retry(&mut self, now: i64) {
        let count = self.display_count as usize;
        let mut raised = false;
        for d in &mut self.ext_mut().displays[..count] {
            if d.retry == 0 || now < d.retry || d.mode == 0 {
                continue;
            }
            d.retry = 0;
            if d.preferred != 0 && size(d.mode) != size(d.preferred) {
                let refresh = (d.preferred >> 32).max(2) - 1;
                d.preferred = (d.preferred & 0xffff_ffff) | refresh << 32;
                raised = true;
            }
        }
        if raised {
            self.interrupts()
                .with(|c| c.status[RENDER] |= ext::IRQ_HOTPLUG);
        }
    }

    fn display_paced(&self, head: usize) -> bool {
        self.desktop_paced && self.now() - self.ext().displays[head].published < PACED
    }

    pub fn extension_desktop_paced(&mut self, paced: bool) {
        self.desktop_paced = paced;
    }

    fn present_primary(&mut self, head: usize, offset: u64) -> Present {
        let slot = self.primary_surface(head, offset);
        let d = &self.ext().displays[head];
        let (width, height, blanked, bytes) = (d.width(), d.height(), d.blanked, d.primary_bytes());
        let image_bytes = u64::from(width) * u64::from(height) * 4;
        if let Some(slot) = slot.filter(|&slot| {
            let surface = self.surface(slot);
            !surface.realization_missing && !surface.paging_invalidated
        }) {
            if !self.command_surface_ready(slot) {
                return Present::Busy;
            }
            if blanked {
                return Present::Deferred;
            }
            return match self.scanout_start(head, slot) {
                Start::Started => {
                    trace_vmware_display_read(head as u32, offset, image_bytes, slot);
                    Present::Started
                }
                Start::Wait => Present::Deferred,
                Start::Rejected => Present::Invalid,
            };
        }
        if !self
            .segment_surfaces(offset, bytes)
            .into_iter()
            .all(|slot| self.command_surface_ready(slot))
        {
            return Present::Busy;
        }
        let (mut cursor, mut image) = (0, 0);
        self.readback_source = Readback::Display;
        let pass = Cohere {
            offset,
            bytes,
            invalidate: false,
            discard: false,
            deadline: i64::MAX,
        };
        let result = self.segment_cohere(&pass, &mut cursor, &mut image);
        self.readback_source = Readback::None;
        if result != 0 {
            return Present::Invalid;
        }
        trace_vmware_display_read(head as u32, offset, image_bytes, u32::MAX);
        // An evicted realization keeps both its pitch and its channel order.
        let rgba = slot.is_some_and(|slot| {
            device_storage_format(self.surface(slot).format) == SVGA3D_R8G8B8A8_UNORM
        });
        let pitch = match slot {
            Some(slot) => match self.gb_image(slot, 0) {
                Some(layout) => u64::from(layout.pitch),
                None => return Present::Invalid,
            },
            None => self.ext().displays[head].pitch,
        };
        self.scanout_discard(1 << head);
        let row_bytes = width as usize * 4;
        let segment = self.segment_bytes().as_ptr();
        let d = &mut self.ext_mut().displays[head];
        let mut changed = d.shown.take().is_some();
        for (row, target) in d.pixels.chunks_exact_mut(row_bytes).enumerate() {
            // SAFETY: The primary's rows lie within the segment, which the
            // guest may write concurrently.
            let source = unsafe {
                std::slice::from_raw_parts(
                    segment.add((offset + row as u64 * pitch) as usize),
                    row_bytes,
                )
            };
            if rgba {
                for (pixel, &[r, g, b, a]) in target
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.as_chunks::<4>().0)
                {
                    let bgra = [b, g, r, a];
                    changed |= *pixel != bgra;
                    *pixel = bgra;
                }
            } else if target != source {
                target.copy_from_slice(source);
                changed = true;
            }
        }
        if changed {
            Present::Changed
        } else {
            Present::Unchanged
        }
    }

    fn display_layout(&mut self) {
        let (mut x, mut primary) = (0, true);
        for head in 0..self.display_count as usize {
            let d = &self.ext().displays[head];
            if d.mode == 0 {
                continue;
            }
            if d.bound {
                // Placing the head shows these pixels instead of the lease.
                if d.shown.is_some() {
                    self.scanout_sync(head);
                    let d = &mut self.ext_mut().displays[head];
                    (d.shown, d.dirty) = (None, d.visible && !d.frozen);
                }
                let d = &self.ext().displays[head];
                let pixels = if d.blanked { &d.black } else { &d.pixels };
                let scanout = Scanout {
                    pixels: pixels.as_ptr().cast_mut(),
                    width: d.width(),
                    height: d.height(),
                    stride: d.width() * 4,
                    x,
                    enabled: true,
                    primary,
                    off: d.blanked,
                    ..Scanout::zeroed()
                };
                self.scanout(head as u32, &scanout);
            }
            x += self.ext().displays[head].width() as i32;
            primary = false;
        }
    }

    fn display_bind(&mut self, head: usize) {
        self.ext_mut().displays[head].bound = true;
        self.display_layout();
        self.cursor_restore();
    }

    /// Snapshotting clears whole dirty-log words, so sources sharing words
    /// merge while unrelated allocations stay separate.
    fn display_dirty(&mut self) {
        let segment = self.ext().bytes;
        let mut ranges = Vec::with_capacity(DISPLAYS * 2);
        for d in &self.ext().displays[..self.display_count as usize] {
            let flips = [
                (d.effective, d.visible && !d.frozen),
                (d.pending, d.pending != 0),
            ];
            for (address, shown) in flips {
                let offset = address & OFFSET;
                if d.mode != 0
                    && shown
                    && Mode::decode(d.mode).is_some_and(|m| m.primary(d.pitch, offset, segment))
                {
                    let span = self.segment_dirty_range(offset, d.primary_bytes());
                    ranges.push((span.address, span.address + span.length));
                }
            }
        }
        ranges.sort_unstable_by_key(|&(first, _)| first);
        let mut ranges = ranges.into_iter().peekable();
        while let Some((first, mut last)) = ranges.next() {
            while let Some((_, end)) = ranges.next_if(|&(next, _)| next <= last) {
                last = last.max(end);
            }
            // Skipping a clean range clears nothing; a racing CPU write stays
            // dirty for the next tick.
            let Some(snapshot) = self.segment_snapshot(first, last - first) else {
                continue;
            };
            trace_vmware_display_dirty(first, last - first);
            let dirty: Vec<usize> = (0..self.display_count as usize)
                .filter(|&head| {
                    let d = &self.ext().displays[head];
                    let offset = d.effective & OFFSET;
                    let bytes = d.primary_bytes();
                    d.mode != 0
                        && d.visible
                        && !d.frozen
                        && offset >= first
                        && offset + bytes <= last
                        && snapshot.changed(offset, bytes)
                })
                .collect();
            drop(snapshot);
            for head in dirty {
                self.ext_mut().displays[head].dirty = true;
            }
        }
    }

    fn display_tick(&mut self) {
        if !self.extension_display_enabled() {
            return;
        }
        self.display_dirty();
        let now = self.now();
        self.display_retry(now);
        let mut next = i64::MAX;
        for head in 0..self.display_count as usize {
            let d = &self.ext().displays[head];
            let Some(mode) = Mode::decode(d.mode).filter(|_| d.mode != 0) else {
                continue;
            };
            let elapsed = (now - d.epoch).max(0) as u64;
            let frames = mode.frames(elapsed);
            if frames > d.ticks {
                self.display_frame(head, frames);
            }
            let d = &self.ext().displays[head];
            let deadline = mode.next_tick(elapsed).min((i64::MAX - d.epoch) as u64);
            next = next.min(d.epoch + deadline as i64);
        }
        self.update_irq();
        if next != i64::MAX
            && let Some(timer) = &self.ext().display_timer
        {
            timer.arm(next, false);
        }
    }

    fn display_frame(&mut self, head: usize, frames: u64) {
        let segment = self.ext().bytes;
        let d = &mut self.ext_mut().displays[head];
        let sequence = (d.effective + frames - d.ticks) & 0xffff;
        d.ticks = frames;
        let (width, height) = (d.width(), d.height());
        let mut flipped = false;
        if d.pending != 0 {
            let (pending, mode, pitch, bytes) = (d.pending, d.mode, d.pitch, d.primary_bytes());
            let offset = pending & OFFSET;
            let valid = pending & 0xffff == 1
                && Mode::decode(mode).is_some_and(|m| m.primary(pitch, offset, segment))
                && self.allocation_range(offset, bytes);
            let result = if !valid {
                Present::Invalid
            } else if self.display_paced(head) {
                Present::Deferred
            } else {
                self.present_primary(head, offset)
            };
            if result == Present::Invalid {
                self.stat_errors += 1;
                trace_vmware_3d_command_error(0, 0, c"invalid display primary");
            } else if result != Present::Busy {
                let now = self.now();
                let d = &mut self.ext_mut().displays[head];
                (d.effective, d.visible, d.frozen) = (offset | sequence, true, false);
                d.dirty = result == Present::Deferred;
                if !d.dirty {
                    d.published = now;
                }
                if matches!(result, Present::Unchanged | Present::Changed) {
                    self.scanout_update(head as u32, 0, 0, width, height);
                }
                flipped = true;
            }
            if result != Present::Busy {
                self.ext_mut().displays[head].pending = 0;
                self.display_pins();
            }
        }
        let d = &self.ext().displays[head];
        if !flipped && d.visible && !d.frozen && d.dirty && !self.display_paced(head) {
            let result = self.present_primary(head, d.effective & OFFSET);
            if matches!(
                result,
                Present::Unchanged | Present::Changed | Present::Started
            ) {
                let now = self.now();
                let d = &mut self.ext_mut().displays[head];
                (d.dirty, d.published) = (false, now);
            }
            if result == Present::Changed {
                self.scanout_update(head as u32, 0, 0, width, height);
            }
        }
        let e = self.ext_mut();
        let d = &mut e.displays[head];
        d.effective = (d.effective & OFFSET) | sequence;
        if e.vsync_mask & (1 << head) != 0 {
            self.interrupts()
                .with(|c| c.status[RENDER] |= ext::IRQ_VSYNC);
        }
    }

    pub(super) fn extension_display_init(&mut self) {
        let timer = self.timer_new(State::display_tick);
        self.ext_mut().display_timer = Some(timer);
        self.scanout_init();
    }

    fn displays_valid(&self, mask: u32) -> bool {
        self.extension_display_enabled() && mask != 0 && mask >> self.display_count == 0
    }

    fn display_budget(&self, old: u64, bytes: u64) -> bool {
        let budget = self.graphics_bytes();
        let others = self.extension_display_bytes() - old;
        others <= budget
            && thufur_svga::resource_fits(budget - others, self.resource_bytes, 0, bytes)
    }

    /// Validation, CPU reservation, and all allocations precede publication so
    /// failure leaves existing displays intact.
    pub(super) fn apply_modes(
        &mut self,
        mask: u32,
        modes: &[u64; DISPLAYS],
        pitches: &[u64; DISPLAYS],
    ) -> bool {
        if !self.displays_valid(mask) {
            return false;
        }
        let segment = self.ext().bytes;
        let (mut mask, mut old, mut bytes) = (mask, 0, 0);
        let heads: Vec<usize> = (0..self.display_count as usize)
            .filter(|head| mask & (1 << head) != 0)
            .collect();
        for head in heads {
            let (mode, pitch) = (modes[head], pitches[head]);
            if mode == 0 && pitch != 0
                || mode != 0
                    && Mode::decode(mode)
                        .and_then(|m| m.bytes(pitch, segment))
                        .unwrap_or(0)
                        == 0
            {
                return false;
            }
            let d = &self.ext().displays[head];
            if (d.mode, d.pitch) == (mode, pitch) {
                mask &= !(1 << head);
                continue;
            }
            old += d.held();
            bytes += mode_bytes(mode) * (1 + u64::from(d.blanked));
        }
        if mask == 0 {
            return true;
        }
        if !self.display_budget(old, bytes) || bytes != 0 && !self.residency().display_prepare() {
            return false;
        }
        let changed = |head: &usize| mask & (1 << head) != 0;
        let result = self.cpu_replace(old, bytes, c"", |s| {
            let mut frames = Vec::new();
            for head in (0..s.display_count as usize).filter(changed) {
                let size = mode_bytes(modes[head]);
                let blanked = s.ext().displays[head].blanked;
                let pixels = zeroed(size).ok_or(c"")?;
                let black = if blanked {
                    zeroed(size).ok_or(c"")?
                } else {
                    Vec::new()
                };
                frames.push((head, pixels, black));
            }
            Ok::<_, &CStr>(frames)
        });
        let Ok(frames) = result else {
            return false;
        };
        let epoch = self.now();
        self.scanout_discard(mask);
        for (head, pixels, black) in frames {
            let d = &mut self.ext_mut().displays[head];
            (d.mode, d.pitch, d.pending, d.shown) = (modes[head], pitches[head], 0, None);
            d.effective &= 0xffff;
            (d.visible, d.frozen, d.epoch, d.ticks) = (false, false, epoch, 0);
            (d.pixels, d.black) = (pixels, black);
        }
        for head in (0..self.display_count as usize).filter(changed) {
            let d = &self.ext().displays[head];
            if d.mode != 0 {
                self.display_bind(head);
            } else if d.bound {
                self.scanout_disable(head as u32);
            }
        }
        self.display_layout();
        self.display_pins();
        self.display_tick();
        true
    }

    pub(super) fn display_visibility(&mut self, mask: u32, visible: bool) -> bool {
        if !self.displays_valid(mask) {
            return false;
        }
        let (mut mask, mut bytes) = (mask, 0);
        let heads: Vec<usize> = (0..self.display_count as usize)
            .filter(|head| mask & (1 << head) != 0)
            .collect();
        for head in heads {
            let d = &self.ext().displays[head];
            if d.blanked != visible {
                mask &= !(1 << head);
                continue;
            }
            bytes += mode_bytes(d.mode);
        }
        if mask == 0 {
            return true;
        }
        let (old, next) = if visible { (bytes, 0) } else { (0, bytes) };
        if !self.display_budget(old, next) {
            return false;
        }
        let changed = |head: &usize| mask & (1 << head) != 0;
        let result = self.cpu_replace(old, next, c"", |s| {
            let mut frames = Vec::new();
            for head in (0..s.display_count as usize).filter(changed) {
                let black = if visible {
                    Vec::new()
                } else {
                    zeroed(mode_bytes(s.ext().displays[head].mode)).ok_or(c"")?
                };
                frames.push((head, black));
            }
            if !visible {
                s.scanout_discard(mask);
            }
            for (head, black) in frames {
                let d = &mut s.ext_mut().displays[head];
                (d.black, d.blanked) = (black, !visible);
                if d.mode != 0 {
                    s.display_bind(head);
                }
            }
            Ok::<_, &CStr>(())
        });
        result.is_ok()
    }

    pub fn extension_display_start(&mut self) {
        self.segment_log(true);
        let e = self.ext_mut();
        if e.system_display {
            let source = e.system_source as usize;
            e.displays[source].bound = true;
            return;
        }
        for head in 0..self.display_count as usize {
            let now = self.now();
            let d = &mut self.ext_mut().displays[head];
            (d.epoch, d.ticks, d.dirty) = (now, 0, d.visible && !d.frozen);
            if d.mode != 0 {
                self.display_bind(head);
            }
        }
        self.display_pins();
        self.display_tick();
    }

    pub(super) fn extension_display_reset(&mut self) {
        // The backend reset dropped the CPU accounting with its graphics
        // state; the display frames still hold the same storage.
        let bytes = self.extension_display_bytes();
        let held = self.cpu_reserve(0, bytes);
        assert!(held.is_some(), "recharging display frames");
        if held == Some(true) {
            self.cpu_finish(true);
        }
        self.scanout_discard(u32::MAX);
        for head in 0..self.display_count as usize {
            let e = self.ext_mut();
            let d = &mut e.displays[head];
            (d.pending, d.frozen) = (0, true);
            if d.mode != 0 && !e.system_display {
                self.display_bind(head);
            }
        }
        self.display_pins();
    }

    pub fn extension_display_clear(&mut self) {
        if let Some(timer) = &self.ext().display_timer {
            timer.cancel();
        }
        self.scanout_discard(u32::MAX);
        self.window_surfaces_clear();
        // Segment logging is reference counted: an extra stop would
        // underflow it and hide later writes after renegotiation.
        if !self.ext().segment.is_null() {
            self.segment_log(false);
        }
        for head in 0..self.display_count as usize {
            let e = self.ext();
            let d = &e.displays[head];
            let (bytes, bound, preferred) = (d.held(), d.bound, d.preferred);
            let shown =
                !d.pixels.is_empty() || e.system_display && head == e.system_source as usize;
            let held = self.cpu_reserve(bytes, 0);
            assert!(held.is_some(), "releasing display frames");
            if bound && shown {
                self.scanout_disable(head as u32);
            }
            self.ext_mut().displays[head] = Display {
                preferred,
                bound,
                ..Display::default()
            };
            if held == Some(true) {
                self.cpu_finish(true);
            }
        }
        let e = self.ext_mut();
        (
            e.vsync_mask,
            e.display_loaded,
            e.system_display,
            e.system_source,
        ) = (0, false, false, 0);
        self.display_pins();
    }

    /// Hands the framebuffer to the system display, as a bugcheck does: it
    /// stops admission without waiting for GPU retirement or releasing
    /// what ordinary teardown owns.
    pub(super) fn system_display(&mut self) -> bool {
        self.ext_mut().powered = false;
        for node in 0..ENGINES {
            let n = &mut self.ext_mut().nodes[node];
            (n.preempt, n.ring_head) = (false, n.ring_tail);
            self.command_abort(node, u32::MAX);
        }
        if let Some(timer) = &self.ext().display_timer {
            timer.cancel();
        }
        self.scanout_discard(u32::MAX);
        let e = self.ext_mut();
        let source = e.system_source as usize;
        e.displays[source].bound = true;
        (e.system_display, e.vsync_mask) = (true, 0);
        for head in 0..self.display_count as usize {
            let d = &mut self.ext_mut().displays[head];
            (d.pending, d.frozen) = (0, true);
            if d.bound && !d.pixels.is_empty() {
                self.scanout_disable(head as u32);
            }
        }
        // Keep the frames and their accounting until teardown: releasing
        // the CPU reservation here could take a draw worker's monitor.
        self.display_pins();
        self.interrupts().with(|c| {
            c.mask[RENDER] = 0;
            c.status[RENDER] &= !(ext::IRQ_VSYNC | ext::IRQ_HOTPLUG);
        });
        (self.enable, self.config) = (true, false);
        let valid = self.check_size();
        self.update_irq();
        valid
    }

    pub(super) fn display_read(&self, address: u64) -> u64 {
        let id = ((address - ext::REG_DISPLAY_BASE) / ext::DISPLAY_STRIDE) as usize;
        if id >= self.display_count as usize {
            return 0;
        }
        let d = &self.ext().displays[id];
        match (address - ext::REG_DISPLAY_BASE) % ext::DISPLAY_STRIDE {
            ext::DISPLAY_PREFERRED => d.preferred,
            ext::DISPLAY_MODE => d.mode,
            ext::DISPLAY_PITCH => d.pitch,
            ext::DISPLAY_PENDING => d.pending,
            ext::DISPLAY_EFFECTIVE => d.effective,
            ext::DISPLAY_SCANLINE => {
                let elapsed = (self.now() - d.epoch).max(0) as u64;
                Mode::decode(d.mode).map_or(0, |m| m.scanline(elapsed))
            }
            ext::DISPLAY_VISIBLE => u64::from(!d.blanked),
            _ => 0,
        }
    }

    pub(super) fn display_write(&mut self, address: u64, value: u64) {
        let id = ((address - ext::REG_DISPLAY_BASE) / ext::DISPLAY_STRIDE) as usize;
        let register = (address - ext::REG_DISPLAY_BASE) % ext::DISPLAY_STRIDE;
        if id < self.display_count as usize
            && self.extension_display_enabled()
            && register == ext::DISPLAY_PENDING
        {
            self.ext_mut().displays[id].pending = value;
            self.display_pins();
        }
    }

    pub fn extension_display_info(&mut self, head: u32, width: u32, height: u32, refresh: u32) {
        if self.extension.is_none() || head >= self.display_count {
            return;
        }
        let shown = width != 0 || height != 0;
        if shown
            && (width == 0
                || height == 0
                || width > SVGA_MAX_WIDTH
                || height > SVGA_MAX_HEIGHT
                || refresh == 0)
        {
            return;
        }
        let mode = if shown {
            u64::from(width) | u64::from(height) << 16 | u64::from(refresh) << 32
        } else {
            0
        };
        let (count, mut changed) = (self.display_count as usize, false);
        let retry = match shown && self.auto_resize {
            true => self.now() + RESIZE_RETRY,
            false => 0,
        };
        for (i, d) in self.ext_mut().displays[..count].iter_mut().enumerate() {
            // Before secondary heads have a surface, the shared viewport
            // supplies their first mode; visible heads then report their
            // own.
            if (i as u32 == head || head == 0 && d.preferred == 0) && d.preferred != mode {
                (d.preferred, d.retry) = (mode, retry);
                changed = true;
            }
        }
        if changed && self.extension_display_enabled() {
            self.interrupts()
                .with(|c| c.status[RENDER] |= ext::IRQ_HOTPLUG);
            self.update_irq();
        }
    }
}
