//! Postcard-encoded file tree listings: relative `/`-separated UTF-8 paths with
//! each directory before its contents. Traversal is rejected here; host-reserved
//! names are each receiver's responsibility.
use crate::Error;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_ENTRIES: usize = 1 << 20;
pub const MAX_PATH: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Kind {
    File,
    Directory,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
    /// A file's length; zero for a directory.
    pub size: u64,
    /// Milliseconds since the Unix epoch, when the sender knows them.
    pub modified: Option<u64>,
}

pub fn name(name: &str) -> bool {
    relative(name) && !name.contains('/')
}

pub fn relative(path: &str) -> bool {
    path.len() <= MAX_PATH
        && !path.is_empty()
        && !path
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':'))
        && path
            .split('/')
            .all(|component| !matches!(component, "" | "." | ".."))
}

pub fn validate(entries: &[Entry]) -> Result<(), Error> {
    if entries.len() > MAX_ENTRIES {
        return Err(Error::Limit);
    }
    let mut directories = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for entry in entries {
        if !relative(&entry.path) {
            return Err(Error::Malformed);
        }
        if let Some((parent, _)) = entry.path.rsplit_once('/')
            && !directories.contains(parent)
        {
            return Err(Error::Malformed);
        }
        if entry.kind == Kind::Directory {
            if entry.size != 0 {
                return Err(Error::Malformed);
            }
            directories.insert(entry.path.as_str());
        }
        if !seen.insert(entry.path.as_str()) {
            return Err(Error::Malformed);
        }
    }
    Ok(())
}

pub fn encode(entries: &[Entry]) -> Result<Vec<u8>, Error> {
    validate(entries)?;
    postcard::to_allocvec(entries).map_err(|_| Error::Malformed)
}

pub fn decode(bytes: &[u8]) -> Result<Vec<Entry>, Error> {
    let entries: Vec<Entry> = match postcard::take_from_bytes(bytes) {
        Ok((entries, [])) => entries,
        _ => return Err(Error::Malformed),
    };
    validate(&entries)?;
    Ok(entries)
}

pub fn summary(entries: &[Entry]) -> crate::message::Tree {
    crate::message::Tree {
        entries: entries.len() as u32,
        bytes: entries.iter().map(|entry| entry.size).sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, kind: Kind) -> Entry {
        Entry {
            path: path.into(),
            kind,
            size: if kind == Kind::File { 3 } else { 0 },
            modified: None,
        }
    }

    #[test]
    fn listings_round_trip_and_traversal_is_refused() {
        let tree = vec![
            entry("folder", Kind::Directory),
            entry("folder/a.txt", Kind::File),
            entry("b.txt", Kind::File),
        ];
        assert_eq!(decode(&encode(&tree).unwrap()).unwrap(), tree);
        for bad in [
            "../x",
            "a/../../x",
            "/x",
            "a//b",
            "C:x",
            "a\\b",
            "",
            "a/./b",
        ] {
            assert_eq!(
                validate(&[entry(bad, Kind::File)]),
                Err(Error::Malformed),
                "{bad}"
            );
        }
        assert!(validate(&[entry("d/x", Kind::File)]).is_err());
        assert!(validate(&[entry("x", Kind::File), entry("x", Kind::File)]).is_err());
    }
}
