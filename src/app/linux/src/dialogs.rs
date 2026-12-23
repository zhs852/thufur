//! What the app asks and tells with: alerts, confirmations,
//! file choosers, and the about dialog.
use crate::{
    app::ID,
    i18n::{gettext, gettext_f},
    library::Library,
    model::Operation,
};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};
use thufur_manager::Resolution;
use uuid::Uuid;

pub fn image_chooser(title: &str, kind: &str, suffixes: &[&str]) -> gtk::FileDialog {
    let images = gtk::FileFilter::new();
    images.set_name(Some(kind));
    for suffix in suffixes {
        images.add_suffix(suffix);
    }
    let all = gtk::FileFilter::new();
    all.set_name(Some(gettext("All Files")));
    all.add_pattern("*");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&images);
    filters.append(&all);
    gtk::FileDialog::builder()
        .title(title)
        .filters(&filters)
        .default_filter(&images)
        .modal(true)
        .build()
}

/// An alert whose `action`, the response `confirm`, loses something.
pub fn destructive(heading: &str, body: &str, action: &str) -> adw::AlertDialog {
    let alert = adw::AlertDialog::new(Some(heading), Some(body));
    alert.add_responses(&[("cancel", gettext("_Cancel")), ("confirm", action)]);
    alert.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    alert.set_default_response(Some("cancel"));
    alert.set_close_response("cancel");
    alert
}

/// An alert that asks for `rows`, with `action` as the response `confirm`.
pub fn form(heading: &str, rows: &gtk::ListBox, action: &str) -> adw::AlertDialog {
    let alert = adw::AlertDialog::new(Some(heading), None);
    alert.set_extra_child(Some(rows));
    alert.add_responses(&[("cancel", gettext("_Cancel")), ("confirm", action)]);
    alert.set_response_appearance("confirm", adw::ResponseAppearance::Suggested);
    alert.set_default_response(Some("confirm"));
    alert
}

/// The rows an alert asks with.
pub fn boxed_list() -> gtk::ListBox {
    gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build()
}

impl Library {
    pub fn alert(&self, error: &str) {
        self.alert_over(&self.parent(), error);
    }

    pub fn alert_over(&self, parent: &impl IsA<gtk::Widget>, error: &str) {
        let alert =
            adw::AlertDialog::new(Some(gettext("Unable to Complete the Action")), Some(error));
        alert.add_response("close", gettext("_Close"));
        alert.present(Some(parent));
    }

    /// The window to ask or tell over: the one the user acted in, a
    /// console's included.
    pub fn parent(&self) -> gtk::Window {
        (self.app.upgrade())
            .and_then(|app| app.application.active_window())
            .unwrap_or_else(|| self.window.clone().upcast())
    }

    /// Asks before an operation that loses what the guest has not saved,
    /// or the machine itself.
    pub fn confirm(&self, operation: Operation, id: Uuid) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let Some(view) = app.view(id) else {
            return;
        };
        let name = [("name", view.machine.config.name.as_str())];
        let (heading, body, action) = match operation {
            Operation::ForceStop => (
                gettext_f("Force Shut Down “{name}”?", &name),
                gettext("Unsaved changes may be lost."),
                gettext("_Force Shut Down"),
            ),
            Operation::Reset => (
                gettext_f("Reset “{name}”?", &name),
                gettext("Unsaved changes may be lost."),
                gettext("_Reset"),
            ),
            Operation::DiscardState => (
                gettext_f("Discard the Saved State of “{name}”?", &name),
                gettext("The virtual machine will start from its disk next time."),
                gettext("_Discard"),
            ),
            Operation::Trash => (
                gettext_f("Move “{name}” to Trash?", &name),
                gettext("The virtual machine and its files will be moved to the trash."),
                gettext("_Move to Trash"),
            ),
            _ => return app.perform(operation, id),
        };
        let alert = destructive(&heading, body, action);
        let parent = self.parent();
        let app = Rc::downgrade(&app);
        alert.connect_response(Some("confirm"), move |_, _| {
            if let Some(app) = app.upgrade() {
                app.perform(operation, id);
            }
        });
        alert.present(Some(&parent));
    }

    /// Asks how to open the package at `path`, whose identity is a machine's
    /// that is not available.
    pub fn resolve(&self, path: PathBuf) {
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let alert = adw::AlertDialog::new(
            Some(&gettext_f(
                "“{name}” Matches an Unavailable Virtual Machine",
                &[("name", &name)],
            )),
            Some(gettext(
                "If you moved the virtual machine here, replace the unavailable one. If this is a copy, keep both. The copy gets an identity of its own.",
            )),
        );
        alert.add_response("cancel", gettext("_Cancel"));
        alert.add_response("copy", gettext("_Keep Both"));
        alert.add_response("replace", gettext("_Replace"));
        alert.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
        alert.set_close_response("cancel");
        let app = self.app.clone();
        alert.connect_response(None, move |_, response| {
            let resolution = match response {
                "copy" => Resolution::Copy,
                "replace" => Resolution::Replace,
                _ => return,
            };
            if let Some(app) = app.upgrade() {
                app.open_package(path.clone(), Some(resolution));
            }
        });
        alert.present(Some(&self.window));
    }

    /// Lets the user choose a machine's package to open where it is.
    pub fn choose_package(&self) {
        let dialog = gtk::FileDialog::builder()
            .title(gettext("Open Virtual Machine"))
            .modal(true)
            .build();
        let app = self.app.clone();
        dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |chosen| {
            if let (Ok(folder), Some(app)) = (chosen, app.upgrade())
                && let Some(path) = folder.path()
            {
                app.open_package(path, None);
            }
        });
    }

    /// Lets the user choose a folder to move machine `id`'s package into.
    pub fn choose_destination(&self, id: Uuid) {
        let dialog = gtk::FileDialog::builder()
            .title(gettext("Select Move Destination"))
            .accept_label(gettext("_Move"))
            .modal(true)
            .build();
        let app = self.app.clone();
        dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |chosen| {
            if let (Ok(folder), Some(app)) = (chosen, app.upgrade())
                && let Some(path) = folder.path()
            {
                app.move_to(id, Some(path));
            }
        });
    }

    pub fn show_in_files(&self, path: &Path) {
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(path)));
        let app = self.app.clone();
        launcher.open_containing_folder(Some(&self.window), gio::Cancellable::NONE, move |done| {
            if let (Err(error), Some(app)) = (done, app.upgrade()) {
                app.library.alert(error.message());
            }
        });
    }

    pub fn about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name("Thufur")
            .application_icon(ID)
            .version(env!("CARGO_PKG_VERSION"))
            .developer_name("Akarin")
            .copyright("© 2026 Akarin")
            .website("https://thufur.zhs.moe")
            .issue_url("https://github.com/zhs852/thufur/issues")
            .license_type(gtk::License::Gpl30)
            .build();
        const POLICY: &str = "thufur:privacy-policy";
        about.add_link(gettext("Privacy Policy"), POLICY);
        let notices = self.app.upgrade().and_then(|app| app.notices.clone());
        let notices = notices.map(gio::File::for_path);
        if let Some(notices) = &notices {
            about.add_link(gettext("Licenses"), &notices.uri());
        }
        about.connect_activate_link(move |about, uri| {
            if uri == POLICY {
                let text = show_text(about, gettext("Privacy Policy"), 280);
                text.buffer()
                    .set_text(include_str!("../../PrivacyPolicy.txt"));
                return true;
            }
            let Some(notices) = notices.clone().filter(|notices| notices.uri() == uri) else {
                return false;
            };
            let text = show_text(about, gettext("Licenses"), 560);
            text.set_monospace(true);
            glib::spawn_future_local(async move {
                if let Ok((bytes, _)) = notices.load_contents_future().await {
                    text.buffer().set_text(&String::from_utf8_lossy(&bytes));
                }
            });
            true
        });
        about.present(Some(&self.window));
    }
}

/// A dialog over `parent` for a text, which the view it returns takes.
fn show_text(parent: &impl IsA<gtk::Widget>, title: &str, height: i32) -> gtk::TextView {
    let text = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(&text)
            .vexpand(true)
            .build(),
    ));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(640)
        .content_height(height)
        .child(&view)
        .build();
    dialog.present(Some(parent));
    text
}
