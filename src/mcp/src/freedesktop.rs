use std::path::PathBuf;

const ID: &str = "moe.zhs.thufur";

pub fn settings() -> Option<PathBuf> {
    let config = absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".config")))?;
    Some(config.join(ID).join("settings.json"))
}

/// Placed in `XDG_RUNTIME_DIR` so only the user can reach it and session end clears it.
pub fn agents() -> Option<PathBuf> {
    Some(absolute("XDG_RUNTIME_DIR")?.join(ID).join("agents.sock"))
}

fn absolute(variable: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(variable)?);
    path.is_absolute().then_some(path)
}
