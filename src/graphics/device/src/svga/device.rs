//! The device's lifetime: creation, reset, display refresh, the FIFO's poll,
//! teardown, and its saved state.
use crate::{
    base::*,
    extension::{ENGINES, interrupts::Interrupts},
    svga::watch::Watch,
};
use std::{
    ptr::NonNull,
    sync::{Arc, atomic::Ordering},
};

/// How often the FIFO is polled without a guest doorbell.
const FIFO_POLL_NS: i64 = 16_000_000;
/// The register ID of the SVGA versions this device speaks.
const SVGA_ID_2: u32 = 0x9000_0002;
const SVGA_ID_3: u32 = 0x9000_0003;
/// Where an SVGA3 buffer's commands go in the FIFO staging.
const COMMAND_START: u32 = 0x48c;

impl State {
    fn fifo_set(&self, index: u32, value: u32) {
        self.fifo_register(index).store(value, Ordering::Relaxed);
    }

    /// Shows a head's picture again from the GPU, so that what the host
    /// composes over a lease, as the guest's cursor, follows a change.
    pub fn display_redisplay(&mut self, head: u32) {
        if self.restoring() {
            return;
        }
        if self.extension_display_enabled() {
            self.extension_redisplay(head as usize);
        } else if head < THUFUR_SCREENS {
            self.target_redisplay(head);
        }
    }

    /// Refreshes the display: false while the VGA core shows it.
    pub fn display_refresh(&mut self) -> bool {
        if self.restoring() {
            return true;
        }
        self.cursor_poll();
        if self.extension_display_enabled() {
            return true;
        }
        if self.svga3 {
            if !self.enable || !self.check_size() {
                return true;
            }
        } else if !self.enable
            || !self.screen_objects && (self.new_width == 0 || self.new_height == 0)
        {
            return false;
        }
        // Keep the last valid surface on invalid mode programming.
        if !self.check_size() {
            return true;
        }
        self.framebuffer_trace();
        self.fifo_collect_run(c"display");
        self.update_rect_flush();
        if self.invalidated {
            self.invalidated = false;
            let heads: Vec<u32> = if self.screen_objects {
                (0..THUFUR_SCREENS)
                    .filter(|&id| self.screens[id as usize].bytes != 0)
                    .collect()
            } else {
                vec![0]
            };
            // A head showing leases has no stale pixels to show again.
            for head in heads.into_iter().filter(|&head| !self.target_leased(head)) {
                let shown = self.shown(head);
                self.scanout_update(head, 0, 0, shown.width, shown.height);
            }
        }
        true
    }

    fn fifo_poll(&mut self) {
        // A restore loads fields and graphics resources in separate steps:
        // the poll must not consume or change that partial state.
        if !self.restoring() {
            let words = self.fifo_length();
            if words != 0 {
                trace_vmware_fifo_poll(self.config.into(), self.enable.into(), words as i32);
            }
            if self.new_width == 0 || self.new_height == 0 {
                self.fifo_collect_run(c"poll");
            }
            if !self.display_refresh() {
                self.vga_update();
            }
        }
        if let Some(timer) = &self.fifo_poll_timer {
            timer.arm(self.now() + FIFO_POLL_NS, false);
        }
    }

    /// Returns the graphics state to the device's power-on state.
    pub fn reset_graphics(&mut self) {
        self.command_buffer_clear();
        self.extension_objects_clear();
        self.watch().set_index(0);
        (self.enable, self.config) = (false, false);
        self.svgaid = if self.svga3 { SVGA_ID_3 } else { SVGA_ID_2 };
        (
            self.devcap,
            self.command_high,
            self.command_prepend_high,
            self.command_contexts,
            self.fence_goal,
        ) = (0, 0, 0, 0, 0);
        (self.pitchlock, self.gmrfb_defined) = (0, false);
        self.screens_clear();
        self.invalidated = true;
        (self.cursor.on, self.cursor.screen_id, self.cursor.count) = (0, u32::MAX, 0);
        self.cursor_clear();
        self.cursor_restore();
        self.redraw_fifo_last = 0;
        (
            self.batch_failed,
            self.batch_active,
            self.batch_commands,
            self.batch_draws,
        ) = (false, false, 0, 0);
        (self.diagnostic_next, self.diagnostic_count) = (0, 0);
        (self.syncing, self.irq_mask, self.irq_status) = (false, 0, 0);
        self.watch().set_busy(false);
        self.update_irq();
        self.fifo_set(SVGA_FIFO_FENCE, 0);
        trace_vmware_fifo_fence(c"reset", 0);
        self.gmr_id = 0;
        self.gmr_clear_all();
        self.gb_clear();
        self.surfaces_clear();
        self.contexts_clear();
        self.backend().reset();
        trace_vmware_3d_backend_state(c"reset", self.backend().allocated_bytes());
        self.vga_active(true, false);
        if self.svga3 {
            self.fifo_set(SVGA_FIFO_MIN, COMMAND_START);
            self.fifo_set(SVGA_FIFO_MAX, self.fifo_size);
            self.fifo_set(SVGA_FIFO_NEXT, COMMAND_START);
            self.fifo_set(SVGA_FIFO_STOP, COMMAND_START);
            self.register_write(SVGA_REG_CONFIG_DONE, 1);
            self.register_write(SVGA_REG_CONFIG_DONE, 0);
        }
    }

    pub fn reset(&mut self) {
        self.command_buffer_clear();
        if self.extension.is_some() {
            self.extension_display_clear();
        }
        self.reset_graphics();
        self.extension_machine_reset();
    }

    pub fn watch(&self) -> &Arc<Watch> {
        self.watch.as_ref().expect("the device's watcher")
    }

    pub fn interrupts(&self) -> &Arc<Interrupts> {
        self.interrupts
            .as_ref()
            .expect("the device's interrupt path")
    }

    pub fn init(&mut self) {
        self.interrupts = Some(Arc::default());
        self.new_depth = 32;
        let timer = self.timer_new(State::fifo_poll);
        timer.arm(self.now() + FIFO_POLL_NS, false);
        self.fifo_poll_timer = Some(timer);
        let timer = self.timer_new(State::fifo_watched);
        let watch = Arc::new(Watch::new(timer.waker()));
        self.fifo_watch_timer = Some(timer);
        self.watch = Some(Arc::clone(&watch));
        if !self.svga3 {
            let registers = NonNull::new(self.fifo_ptr.cast()).expect("the device's FIFO");
            watch.watch(registers);
            self.services().timers().set_watch(Some(watch));
        }
    }

    pub fn finalize(&mut self) {
        self.services().timers().set_watch(None);
        if let Some(watch) = &self.watch {
            watch.clear();
        }
        self.command_buffer_clear();
        // Joins the host's workers before freeing the timer they notify.
        self.backend_close();
        (self.command_timer, self.command_waker) = (None, None);
        self.cursor_clear();
        self.gmr_clear_all();
        self.gb_clear();
        (self.fifo_poll_timer, self.fifo_watch_timer) = (None, None);
        self.commands = None;
    }

    pub fn saved_memory(f: &mut Stream) -> Option<u32> {
        Header::transfer(f, None).ok().map(|header| header.memory)
    }

    /// Whether buffers or preemptions are outstanding.
    fn transfer_busy(&self) -> bool {
        self.command_buffer_busy()
            || self
                .extension
                .as_ref()
                .is_some_and(|e| e.nodes[..ENGINES].iter().any(|n| n.preempt))
    }

    pub fn save(&mut self, f: &mut Stream) -> Io {
        self.scanout_drain();
        if self.transfer_busy() {
            return Err(-libc::EBUSY);
        }
        self.framebuffer_trace();
        self.cursor_poll();
        let header = Header::transfer(f, Some(self))?;
        self.graphics_save(f)?;
        self.framebuffer_save(f)?;
        if self.screen_objects {
            self.screens_save(f)?;
        }
        if header.cursor {
            self.cursor_save(f)?;
        }
        if header.extension {
            self.extension_state(f)?;
        }
        Ok(())
    }

    /// Drops what a load replaces.
    fn load_clear(&mut self) {
        self.command_buffer_clear();
        self.command_serial = 0;
        if self.extension.is_some() {
            self.extension_display_clear();
            let e = self.ext_mut();
            e.nodes = Default::default();
            e.forget();
            self.interrupts().with(|c| c.clear());
        }
        (self.irq_mask, self.irq_status, self.gmrfb_defined) = (0, 0, false);
        self.screens_clear();
        self.cursor_clear();
    }

    fn load_valid(&mut self) -> bool {
        self.residency_scope(false)
            && (!self.svga3 || self.svgaid == SVGA_ID_3 && self.command_contexts & !3 == 0)
            && matches!(self.new_depth, 8 | 16 | 24 | 32)
            && (self.irq_mask | self.irq_status) & !SVGA_IRQ_FLAGS == 0
            && (!self.gmrfb_defined || self.gmrfb.unit().is_ok())
            && self.restore_mode().is_ok()
            && self.resource_fits(0, 0)
            && self.gb_residency_valid()
    }

    pub fn load(&mut self, f: &mut Stream) -> Result<(), String> {
        let failed = |code: i32| std::io::Error::from_raw_os_error(-code).to_string();
        self.load_clear();
        let Header {
            display_count,
            cursor,
            extension,
            memory,
        } = Header::transfer(f, Some(self)).map_err(failed)?;
        if display_count != self.display_count || extension && self.extension.is_none() {
            return Err("saved display configuration does not match".into());
        }
        if memory != self.graphics_memory_mb {
            return Err(format!(
                "saved graphics memory is {memory} MiB, configured {} MiB",
                self.graphics_memory_mb
            ));
        }
        self.load_contents(f, cursor, extension).map_err(failed)
    }

    fn load_contents(&mut self, f: &mut Stream, cursor: bool, extension: bool) -> Io {
        self.graphics_load(f)?;
        self.framebuffer_load(f)?;
        if self.screen_objects {
            self.screens_load(f)?;
        }
        if cursor {
            self.cursor_load(f)?;
        }
        if extension {
            self.extension_state(f)?;
        }
        if !self.load_valid() {
            return Err(-libc::EINVAL);
        }
        self.invalidated = true;
        self.cursor_restore();
        self.fifo_configured |= self.config || self.extension_enabled();
        self.update_irq();
        Ok(())
    }
}

#[derive(Default)]
struct Header {
    display_count: u32,
    cursor: bool,
    extension: bool,
    memory: u32,
}

impl Header {
    // Preflight reads the same fields without a device or a scratch buffer.
    fn transfer(f: &mut Stream, mut device: Option<&mut State>) -> Io<Self> {
        let mut header = Self::default();
        let mut index = 0;
        if let Some(s) = device.as_deref_mut() {
            header.display_count = s.display_count;
            header.cursor = s.cursor.shape.is_some();
            header.extension = s.extension.as_ref().is_some_and(|e| !e.segment.is_null());
            header.memory = s.graphics_memory_mb;
            index = s.watch().index();
            s.syncing |= s.watch().busy();
        }
        macro_rules! registers {
            ($($field:ident$(.$member:ident)?),+ $(,)?) => {
                $(f.field(device.as_deref_mut().map(|s| &mut s.$field$(.$member)?)
                    .unwrap_or(&mut Default::default()));)+
            };
        }
        f.field(&mut header.display_count);
        registers!(new_depth, enable, config);
        registers!(
            cursor.id,
            cursor.x,
            cursor.y,
            cursor.on,
            cursor.screen_id,
            cursor.count
        );
        f.field(&mut index);
        if let Some(s) = device.as_deref_mut() {
            f.field(&mut *s.scratch);
        } else {
            f.take(SVGA_SCRATCH_SIZE as usize * size_of::<u32>());
        }
        registers!(new_width, new_height, guest, svgaid, syncing, pitchlock);
        registers!(mode.width, mode.height, mode.stride);
        registers!(gmr_id, screen_objects, irq_mask, irq_status, gmrfb_defined);
        registers!(gmrfb.gmr, gmrfb.offset, gmrfb.pitch, gmrfb.format);
        registers!(devcap, command_high, command_prepend_high, command_contexts);
        registers!(fence_goal, command_serial);
        f.field(&mut header.cursor);
        f.field(&mut header.extension);
        f.field(&mut header.memory);
        f.status()?;
        if let Some(s) = device {
            s.watch().set_index(index);
            s.watch().set_busy(s.syncing);
        }
        Ok(header)
    }
}
