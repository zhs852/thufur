//! The app's preferences, in the settings file `thufur-mcp` also reads for
//! the agents' access.
use serde::{Deserialize, Serialize};
use std::fs;
use thufur_mcp::{access::Access, freedesktop};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// The guest's screen takes the monitor's pixels rather than its
    /// logical size.
    pub use_physical_resolution: bool,
    pub smooth_scaling: bool,
    agent_access: Option<String>,
    /// The machines in the order the user gave them; others follow by name.
    pub machine_order: Vec<Uuid>,
    pub selected_machine: Option<Uuid>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            use_physical_resolution: true,
            smooth_scaling: true,
            agent_access: None,
            machine_order: Vec::new(),
            selected_machine: None,
        }
    }
}

impl Settings {
    /// The stored settings; a missing or unreadable file gives defaults.
    pub fn load() -> Self {
        let file = freedesktop::settings().and_then(|path| fs::read(path).ok());
        file.and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn agent_access(&self) -> Access {
        Access::parse(self.agent_access.as_deref())
    }

    pub fn set_agent_access(&mut self, access: Access) {
        self.agent_access = Some(access.name().into());
    }

    /// Replaces the file whole, so the helper never reads half of it.
    pub fn save(&self) -> Result<(), String> {
        let path = freedesktop::settings().ok_or("The settings folder is unknown.")?;
        let folder = path.parent().ok_or("The settings folder is unknown.")?;
        fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        thufur_platform::replace_file(&path, &bytes).map_err(|e| e.to_string())
    }
}
