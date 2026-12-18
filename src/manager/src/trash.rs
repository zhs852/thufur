//! What the user removes goes to the Trash, where they can still recover it.
#[cfg(target_os = "linux")]
mod freedesktop;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use freedesktop::trash;
#[cfg(target_os = "macos")]
use macos::trash;
use std::path::Path;
#[cfg(windows)]
use windows::trash;

/// Moves `path` to the Trash, or deletes it when the manager keeps no Trash.
pub(crate) fn discard(resources: &crate::Resources, path: &Path) -> Result<(), String> {
    if !resources.trash {
        return if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
        .map_err(|e| e.to_string());
    }
    trash(path)
}
