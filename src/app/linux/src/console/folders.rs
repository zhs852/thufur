//! The console's File Sharing menu: whether the machine shares items, and
//! which, changed while it runs, as the macOS console's disk menu does.
use crate::{app::App, i18n::gettext, sharing};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use thufur_manager::{
    MachineView, Request,
    config::sharing::{Config, Entry},
    session::Status,
};
use uuid::Uuid;

pub struct Folders {
    app: Weak<App>,
    id: Uuid,
    window: glib::WeakRef<adw::ApplicationWindow>,
    /// A section of the console's menu, empty for a guest without Thufur
    /// Tools, which share the folders.
    pub menu: gio::Menu,
    /// The `folders` actions its items name.
    pub group: gio::SimpleActionGroup,
    enabled: gio::SimpleAction,
    edit: gio::SimpleAction,
    config: RefCell<Config>,
}

impl Folders {
    pub fn new(app: &Rc<App>, id: Uuid, window: &adw::ApplicationWindow) -> Rc<Self> {
        let enabled = gio::SimpleAction::new_stateful("enabled", None, &false.to_variant());
        let edit = gio::SimpleAction::new("edit", None);
        let group = gio::SimpleActionGroup::new();
        group.add_action(&enabled);
        group.add_action(&edit);
        let folders = Rc::new(Self {
            app: Rc::downgrade(app),
            id,
            window: window.downgrade(),
            menu: gio::Menu::new(),
            group,
            enabled,
            edit,
            config: RefCell::default(),
        });
        let this = Rc::downgrade(&folders);
        folders.enabled.connect_change_state(move |_, state| {
            if let (Some(this), Some(on)) = (this.upgrade(), state.and_then(bool::from_variant)) {
                this.enable(on);
            }
        });
        let this = Rc::downgrade(&folders);
        folders.edit.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.open();
            }
        });
        folders
    }

    pub fn follow(&self, app: &App, view: &MachineView) {
        let shares = view.machine.config.supports_guest_tools();
        if shares != (self.menu.n_items() > 0) {
            self.menu.remove_all();
            if shares {
                let items = gio::Menu::new();
                items.append(Some(gettext("_Enable")), Some("folders.enabled"));
                items.append(Some(gettext("_Edit…")), Some("folders.edit"));
                self.menu
                    .append_submenu(Some(gettext("_File Sharing")), &items);
            }
        }
        let changeable = matches!(view.state.status, Status::Running | Status::Paused)
            && !view.state.ves_ready
            && !app.unavailable(view);
        let config = &view.machine.config.sharing;
        let unsupported = (view.state.tools.as_ref()).is_some_and(|tools| !tools.folders);
        // Sharing that a guest cannot use can still be turned off.
        self.enabled
            .set_enabled(changeable && (!unsupported || config.enabled));
        self.edit.set_enabled(changeable && !unsupported);
        self.enabled.set_state(&config.enabled.to_variant());
        self.config.replace(config.clone());
    }

    fn enable(&self, on: bool) {
        let mut config = self.config.borrow().clone();
        config.enabled = on;
        self.send(config, None);
    }

    fn send(&self, config: Config, done: Option<Box<dyn FnOnce()>>) {
        let (Some(app), Some(window)) = (self.app.upgrade(), self.window.upgrade()) else {
            return;
        };
        let id = self.id;
        glib::spawn_future_local(async move {
            let result = app.ask(Request::Sharing { id, config }).await;
            // The manager announces no change of configuration.
            app.state_changed();
            match result {
                Ok(_) => done.into_iter().for_each(|done| done()),
                Err(error) => app.library.alert_over(&window, &error),
            }
        });
    }

    /// The shared items in a dialog over the console, sent when saved.
    fn open(self: &Rc<Self>) {
        let list = List::new(self.config.borrow().entries.clone());
        let page = adw::PreferencesPage::new();
        page.add(&list.group);
        let cancel = gtk::Button::builder()
            .label(gettext("_Cancel"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        let save = gtk::Button::builder()
            .label(gettext("_Save"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .build();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header.pack_start(&cancel);
        header.pack_end(&save);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&page));
        let dialog = adw::Dialog::builder()
            .title(gettext("File Sharing"))
            .content_width(480)
            .content_height(420)
            .child(&view)
            .build();
        let target = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = target.upgrade() {
                dialog.close();
            }
        });
        let (this, target) = (Rc::clone(self), dialog.downgrade());
        save.connect_clicked(move |_| {
            let mut config = this.config.borrow().clone();
            config.entries = list.entries.borrow().clone();
            let target = target.clone();
            this.send(
                config,
                Some(Box::new(move || {
                    if let Some(dialog) = target.upgrade() {
                        dialog.close();
                    }
                })),
            );
        });
        dialog.present(self.window.upgrade().as_ref());
    }
}

/// The items in the dialog, as the user changes them.
struct List {
    group: adw::PreferencesGroup,
    entries: RefCell<Vec<Entry>>,
    rows: RefCell<Vec<adw::ActionRow>>,
}

impl List {
    fn new(entries: Vec<Entry>) -> Rc<Self> {
        let list = Rc::new(Self {
            group: adw::PreferencesGroup::new(),
            entries: RefCell::new(entries),
            rows: RefCell::default(),
        });
        list.show();
        list
    }

    fn show(self: &Rc<Self>) {
        for row in self.rows.borrow_mut().drain(..) {
            self.group.remove(&row);
        }
        let entries = self.entries.borrow().clone();
        for (index, entry) in entries.iter().enumerate() {
            let this = Rc::downgrade(self);
            let writable = move |writable| {
                if let Some(this) = this.upgrade() {
                    this.entries.borrow_mut()[index].writable = writable;
                }
            };
            let this = Rc::downgrade(self);
            let remove = move || {
                if let Some(this) = this.upgrade() {
                    this.entries.borrow_mut().remove(index);
                    this.show();
                }
            };
            self.add(sharing::entry_row(entry, writable, remove));
        }
        for kind in sharing::Kind::ALL {
            let this = Rc::downgrade(self);
            self.add(sharing::add_row(kind, move || {
                let Some(this) = this.upgrade() else {
                    return;
                };
                let parent = this.group.root().and_downcast::<gtk::Window>();
                let this = Rc::downgrade(&this);
                sharing::choose(kind, parent, move |items| {
                    if let Some(this) = this.upgrade() {
                        sharing::add(&mut this.entries.borrow_mut(), items);
                        this.show();
                    }
                });
            }));
        }
    }

    fn add(&self, row: adw::ActionRow) {
        self.group.add(&row);
        self.rows.borrow_mut().push(row);
    }
}
