use crate::app::App;
use gtk::{gdk, prelude::*};
use std::{
    cell::Cell,
    rc::{Rc, Weak},
};
use thufur_manager::{Drag, Request};
use uuid::Uuid;

pub fn accept(
    app: &Rc<App>,
    id: Uuid,
    widget: &impl IsA<gtk::Widget>,
    position: impl Fn(f64, f64) -> Option<(u32, u32, u32)> + 'static,
) {
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    target.set_preload(true);
    let state = Rc::new(State {
        app: Rc::downgrade(app),
        id,
        position: Box::new(position),
        at: Cell::new((0.0, 0.0)),
        entered: Cell::new(false),
    });
    target.connect_enter({
        let state = Rc::clone(&state);
        move |_, x, y| {
            if !state.connected() {
                return gdk::DragAction::empty();
            }
            state.at.set((x, y));
            gdk::DragAction::COPY
        }
    });
    // The files arrive after the drag enters.
    target.connect_value_notify({
        let state = Rc::clone(&state);
        move |target| state.enter(target)
    });
    target.connect_motion({
        let state = Rc::clone(&state);
        move |target, x, y| {
            state.at.set((x, y));
            state.enter(target);
            if !state.entered.get() {
                return gdk::DragAction::COPY;
            }
            match state.position() {
                Some((head, x, y)) if state.send(Drag::Move { head, x, y }) => {
                    gdk::DragAction::COPY
                }
                _ => gdk::DragAction::empty(),
            }
        }
    });
    target.connect_leave({
        let state = Rc::clone(&state);
        move |_| {
            if state.entered.replace(false) {
                state.send(Drag::Leave);
            }
        }
    });
    target.connect_drop(move |target, _, x, y| {
        state.at.set((x, y));
        state.enter(target);
        state.entered.replace(false) && state.send(Drag::Drop)
    });
    widget.add_controller(target);
}

type Position = dyn Fn(f64, f64) -> Option<(u32, u32, u32)>;

struct State {
    app: Weak<App>,
    id: Uuid,
    position: Box<Position>,
    at: Cell<(f64, f64)>,
    entered: Cell<bool>,
}

impl State {
    fn connected(&self) -> bool {
        let app = self.app.upgrade();
        let view = app.and_then(|app| app.view(self.id));
        view.is_some_and(|view| view.state.tools.is_some())
    }

    fn position(&self) -> Option<(u32, u32, u32)> {
        let (x, y) = self.at.get();
        (self.position)(x, y)
    }

    fn enter(&self, target: &gtk::DropTarget) {
        if self.entered.get() || !self.connected() {
            return;
        }
        let Some(files) = target
            .value()
            .and_then(|value| value.get::<gdk::FileList>().ok())
        else {
            return;
        };
        let paths: Vec<_> = files
            .files()
            .iter()
            .filter_map(|file| file.path())
            .collect();
        if paths.is_empty() {
            return;
        }
        if let Some((head, x, y)) = self.position() {
            let entered = self.send(Drag::Enter { paths, head, x, y });
            self.entered.set(entered);
        }
    }

    fn send(&self, event: Drag) -> bool {
        let Some(app) = self.app.upgrade() else {
            return false;
        };
        let request = Request::Drag { id: self.id, event };
        app.manager.request(request).is_ok()
    }
}
