use super::DISPLAYS;
use crate::{
    Scanout,
    base::*,
    pass::{Progress, Signal, pass_done},
};
use std::{ffi::c_void, ptr::NonNull, sync::Arc};
use thufur_driver_protocol::registers as ext;

pub enum Start {
    Started,
    Wait,
    Rejected,
}

pub struct Pass {
    signal: Arc<Signal>,
    lease: Option<NonNull<c_void>>,
    slot: u32,
    discard: bool,
    superseded: bool,
    dropped: bool,
    window: Option<u32>,
}

impl Pass {
    pub fn new() -> Self {
        let signal = Signal::new(None);
        Self {
            signal,
            lease: None,
            slot: u32::MAX,
            discard: false,
            superseded: false,
            dropped: false,
            window: None,
        }
    }
}

impl State {
    pub(super) fn scanout_init(&mut self) {
        let timer = self.timer_new(State::scanout_poll);
        let waker = timer.waker();
        let e = self.ext_mut();
        e.scanout_timer = Some(timer);
        for pass in &mut e.passes {
            pass.signal = Signal::new(Some(waker.clone()));
        }
    }

    /// A reset may have already cleared the surfaces before discarding the pass.
    fn reader_done(&mut self, head: usize) {
        let slot = std::mem::replace(&mut self.ext_mut().passes[head].slot, u32::MAX);
        if slot < self.surface_capacity() && self.surface(slot).scanout_readers != 0 {
            self.surface_mut(slot).scanout_readers -= 1;
        }
    }

    fn pass_finish(&mut self, head: usize, state: Progress) {
        self.reader_done(head);
        let pass = &mut self.ext_mut().passes[head];
        let lease = pass.lease.take().expect("a pass in flight");
        // One unpublished frame gives way to the newer one, but a stream of
        // frames faster than their passes still shows every other one.
        let superseded = pass.superseded && !pass.dropped;
        (pass.superseded, pass.dropped) = (false, superseded);
        let discard = std::mem::take(&mut pass.discard);
        if state == Progress::Failed {
            self.stat_errors += 1;
            trace_vmware_3d_command_error(0, 0, c"display scanout failed");
            self.ext_mut().displays[head].dirty = !discard;
        }
        if state == Progress::Failed || discard || superseded {
            trace_vmware_scanout_discard(head as u32, discard, superseded);
            self.lease_release(head as u32, lease);
        } else {
            trace_vmware_scanout_publish(head as u32, trace_clock());
            self.lease_publish(head as u32, lease);
            self.ext_mut().displays[head].shown = Some(lease);
        }
    }

    pub(crate) fn extension_redisplay(&mut self, head: usize) {
        let e = self.ext_mut();
        if head < e.displays.len() && e.passes[head].lease.is_none() {
            let d = &mut e.displays[head];
            d.dirty |= d.visible && !d.frozen;
        }
    }

    fn scanout_poll(&mut self) {
        for head in self.scanout_heads() {
            let pass = &self.ext().passes[head];
            let state = pass.signal.state();
            if pass.lease.is_some() && state != Progress::Running {
                self.pass_finish(head, state);
            }
            self.window_next(head);
        }
    }

    fn scanout_heads(&self) -> impl Iterator<Item = usize> + use<> {
        let first = ext::FIRST_WINDOW_HEAD as usize;
        (0..self.display_count as usize).chain(first..DISPLAYS)
    }

    pub(super) fn window_surface(&mut self, head: u32, sid: u32) {
        let at = head as usize;
        if !(ext::FIRST_WINDOW_HEAD as usize..DISPLAYS).contains(&at) {
            return;
        }
        if sid == ext::NO_WINDOW_SURFACE {
            self.ext_mut().passes[at].window = None;
            self.scanout_discard(1 << head);
            self.ext_mut().displays[at].mode = 0;
            self.scanout_disable(head);
            return;
        }
        self.ext_mut().passes[at].window = Some(sid);
        self.window_next(at);
    }

    pub(super) fn window_surfaces_clear(&mut self) {
        for head in ext::FIRST_WINDOW_HEAD..ext::MAX_DISPLAYS {
            if self.ext().displays[head as usize].mode != 0 {
                self.window_surface(head, ext::NO_WINDOW_SURFACE);
            }
        }
    }

    fn window_next(&mut self, head: usize) {
        let pass = &self.ext().passes[head];
        let (Some(sid), None) = (pass.window, pass.lease) else {
            return;
        };
        let Some(slot) = self.slot_of(sid) else {
            self.ext_mut().passes[head].window = None;
            trace_vmware_3d_command_error(0, 0, c"window surface unknown");
            return;
        };
        let surface = self.surface(slot);
        let (width, height) = (surface.width, surface.height);
        let mode = u64::from(width) | u64::from(height) << 16;
        if self.ext().displays[head].mode != mode {
            self.ext_mut().displays[head].mode = mode;
            self.scanout(
                head as u32,
                &Scanout {
                    width,
                    height,
                    stride: width * 4,
                    enabled: true,
                    ..Scanout::default()
                },
            );
        }
        match self.scanout_start(head, slot) {
            Start::Started => self.ext_mut().passes[head].window = None,
            Start::Wait => {}
            Start::Rejected => {
                self.ext_mut().passes[head].window = None;
                trace_vmware_3d_command_error(0, 0, c"window surface rejected");
            }
        }
    }

    pub(super) fn scanout_start(&mut self, head: usize, slot: u32) -> Start {
        let pass = &mut self.ext_mut().passes[head];
        if pass.lease.is_some() {
            pass.superseded = true;
            return Start::Wait;
        }
        let mode = self.ext().displays[head].mode;
        let Some(lease) = self.lease_acquire(
            head as u32,
            (mode & 0xffff) as u32,
            ((mode >> 16) & 0xffff) as u32,
        ) else {
            return Start::Wait;
        };
        let pass = &mut self.ext_mut().passes[head];
        (pass.lease, pass.slot) = (Some(lease), slot);
        pass.signal.start();
        let signal = pass.signal.data();
        self.surface_mut(slot).scanout_readers += 1;
        if !self.residency().scanout_begin(
            slot,
            lease.as_ptr(),
            head >= ext::FIRST_WINDOW_HEAD as usize,
            false,
            pass_done,
            signal,
        ) {
            self.surface_mut(slot).scanout_readers -= 1;
            self.ext_mut().passes[head].lease = None;
            self.lease_release(head as u32, lease);
            return Start::Rejected;
        }
        Start::Started
    }

    pub fn scanout_discard(&mut self, mask: u32) {
        for head in self.scanout_heads() {
            if mask & (1 << head) != 0 && self.ext().passes[head].lease.is_some() {
                self.ext_mut().passes[head].discard = true;
                self.reader_done(head);
            }
        }
    }

    pub fn scanout_drain(&mut self) {
        if self.extension.is_some() {
            self.residency().scanout_wait();
            self.scanout_poll();
        }
        self.targets_drain();
    }

    pub fn scanout_order(&mut self, slot: u32) {
        if self.surface(slot).scanout_readers != 0 {
            self.scanout_drain();
        }
    }

    pub(super) fn scanout_sync(&mut self, head: usize) -> bool {
        let d = &mut self.ext_mut().displays[head];
        let Some(shown) = d.shown else {
            return true;
        };
        let mut pixels = std::mem::take(&mut d.pixels);
        let read = self.residency().scanout_read(shown.as_ptr(), &mut pixels);
        self.ext_mut().displays[head].pixels = pixels;
        read
    }

    pub(super) fn scanout_finish(&mut self) {
        self.scanout_discard(u32::MAX);
        self.scanout_drain();
        self.ext_mut().scanout_timer = None;
    }
}
