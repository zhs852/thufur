//! External agents: the socket the app serves them on while the user lets
//! them in, which of them uses which machine, and the runs they start,
//! which the app announces.
use crate::{
    app::{App, with},
    i18n::{gettext, gettext_f},
};
use gtk::{gio, glib, prelude::*};
use serde::Deserialize;
use std::{collections::HashSet, fs, os::unix::fs::DirBuilderExt, time::Duration};
use thufur_mcp::access::Access;
use uuid::Uuid;

/// How long an app started for agents stays with nothing to do.
const IDLE: Duration = Duration::from_secs(30);

#[derive(Clone, Default, Deserialize, PartialEq)]
pub struct AgentStatus {
    pub enabled: bool,
    pub connected: Vec<Connection>,
    /// The current runs agents started, which outlast their connections.
    pub started: Vec<Start>,
}

#[derive(Clone, Deserialize, PartialEq)]
pub struct Connection {
    pub id: Uuid,
    pub name: Option<String>,
    pub machines: HashSet<Uuid>,
}

#[derive(Clone, Deserialize, Eq, Hash, PartialEq)]
pub struct Start {
    pub machine: Uuid,
    pub pid: u32,
    pub name: Option<String>,
    pub show: bool,
}

/// An agent's name as the user reads it, quoted when the agent gave one.
pub fn quoted(name: Option<&str>) -> String {
    match name {
        Some(name) => gettext_f("“{name}”", &[("name", name)]),
        None => gettext("Agent").to_owned(),
    }
}

impl App {
    /// Serves agents on the socket unless `access` is never, and keeps the
    /// choice where `thufur-mcp` reads it; a socket that cannot be served
    /// keeps them out.
    pub fn set_agent_access(&self, access: Access) -> Result<(), String> {
        let socket = (access != Access::Never)
            .then(thufur_mcp::socket::agents)
            .map(|socket| socket.ok_or("The runtime folder is unknown."))
            .transpose()?;
        if let Some(folder) = socket.as_ref().and_then(|socket| socket.parent()) {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder)
                .map_err(|e| e.to_string())?;
        }
        let served = self.agents.borrow_mut().set(&self.manager, socket);
        let access = if served.is_ok() {
            access
        } else {
            Access::Never
        };
        self.settings.borrow_mut().set_agent_access(access);
        let saved = self.settings.borrow().save();
        self.state_changed();
        served.and(saved)
    }

    pub fn disconnect_agent(&self, id: Uuid) {
        self.agents.borrow().disconnect(id);
        self.state_changed();
    }

    /// The agent using machine `id`.
    pub fn agent(&self, id: Uuid) -> Option<Connection> {
        let status = self.agent_status.borrow();
        let agent = status.connected.iter().find(|c| c.machines.contains(&id));
        agent.cloned()
    }

    /// The agent using machine `id`, as its state says it.
    pub fn agent_usage(&self, id: Uuid) -> Option<String> {
        let agent = quoted(self.agent(id)?.name.as_deref());
        Some(gettext_f("Used by {agent}", &[("agent", &agent)]))
    }

    /// Reads which agents connect and what they started, and announces a
    /// run an agent started: its console opens when the agent asked, or a
    /// notification tells the user, since a run in the background shows
    /// nowhere they look. Each start is announced once.
    pub fn agents_changed(&self) {
        let status = self.agents.borrow().status(&self.manager);
        let status: AgentStatus = serde_json::from_value(status).unwrap_or_default();
        let changed = *self.agent_status.borrow() != status;
        for start in &status.started {
            if !self.announced.borrow_mut().insert(start.clone()) {
                continue;
            }
            let Some(view) = self.view(start.machine) else {
                continue;
            };
            if start.show {
                let id = start.machine;
                glib::idle_add_local_once(move || with(|app| app.console(id)));
                continue;
            }
            let notification = gio::Notification::new(&view.machine.config.name);
            let agent = quoted(start.name.as_deref());
            notification.set_body(Some(&gettext_f(
                "{agent} started this virtual machine in the background.",
                &[("agent", &agent)],
            )));
            notification.set_default_action_and_target_value(
                "app.show-machine",
                Some(&start.machine.to_string().to_variant()),
            );
            let id = format!("agent/{}/{}", start.machine, start.pid);
            self.application.send_notification(Some(&id), &notification);
        }
        let started: HashSet<_> = status.started.iter().cloned().collect();
        self.announced
            .borrow_mut()
            .retain(|start| started.contains(start));
        if changed {
            self.agent_status.replace(status);
            if let Some(preferences) = self.preferences.borrow().as_ref() {
                preferences.show_agents(&self.agent_status.borrow());
            }
        }
    }

    /// Quits an app that `thufur-mcp` started without a window once no
    /// agent is connected and no machine runs for a while, since nothing
    /// shows the user that it is there.
    pub fn leave_when_idle(&self) {
        if !self.background.get() || self.busy() || self.leaving.borrow().is_some() {
            return;
        }
        let source = glib::timeout_add_local_once(IDLE, || {
            with(|app| {
                app.leaving.replace(None);
                if app.background.get() && !app.busy() {
                    app.application.quit();
                }
            });
        });
        self.leaving.replace(Some(source));
    }

    fn busy(&self) -> bool {
        !self.agent_status.borrow().connected.is_empty()
            || (self.manager.views().iter()).any(|view| view.state.status.active())
    }
}
