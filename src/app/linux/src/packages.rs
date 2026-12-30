//! Watches unreadable packages so external fixes, moves, or deletions trigger
//! a reload.
use crate::app::App;
use gtk::{gio, glib, prelude::*};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::PathBuf,
    rc::{Rc, Weak},
    time::Duration,
};

/// How long changes gather before the packages they touch reload, as a
/// save writes several files.
const SETTLE: Duration = Duration::from_secs(1);

pub struct Packages {
    app: Weak<App>,
    watched: RefCell<Vec<(PathBuf, gio::FileMonitor)>>,
    changed: Rc<RefCell<BTreeSet<PathBuf>>>,
}

impl Packages {
    pub fn new(app: Weak<App>) -> Self {
        Self {
            app,
            watched: RefCell::default(),
            changed: Rc::default(),
        }
    }

    pub fn watch(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().filter(|path| path.exists()).collect();
        let mut watched = self.watched.borrow_mut();
        if watched.iter().map(|(path, _)| path).eq(paths.iter()) {
            return;
        }
        for (_, monitor) in watched.drain(..) {
            monitor.cancel();
        }
        for path in paths {
            let file = gio::File::for_path(&path);
            let Ok(monitor) =
                file.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            else {
                continue;
            };
            let (app, changed, package) =
                (self.app.clone(), Rc::clone(&self.changed), path.clone());
            monitor.connect_changed(move |_, _, _, _| {
                let first = changed.borrow().is_empty();
                changed.borrow_mut().insert(package.clone());
                if first {
                    settle(app.clone(), Rc::clone(&changed));
                }
            });
            watched.push((path, monitor));
        }
    }
}

fn settle(app: Weak<App>, changed: Rc<RefCell<BTreeSet<PathBuf>>>) {
    glib::timeout_add_local_once(SETTLE, move || {
        let paths = std::mem::take(&mut *changed.borrow_mut());
        if let Some(app) = app.upgrade() {
            for path in paths {
                app.reload(path);
            }
        }
    });
}
