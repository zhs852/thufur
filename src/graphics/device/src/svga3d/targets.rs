use crate::{
    base::*,
    pass::{Progress, Signal, pass_done},
};
use std::{ffi::c_void, ptr::NonNull, sync::Arc};

pub struct TargetPass {
    signal: Arc<Signal>,
    lease: NonNull<c_void>,
}

impl State {
    pub(super) fn target_present(&mut self, view: &ScreenView, image: u32) -> bool {
        if !self.screen_objects || !self.screens[view.id as usize].gpu_shown() {
            return false;
        }
        if self.screens[view.id as usize].pass.is_some() {
            self.targets_poll();
        }
        let screen = &mut self.screens[view.id as usize];
        if screen.pass.is_some() {
            screen.pending = Some(image);
            return true;
        }
        self.target_start(view.id, image)
    }

    fn target_start(&mut self, id: u32, image: u32) -> bool {
        let screen = &self.screens[id as usize];
        let (width, height) = (screen.definition.width, screen.definition.height);
        let Some(slot) = self.surface_slot(image).filter(|&slot| {
            let surface = self.surface(slot);
            (surface.width, surface.height) == (width, height) && self.screen_gpu_image(slot)
        }) else {
            return false;
        };
        if !self.targets_prepare() {
            return false;
        }
        let Some(lease) = self.lease_acquire(id, width, height) else {
            return false;
        };
        let waker = self.target_timer.as_ref().map(|timer| timer.waker());
        let signal = Signal::new(waker);
        let data = signal.data();
        if !self
            .residency()
            .scanout_begin(slot, lease.as_ptr(), false, true, pass_done, data)
        {
            self.lease_release(id, lease);
            return false;
        }
        let screen = &mut self.screens[id as usize];
        screen.pass = Some(TargetPass { signal, lease });
        screen.image = Some(image);
        true
    }

    pub(crate) fn target_redisplay(&mut self, id: u32) {
        let screen = &self.screens[id as usize];
        if !self.screen_objects || !screen.gpu_shown() || screen.pass.is_some() {
            return;
        }
        if let Some(image) = screen.image {
            self.target_start(id, image);
        }
    }

    fn targets_prepare(&mut self) -> bool {
        if self.target_timer.is_some() {
            return true;
        }
        if !self.residency().display_prepare() {
            return false;
        }
        self.target_timer = Some(self.timer_new(State::targets_poll));
        true
    }

    fn targets_poll(&mut self) {
        for id in 0..THUFUR_SCREENS {
            let pass = self.screens[id as usize].pass.as_ref();
            if pass.is_some_and(|pass| pass.signal.state() != Progress::Running) {
                self.target_finish(id, true);
            }
        }
        if self.targets_may_encode() {
            self.targets_pending();
        }
    }

    /// Ensures no draw is encoding behind the decoder before starting a
    /// scanout pass.
    fn targets_may_encode(&self) -> bool {
        self.command_active || self.commands.is_none() || !self.command_buffer_busy()
    }

    pub fn targets_pending(&mut self) {
        for id in 0..THUFUR_SCREENS {
            let screen = &mut self.screens[id as usize];
            if screen.pass.is_none()
                && let Some(image) = screen.pending.take()
                && !self.target_start(id, image)
            {
                trace_vmware_3d_command_error(0, 0, c"screen target update dropped");
            }
        }
    }

    fn target_finish(&mut self, id: u32, show: bool) {
        let Some(pass) = self.screens[id as usize].pass.take() else {
            return;
        };
        if pass.signal.state() == Progress::Failed {
            self.stat_errors += 1;
            trace_vmware_3d_command_error(0, 0, c"screen target scanout failed");
        } else if show {
            trace_vmware_scanout_publish(id, trace_clock());
            self.lease_publish(id, pass.lease);
            self.screens[id as usize].shown = Some(pass.lease);
            return;
        }
        self.lease_release(id, pass.lease);
    }

    pub fn targets_drain(&mut self) {
        if self.screens.iter().any(|screen| screen.pass.is_some()) {
            self.residency().scanout_wait();
            self.targets_poll();
        }
    }

    /// Flushes the newest GPU lease into CPU pixels before a CPU read or
    /// write; drops a pending pass if encoding is unsafe.
    pub fn target_sync(&mut self, id: u32) {
        if self.screens[id as usize].pass.is_some() {
            self.targets_drain();
        }
        if let Some(image) = self.screens[id as usize].pending.take()
            && self.targets_may_encode()
            && self.target_start(id, image)
        {
            self.targets_drain();
        }
        let screen = &mut self.screens[id as usize];
        let Some(lease) = screen.shown.take() else {
            return;
        };
        let Some(mut pixels) = screen.pixels.take() else {
            return;
        };
        let read = self.residency().scanout_read(lease.as_ptr(), &mut pixels);
        self.screens[id as usize].pixels = Some(pixels);
        if !read {
            self.stat_errors += 1;
            trace_vmware_3d_command_error(0, 0, c"screen target pixels unreadable");
        }
    }

    pub fn target_leased(&self, id: u32) -> bool {
        let screen = &self.screens[id as usize];
        screen.pass.is_some() || screen.pending.is_some() || screen.shown.is_some()
    }

    pub fn target_release(&mut self, id: u32) {
        if self.screens[id as usize].pass.is_some() {
            self.residency().scanout_wait();
            self.target_finish(id, false);
        }
        let screen = &mut self.screens[id as usize];
        (screen.pending, screen.shown) = (None, None);
    }
}
