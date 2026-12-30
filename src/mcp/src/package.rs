use std::path::PathBuf;
use thufur_platform::package_family;

pub fn settings() -> Option<PathBuf> {
    Some(folder()?.join("settings.json"))
}

pub fn agents() -> Option<PathBuf> {
    Some(folder()?.join("agents.sock"))
}

/// Packaged apps cannot expose sockets under `%LOCALAPPDATA%` due to Windows
/// redirection, so they use the package folder instead.
pub fn folder() -> Option<PathBuf> {
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    Some(match package_family() {
        Some(family) => data.join("Packages").join(family).join("LocalState"),
        None => data.join("Thufur"),
    })
}
