//! When the app lets external agents in: its setting, which the helper
//! reads to open the app for an agent, report that the app is closed, or
//! refuse.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Access {
    Always,
    WhileOpen,
    #[default]
    Never,
}

impl Access {
    /// The setting's stored value, which the macOS app's defaults share.
    pub fn name(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::WhileOpen => "whileOpen",
            Self::Never => "never",
        }
    }

    /// The access the app's settings file stores: a JSON object whose
    /// `agentAccess` the helper reads.
    pub fn stored(settings: Option<std::path::PathBuf>) -> Self {
        let settings = settings.and_then(|path| std::fs::read(path).ok());
        let settings =
            settings.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        Self::parse(settings.as_ref().and_then(|s| s["agentAccess"].as_str()))
    }

    /// The access a stored value names; anything else keeps agents out.
    pub fn parse(name: Option<&str>) -> Self {
        match name {
            Some("always") => Self::Always,
            Some("whileOpen") => Self::WhileOpen,
            _ => Self::Never,
        }
    }
}
