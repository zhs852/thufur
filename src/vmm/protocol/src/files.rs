//! Paths are relative and `/`-separated; `""` names the shared folder root
//! (valid only for [`FileRequest::List`]).
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Without a session, the shared folder is empty.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SharedFolder {
    pub session: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FileRelay {
    Request {
        id: u32,
        request: FileRequest,
    },
    Answer {
        id: u32,
        answer: Result<FileReply, FileError>,
    },
}

pub const MAX_FILE_BYTES: u32 = 256 << 10;
pub const MAX_ENTRIES: usize = 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FileRequest {
    Stat(String),
    /// A directory's entries, sorted by name, from the `from`th on.
    List {
        path: String,
        from: u32,
    },
    Read {
        path: String,
        offset: u64,
        length: u32,
    },
    Write {
        path: String,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// Makes an empty file, or with `exclusive` false opens what is there.
    Create {
        path: String,
        exclusive: bool,
    },
    Resize {
        path: String,
        size: u64,
    },
    /// `modified` is nanoseconds since the Unix epoch.
    Touch {
        path: String,
        modified: u64,
    },
    MakeDirectory(String),
    Remove(String),
    RemoveDirectory(String),
    /// Renames within one item; `replace` lets it take the place of a file
    /// or empty directory at `to`, as POSIX renames do.
    Rename {
        from: String,
        to: String,
        replace: bool,
    },
    Usage(String),
    Sync(String),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FileReply {
    Done,
    Entry(FileEntry),
    Entries { entries: Vec<FileEntry>, more: bool },
    Bytes(Vec<u8>),
    Usage(FileUsage),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileEntry {
    /// Basename only.
    pub name: String,
    pub directory: bool,
    pub size: u64,
    /// Nanoseconds since the Unix epoch.
    pub modified: u64,
    /// The host's permission bits, without those for writing under a
    /// read-only item.
    pub mode: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileUsage {
    pub blocks: u64,
    pub free: u64,
    pub available: u64,
    pub block_size: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FileError {
    NotFound,
    Exists,
    ReadOnly,
    NotEmpty,
    NotDirectory,
    IsDirectory,
    Invalid,
    NoSpace,
    Failed,
}
