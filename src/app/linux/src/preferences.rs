//! The preferences: how consoles scale the guest's screen, and whether
//! external agents may use the app's machines.
use crate::{
    agents::{AgentStatus, quoted},
    app::App,
    i18n::gettext,
};
use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use thufur_mcp::access::Access;

const ACCESS: [Access; 3] = [Access::Always, Access::WhileOpen, Access::Never];

pub struct Preferences {
    dialog: adw::PreferencesDialog,
    access: adw::ComboRow,
    connected: adw::PreferencesGroup,
    rows: RefCell<Vec<adw::ActionRow>>,
    connect: adw::PreferencesGroup,
    /// Set while the dialog shows a setting, which the user did not change.
    showing: Cell<bool>,
    app: Weak<App>,
}

impl App {
    pub fn preferences(self: &Rc<Self>) {
        if let Some(preferences) = self.preferences.borrow().as_ref() {
            preferences.dialog.present(Some(&self.library.parent()));
            return;
        }
        let preferences = Preferences::new(self);
        let app = Rc::downgrade(self);
        preferences.dialog.connect_closed(move |_| {
            if let Some(app) = app.upgrade() {
                app.preferences.replace(None);
            }
        });
        preferences.dialog.present(Some(&self.library.parent()));
        self.preferences.replace(Some(preferences));
    }
}

impl Preferences {
    fn new(app: &Rc<App>) -> Rc<Self> {
        let settings = app.settings.borrow().clone();
        let physical = adw::SwitchRow::builder()
            .title(gettext("Use Physical Resolution"))
            .subtitle(gettext(
                "Give virtual machines the display’s pixels rather than its scaled size",
            ))
            .active(settings.use_physical_resolution)
            .build();
        let smooth = adw::SwitchRow::builder()
            .title(gettext("Smooth Scaling"))
            .active(settings.smooth_scaling)
            .build();
        let scaling = adw::PreferencesGroup::builder()
            .title(gettext("Scaling"))
            .build();
        scaling.add(&physical);
        scaling.add(&smooth);
        let display = adw::PreferencesPage::builder()
            .title(gettext("Display"))
            .icon_name("video-display-symbolic")
            .build();
        display.add(&scaling);

        let labels = [
            gettext("Always"),
            gettext("While Thufur Is Open"),
            gettext("Never"),
        ];
        let access = adw::ComboRow::builder()
            .title(gettext("Allow External Agents"))
            .model(&gtk::StringList::new(&labels))
            .build();
        let protocol = adw::PreferencesGroup::builder()
            .title(gettext("Model Context Protocol"))
            .description(gettext(
                "Control whether external agents can use Thufur through MCP.",
            ))
            .build();
        protocol.add(&access);
        let connected = adw::PreferencesGroup::builder()
            .title(gettext("Connected Agents"))
            .build();
        let copy = gtk::Button::builder()
            .label(gettext("_Copy"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        let prompt = adw::ActionRow::builder()
            .title(gettext("Connect an Agent"))
            .subtitle(gettext(
                "Paste the setup prompt into your agent to connect it.",
            ))
            .build();
        prompt.add_suffix(&copy);
        let connect = adw::PreferencesGroup::new();
        connect.add(&prompt);
        let intelligence = adw::PreferencesPage::builder()
            .title(gettext("Intelligence"))
            .icon_name("network-server-symbolic")
            .build();
        intelligence.add(&protocol);
        intelligence.add(&connected);
        intelligence.add(&connect);

        let dialog = adw::PreferencesDialog::builder()
            .content_height(560)
            .build();
        dialog.add(&display);
        dialog.add(&intelligence);
        let preferences = Rc::new(Self {
            dialog,
            access,
            connected,
            rows: RefCell::default(),
            connect,
            showing: Cell::new(false),
            app: Rc::downgrade(app),
        });

        let weak = Rc::downgrade(app);
        physical.connect_active_notify(move |row| {
            if let Some(app) = weak.upgrade() {
                app.change_settings(|settings| settings.use_physical_resolution = row.is_active());
            }
        });
        let weak = Rc::downgrade(app);
        smooth.connect_active_notify(move |row| {
            if let Some(app) = weak.upgrade() {
                app.change_settings(|settings| settings.smooth_scaling = row.is_active());
            }
        });
        let this = Rc::downgrade(&preferences);
        preferences.access.connect_selected_notify(move |row| {
            if let Some(this) = this.upgrade() {
                this.choose(ACCESS.get(row.selected() as usize).copied());
            }
        });
        let dialog = preferences.dialog.downgrade();
        copy.connect_clicked(move |button| {
            button.clipboard().set_text(&setup_prompt());
            if let Some(dialog) = dialog.upgrade() {
                dialog.add_toast(adw::Toast::new(gettext("Copied")));
            }
        });
        preferences.show_access(app.settings.borrow().agent_access());
        preferences.show_agents(&app.agent_status.borrow());
        preferences
    }

    fn choose(&self, access: Option<Access>) {
        let (Some(access), Some(app)) = (access, self.app.upgrade()) else {
            return;
        };
        if self.showing.get() {
            return;
        }
        if let Err(error) = app.set_agent_access(access) {
            app.library.alert_over(&self.dialog, &error);
        }
        self.show_access(app.settings.borrow().agent_access());
    }

    fn show_access(&self, access: Access) {
        self.showing.set(true);
        let index = ACCESS.iter().position(|&a| a == access).unwrap_or(2);
        self.access.set_selected(index as u32);
        self.showing.set(false);
        self.connect.set_visible(access != Access::Never);
    }

    /// Lists the connected agents, each with the machines it uses and a way
    /// to disconnect it.
    pub fn show_agents(&self, status: &AgentStatus) {
        for row in self.rows.borrow_mut().drain(..) {
            self.connected.remove(&row);
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        for agent in &status.connected {
            let machines: Vec<String> = (agent.machines.iter())
                .filter_map(|&id| app.view(id))
                .map(|view| view.machine.config.name)
                .collect();
            let row = adw::ActionRow::builder()
                .title(quoted(agent.name.as_deref()))
                .subtitle(machines.join(", "))
                .build();
            let disconnect = gtk::Button::builder()
                .label(gettext("_Disconnect"))
                .use_underline(true)
                .valign(gtk::Align::Center)
                .build();
            let (weak, id) = (Rc::downgrade(&app), agent.id);
            disconnect.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.disconnect_agent(id);
                }
            });
            row.add_suffix(&disconnect);
            self.connected.add(&row);
            self.rows.borrow_mut().push(row);
        }
        self.connected.set_visible(!status.connected.is_empty());
    }
}

/// What the user pastes into an agent to add the helper beside the app.
/// In English, since an agent reads it.
fn setup_prompt() -> String {
    let helper = std::env::current_exe()
        .map(|app| app.with_file_name("thufur-mcp").display().to_string())
        .unwrap_or_else(|_| "thufur-mcp".into());
    format!(
        "Add Thufur as a local stdio MCP server named thufur, with the command `{helper}`. \
         Then reconnect or start a new session so its tools load."
    )
}
