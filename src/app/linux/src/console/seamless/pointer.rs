//! The pointer in the guest's windows.
use super::{RAISE, Seamless, Shown, holds, whole};
use crate::console::{button, notches};
use adw::prelude::*;
use gtk::{gdk, glib};
use std::{rc::Rc, time::Duration};
use thufur_manager::{
    Request, WindowControl,
    guest::{Rect, WindowKind},
};

/// How long the guest's program has to let go of a title bar.
const LET_GO: Duration = Duration::from_millis(150);

/// A press the guest has, and its window as it began.
pub(super) struct Press {
    pub(super) window: u64,
    frame: Rect,
    maximized: bool,
    device: gdk::Device,
    at: (f64, f64),
    time: u32,
}

/// A press on a window that another covers in the guest, with what followed
/// it: points of the pane, and the buttons held there.
pub(super) struct Waiting {
    pub(super) window: u64,
    events: Vec<(f64, f64, u8)>,
}

impl Seamless {
    pub(super) fn pointer(self: &Rc<Self>, shown: &Rc<Shown>) {
        let both = {
            let (this, shown) = (Rc::downgrade(self), Rc::downgrade(shown));
            move || Some((this.upgrade()?, shown.upgrade()?))
        };
        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion({
            let both = both.clone();
            move |_, x, y| {
                if let Some((this, shown)) = both() {
                    this.point(&shown, x, y);
                }
            }
        });
        motion.connect_enter({
            let both = both.clone();
            move |_, x, y| {
                if let Some((this, shown)) = both() {
                    if let Some(hold) = shown.hold() {
                        hold.set_inside(true);
                    }
                    this.point(&shown, x, y);
                }
            }
        });
        motion.connect_leave({
            let both = both.clone();
            move |_| {
                if let Some(hold) = both().as_ref().and_then(|(_, shown)| shown.hold()) {
                    hold.set_inside(false);
                }
            }
        });
        shown.pane.add_controller(motion);

        let click = gtk::GestureClick::builder().button(0).build();
        click.connect_pressed({
            let both = both.clone();
            move |click, _, x, y| {
                if let Some((this, shown)) = both() {
                    this.pressed(&shown, click, x, y);
                }
            }
        });
        click.connect_released({
            let both = both.clone();
            move |click, _, x, y| {
                if let Some((this, shown)) = both() {
                    let buttons = this.pointing.buttons.get() & !button(click);
                    this.pointing.buttons.set(buttons);
                    this.point_held(&shown, x, y);
                    if buttons == 0 {
                        shown.pressed.set(false);
                        this.press.take();
                        if shown.window().is_none() {
                            this.place();
                        }
                    }
                }
            }
        });
        shown.pane.add_controller(click);

        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::DISCRETE,
        );
        scroll.connect_scroll(move |_, dx, dy| {
            if let Some((this, shown)) = both() {
                let held = this.pointing.buttons.get();
                notches(dx, dy, |wheel| {
                    this.send_pointer(&shown, held | wheel);
                    this.send_pointer(&shown, held);
                });
            }
            glib::Propagation::Stop
        });
        shown.pane.add_controller(scroll);
    }

    /// The pointer moved in a window. Over what another window covers in the
    /// guest, only a held button's motion is the window's.
    fn point(&self, shown: &Rc<Shown>, x: f64, y: f64) {
        if shown.hold().is_some_and(|hold| hold.holding()) {
            return;
        }
        if self.pointing.buttons.get() == 0 {
            let id = shown.guest.borrow().id;
            let reached = (shown.guest_point(x, y)).is_some_and(|at| self.reaches(id, at));
            if !reached {
                return;
            }
        }
        self.point_held(shown, x, y);
    }

    fn point_held(&self, shown: &Rc<Shown>, x: f64, y: f64) {
        let buttons = self.pointing.buttons.get();
        if let Some(waiting) = self.waiting.borrow_mut().as_mut() {
            waiting.events.push((x, y, buttons));
            return;
        }
        if let Some(press) = self.press.borrow_mut().as_mut() {
            press.at = (x, y);
        }
        if let Some(position) = self.normalized(shown, x, y) {
            self.pointing.position.set(position);
        }
        self.send_pointer(shown, buttons);
    }

    pub(super) fn send_pointer(&self, shown: &Shown, buttons: u8) {
        let hold = shown.hold();
        let (x, y) = self.pointing.position.get();
        (self.send)(Request::Pointer {
            id: self.id,
            x,
            y,
            dx: 0,
            dy: 0,
            buttons,
            relative: hold.is_some_and(|hold| hold.holding()),
        });
        if let Some(hold) = hold.filter(|_| buttons == 0) {
            hold.update();
        }
    }

    /// The pane's point (`x`, `y`) as 0..=32767 across the guest's desktop.
    fn normalized(&self, shown: &Shown, x: f64, y: f64) -> Option<(u16, u16)> {
        let [x, y] = shown.guest_point(x, y)?;
        let heads = self.heads.borrow();
        let head = heads.get(&shown.guest.borrow().head)?;
        let [left, top, width, height] = self.desktop.get();
        let across = |at: f64, origin: i32, start: i64, length: i64| {
            let at = at + f64::from(origin) - start as f64;
            (at / length.max(1) as f64 * 32767.0).clamp(0.0, 32767.0) as u16
        };
        Some((
            across(x, head.origin[0], left, width),
            across(y, head.origin[1], top, height),
        ))
    }

    fn pressed(self: &Rc<Self>, shown: &Rc<Shown>, click: &gtk::GestureClick, x: f64, y: f64) {
        shown.pane.grab_focus();
        if let Some(hold) = shown.hold() {
            hold.clicked();
        }
        let (id, frame, maximized) = {
            let guest = shown.guest.borrow();
            (guest.id, guest.frame, guest.maximized)
        };
        let first = self.pointing.buttons.get() == 0;
        (self.pointing.buttons).set(self.pointing.buttons.get() | button(click));
        if first {
            shown.pressed.set(true);
            if button(click) == 1
                && let Some(device) = click.device()
            {
                self.press.replace(Some(Press {
                    window: id,
                    frame,
                    maximized,
                    device,
                    at: (x, y),
                    time: click.current_event_time(),
                }));
            }
            // Another press on a window that still waits joins the first.
            let at = shown.guest_point(x, y).filter(|_| !self.waits(id));
            if let Some(at) = at.filter(|&at| !self.reaches(id, at)) {
                self.wait(id, at, (x, y));
                return;
            }
        }
        self.point_held(shown, x, y);
    }

    /// Whether the guest gives the window `id` a press at `at`: whether that
    /// is on its display with no other window in front.
    pub(super) fn reaches(&self, id: u64, at: [f64; 2]) -> bool {
        let listed = self.listed.borrow();
        let windows = || listed.iter().flatten().filter(|window| !window.minimized);
        let Some(head) = windows().find(|window| window.id == id).map(|w| w.head) else {
            return false;
        };
        let on = (self.heads.borrow().get(&head)).is_some_and(|head| holds(whole(head.size), at));
        let front = windows().find(|window| {
            window.kind != WindowKind::Overlay && window.head == head && holds(window.frame, at)
        });
        on && front.is_some_and(|window| window.id == id)
    }

    /// Has the guest bring the window `id` in front, and `at` onto its
    /// display.
    pub(super) fn raise(&self, id: u64, at: [f64; 2]) {
        self.control(id, WindowControl::Activate);
        if let (Some(guest), Some((_, size))) = (self.guest(id), self.display())
            && !guest.minimized
            && !holds(whole(size), at)
        {
            self.move_to(id, guest.frame, size);
        }
    }

    /// Keeps a press back until it reaches its window, or drops it when the
    /// guest does not bring that in front.
    fn wait(self: &Rc<Self>, id: u64, at: [f64; 2], (x, y): (f64, f64)) {
        self.raise(id, at);
        let buttons = self.pointing.buttons.get();
        self.waiting.replace(Some(Waiting {
            window: id,
            events: vec![(x, y, 0), (x, y, buttons)],
        }));
        let this = Rc::downgrade(self);
        glib::timeout_add_local_once(RAISE, move || {
            if let Some(this) = this.upgrade().filter(|this| this.waits(id)) {
                this.let_go();
            }
        });
    }

    pub(super) fn waits(&self, id: u64) -> bool {
        (self.waiting.borrow().as_ref()).is_some_and(|waiting| waiting.window == id)
    }

    /// Gives a window the press it waits for, once that reaches it.
    pub(super) fn reach(&self) {
        let ready = self.waiting.borrow().as_ref().and_then(|waiting| {
            let shown = self.windows.borrow().get(&waiting.window).cloned()?;
            let &(x, y, _) = waiting.events.first()?;
            let at = shown.guest_point(x, y)?;
            self.reaches(waiting.window, at).then_some(shown)
        });
        let Some(shown) = ready else {
            return;
        };
        let Some(waiting) = self.waiting.take() else {
            return;
        };
        if let Some(press) = self.press.borrow_mut().as_mut() {
            press.frame = shown.guest.borrow().frame;
        }
        let held = self.pointing.buttons.get();
        for (x, y, buttons) in waiting.events {
            self.pointing.buttons.set(buttons);
            self.point_held(&shown, x, y);
        }
        self.pointing.buttons.set(held);
    }

    /// Takes over a drag of a guest window by its title bar, which shows as
    /// the window moving under a held button: the guest's lets go and goes
    /// back, and the host's window follows the pointer instead.
    pub(super) fn carry(self: &Rc<Self>) {
        let dragged = self.press.borrow().as_ref().and_then(|press| {
            let guest = self.guest(press.window)?;
            let (now, then) = (guest.frame, press.frame);
            let moved = [now.x, now.y] != [then.x, then.y];
            let same = [now.width, now.height] == [then.width, then.height];
            let restored = press.maximized && !guest.maximized;
            (moved && (same || restored)).then_some((guest, restored))
        });
        let Some((guest, restored)) =
            dragged.filter(|_| self.pointing.buttons.get() == 1 && self.waiting.borrow().is_none())
        else {
            return;
        };
        let Some(press) = self.press.take() else {
            return;
        };
        let Some(shown) = self.windows.borrow().get(&guest.id).cloned() else {
            return;
        };
        self.pointing.buttons.set(0);
        self.send_pointer(&shown, 0);
        let frame = if restored { guest.frame } else { press.frame };
        if let Some((_, size)) = self.display() {
            let (this, id) = (Rc::downgrade(self), guest.id);
            glib::timeout_add_local_once(LET_GO, move || {
                if let Some(this) = this.upgrade() {
                    this.move_to(id, frame, size);
                }
            });
        }
        if let Some(window) = shown.window()
            && let Some(surface) = window.surface().and_downcast::<gdk::Toplevel>()
        {
            if restored {
                window.unmaximize();
            }
            let (x, y) = press.at;
            let (left, top) = window.surface_transform();
            surface.begin_move(&press.device, 1, x + left, y + top, press.time);
        }
    }
}
