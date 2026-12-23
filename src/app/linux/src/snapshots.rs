//! A machine's snapshots, in a dialog over the library or its console: the
//! list, a snapshot of the machine as it is, and what to do with each.
use crate::{
    app::App,
    dialogs::{boxed_list, destructive, form},
    i18n::{gettext, gettext_f},
    model::Operation,
};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use thufur_manager::{Request, SnapshotView, session::Status};
use uuid::Uuid;

pub struct Snapshots {
    app: Weak<App>,
    id: Uuid,
    dialog: adw::Dialog,
    stack: gtk::Stack,
    page: adw::PreferencesPage,
    group: RefCell<adw::PreferencesGroup>,
    create: gio::SimpleAction,
    /// What each row's menu names, with the snapshot as its target.
    restore: gio::SimpleAction,
    rename: gio::SimpleAction,
    delete: gio::SimpleAction,
    listed: RefCell<Vec<SnapshotView>>,
    /// Whether a change was sent, after which the list is read again.
    changing: Cell<bool>,
}

impl Snapshots {
    /// Shows machine `id`'s snapshots over `parent`.
    pub fn present(app: &Rc<App>, id: Uuid, parent: &impl IsA<gtk::Widget>) {
        let Some(view) = app.view(id) else {
            return;
        };
        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("Create Snapshot"))
            .action_name("snapshots.create")
            .build();
        let header = adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new(
                gettext("Snapshots"),
                &view.machine.config.name,
            ))
            .build();
        header.pack_start(&add);
        let empty = adw::StatusPage::builder()
            .icon_name("camera-photo-symbolic")
            .title(gettext("No Snapshots"))
            .child(
                &gtk::Button::builder()
                    .label(gettext("_Create Snapshot…"))
                    .use_underline(true)
                    .action_name("snapshots.create")
                    .halign(gtk::Align::Center)
                    .css_classes(["pill", "suggested-action"])
                    .build(),
            )
            .build();
        let page = adw::PreferencesPage::new();
        let group = adw::PreferencesGroup::new();
        page.add(&group);
        let stack = gtk::Stack::builder().vexpand(true).build();
        stack.add_named(&gtk::Box::default(), Some("loading"));
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&page, Some("list"));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&stack));
        let dialog = adw::Dialog::builder()
            .title(gettext("Snapshots"))
            .content_width(520)
            .content_height(480)
            .child(&toolbar)
            .build();
        let target = Some(glib::VariantTy::STRING);
        let snapshots = Rc::new(Self {
            app: Rc::downgrade(app),
            id,
            dialog,
            stack,
            page,
            group: RefCell::new(group),
            create: gio::SimpleAction::new("create", None),
            restore: gio::SimpleAction::new("restore", target),
            rename: gio::SimpleAction::new("rename", target),
            delete: gio::SimpleAction::new("delete", target),
            listed: RefCell::default(),
            changing: Cell::default(),
        });
        snapshots.connect();
        snapshots.update(app);
        snapshots.load();
        snapshots.dialog.present(Some(parent));
        app.snapshots.replace(Rc::downgrade(&snapshots));
    }

    fn connect(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        let actions: [(&gio::SimpleAction, fn(&Rc<Self>, Uuid)); 4] = [
            (&self.create, |this, _| this.ask_name(None)),
            (&self.restore, Self::confirm_restore),
            (&self.rename, |this, snapshot| this.ask_name(Some(snapshot))),
            (&self.delete, Self::confirm_delete),
        ];
        for (action, run) in actions {
            let this = Rc::downgrade(self);
            action.connect_activate(move |_, target| {
                let snapshot = target
                    .and_then(|target| target.str())
                    .and_then(|target| Uuid::parse_str(target).ok());
                if let Some(this) = this.upgrade() {
                    run(&this, snapshot.unwrap_or_default());
                }
            });
            group.add_action(action);
        }
        self.dialog.insert_action_group("snapshots", Some(&group));
        // The dialog keeps its state while it shows.
        let this = RefCell::new(Some(Rc::clone(self)));
        self.dialog.connect_closed(move |_| drop(this.take()));
    }

    /// Follows the machine: what it takes now.
    pub fn update(self: &Rc<Self>, app: &App) {
        let Some(view) = app.view(self.id) else {
            self.dialog.force_close();
            return;
        };
        let ready = !app.unavailable(&view);
        self.create.set_enabled(ready && view.can_take_snapshot());
        self.restore.set_enabled(ready);
        self.rename.set_enabled(ready);
        self.delete.set_enabled(ready);
        if app.operation(self.id).is_none() && self.changing.take() {
            self.load();
        }
    }

    fn load(self: &Rc<Self>) {
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let Some(app) = this.app.upgrade() else {
                return;
            };
            let listed = app.ask(Request::Snapshots { id: this.id }).await;
            let listed = listed.and_then(|listed| {
                serde_json::from_value::<Vec<SnapshotView>>(listed).map_err(|e| e.to_string())
            });
            match listed {
                Ok(listed) => this.show(listed),
                Err(error) => app.library.alert_over(&this.dialog, &error),
            }
            this.update(&app);
        });
    }

    fn show(&self, listed: Vec<SnapshotView>) {
        let group = adw::PreferencesGroup::new();
        for view in &listed {
            group.add(&row(view));
        }
        self.page.remove(&self.group.replace(group.clone()));
        self.page.add(&group);
        self.stack
            .set_visible_child_name(if listed.is_empty() { "empty" } else { "list" });
        self.listed.replace(listed);
    }

    fn name(&self, snapshot: Uuid) -> Option<String> {
        (self.listed.borrow().iter())
            .find(|view| view.snapshot.id == snapshot)
            .map(|view| view.snapshot.name.clone())
    }

    /// Says what to do first, if the machine as it is cannot take the change.
    fn refused(&self, restoring: bool) -> bool {
        let Some(app) = self.app.upgrade() else {
            return true;
        };
        let obstacle = match app.view(self.id).map(|view| view.state.status) {
            Some(Status::Saved) => gettext("Restore or discard the saved state first."),
            Some(Status::Stopped) => return false,
            _ if restoring => gettext("Shut down the virtual machine before restoring."),
            _ => return false,
        };
        app.library.alert_over(&self.dialog, obstacle);
        true
    }

    /// Sends `request` once `alert` is confirmed.
    fn ask(
        self: &Rc<Self>,
        alert: adw::AlertDialog,
        request: impl FnOnce(Uuid) -> Request + 'static,
    ) {
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            if alert.choose_future(Some(&this.dialog)).await != "confirm" {
                return;
            }
            if let Some(app) = this.app.upgrade() {
                this.changing.set(true);
                app.run(Operation::Snapshots, this.id, request(this.id), |_, _| {});
            }
        });
    }

    /// Asks for the name of a new snapshot, or another one for `snapshot`.
    fn ask_name(self: &Rc<Self>, snapshot: Option<Uuid>) {
        if snapshot.is_none() && self.refused(false) {
            return;
        }
        let (heading, action, name) = if let Some(snapshot) = snapshot {
            let name = self.name(snapshot).unwrap_or_default();
            (gettext("Rename Snapshot"), gettext("_Rename"), name)
        } else {
            let number = (self.listed.borrow().len() + 1).to_string();
            let name = gettext_f("Snapshot {number}", &[("number", &number)]);
            (gettext("Create Snapshot"), gettext("_Create"), name)
        };
        let running = (self.app.upgrade())
            .and_then(|app| app.view(self.id))
            .is_some_and(|view| view.state.status.active());
        let entry = adw::EntryRow::builder()
            .title(gettext("Name"))
            .text(&name)
            .activates_default(true)
            .build();
        let list = boxed_list();
        list.append(&entry);
        let alert = form(heading, &list, action);
        if snapshot.is_none() && running {
            alert.set_body(gettext(
                "Memory isn’t included. Save your work in the virtual machine first.",
            ));
        }
        alert.set_focus(Some(&entry));
        entry.connect_changed({
            let alert = alert.downgrade();
            move |entry| {
                if let Some(alert) = alert.upgrade() {
                    alert.set_response_enabled("confirm", !entry.text().trim().is_empty());
                }
            }
        });
        self.ask(alert, move |id| {
            let name = entry.text().into();
            match snapshot {
                Some(snapshot) => Request::RenameSnapshot { id, snapshot, name },
                None => Request::CreateSnapshot { id, name },
            }
        });
    }

    fn confirm_restore(self: &Rc<Self>, snapshot: Uuid) {
        if self.refused(true) {
            return;
        }
        let name = self.name(snapshot).unwrap_or_default();
        let alert = destructive(
            &gettext_f("Restore “{name}”?", &[("name", &name)]),
            gettext("Changes made since then will be lost."),
            gettext("_Restore"),
        );
        self.ask(alert, move |id| Request::RestoreSnapshot { id, snapshot });
    }

    fn confirm_delete(self: &Rc<Self>, snapshot: Uuid) {
        let name = self.name(snapshot).unwrap_or_default();
        let alert = destructive(
            &gettext_f("Delete “{name}”?", &[("name", &name)]),
            gettext("The snapshot can’t be recovered."),
            gettext("_Delete"),
        );
        self.ask(alert, move |id| Request::DeleteSnapshot { id, snapshot });
    }
}

fn row(view: &SnapshotView) -> adw::ActionRow {
    let snapshot = &view.snapshot;
    let time = i64::try_from(snapshot.created / 1000)
        .ok()
        .and_then(|time| glib::DateTime::from_unix_local(time).ok())
        .and_then(|time| time.format("%x %X").ok());
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&snapshot.name))
        .title_lines(1)
        .subtitle(time.as_deref().unwrap_or_default())
        .build();
    let texture = (view.preview.as_ref()).and_then(|path| gdk::Texture::from_filename(path).ok());
    let picture: gtk::Widget = match texture {
        Some(texture) => gtk::Picture::builder()
            .paintable(&texture)
            .content_fit(gtk::ContentFit::Cover)
            .build()
            .upcast(),
        None => gtk::Image::builder()
            .icon_name("system-shutdown-symbolic")
            .css_classes(["dim-label"])
            .build()
            .upcast(),
    };
    // A clamp keeps the picture from asking for its whole size.
    let frame = adw::Clamp::builder()
        .maximum_size(80)
        .width_request(80)
        .height_request(50)
        .margin_top(6)
        .margin_bottom(6)
        .valign(gtk::Align::Center)
        .overflow(gtk::Overflow::Hidden)
        .css_classes(["snapshot"])
        .child(&picture)
        .build();
    row.add_prefix(&frame);
    let target = snapshot.id.to_string().to_variant();
    let menu = gio::Menu::new();
    for section in [
        &[
            (gettext("_Restore…"), "snapshots.restore"),
            (gettext("Re_name…"), "snapshots.rename"),
        ][..],
        &[(gettext("_Delete…"), "snapshots.delete")],
    ] {
        let items = gio::Menu::new();
        for (label, action) in section {
            let item = gio::MenuItem::new(Some(label), None);
            item.set_action_and_target_value(Some(action), Some(&target));
            items.append_item(&item);
        }
        menu.append_section(None, &items);
    }
    row.add_suffix(
        &gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("More"))
            .menu_model(&menu)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build(),
    );
    row
}
