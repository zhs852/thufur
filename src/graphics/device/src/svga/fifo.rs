use crate::{CursorImage, base::*, svga::command_buffers::START};
use std::{
    ffi::CStr,
    mem,
    sync::atomic::{AtomicU32, Ordering},
};
use thufur_svga::cursor;

enum Flow {
    Next,
    Yield,
    /// Leaves the command for the next run, the producer's or the backend's
    /// progress.
    Rewind,
}

fn take(len: &mut i64, words: i64) -> Option<()> {
    *len -= words;
    (*len >= 0).then_some(())
}

/// SVGA II's staging FIFO, or, while it is in place, the guest's FIFO and
/// position it stands in for.
pub struct StagedFifo {
    /// The staging words, which `ptr` or the device's FIFO pointer holds.
    _storage: Box<[u32]>,
    ptr: *mut u8,
    size: u32,
    min: u32,
    max: u32,
    next: u32,
    stop: u32,
}

impl StagedFifo {
    const BYTES: u32 = 1 << 20;

    pub(super) fn new() -> Box<Self> {
        let mut memory = vec![0u32; Self::BYTES as usize / 4].into_boxed_slice();
        memory[..4].copy_from_slice(&[START, Self::BYTES, START, START]);
        let ptr = memory.as_mut_ptr().cast();
        Box::new(Self {
            _storage: memory,
            ptr,
            size: Self::BYTES,
            min: START,
            max: Self::BYTES,
            next: START,
            stop: START,
        })
    }
}

impl State {
    /// Puts SVGA II's staging FIFO in the decoder's place, or the guest's
    /// back: render buffers decode through a FIFO of their own, as SVGA3's
    /// device-owned one is, so that the guest's stays as it wrote it.
    pub(super) fn fifo_stage(&mut self, staging: bool) {
        let Some(mut staged) = self.staged_fifo.take() else {
            return;
        };
        if staging != self.staging {
            mem::swap(&mut self.fifo_ptr, &mut staged.ptr);
            mem::swap(&mut self.fifo_size, &mut staged.size);
            mem::swap(&mut self.fifo_min, &mut staged.min);
            mem::swap(&mut self.fifo_max, &mut staged.max);
            mem::swap(&mut self.fifo_next, &mut staged.next);
            mem::swap(&mut self.fifo_stop, &mut staged.stop);
            self.fifo_configured |= staging;
            self.staging = staging;
        }
        self.staged_fifo = Some(staged);
    }

    /// A register of the FIFO the guest reads, staged or not.
    pub fn guest_fifo_register(&self, index: u32) -> &AtomicU32 {
        let ptr = match &self.staged_fifo {
            Some(staged) if self.staging => staged.ptr,
            _ => self.fifo_ptr,
        };
        // SAFETY: The FIFO's first page holds its registers, aligned words
        // the guest shares with the device.
        unsafe { AtomicU32::from_ptr(ptr.cast::<u32>().add(index as usize)) }
    }

    pub fn fifo_register(&self, index: u32) -> &AtomicU32 {
        // SAFETY: The FIFO's first page holds its registers, aligned words
        // the guest shares with the device.
        unsafe { AtomicU32::from_ptr(self.fifo_ptr.cast::<u32>().add(index as usize)) }
    }

    pub fn fifo_read(&mut self) -> u32 {
        // SAFETY: The FIFO holds `fifo_stop`, which the length check bounded.
        let word = unsafe {
            *self
                .fifo_ptr
                .cast::<u32>()
                .add(self.fifo_stop as usize >> 2)
        };
        self.fifo_stop += 4;
        if self.fifo_stop >= self.fifo_max {
            self.fifo_stop = self.fifo_min;
        }
        word
    }

    fn fifo_publish_stop(&self) {
        self.fifo_register(SVGA_FIFO_STOP)
            .store(self.fifo_stop, Ordering::Release);
    }

    pub fn fifo_length(&mut self) -> u32 {
        // Display callbacks can run before a restore sets the FIFO up.
        if !self.fifo_configured || (!self.config || !self.enable) && !self.extension_enabled() {
            return 0;
        }
        // NEXT publishes the producer's preceding payload writes.
        self.fifo_next = self.fifo_register(SVGA_FIFO_NEXT).load(Ordering::Acquire);
        self.fifo_min = self.fifo_register(SVGA_FIFO_MIN).load(Ordering::Relaxed);
        self.fifo_max = self.fifo_register(SVGA_FIFO_MAX).load(Ordering::Relaxed);
        self.fifo_stop = self.fifo_register(SVGA_FIFO_STOP).load(Ordering::Relaxed);
        let (min, max, next, stop, size) = (
            self.fifo_min,
            self.fifo_max,
            self.fifo_next,
            self.fifo_stop,
            self.fifo_size,
        );
        let ring = min..max;
        if (min | max | next | stop) & 3 != 0
            || min < 16
            || max > size
            || [min, stop, next].iter().any(|&offset| offset >= size)
            || max < min + 10 * 1024
            || !ring.contains(&stop)
            || !ring.contains(&next)
        {
            return 0;
        }
        let bytes = if next >= stop {
            next - stop
        } else {
            next + (max - min) - stop
        };
        bytes >> 2
    }

    pub fn fifo_publish_fence(&mut self, value: u32) {
        let mut flags = SVGA_IRQFLAG_ANY_FENCE;
        self.guest_fifo_register(SVGA_FIFO_FENCE)
            .store(value, Ordering::Release);
        trace_vmware_fifo_fence(c"complete", value);
        if self.svga3 && self.fence_goal == value {
            flags |= SVGA_IRQFLAG_REG_FENCE_GOAL;
        }
        let min = self
            .guest_fifo_register(SVGA_FIFO_MIN)
            .load(Ordering::Relaxed);
        if min > SVGA_FIFO_FENCE_GOAL * 4
            && self
                .guest_fifo_register(SVGA_FIFO_FENCE_GOAL)
                .load(Ordering::Relaxed)
                == value
        {
            flags |= SVGA_IRQFLAG_FENCE_GOAL;
        }
        self.raise_irq(flags);
    }

    /// Waits for the backend's work so far without publishing a guest fence:
    /// pending while command buffers wait for it asynchronously.
    pub fn fifo_fence(&mut self) -> Status {
        if !self.command_active {
            return Status::of(self.batch().finish());
        }
        if !self.command_waiting {
            let result = self.async_batch().submit();
            trace_vmware_3d_batch(
                c"fence-submit",
                self.batch_pass,
                self.batch_commands,
                self.batch_draws,
                result,
            );
            self.batch_active = false;
            if result != 0 {
                return Status::of(result);
            }
            self.command_waiting = true;
        }
        let status = Status::of(self.async_batch().poll());
        self.command_waiting = status == Status::Pending;
        status
    }

    /// Counts a failed batch, which stalls the FIFO until the guest
    /// recovers.
    pub(crate) fn batch_error(&mut self, action: &CStr, result: i32) {
        self.stat_errors += 1;
        trace_vmware_3d_batch_error(
            action,
            self.batch_pass,
            self.batch_commands,
            self.batch_draws,
            result,
        );
        self.batch_failed = true;
        self.diagnostic_error();
    }

    fn fifo_error(&mut self) {
        self.stat_errors += 1;
        self.diagnostic_error();
    }

    fn poll_backend(&mut self) {
        if self.command_buffer_busy() || self.draw_pending || self.shader_pending != 0 {
            self.syncing = true;
            return;
        }
        if !self.batch_failed {
            let pending = self.async_batch().poll();
            if pending < 0 {
                self.batch_error(c"poll", pending);
            }
            self.syncing |= pending != 0;
        }
    }

    pub fn fifo_run(&mut self) {
        self.cursor_poll();
        // SVGA3 has command buffers alone; SVGA II decodes its FIFO after them.
        if !self.command_active {
            self.command_buffer_run();
            if self.svga3 {
                self.syncing = self.batch_failed || self.command_buffer_busy();
                self.poll_backend();
                return;
            }
        }
        // A failed completion cannot become a later successful guest fence.
        if self.batch_failed || self.batch_active && !self.draw_pending && self.shader_pending == 0
        {
            self.syncing = true;
            return;
        }
        let mut len = i64::from(self.fifo_length());
        let initial_stop = self.fifo_stop;
        self.diagnostic_command_valid = false;
        if len > 0 && !self.batch_active {
            let result = self.batch().begin();
            (self.batch_pass, self.batch_commands, self.batch_draws) = (self.batch_pass + 1, 0, 0);
            trace_vmware_3d_batch(c"begin", self.batch_pass, 0, 0, result);
            if result != 0 {
                self.batch_error(c"begin", result);
                self.syncing = true;
                return;
            }
            self.batch_active = true;
        }
        let queued = self.fifo_commands(&mut len);
        self.diagnostic_command_valid = false;
        if self.fifo_stop != initial_stop {
            self.fifo_publish_stop();
        }
        if self.config {
            let min = self.fifo_min;
            if min > SVGA_FIFO_BUSY * 4 && min < SVGA_FIFO_SIZE && min & 3 == 0 {
                self.fifo_register(SVGA_FIFO_BUSY)
                    .store(0, Ordering::Release);
            }
            if self.fifo_stop != initial_stop {
                self.raise_irq(SVGA_IRQFLAG_FIFO_PROGRESS);
            }
        }
        if self.batch_active && !self.draw_pending && self.shader_pending == 0 {
            // A slice that ran out of budget inside its packet decodes on at
            // the next turn, so its open render pass may wait for it.
            let paused = queued && self.command_active && !self.command_waiting;
            let batch = self.async_batch();
            let result = if paused {
                batch.pause()
            } else {
                batch.submit()
            };
            trace_vmware_3d_batch(
                c"end",
                self.batch_pass,
                self.batch_commands,
                self.batch_draws,
                result,
            );
            if result != 0 {
                self.batch_error(c"end", result);
            }
            self.batch_active = false;
        }
        self.syncing = self.batch_failed || queued;
        self.poll_backend();
    }

    fn fifo_commands(&mut self, len: &mut i64) -> bool {
        // Compilation bursts must leave time for the monitor and the other
        // devices.
        // A command takes microseconds, so the clock is read for every
        // sixteenth one.
        let mut now = self.now();
        let deadline = now + if self.command_active { 2 } else { 10 } * THUFUR_MS as i64;
        for command in 1..1024 {
            if command % 16 == 0 {
                now = self.now();
            }
            if *len <= 0 || now >= deadline {
                break;
            }
            // A concurrent producer may reuse everything before STOP: never
            // expose the cursor of a partly decoded command.
            self.fifo_publish_stop();
            let start = self.fifo_stop;
            let errors = self.stat_errors;
            self.diagnostic_record(start, *len as u32, now);
            match self.fifo_command(len, start, errors) {
                Flow::Next => {}
                Flow::Yield => break,
                Flow::Rewind => {
                    self.fifo_stop = start;
                    self.fifo_publish_stop();
                    // Wait for the producer instead of retrying an unchanged
                    // frame.
                    return false;
                }
            }
        }
        *len > 0
    }

    fn fifo_command(&mut self, len: &mut i64, start: u32, errors: u64) -> Flow {
        let cmd = self.fifo_read();
        let observation = self.command_observe(cmd);
        if observation != Status::Done {
            if observation.failed() {
                self.reject(cmd, 0, c"ordered publication failed");
            }
            return Flow::Rewind;
        }
        trace_vmware_fifo_command(cmd, *len as i32, start);
        if self.batch_active {
            self.batch_commands += 1;
        }
        let private = (THUFUR_EXT_COMMAND_BASE..THUFUR_EXT_COMMAND_LIMIT).contains(&cmd);
        if private || (SVGA_3D_CMD_BASE..SVGA_3D_CMD_FUTURE_MAX).contains(&cmd) {
            return self.fifo_3d(cmd, private, len, start, errors);
        }
        if self.fifo_2d(cmd, len).is_none() || self.command_active && self.stat_errors != errors {
            Flow::Rewind
        } else if self.batch_active {
            Flow::Next
        } else {
            Flow::Yield
        }
    }

    fn fifo_3d(&mut self, cmd: u32, private: bool, len: &mut i64, start: u32, errors: u64) -> Flow {
        if *len < 2 {
            return Flow::Rewind;
        }
        let bytes = self.fifo_read();
        if bytes & 3 != 0 {
            self.reject(cmd, bytes, c"payload is not aligned");
            self.diagnostic_error();
            self.fifo_stop = start;
            self.fifo_publish_stop();
            return Flow::Yield;
        }
        // NEXT must leave a word free to distinguish full from empty.
        if bytes > self.fifo_max - self.fifo_min - 12 {
            self.reject(cmd, bytes, c"payload exceeds FIFO capacity");
            self.diagnostic_error();
            return Flow::Rewind;
        }
        let words = bytes / 4;
        if i64::from(words) > *len - 2 {
            return Flow::Rewind;
        }
        trace_vmware_3d_command(cmd, bytes);
        let timing = tracing_vmware_3d_command_timing().then(|| (trace_clock(), thread_cpu_ns()));
        self.fixed_request(cmd, words);
        *len -= i64::from(words) + 2;
        if !self.residency_scope(true) {
            self.stat_errors += 1;
            return Flow::Rewind;
        }
        if private {
            // SAFETY: The checked payload of `bytes` bytes follows STOP within
            // the FIFO, which the device does not change during the command.
            let data = unsafe {
                std::slice::from_raw_parts(
                    self.fifo_ptr.add(self.fifo_stop as usize),
                    bytes as usize,
                )
            };
            let fault = self.command_private(cmd, data);
            if fault == u32::MAX {
                self.command_waiting = true;
                return Flow::Rewind;
            }
            self.fifo_skip(words);
            if fault != 0 {
                self.reject(cmd, bytes, c"invalid private command");
            }
        } else if !self.command_privileged()
            && cmd < SVGA_3D_CMD_SET_OTABLE_BASE
            && !user_legacy(cmd)
        {
            self.reject(cmd, bytes, c"legacy global command in user descriptor");
        } else if !self.gb_command(cmd, bytes) {
            // Every guest-backed command has a bounded route or rejection.
            self.legacy_3d_command(cmd, bytes);
        }
        if let Some((started, cpu)) = timing {
            let (elapsed, used) = (trace_clock() - started, thread_cpu_ns() - cpu);
            let failed = self.stat_errors != errors;
            trace_vmware_3d_command_timing(
                cmd,
                start,
                started,
                elapsed,
                used,
                self.command_waiting,
                failed,
            );
        }
        // A packet's slice shares one scope, closed when it yields.
        if !self.command_active && !self.command_waiting && !self.residency_scope(false) {
            self.stat_errors += 1;
        }
        if self.stat_errors != errors {
            self.diagnostic_error();
            if self.command_active {
                if self.shader_pending != 0 {
                    self.async_ops().discard();
                    (self.shader_pending, self.command_waiting) = (0, false);
                    self.residency_scope(false);
                }
                return Flow::Rewind;
            }
        }
        if self.command_waiting {
            Flow::Rewind
        } else if !self.batch_active
            || self.command_active && self.async_ops().queued() == Queue::Blocked
        {
            Flow::Yield
        } else {
            Flow::Next
        }
    }

    fn legacy_3d_command(&mut self, cmd: u32, bytes: u32) {
        let words = bytes / 4;
        match cmd {
            SVGA_3D_CMD_SURFACE_DEFINE | SVGA_3D_CMD_SURFACE_DEFINE_V2 => {
                self.surface_define(cmd, bytes)
            }
            SVGA_3D_CMD_SURFACE_DESTROY => self.surface_destroy(bytes),
            SVGA_3D_CMD_BEGIN_QUERY..=SVGA_3D_CMD_WAIT_FOR_QUERY => self.query_command(cmd, bytes),
            SVGA_3D_CMD_ACTIVATE_SURFACE | SVGA_3D_CMD_DEACTIVATE_SURFACE => {
                self.surface_activity(cmd, bytes)
            }
            SVGA_3D_CMD_GENERATE_MIPMAPS => self.mipmaps_command(bytes),
            SVGA_3D_CMD_SURFACE_COPY => self.copy_request(words),
            SVGA_3D_CMD_SURFACE_STRETCHBLT => self.stretch_request(words),
            SVGA_3D_CMD_SETMATERIAL
            | SVGA_3D_CMD_SETLIGHTDATA
            | SVGA_3D_CMD_SETLIGHTENABLED
            | SVGA_3D_CMD_SETTRANSFORM
            | SVGA_3D_CMD_SETZRANGE..=SVGA_3D_CMD_SETTEXTURESTATE
            | SVGA_3D_CMD_SETVIEWPORT
            | SVGA_3D_CMD_SETCLIPPLANE
            | SVGA_3D_CMD_CLEAR
            | SVGA_3D_CMD_DRAW_PRIMITIVES
            | SVGA_3D_CMD_SETSCISSORRECT => self.raster_command(cmd, bytes),
            SVGA_3D_CMD_PRESENT_READBACK => self.present_readback(bytes),
            SVGA_3D_CMD_BLIT_SURFACE_TO_SCREEN | SVGA_3D_CMD_SCREEN_DMA => {
                self.screen_command(cmd, bytes)
            }
            SVGA_3D_CMD_SURFACE_DMA | SVGA_3D_CMD_PRESENT => self.transfer_command(cmd, bytes),
            SVGA_3D_CMD_CONTEXT_DEFINE
            | SVGA_3D_CMD_CONTEXT_DESTROY
            | SVGA_3D_CMD_SHADER_DEFINE..=SVGA_3D_CMD_SET_SHADER_CONST => {
                self.shader_command(cmd, bytes)
            }
            _ => {
                self.reject(cmd, bytes, c"command not implemented");
                self.fifo_skip(words);
            }
        }
    }

    fn fifo_skip(&mut self, words: u32) {
        for _ in 0..words {
            self.fifo_read();
        }
    }

    fn fifo_2d(&mut self, cmd: u32, len: &mut i64) -> Option<()> {
        match cmd {
            SVGA_CMD_DEFINE_GMR2 => {
                take(len, 3)?;
                let (id, pages) = (self.fifo_read(), self.fifo_read());
                if !self.gmr2_define(id, pages) {
                    self.fifo_error();
                }
            }
            SVGA_CMD_REMAP_GMR2 => {
                if *len < 5 {
                    return None;
                }
                let header = [(); 4].map(|_| self.fifo_read());
                let flags = header[1];
                let words = if flags & SVGA_REMAP_GMR2_VIA_GMR != 0 {
                    2
                } else {
                    let pages = if flags & SVGA_REMAP_GMR2_SINGLE_PPN != 0 {
                        1
                    } else {
                        u64::from(header[3])
                    };
                    pages
                        * if flags & SVGA_REMAP_GMR2_PPN64 != 0 {
                            2
                        } else {
                            1
                        }
                };
                if words > u64::from((self.fifo_max - self.fifo_min) / 4 - 6) {
                    self.stat_errors += 1;
                    trace_vmware_gmr_error(header[0], 0, c"GMR2 remap exceeds FIFO capacity");
                    return None;
                }
                take(len, words as i64 + 5)?;
                let data: Vec<u32> = (0..words).map(|_| self.fifo_read()).collect();
                if !self.gmr2_remap(header, &data) {
                    self.fifo_error();
                }
            }
            SVGA_CMD_DEFINE_SCREEN => {
                if *len < 2 {
                    return None;
                }
                let size = self.fifo_read();
                let words = size / 4;
                if size & 3 != 0 || words == 0 || words >= (self.fifo_max - self.fifo_min) / 4 {
                    return None;
                }
                take(len, i64::from(words) + 1)?;
                let data: Vec<u32> = [size]
                    .into_iter()
                    .chain((1..words).map(|_| self.fifo_read()))
                    .collect();
                self.screen_define(&data);
            }
            SVGA_CMD_DESTROY_SCREEN => {
                take(len, 2)?;
                let id = self.fifo_read();
                self.screen_destroy(id);
            }
            SVGA_CMD_DEFINE_GMRFB
            | SVGA_CMD_BLIT_GMRFB_TO_SCREEN
            | SVGA_CMD_BLIT_SCREEN_TO_GMRFB => {
                take(len, if cmd == SVGA_CMD_DEFINE_GMRFB { 5 } else { 8 })?;
                self.gmrfb_command(cmd);
            }
            SVGA_CMD_ANNOTATION_FILL | SVGA_CMD_ANNOTATION_COPY => {
                let words = if cmd == SVGA_CMD_ANNOTATION_FILL {
                    1
                } else {
                    3
                };
                take(len, i64::from(words) + 1)?;
                // Optional blit hints never replace the authoritative pixels.
                self.fifo_skip(words);
            }
            SVGA_CMD_FENCE => {
                take(len, 2)?;
                let value = self.fifo_read();
                if self.command_fence(0, value.into(), 0) {
                    return Some(());
                }
                if self.batch_active {
                    let status = self.fifo_fence();
                    trace_vmware_3d_batch(
                        c"fence",
                        self.batch_pass,
                        self.batch_commands,
                        self.batch_draws,
                        status.code(),
                    );
                    if let Status::Failed(error) = status {
                        self.batch_error(c"fence", error);
                    }
                    if status != Status::Done {
                        return None;
                    }
                    self.batch_draws = 0;
                }
                // Publish only after the host barrier succeeded.
                self.fifo_publish_fence(value);
            }
            SVGA_CMD_UPDATE | SVGA_CMD_UPDATE_VERBOSE => {
                let verbose = cmd == SVGA_CMD_UPDATE_VERBOSE;
                take(len, if verbose { 6 } else { 5 })?;
                let [x, y, width, height] = [(); 4].map(|_| self.fifo_read());
                if verbose {
                    self.fifo_read(); // The update's reason is a hint.
                }
                self.screens_update(x, y, width, height);
            }
            SVGA_CMD_RECT_FILL => {
                take(len, 6)?;
                let color = self.fifo_read();
                let rect = [(); 4].map(|_| self.fifo_read());
                if !self.fill_rect(color, rect) {
                    return self.fifo_unsupported(cmd, len, 0);
                }
            }
            SVGA_CMD_RECT_COPY => {
                take(len, 7)?;
                let rect = [(); 6].map(|_| self.fifo_read());
                if !self.copy_rect(rect) {
                    return self.fifo_unsupported(cmd, len, 0);
                }
            }
            SVGA_CMD_DEFINE_CURSOR | SVGA_CMD_DEFINE_ALPHA_CURSOR => {
                return self.define_cursor(cmd, len);
            }
            SVGA_CMD_RECT_ROP_FILL => return self.fifo_unsupported(cmd, len, 6),
            SVGA_CMD_RECT_ROP_COPY => return self.fifo_unsupported(cmd, len, 7),
            SVGA_CMD_DRAW_GLYPH_CLIPPED => {
                take(len, 4)?;
                let [_, _, size] = [(); 3].map(|_| self.fifo_read());
                return self.fifo_unsupported(cmd, len, 7 + i64::from(size >> 2));
            }
            SVGA_CMD_SURFACE_ALPHA_BLEND => return self.fifo_unsupported(cmd, len, 12),
            // Commands no capability names and no documentation describes.
            SVGA_CMD_SURFACE_FILL
            | SVGA_CMD_SURFACE_COPY
            | SVGA_CMD_FRONT_ROP_FILL
            | SVGA_CMD_INVALID_CMD => {}
            _ => return self.fifo_unsupported(cmd, len, 0),
        }
        Some(())
    }

    fn define_cursor(&mut self, cmd: u32, len: &mut i64) -> Option<()> {
        let masked = cmd == SVGA_CMD_DEFINE_CURSOR;
        let header = if masked { 8 } else { 6 };
        take(len, header)?;
        self.fifo_read(); // Bypass definitions select the current shape.
        let [hot_x, hot_y, width, height] = [(); 4].map(|_| self.fifo_read());
        let [and_depth, xor_depth] = if masked {
            [(); 2].map(|_| self.fifo_read())
        } else {
            [0; 2]
        };
        let layout = cursor::Layout {
            width,
            height,
            hot_x,
            hot_y,
            and_depth,
            xor_depth,
        };
        let mask = |depth: u32| (u64::from(width) * u64::from(depth)).div_ceil(32);
        let row = if masked {
            mask(and_depth) + mask(xor_depth)
        } else {
            u64::from(width)
        };
        let capacity = u64::from((self.fifo_max - self.fifo_min) / 4);
        let header = header as u64;
        // An impossible extent cannot identify a following command.
        if and_depth > 32
            || xor_depth > 32
            || capacity <= header
            || height != 0 && row > (capacity - header - 1) / u64::from(height)
        {
            return None;
        }
        let words = row * u64::from(height);
        if (*len as u64) < words {
            return None;
        }
        if masked && and_depth != 1 || layout.words() != Some(words as usize) {
            return self.fifo_unsupported(cmd, len, words as i64);
        }
        let source: Vec<u32> = (0..words).map(|_| self.fifo_read()).collect();
        *len -= words as i64;
        let mut shape = CursorImage::new(width, height);
        (shape.hot_x, shape.hot_y, shape.xor) = (hot_x, hot_y, masked);
        if !masked {
            shape.pixels_mut().copy_from_slice(&source);
        } else if !cursor::decode(layout, &source, shape.pixels_mut()) {
            return self.fifo_unsupported(cmd, len, 0);
        }
        self.cursor_define(shape);
        Some(())
    }

    fn fifo_unsupported(&mut self, cmd: u32, len: &mut i64, words: i64) -> Option<()> {
        take(len, words)?;
        self.fifo_skip(words as u32);
        crate::report::error(format!("Unknown SVGA FIFO command {cmd:#04x}"), None);
        self.fifo_error();
        Some(())
    }

    pub fn fifo_collect_run(&mut self, reason: &CStr) {
        let words = self.fifo_length();
        if words > 0 && !self.batch_failed {
            trace_vmware_fifo_collect(reason, words as i32);
        }
        self.fifo_run();
        self.watch().set_busy(self.syncing);
    }

    pub fn fifo_watched(&mut self) {
        // A restore loads fields and graphics resources in separate steps.
        if self.restoring() {
            return;
        }
        let watch = std::sync::Arc::clone(self.watch());
        let stop = self.fifo_register(SVGA_FIFO_STOP).load(Ordering::Relaxed);
        watch.begin(self.fifo_register(SVGA_FIFO_NEXT).load(Ordering::Acquire));
        self.fifo_collect_run(c"watch");
        let moved = self.fifo_register(SVGA_FIFO_STOP).load(Ordering::Relaxed) != stop;
        if self.syncing && moved {
            watch.repeat();
        }
    }
}

/// The traditional commands a user descriptor may carry: its own context's
/// state, shaders, clears and draws, and surface operations whose surfaces
/// it may reach. Lifetimes, guest memory transfers, presentation and
/// queries into guest memory stay with the kernel.
fn user_legacy(cmd: u32) -> bool {
    matches!(
        cmd,
        SVGA_3D_CMD_SURFACE_COPY
            | SVGA_3D_CMD_SURFACE_STRETCHBLT
            | SVGA_3D_CMD_SETTRANSFORM..=SVGA_3D_CMD_CLEAR
            | SVGA_3D_CMD_SHADER_DEFINE..=SVGA_3D_CMD_SETSCISSORRECT
            | SVGA_3D_CMD_GENERATE_MIPMAPS
    )
}
