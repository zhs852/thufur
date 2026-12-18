//! The shared folder by path, as the virtio-fs device asks for it: the same
//! items and the same limits as the agent's transfers, with files written in
//! place, since the guest's kernel writes them piece by piece.
use crate::folders::Server;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, File, Metadata},
    io,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};
use thufur_guest_protocol::{message::FolderAnswer, tree};
use thufur_platform::FileExt;
use thufur_vmm_protocol::{
    FileEntry, FileError, FileReply, FileRequest, FileUsage, MAX_ENTRIES, MAX_FILE_BYTES,
};

type Answer = Result<FileReply, FileError>;

fn failed(error: &io::Error) -> FileError {
    use io::ErrorKind::*;
    match error.kind() {
        NotFound => FileError::NotFound,
        AlreadyExists => FileError::Exists,
        PermissionDenied | ReadOnlyFilesystem => FileError::ReadOnly,
        DirectoryNotEmpty => FileError::NotEmpty,
        NotADirectory => FileError::NotDirectory,
        IsADirectory => FileError::IsDirectory,
        InvalidInput | InvalidFilename => FileError::Invalid,
        StorageFull | QuotaExceeded | FileTooLarge => FileError::NoSpace,
        _ => FileError::Failed,
    }
}

fn refused(answer: FolderAnswer) -> FileError {
    match answer {
        FolderAnswer::NotFound => FileError::NotFound,
        FolderAnswer::ReadOnly => FileError::ReadOnly,
        FolderAnswer::Exists => FileError::Exists,
        _ => FileError::Failed,
    }
}

/// A file or directory's entry; links and other kinds are not there.
fn entry(name: &str, metadata: &Metadata, writable: bool) -> Result<FileEntry, FileError> {
    if thufur_platform::linked(metadata) || (!metadata.is_dir() && !metadata.is_file()) {
        return Err(FileError::NotFound);
    }
    let modified = metadata.modified().ok();
    let since = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    #[cfg(windows)]
    let mut mode = if metadata.is_dir() { 0o777 } else { 0o666 };
    #[cfg(unix)]
    let mut mode = (metadata.permissions().mode() & 0o777) as u16;
    if !writable || metadata.permissions().readonly() {
        mode &= !0o222;
    }
    Ok(FileEntry {
        name: name.to_owned(),
        directory: metadata.is_dir(),
        size: if metadata.is_file() {
            metadata.len()
        } else {
            0
        },
        modified: since.map_or(0, |since| since.as_nanos() as u64),
        mode,
    })
}

#[cfg(unix)]
fn usage(path: &Path) -> io::Result<FileUsage> {
    let usage = rustix::fs::statvfs(path)?;
    Ok(FileUsage {
        blocks: usage.f_blocks,
        free: usage.f_bfree,
        available: usage.f_bavail,
        block_size: u32::try_from(usage.f_frsize).unwrap_or(4096),
    })
}

#[cfg(windows)]
fn usage(path: &Path) -> io::Result<FileUsage> {
    let usage = thufur_platform::disk_space(path)?;
    Ok(FileUsage {
        blocks: usage.ActualTotalAllocationUnits,
        free: usage.ActualAvailableAllocationUnits,
        available: usage.CallerAvailableAllocationUnits,
        block_size: usage.SectorsPerAllocationUnit * usage.BytesPerSector,
    })
}

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl Server {
    /// Answers one of the device's requests.
    pub fn file(&self, request: FileRequest) -> Answer {
        match request {
            FileRequest::Stat(path) => self.stat(&path).map(FileReply::Entry),
            FileRequest::List { path, from } => self.entries(&path, from as usize),
            FileRequest::Read {
                path,
                offset,
                length,
            } => {
                let (_, host) = self.resolve(&path).map_err(refused)?;
                let file = self.regular(&host, false)?;
                let mut bytes = vec![0; length.min(MAX_FILE_BYTES) as usize];
                let mut read = 0;
                while read < bytes.len() {
                    match file.read_at(&mut bytes[read..], offset + read as u64) {
                        Ok(0) => break,
                        Ok(count) => read += count,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(failed(&error)),
                    }
                }
                bytes.truncate(read);
                Ok(FileReply::Bytes(bytes))
            }
            FileRequest::Write {
                path,
                offset,
                bytes,
            } => {
                let file = self.content(&path)?;
                file.write_all_at(&bytes, offset).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::Create { path, exclusive } => {
                let (_, host) = self.writable(&path).map_err(refused)?;
                let mut options = File::options();
                match exclusive {
                    true => options.write(true).create_new(true),
                    false => options.write(true).create(true),
                };
                options.open(&host).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::Resize { path, size } => {
                let file = self.content(&path)?;
                file.set_len(size).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::Touch { path, modified } => {
                let (item, host) = self.resolve(&path).map_err(refused)?;
                if !item.writable {
                    return Err(FileError::ReadOnly);
                }
                let time = UNIX_EPOCH + Duration::from_nanos(modified);
                thufur_platform::touch(&host, time).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::MakeDirectory(path) => {
                let (_, host) = self.writable(&path).map_err(refused)?;
                fs::create_dir(host).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::Remove(path) => {
                let (_, host) = self.writable(&path).map_err(refused)?;
                if fs::symlink_metadata(&host).is_ok_and(|m| m.is_dir()) {
                    return Err(FileError::IsDirectory);
                }
                fs::remove_file(host).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::RemoveDirectory(path) => {
                let (_, host) = self.writable(&path).map_err(refused)?;
                fs::remove_dir(host).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::Rename { from, to, replace } => {
                let (item, source) = self.writable(&from).map_err(refused)?;
                let (other, target) = self.writable(&to).map_err(refused)?;
                if other.name != item.name {
                    return Err(FileError::ReadOnly);
                }
                if !replace && fs::symlink_metadata(&target).is_ok() {
                    return Err(FileError::Exists);
                }
                fs::rename(source, target).map_err(|e| failed(&e))?;
                Ok(FileReply::Done)
            }
            FileRequest::Usage(path) => {
                let host = match path.as_str() {
                    "" => self.first().ok_or(FileError::NotFound)?,
                    path => self.resolve(path).map_err(refused)?.1,
                };
                usage(&host).map(FileReply::Usage).map_err(|e| failed(&e))
            }
            FileRequest::Sync(path) => {
                let (item, host) = self.resolve(&path).map_err(refused)?;
                // Windows flushes only through a handle that can write.
                let file = self.regular(&host, item.writable && cfg!(windows))?;
                if item.writable {
                    file.sync_all().map_err(|e| failed(&e))?;
                }
                Ok(FileReply::Done)
            }
        }
    }

    fn stat(&self, path: &str) -> Result<FileEntry, FileError> {
        let (item, host) = self.resolve(path).map_err(refused)?;
        let metadata = fs::symlink_metadata(host).map_err(|e| failed(&e))?;
        entry(last(path), &metadata, item.writable)
    }

    /// Opens a file and nothing else: a FIFO would wait for a writer.
    fn regular(&self, host: &Path, write: bool) -> Result<File, FileError> {
        match fs::symlink_metadata(host) {
            Ok(metadata) if metadata.is_dir() => return Err(FileError::IsDirectory),
            Ok(metadata) if !metadata.is_file() => return Err(FileError::NotFound),
            Ok(_) => {}
            Err(error) => return Err(failed(&error)),
        }
        File::options()
            .read(!write)
            .write(write)
            .open(host)
            .map_err(|e| failed(&e))
    }

    /// A file whose content the guest may change: one under a writable
    /// item, or a writable item that is itself a file.
    fn content(&self, path: &str) -> Result<File, FileError> {
        let (item, host) = self.resolve(path).map_err(refused)?;
        if !item.writable {
            return Err(FileError::ReadOnly);
        }
        self.regular(&host, true)
    }

    fn entries(&self, path: &str, from: usize) -> Answer {
        let mut entries: Vec<FileEntry> = if path.is_empty() {
            (self.shared().into_iter())
                .filter_map(|shared| self.stat(&shared.name).ok())
                .collect()
        } else {
            let (item, host) = self.resolve(path).map_err(refused)?;
            let mut entries: Vec<FileEntry> = fs::read_dir(host)
                .map_err(|e| failed(&e))?
                .filter_map(Result::ok)
                .filter_map(|child| {
                    let name = child.file_name().into_string().ok()?;
                    let hidden = name.starts_with('.') && name.contains(".thufur-");
                    if !tree::name(&name) || hidden {
                        return None;
                    }
                    let metadata = fs::symlink_metadata(child.path()).ok()?;
                    entry(&name, &metadata, item.writable).ok()
                })
                .collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            entries
        };
        let more = entries.len() > from + MAX_ENTRIES;
        entries.truncate(from + MAX_ENTRIES);
        let entries = entries.split_off(from.min(entries.len()));
        Ok(FileReply::Entries { entries, more })
    }
}
