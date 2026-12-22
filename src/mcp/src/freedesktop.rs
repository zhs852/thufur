//! Where the app keeps its settings and its agent socket on a freedesktop
//! host, as the XDG base directories place them.
use std::path::PathBuf;

const ID: &str = "moe.zhs.thufur";

/// The app's settings: a JSON object whose `agentAccess` the helper reads.
pub fn settings() -> Option<PathBuf> {
    let config = absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".config")))?;
    Some(config.join(ID).join("settings.json"))
}

/// The agent socket, in the user's runtime folder, which only they reach
/// and which their session's end clears.
pub fn agents() -> Option<PathBuf> {
    Some(absolute("XDG_RUNTIME_DIR")?.join(ID).join("agents.sock"))
}

fn absolute(variable: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(variable)?);
    path.is_absolute().then_some(path)
}
