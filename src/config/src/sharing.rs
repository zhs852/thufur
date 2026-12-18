//! File sharing's configuration: the host items a machine shares with its
//! guest through Thufur Tools.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Entry {
    pub path: PathBuf,
    pub writable: bool,
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.entries.len() > 512 {
            return Err("Share at most 512 top-level items.".into());
        }
        let mut names = BTreeSet::new();
        for entry in &self.entries {
            let name = entry
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if !entry.path.is_absolute() || !valid_name(name) || !names.insert(name_key(name)) {
                return Err(
                    "Shared items need absolute paths and unique, valid Windows file names.".into(),
                );
            }
        }
        for (index, entry) in self.entries.iter().enumerate() {
            if self.entries[..index].iter().any(|other| {
                entry.path.starts_with(&other.path) || other.path.starts_with(&entry.path)
            }) {
                return Err("Shared items must not overlap.".into());
            }
        }
        Ok(())
    }
}

pub fn name_key(name: &str) -> String {
    name.nfc().flat_map(char::to_uppercase).collect()
}

pub use thufur_platform::valid_name;
