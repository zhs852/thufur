//! Keep unknown keys because the helper shares this settings file.
use crate::i18n::tr;
use serde_json::{Map, Value};
use std::{fs, path::PathBuf};
use thufur_mcp::access::Access;
use uuid::Uuid;

const PHYSICAL_RESOLUTION: &str = "usePhysicalResolution";
const DEFAULT_LOCATION: &str = "defaultLocation";
const AGENT_ACCESS: &str = "agentAccess";
const SELECTED_MACHINE: &str = "selectedMachine";
const MACHINE_ORDER: &str = "machineOrder";

#[derive(Default)]
pub struct Settings(Map<String, Value>);

impl Settings {
    pub fn load() -> Self {
        let file = thufur_mcp::package::settings().and_then(|path| fs::read(path).ok());
        Self(
            file.and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default(),
        )
    }

    pub fn physical_resolution(&self) -> bool {
        (self.0.get(PHYSICAL_RESOLUTION).and_then(Value::as_bool)).unwrap_or(true)
    }

    pub fn set_physical_resolution(&mut self, physical: bool) {
        self.0.insert(PHYSICAL_RESOLUTION.into(), physical.into());
    }

    pub fn default_location(&self) -> Option<PathBuf> {
        self.0.get(DEFAULT_LOCATION)?.as_str().map(PathBuf::from)
    }

    pub fn set_default_location(&mut self, path: Option<PathBuf>) {
        if let Some(path) = path {
            self.0.insert(
                DEFAULT_LOCATION.into(),
                path.to_string_lossy().into_owned().into(),
            );
        } else {
            self.0.remove(DEFAULT_LOCATION);
        }
    }

    pub fn agent_access(&self) -> Access {
        Access::parse(self.0.get(AGENT_ACCESS).and_then(Value::as_str))
    }

    pub fn set_agent_access(&mut self, access: Access) {
        self.0.insert(AGENT_ACCESS.into(), access.name().into());
    }

    pub fn selected_machine(&self) -> Option<Uuid> {
        Uuid::parse_str(self.0.get(SELECTED_MACHINE)?.as_str()?).ok()
    }

    pub fn set_selected_machine(&mut self, id: Uuid) {
        self.0
            .insert(SELECTED_MACHINE.into(), id.to_string().into());
    }

    /// Unlisted machines follow in name order.
    pub fn machine_order(&self) -> Vec<Uuid> {
        let order = self.0.get(MACHINE_ORDER).and_then(Value::as_array);
        (order.into_iter().flatten())
            .filter_map(|id| Uuid::parse_str(id.as_str()?).ok())
            .collect()
    }

    pub fn set_machine_order(&mut self, order: &[Uuid]) {
        let order: Vec<_> = order.iter().map(Uuid::to_string).collect();
        self.0.insert(MACHINE_ORDER.into(), order.into());
    }

    /// Replace atomically because the helper reads the same file.
    pub fn save(&self) -> Result<(), String> {
        let path = thufur_mcp::package::settings().ok_or(tr("DataFolderUnknown"))?;
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec_pretty(&self.0).map_err(|e| e.to_string())?;
        thufur_platform::replace_file(&path, &bytes).map_err(|e| e.to_string())
    }
}
