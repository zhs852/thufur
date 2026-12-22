//! When a window holds the pointer for the guest: while a guest program
//! holds its own, as a game does, and for a guest that reads no tablet,
//! such as DOS, from a click inside; until Ctrl+Alt+R or the window loses
//! focus. Held, the pointer's motion goes to the guest's mouse.
use super::{Pointing, lock::Lock};
use adw::prelude::*;
use gtk::glib;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use thufur_manager::Request;
use uuid::Uuid;

type Changed = Box<dyn Fn(bool)>;

pub struct Hold {
    lock: Option<Lock>,
    surface: glib::WeakRef<gtk::Widget>,
    window: glib::WeakRef<gtk::Window>,
    send: Rc<dyn Fn(Request)>,
    id: Uuid,
    pointing: Rc<Pointing>,
    absolute: Cell<bool>,
    guest_holds: Cell<bool>,
    /// The user let go of a hold, which stays off until they click.
    declined: Cell<bool>,
    inside: Cell<bool>,
    holding: Cell<bool>,
    changed: RefCell<Option<Changed>>,
}

impl Hold {
    pub fn new(
        surface: &impl IsA<gtk::Widget>,
        window: &impl IsA<gtk::Window>,
        send: Rc<dyn Fn(Request)>,
        id: Uuid,
        pointing: Rc<Pointing>,
    ) -> Rc<Self> {
        Rc::new(Self {
            lock: Lock::new(&surface.display()),
            surface: surface.upcast_ref().downgrade(),
            window: window.upcast_ref().downgrade(),
            send,
            id,
            pointing,
            absolute: Cell::new(true),
            guest_holds: Cell::new(false),
            declined: Cell::new(false),
            inside: Cell::new(false),
            holding: Cell::new(false),
            changed: RefCell::default(),
        })
    }

    /// Calls `changed` whenever the hold starts or ends.
    pub fn on_change(&self, changed: impl Fn(bool) + 'static) {
        self.changed.replace(Some(Box::new(changed)));
    }

    pub fn holding(&self) -> bool {
        self.holding.get()
    }

    /// Follows whether the guest reads a tablet, and whether one of its
    /// programs holds the pointer here.
    pub fn follow(self: &Rc<Self>, absolute: bool, guest_holds: bool) {
        let lost = self.guest_holds.replace(guest_holds) && !guest_holds;
        if self.absolute.replace(absolute) != absolute || lost {
            self.declined.set(!absolute);
        }
        self.update();
    }

    pub fn set_inside(self: &Rc<Self>, inside: bool) {
        self.inside.set(inside);
        self.update();
    }

    /// A click takes back a hold the user let go of, once its buttons are
    /// up.
    pub fn clicked(&self) {
        self.declined.set(false);
    }

    /// Ctrl+Alt+R: lets go of a held pointer, or else releases what the
    /// guest's keyboard and buttons hold.
    pub fn release(self: &Rc<Self>) {
        if self.holding.get() {
            self.declined.set(true);
            self.update();
        } else {
            (self.send)(Request::Release { id: self.id });
        }
    }

    /// Starts or ends the hold as things now stand. It changes only with no
    /// button down, since a press does not carry over between the tablet
    /// and the mouse.
    pub fn update(self: &Rc<Self>) {
        let active = self.window.upgrade().is_some_and(|w| w.is_active());
        let hold = self.lock.is_some()
            && active
            && self.inside.get()
            && (self.guest_holds.get() || !self.absolute.get())
            && !self.declined.get();
        if hold == self.holding.get() || (self.pointing.buttons.get() != 0 && active) {
            return;
        }
        let (Some(lock), Some(surface)) = (&self.lock, self.surface.upgrade()) else {
            return;
        };
        if hold {
            let (this, ended) = (Rc::downgrade(self), Rc::downgrade(self));
            let held = lock.hold(
                &surface,
                move |dx, dy| {
                    if let Some(this) = this.upgrade() {
                        let (x, y) = this.pointing.position.get();
                        (this.send)(Request::Pointer {
                            id: this.id,
                            x,
                            y,
                            dx,
                            dy,
                            buttons: this.pointing.buttons.get(),
                            relative: true,
                        });
                    }
                },
                move || {
                    if let Some(this) = ended.upgrade() {
                        this.declined.set(true);
                        this.update();
                    }
                },
            );
            if !held {
                return;
            }
        } else {
            lock.release();
        }
        self.holding.set(hold);
        (self.send)(Request::HostPointer {
            id: self.id,
            on: !hold,
        });
        if let Some(changed) = self.changed.borrow().as_ref() {
            changed(hold);
        }
    }
}
