use crate::{
    app::Shared,
    i18n::{tr, tr_f},
};
use serde::Deserialize;
use thufur_mcp::access::Access;
use uuid::Uuid;

#[derive(Clone, Default, Deserialize, PartialEq)]
pub struct AgentStatus {
    pub connected: Vec<Connection>,
    pub started: Vec<Start>,
}

#[derive(Clone, Deserialize, PartialEq)]
pub struct Connection {
    pub id: Uuid,
    pub name: Option<String>,
    pub machines: Vec<Uuid>,
}

#[derive(Clone, Deserialize, Eq, Hash, PartialEq)]
pub struct Start {
    pub machine: Uuid,
    pub pid: u32,
    pub name: Option<String>,
    pub show: bool,
}

pub fn used_by(agent: &Connection) -> String {
    tr_f("UsedBy", &[("agent", &name(agent.name.as_deref()))])
}

pub fn name(name: Option<&str>) -> String {
    match name {
        Some(name) => tr_f("AgentName", &[("name", name)]),
        None => tr("Agent").to_owned(),
    }
}

impl Shared {
    /// Persists the choice where `thufur-mcp` reads it; keeps agents out if the socket cannot be served.
    pub fn set_agent_access(&self, access: Access) -> Result<(), String> {
        let socket = (access != Access::Never)
            .then(thufur_mcp::socket::agents)
            .map(|socket| socket.ok_or(tr("DataFolderUnknown")))
            .transpose()?;
        let served = self.agents.lock().unwrap().set(&self.manager, socket);
        let access = if served.is_ok() {
            access
        } else {
            Access::Never
        };
        let saved = self.change_settings(|settings| settings.set_agent_access(access));
        served.and(saved)
    }

    pub fn agent_status(&self) -> AgentStatus {
        let status = self.agents.lock().unwrap().status(&self.manager);
        serde_json::from_value(status).unwrap_or_default()
    }

    pub fn agent(&self, id: Uuid) -> Option<Connection> {
        (self.agent_status().connected.into_iter()).find(|agent| agent.machines.contains(&id))
    }

    pub fn disconnect_agent(&self, id: Uuid) {
        self.agents.lock().unwrap().disconnect(id);
        self.notify(false);
    }
}
