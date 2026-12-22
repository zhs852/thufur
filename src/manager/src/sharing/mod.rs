//! File sharing: the items a machine shares, which Thufur Tools serve as the
//! guest's shared folder.
use std::{fs, path::Path};
pub use thufur_config::sharing::{Config, Entry};
use thufur_platform::plain_path;

/// Whether an item is missing or out of reach, which a configuration may
/// name until it returns.
fn unavailable(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
    )
}

/// The configuration with each item's path resolved, once validated.
pub(crate) fn canonicalize(mut config: Config) -> Result<Config, String> {
    if config.enabled {
        for entry in &mut config.entries {
            match fs::canonicalize(&entry.path) {
                Ok(path) => entry.path = path,
                Err(error) if unavailable(&error) => {}
                Err(error) => {
                    return Err(format!("{}: {error}", plain_path(&entry.path).display()));
                }
            }
        }
    }
    config.validate()?;
    Ok(config)
}

pub(crate) fn validate_files(config: &Config) -> Result<(), String> {
    let config = canonicalize(config.clone())?;
    if config.enabled {
        for entry in &config.entries {
            fs::metadata(&entry.path)
                .map_err(|e| format!("{}: {e}", plain_path(&entry.path).display()))?;
        }
    }
    Ok(())
}

/// The items Thufur Tools share from `config`, named as they are on the
/// host.
pub(crate) fn folder_items(config: &Config) -> Vec<thufur_guest::folders::Item> {
    if !config.enabled {
        return Vec::new();
    }
    let item = |entry: &Entry| thufur_guest::folders::Item::new(&entry.path, entry.writable);
    config.entries.iter().filter_map(item).collect()
}

pub(crate) fn write_config(package: &Path, sharing: &Config) -> Result<(), String> {
    let mut config = crate::storage::read_config(package)?;
    config.sharing = sharing.clone();
    crate::storage::write_config(package, &config)
}
