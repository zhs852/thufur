//! Where the app keeps its settings and its agent socket on Windows, which
//! depends on whether it runs from a package.
use std::path::PathBuf;
use thufur_platform::package_family;

pub fn settings() -> Option<PathBuf> {
    Some(folder()?.join("settings.json"))
}

pub fn agents() -> Option<PathBuf> {
    Some(folder()?.join("agents.sock"))
}

/// Where the app keeps its data. Windows redirects what a packaged app
/// writes to `%LOCALAPPDATA%`, and no socket there can be reached, so a
/// package uses the folder Windows gives it.
pub fn folder() -> Option<PathBuf> {
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    Some(match package_family() {
        Some(family) => data.join("Packages").join(family).join("LocalState"),
        None => data.join("Thufur"),
    })
}
