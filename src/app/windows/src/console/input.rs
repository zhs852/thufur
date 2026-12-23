//! The keyboard and pointer of the console as the guest's. While a guest
//! program holds its own pointer, as a game does, and for a guest that reads
//! no tablet, such as DOS, the console holds this PC's and gives the guest
//! its motion, until Ctrl+Alt+R or the window loses focus.
use super::{Message, capture::Capture};
use crate::{
    keys,
    pointer::{self, Cursor},
    screen,
    sdk::{Element, FocusWatch},
    window,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use thufur_manager::{Request, session::State};
use uuid::Uuid;
use windows_reactor::{InputModifiers, KeyEventInfo, LocalSender, PointerEventInfo};

/// How near the top edge the pointer brings back a full-screen console's
/// bar, and how far below it the bar hides again.
const REVEAL: f64 = 2.0;
const CONCEAL: f64 = 96.0;
/// What Windows counts for a notch of the wheel.
const NOTCH: i32 = 120;

#[derive(Clone, Copy, PartialEq)]
enum Out {
    No,
    Asked,
    Dragging,
}

pub struct Input {
    id: Uuid,
    screen: screen::Shared,
    sender: LocalSender<Message>,
    window: Cell<usize>,
    position: Cell<(u16, u16)>,
    /// Left 1, middle 2 and right 4, as the manager numbers them, then the
    /// wheel's up 8, down 16, left 32 and right 64.
    buttons: Cell<u8>,
    wheel: Cell<(i32, i32)>,
    active: Cell<bool>,
    /// Whether the machine has a session, which hears of the console anew
    /// each time it starts.
    running: Cell<bool>,
    inside: Cell<bool>,
    absolute: Cell<bool>,
    guest_holds: Cell<bool>,
    /// The user let go of a hold, which stays off until they click.
    declined: Cell<bool>,
    holding: Cell<bool>,
    revealed: Cell<bool>,
    connected: Cell<bool>,
    /// An agent uses the machine, which the user takes over with a click.
    agent: Cell<bool>,
    taken: Cell<bool>,
    guest_drag: Cell<Option<u64>>,
    out: Cell<Out>,
    /// The guest's pointer, with what it was made from.
    cursor: RefCell<Option<(u64, f64, Cursor)>>,
    empty: Option<Cursor>,
    /// The element that shows the guest's picture, once it had the focus.
    element: RefCell<Option<Element>>,
    focus: RefCell<Option<FocusWatch>>,
    /// The console shows nothing but the guest, which has all the keys.
    alone: Cell<bool>,
    capture: RefCell<Option<Capture>>,
}

impl Input {
    pub fn new(id: Uuid, screen: screen::Shared, sender: LocalSender<Message>) -> Rc<Self> {
        Rc::new(Self {
            id,
            screen,
            sender,
            window: Cell::default(),
            position: Cell::default(),
            buttons: Cell::default(),
            wheel: Cell::default(),
            active: Cell::default(),
            running: Cell::default(),
            inside: Cell::default(),
            absolute: Cell::new(true),
            guest_holds: Cell::default(),
            declined: Cell::default(),
            holding: Cell::default(),
            revealed: Cell::default(),
            connected: Cell::default(),
            agent: Cell::default(),
            taken: Cell::default(),
            guest_drag: Cell::default(),
            out: Cell::new(Out::No),
            cursor: RefCell::default(),
            empty: Cursor::empty(),
            element: RefCell::default(),
            focus: RefCell::default(),
            alone: Cell::default(),
            capture: RefCell::default(),
        })
    }

    pub fn set_window(self: &Rc<Self>, window: usize) {
        self.window.set(window);
        let input = Rc::downgrade(self);
        let watch = FocusWatch::new(move |element| {
            if let Some(input) = input.upgrade()
                && element.is_border_of(window)
            {
                input.element.replace(Some(element));
                input.show_cursor();
            }
        });
        self.focus.replace(watch.ok());
    }

    /// Whether the user only looks on as an agent uses the machine.
    fn looks_on(&self) -> bool {
        self.agent.get() && !self.taken.get()
    }

    fn take(&self, taken: bool) {
        if self.taken.replace(taken) != taken && self.agent.get() {
            self.show_cursor();
            self.send_pointer();
        }
    }

    /// Gives this PC's pointer the guest's shape over the guest's picture,
    /// and none while held.
    fn show_cursor(&self) {
        let guest = self.cursor.borrow();
        let cursor = if self.holding.get() {
            self.empty.as_ref()
        } else if self.looks_on() {
            None
        } else {
            guest.as_ref().map(|(.., cursor)| cursor)
        };
        if let Some(element) = &*self.element.borrow() {
            element.set_cursor(cursor.map(|cursor| &cursor.shape));
            if self.inside.get() && self.active.get() {
                pointer::nudge();
            }
        }
    }

    /// Follows the pointer of the newest picture.
    pub fn follow_cursor(&self) {
        let screen = self.screen.borrow();
        let Some(pointer) = screen.snapshot.as_ref().and_then(|s| s.pointer.as_ref()) else {
            return;
        };
        let (sequence, magnification) = (pointer.sequence(), screen.magnification());
        let made = (self.cursor.borrow().as_ref()).map(|(sequence, size, _)| (*sequence, *size));
        if made == Some((sequence, magnification)) {
            return;
        }
        if let Some(cursor) = Cursor::new(pointer, magnification) {
            let old = (self.cursor).replace(Some((sequence, magnification, cursor)));
            if !self.holding.get() {
                self.show_cursor();
            }
            drop(old);
        }
    }

    pub fn holding(&self) -> bool {
        self.holding.get()
    }

    pub fn follow(&self, state: &State, agent: bool) {
        if self.agent.replace(agent) != agent {
            self.taken.set(false);
            self.show_cursor();
            self.send_pointer();
        }
        let running = state.status.active();
        if !self.running.replace(running) && running {
            self.send_focus();
            self.send_pointer();
        }
        let guest_holds = state.pointer_held.is_some();
        let lost = self.guest_holds.replace(guest_holds) && !guest_holds;
        if self.absolute.replace(state.absolute_pointer) != state.absolute_pointer || lost {
            self.declined.set(!state.absolute_pointer);
        }
        self.connected.set(state.tools.is_some());
        self.guest_drag.set(state.guest_drag);
        self.update();
    }

    /// Follows whether the user is in the guest, through `window`.
    pub fn activate(self: &Rc<Self>, window: usize, active: bool) {
        if active {
            pointer::follow(window);
        }
        if self.active.replace(active) == active {
            return;
        }
        if !active {
            self.buttons.set(0);
            self.take(false);
            super::send(Request::Release { id: self.id });
        }
        self.follow_capture();
        self.send_focus();
        self.update();
    }

    /// Gives the guest this PC's own shortcuts too while the console is
    /// `alone` on the screen.
    pub fn capture(self: &Rc<Self>, alone: bool) {
        self.alone.set(alone);
        self.follow_capture();
    }

    fn follow_capture(self: &Rc<Self>) {
        let captures = self.alone.get() && self.active.get();
        if captures == self.capture.borrow().is_some() {
            return;
        }
        let capture = captures.then(|| {
            let input = Rc::downgrade(self);
            Capture::new(move |usage, down, release| {
                let input = input.upgrade().filter(|input| !input.looks_on());
                input.is_some_and(|input| {
                    input.press(Some(usage), down, release);
                    true
                })
            })
        });
        drop(self.capture.replace(capture.flatten()));
    }

    fn send_focus(&self) {
        super::send(Request::Focus {
            id: self.id,
            focused: self.active.get(),
        });
    }

    /// The guest's pointer shows as this PC's unless the console holds it or
    /// an agent moves it.
    fn send_pointer(&self) {
        super::send(Request::HostPointer {
            id: self.id,
            on: !self.holding.get() && !self.looks_on(),
        });
    }

    pub fn key(&self, info: &KeyEventInfo, down: bool) {
        let usage = keys::usage(info.status.scan_code, info.status.is_extended, info.key.0);
        let release = info.modifiers.contains(InputModifiers::CONTROL)
            && info.modifiers.contains(InputModifiers::ALT);
        self.press(usage, down, release);
    }

    /// Sends a key, or lets go of the pointer for R with `release`.
    pub fn press(&self, usage: Option<u8>, down: bool, release: bool) {
        if self.looks_on() {
            return;
        }
        match usage {
            Some(keys::R) if down && release => self.release(),
            Some(usage) => super::send(Request::Key {
                id: self.id,
                usage,
                down,
            }),
            None => {}
        }
    }

    /// Lets go of a held pointer, or else releases what the guest's keyboard
    /// and buttons hold.
    fn release(&self) {
        if self.holding.get() {
            self.declined.set(true);
            self.update();
        } else {
            super::send(Request::Release { id: self.id });
        }
    }

    pub fn enter(&self, inside: bool) {
        self.inside.set(inside);
        if !inside {
            self.take(false);
        }
        self.update();
    }

    pub fn pointer(self: &Rc<Self>, info: &PointerEventInfo) {
        let buttons = u8::from(info.is_left_button_pressed)
            | u8::from(info.is_middle_button_pressed) << 1
            | u8::from(info.is_right_button_pressed) << 2;
        if self.buttons.get() != buttons && buttons != 0 {
            // A console that opens behind another app's window misses the
            // message that it came to the front.
            self.activate(self.window.get(), true);
        }
        if !self.holding.get() {
            if info.y <= REVEAL && !self.revealed.replace(true) {
                let _ = self.sender.send(Message::Reveal(true));
            } else if info.y > CONCEAL && self.revealed.replace(false) {
                let _ = self.sender.send(Message::Reveal(false));
            }
            if !self.looks_on() && self.drags_out(info.x, info.y, buttons) {
                self.buttons.set(buttons);
                return;
            }
        }
        let viewport = self.screen.borrow().viewport;
        if let Some(viewport) = viewport {
            self.move_to(viewport.normalized(info.x, info.y), buttons);
        }
    }

    /// Takes the pointer to `position` with `buttons` down.
    pub fn move_to(&self, position: (u16, u16), buttons: u8) {
        let changed = self.buttons.replace(buttons) != buttons;
        if changed && buttons != 0 {
            self.declined.set(false);
        }
        if !self.holding.get() {
            if self.looks_on() {
                // The click itself does not reach the guest.
                if changed && buttons == 0 {
                    self.take(true);
                }
                return;
            }
            self.position.set(position);
            self.point(buttons, (0, 0));
        } else if changed {
            self.point(buttons, (0, 0));
        }
        if buttons == 0 {
            self.update();
        }
    }

    fn point(&self, buttons: u8, (dx, dy): (i32, i32)) {
        let (x, y) = self.position.get();
        super::send(Request::Pointer {
            id: self.id,
            x,
            y,
            dx,
            dy,
            buttons,
            relative: self.holding.get(),
        });
    }

    /// What the mouse itself reports, which WinUI's pointer leaves out.
    pub fn mouse(&self, motion: pointer::Motion) {
        if self.holding.get() && (motion.dx, motion.dy) != (0, 0) {
            self.point(self.buttons.get(), (motion.dx, motion.dy));
        }
        if self.inside.get() {
            self.turn(motion.up, motion.right);
        }
    }

    /// Turns the wheel, in Windows' parts of a notch.
    pub fn turn(&self, up: i32, right: i32) {
        if self.looks_on() {
            return;
        }
        let (up, right) = (self.wheel.get().0 + up, self.wheel.get().1 + right);
        self.wheel.set((up % NOTCH, right % NOTCH));
        let held = self.buttons.get();
        for (turned, forward, back) in [(up, 8, 16), (right, 64, 32)] {
            let wheel = if turned > 0 { forward } else { back };
            for _ in 0..(turned / NOTCH).abs() {
                self.point(held | wheel, (0, 0));
                self.point(held, (0, 0));
            }
        }
    }

    /// Starts or ends the hold as things now stand. It changes only with no
    /// button down, since a press does not carry over between the tablet
    /// and the mouse.
    fn update(&self) {
        let active = self.active.get();
        let hold = active
            && self.inside.get()
            && !self.looks_on()
            && (self.guest_holds.get() || !self.absolute.get())
            && !self.declined.get();
        if hold == self.holding.get() || (self.buttons.get() != 0 && active) {
            return;
        }
        self.holding.set(hold);
        pointer::hold(hold);
        self.show_cursor();
        self.send_pointer();
        let _ = self.sender.send(Message::Held(hold));
    }

    /// Takes a left-button drag that leaves the guest's picture, asking
    /// once whether the guest is dragging; the guest is not told of those
    /// moves. Its files leave as a drag of this PC once the guest answers.
    fn drags_out(&self, x: f64, y: f64, buttons: u8) -> bool {
        if self.out.get() == Out::Dragging {
            return true;
        }
        let head = (self.screen.borrow().head_position(x, y))
            .filter(|_| !self.screen.borrow().shows(x, y));
        let dragging = buttons & 1 != 0 && self.connected.get();
        let Some((head, x, y)) = head.filter(|_| dragging) else {
            self.out.set(Out::No);
            return false;
        };
        if self.out.get() == Out::No {
            self.out.set(Out::Asked);
            super::drag::send(self.id, thufur_manager::Drag::Query { head, x, y });
        } else if self.guest_drag.get().is_some() {
            self.out.set(Out::Dragging);
            // The drag runs a message loop of its own, which cannot start
            // inside WinUI's handling of the pointer.
            window::call_back(self.window.get());
        }
        true
    }

    /// Runs this PC's drag of what the guest drags; the guest's ends where
    /// the pointer left it.
    pub fn drag_out(&self) {
        if let Some(token) = self.guest_drag.get() {
            super::drag::leave(token);
        }
        self.out.set(Out::No);
        self.buttons.set(0);
        super::send(Request::Release { id: self.id });
        self.update();
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.holding.get() {
            pointer::hold(false);
        }
    }
}
