use crate::i18n::gettext;
use serde::{Deserialize, Serialize};
use std::fs;
use thufur_mcp::{access::Access, freedesktop};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub use_physical_resolution: bool,
    pub smooth_scaling: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_location: Option<std::path::PathBuf>,
    agent_access: Option<String>,
    /// Unlisted machines follow in name order.
    pub machine_order: Vec<Uuid>,
    pub selected_machine: Option<Uuid>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            use_physical_resolution: true,
            smooth_scaling: true,
            default_location: None,
            agent_access: None,
            machine_order: Vec::new(),
            selected_machine: None,
        }
    }
}

impl Settings {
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

    /// Replace atomically because the helper reads the same file.
    pub fn save(&self) -> Result<(), String> {
        let missing = gettext("The settings folder is unknown.");
        let path = freedesktop::settings().ok_or(missing)?;
        let folder = path.parent().ok_or(missing)?;
        fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        thufur_platform::replace_file(&path, &bytes).map_err(|e| e.to_string())
    }
}
