//! Who drives the guest while an agent uses the machine: the agent, whose
//! pointer the pictures then show so that the user can watch it, until the
//! user clicks inside, and again once their pointer or focus leaves.
use super::hold::Hold;
use crate::screen::{Cursor, Screen};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use thufur_manager::Request;
use uuid::Uuid;

pub struct Takeover {
    screen: Screen,
    hold: Weak<Hold>,
    send: Rc<dyn Fn(Request)>,
    id: Uuid,
    agent: Cell<bool>,
    /// Whether the user drives a machine that an agent uses.
    user: Cell<bool>,
    inside: Cell<bool>,
    changed: RefCell<Option<Box<dyn Fn()>>>,
}

impl Takeover {
    pub fn new(screen: &Screen, hold: &Rc<Hold>, send: Rc<dyn Fn(Request)>, id: Uuid) -> Rc<Self> {
        Rc::new(Self {
            screen: screen.clone(),
            hold: Rc::downgrade(hold),
            send,
            id,
            agent: Cell::default(),
            user: Cell::default(),
            inside: Cell::default(),
            changed: RefCell::default(),
        })
    }

    /// Calls `changed` whenever who drives the guest changes.
    pub fn on_change(&self, changed: impl Fn() + 'static) {
        self.changed.replace(Some(Box::new(changed)));
    }

    /// Whether the user's input goes to the guest.
    pub fn driving(&self) -> bool {
        !self.agent.get() || self.user.get()
    }

    /// An agent arriving leaves the machine to a user whose pointer is in it.
    pub fn follow(&self, agent: bool, active: bool) {
        self.change(|| {
            if self.agent.replace(agent) != agent {
                self.user.set(agent && active && self.inside.get());
            }
        });
    }

    pub fn set_inside(&self, inside: bool) {
        self.inside.set(inside);
        if inside {
            self.update_hold();
        } else {
            self.leave();
        }
    }

    pub fn take(&self) {
        self.change(|| self.user.set(self.agent.get()));
    }

    /// The user's pointer or focus left the console, or they let go.
    pub fn leave(&self) {
        self.change(|| {
            if self.user.replace(false) {
                (self.send)(Request::Release { id: self.id });
            }
        });
        self.update_hold();
    }

    fn change(&self, change: impl FnOnce()) {
        let before = self.driving();
        change();
        let driving = self.driving();
        if driving == before {
            return;
        }
        self.update_hold();
        self.screen
            .show_cursor(if driving { Cursor::Guest } else { Cursor::Host });
        (self.send)(Request::HostPointer {
            id: self.id,
            on: driving,
        });
        if let Some(changed) = self.changed.borrow().as_ref() {
            changed();
        }
    }

    fn update_hold(&self) {
        if let Some(hold) = self.hold.upgrade() {
            hold.set_inside(self.inside.get() && self.driving());
        }
    }
}
