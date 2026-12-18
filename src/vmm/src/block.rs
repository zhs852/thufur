//! Block backends: qcow2 disks and raw images read and written in place,
//! and conversion between the image formats.
pub mod image;
pub mod qcow2;

use crate::host::file;
use qcow2::Qcow2;
use std::{
    fs::{self, File},
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use thufur_platform::FileExt;

/// Opens a qcow2 image, or any other file as raw.
pub fn open(path: &Path, read_only: bool) -> io::Result<Box<dyn Block>> {
    let mut magic = [0; 4];
    let read = File::open(path)?.read_at(&mut magic, 0)?;
    if Qcow2::is_qcow2(&magic[..read]) {
        Ok(Box::new(Qcow2::open(path, read_only)?))
    } else {
        Ok(Box::new(Raw::open(path, read_only)?))
    }
}

pub trait Block: Send + Sync {
    fn size(&self) -> u64;
    fn read_only(&self) -> bool;
    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()>;
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Makes every write so far durable, through the drive's cache.
    fn flush(&self) -> io::Result<()>;

    /// Lets the backend forget `len` bytes at `offset`, which then read as
    /// zero or keep their contents.
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let _ = (offset, len);
        Ok(())
    }

    fn snapshot(&self, name: &str) -> io::Result<()> {
        let _ = name;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the disk image keeps no snapshots",
        ))
    }
}

/// Whether an image holds writes no flush has made durable yet, so that a
/// flush with nothing to add costs nothing: one takes milliseconds, and
/// guests repeat theirs with no write between.
#[derive(Default)]
struct Unflushed(AtomicBool);

impl Unflushed {
    /// Something was written. Called once the write is in the file, or
    /// under the lock a flush takes too.
    fn wrote(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Runs `sync` if anything was written since the last one that
    /// succeeded. A write that races it marks the image again, so the next
    /// flush covers it.
    fn flush(&self, sync: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if !self.0.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        sync().inspect_err(|_| self.wrote())
    }
}

/// A raw image file, sparse on APFS.
pub struct Raw {
    file: File,
    len: u64,
    read_only: bool,
    unflushed: Unflushed,
}

impl Raw {
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let file = File::options().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            read_only,
            unflushed: Unflushed::default(),
        })
    }
}

impl Block for Raw {
    fn size(&self) -> u64 {
        self.len
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(data, offset)
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // Marked once the bytes are in the file, so that a flush which
        // starts after this returns never misses them.
        let written = self.file.write_all_at(data, offset);
        self.unflushed.wrote();
        written
    }

    fn flush(&self) -> io::Result<()> {
        self.unflushed.flush(|| file::full_sync(&self.file))
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        file::punch(&self.file, offset, len);
        self.unflushed.wrote();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Qcow2,
    /// qcow2 with every cluster that deflating shrinks stored deflated.
    CompressedQcow2,
    Raw,
}

/// Copies `source` into a new image at `path`, leaving out zero ranges: a
/// qcow2 image allocates no cluster for them and a raw image stays sparse.
/// `progress` hears how many of the source's bytes are done.
pub fn convert(
    source: &dyn Block,
    path: &Path,
    format: Format,
    mut progress: impl FnMut(u64),
) -> io::Result<()> {
    const CHUNK: u64 = 1 << 20;
    let size = source.size();
    let layout = qcow2::Layout::default();
    let cluster = 1 << layout.cluster_bits;
    let (qcow2, raw) = if format == Format::Raw {
        file::create_sparse(path)?.set_len(size)?;
        (None, Some(Raw::open(path, false)?))
    } else {
        Qcow2::create(path, size.next_multiple_of(512), layout)?;
        (Some(Qcow2::open(path, false)?), None)
    };
    let destination: &dyn Block = match (&qcow2, &raw) {
        (Some(qcow2), _) => qcow2,
        (_, raw) => raw.as_ref().unwrap(),
    };
    let result = (|| {
        let mut data = vec![0; CHUNK as usize];
        for offset in (0..size).step_by(CHUNK as usize) {
            let chunk = &mut data[..CHUNK.min(size - offset) as usize];
            source.read(offset, chunk)?;
            // Zero clusters within a chunk stay unallocated too.
            for (at, piece) in chunk.chunks(cluster as usize).enumerate() {
                let at = offset + at as u64 * cluster;
                if piece.iter().all(|&byte| byte == 0) {
                    continue;
                }
                if format == Format::CompressedQcow2
                    && piece.len() as u64 == cluster
                    && let Some(qcow2) = &qcow2
                    && qcow2.write_compressed(at / cluster, piece)?
                {
                    continue;
                }
                destination.write(at, piece)?;
            }
            progress(offset + chunk.len() as u64);
        }
        destination.flush()
    })();
    if result.is_err() {
        drop((qcow2, raw));
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_flush_runs_only_after_a_write() {
        let (unflushed, runs) = (Unflushed::default(), Cell::new(0));
        let sync = || {
            runs.set(runs.get() + 1);
            Ok(())
        };
        unflushed.flush(sync).unwrap();
        assert_eq!(runs.get(), 0);
        unflushed.wrote();
        unflushed.flush(sync).unwrap();
        unflushed.flush(sync).unwrap();
        assert_eq!(runs.get(), 1);
        // A flush that fails leaves the writes owed.
        unflushed.wrote();
        let failed = unflushed.flush(|| Err(io::ErrorKind::Other.into()));
        failed.unwrap_err();
        unflushed.flush(sync).unwrap();
        assert_eq!(runs.get(), 2);
    }
}
