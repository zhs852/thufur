//! Holding the pointer on the console, which GTK 4 does not offer, through
//! the display's own window system.
mod wayland;
mod x11;

use gtk::{gdk, prelude::*};
use std::rc::Rc;

pub enum Lock {
    Wayland(Rc<wayland::Lock>),
    X11(Rc<x11::Lock>),
}

impl Lock {
    pub fn new(display: &gdk::Display) -> Option<Self> {
        (wayland::Lock::new(display).map(Self::Wayland))
            .or_else(|| x11::Lock::new(display).map(Self::X11))
    }

    pub fn hold(
        &self,
        widget: &impl IsA<gtk::Widget>,
        moved: impl Fn(i32, i32) + 'static,
        ended: impl Fn() + 'static,
    ) -> bool {
        match self {
            Self::Wayland(lock) => lock.hold(widget, moved, ended),
            Self::X11(lock) => lock.hold(widget, moved),
        }
    }

    pub fn release(&self) {
        match self {
            Self::Wayland(lock) => lock.release(),
            Self::X11(lock) => lock.release(),
        }
    }
}
