//! The header bar's button for the agent that uses the machine, which names
//! it and lets the user disconnect it.
use crate::{agents::quoted, app::App, i18n::gettext};
use gtk::prelude::*;
use std::{
    cell::Cell,
    rc::{Rc, Weak},
};
use uuid::Uuid;

pub struct AgentButton {
    pub button: gtk::MenuButton,
    name: gtk::Label,
    machine: Uuid,
    agent: Cell<Option<Uuid>>,
    app: Weak<App>,
}

impl AgentButton {
    pub fn new(app: &Rc<App>, machine: Uuid) -> Rc<Self> {
        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(24)
            .build();
        let disconnect = gtk::Button::builder()
            .label(gettext("_Disconnect"))
            .use_underline(true)
            .build();
        let row = gtk::Box::builder().spacing(18).build();
        row.append(&name);
        row.append(&disconnect);
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .build();
        panel.append(
            &gtk::Label::builder()
                .label(gettext("Connected Agents"))
                .xalign(0.0)
                .css_classes(["heading"])
                .build(),
        );
        panel.append(&row);
        let button = gtk::MenuButton::builder()
            .icon_name("preferences-desktop-remote-desktop-symbolic")
            .tooltip_text(gettext("Connected Agents"))
            .popover(&gtk::Popover::builder().child(&panel).build())
            .visible(false)
            .build();
        let this = Rc::new(Self {
            button,
            name,
            machine,
            agent: Cell::default(),
            app: Rc::downgrade(app),
        });
        let weak = Rc::downgrade(&this);
        disconnect.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade()
                && let (Some(app), Some(agent)) = (this.app.upgrade(), this.agent.get())
            {
                app.disconnect_agent(agent);
            }
        });
        this
    }

    /// Follows the agent, and returns whether another one uses the machine
    /// since.
    pub fn follow(&self, app: &App) -> bool {
        let agent = app.agent(self.machine);
        let now = agent.as_ref().map(|agent| agent.id);
        let before = self.agent.replace(now);
        if let Some(agent) = &agent {
            self.name.set_label(&quoted(agent.name.as_deref()));
        } else {
            self.button.popdown();
        }
        self.button.set_visible(now.is_some());
        now.is_some() && now != before
    }
}
