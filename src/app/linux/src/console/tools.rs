//! The console's Thufur Tools item: the app's image inserted into the
//! machine's optical drive, to install the Tools or bring them up to date.
use super::media::Media;
use crate::{app::App, i18n::gettext, model};
use adw::prelude::*;
use gtk::{gio, glib};
use std::rc::{Rc, Weak};
use thufur_manager::{MachineView, session::Status};

pub struct Tools {
    app: Weak<App>,
    window: glib::WeakRef<adw::ApplicationWindow>,
    media: Weak<Media>,
    /// A section of the console's menu, empty unless the machine takes the
    /// image now and its Tools are missing or old.
    pub menu: gio::Menu,
    /// The `tools` actions its items name.
    pub group: gio::SimpleActionGroup,
}

impl Tools {
    pub fn new(app: &Rc<App>, window: &adw::ApplicationWindow, media: &Rc<Media>) -> Rc<Self> {
        let tools = Rc::new(Self {
            app: Rc::downgrade(app),
            window: window.downgrade(),
            media: Rc::downgrade(media),
            menu: gio::Menu::new(),
            group: gio::SimpleActionGroup::new(),
        });
        let install = gio::SimpleAction::new("install", None);
        let this = Rc::downgrade(&tools);
        install.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.ask();
            }
        });
        let update = gio::SimpleAction::new("update", None);
        let this = Rc::downgrade(&tools);
        update.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.insert();
            }
        });
        tools.group.add_action(&install);
        tools.group.add_action(&update);
        tools
    }

    pub fn follow(&self, app: &App, view: &MachineView) {
        self.menu.remove_all();
        let insertable = app.tools.is_some()
            && view.machine.config.supports_guest_tools()
            && view.state.status == Status::Running
            && !app.unavailable(view)
            && self
                .media
                .upgrade()
                .is_some_and(|media| media.drive().is_some());
        if !insertable {
            return;
        }
        if view.state.tools.is_none() {
            self.menu.append(
                Some(gettext("Install Thufur _Tools…")),
                Some("tools.install"),
            );
        } else if model::tools_need_update(view) {
            self.menu
                .append(Some(gettext("Update Thufur _Tools")), Some("tools.update"));
        }
    }

    fn ask(self: &Rc<Self>) {
        let alert = adw::AlertDialog::new(
            Some(gettext("Install Thufur Tools?")),
            Some(gettext(
                "Thufur Tools work in Windows 8.1 or later and in Linux.",
            )),
        );
        alert.add_response("cancel", gettext("_Cancel"));
        alert.add_response("install", gettext("_Install"));
        alert.set_response_appearance("install", adw::ResponseAppearance::Suggested);
        alert.set_default_response(Some("install"));
        alert.set_close_response("cancel");
        let this = Rc::downgrade(self);
        alert.connect_response(Some("install"), move |_, _| {
            if let Some(this) = this.upgrade() {
                this.insert();
            }
        });
        alert.present(self.window.upgrade().as_ref());
    }

    fn insert(&self) {
        let (Some(app), Some(media)) = (self.app.upgrade(), self.media.upgrade()) else {
            return;
        };
        if let (Some(drive), Some(image)) = (media.drive(), app.tools.clone()) {
            media.change(drive, Some(image));
        }
    }
}
