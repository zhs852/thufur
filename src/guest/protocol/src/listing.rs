use crate::tree::{self, Entry, Kind, MAX_ENTRIES, MAX_PATH};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(Default)]
pub struct Listing {
    pub entries: Vec<Entry>,
    sources: Vec<PathBuf>,
}

impl Listing {
    /// Skips symlinks, special files, and names the protocol cannot represent.
    pub fn walk(paths: &[PathBuf]) -> io::Result<Self> {
        let mut listing = Self::default();
        let mut tops = HashSet::new();
        for path in paths {
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if component(name) && tops.insert(name.to_owned()) {
                listing.add(path, name.to_owned())?;
            }
        }
        if listing.entries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nothing that can cross",
            ));
        }
        tree::validate(&listing.entries)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "an invalid file tree"))?;
        Ok(listing)
    }

    fn add(&mut self, path: &Path, relative: String) -> io::Result<()> {
        if relative.len() > MAX_PATH || self.entries.len() >= MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "a file tree beyond its bounds",
            ));
        }
        let metadata = fs::symlink_metadata(path)?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_millis() as u64);
        let (kind, size) = match metadata {
            m if m.is_dir() => (Kind::Directory, 0),
            m if m.is_file() => (Kind::File, m.len()),
            _ => return Ok(()),
        };
        self.entries.push(Entry {
            path: relative.clone(),
            kind,
            size,
            modified,
        });
        self.sources.push(path.to_path_buf());
        if kind == Kind::Directory {
            let mut children: Vec<_> = fs::read_dir(path)?.collect::<io::Result<_>>()?;
            children.sort_by_key(fs::DirEntry::file_name);
            for child in children {
                let name = child.file_name();
                if let Some(name) = name.to_str().filter(|name| component(name)) {
                    self.add(&child.path(), format!("{relative}/{name}"))?;
                }
            }
        }
        Ok(())
    }

    pub fn open(&self, index: u32) -> Option<Box<dyn Read + Send>> {
        let index = index as usize;
        if self.entries.get(index)?.kind != Kind::File {
            return None;
        }
        let file = File::open(&self.sources[index]).ok()?;
        Some(Box::new(file))
    }
}

fn component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
}
