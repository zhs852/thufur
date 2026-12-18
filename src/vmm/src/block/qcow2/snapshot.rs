//! qcow2 internal snapshots: the snapshot table, and creating, applying and
//! deleting snapshots. A snapshot keeps a copy of the L1 table and one more
//! reference to every cluster it reaches; the active image then copies a
//! cluster before writing it. Each step reaches the disk before the step that
//! relies on it, so a crash only leaks clusters.
use super::{
    COMPRESSED, COPIED, Cluster, Inner, OFFSET_MASK, Qcow2, be32, be64, invalid, read_table,
};
use crate::host::file;
use std::{
    fs::File,
    io,
    time::{SystemTime, UNIX_EPOCH},
};
use thufur_platform::FileExt;

/// The most snapshots and table bytes an image may have.
const MAX_SNAPSHOTS: u32 = 65536;
const MAX_TABLE: u64 = 64 << 20;
const FIXED: usize = 40;

pub(super) struct Snapshot {
    l1_offset: u64,
    l1_size: u32,
    id: String,
    name: String,
    seconds: u32,
    nanoseconds: u32,
    /// The guest clock in nanoseconds.
    clock: u64,
    /// Bytes of machine state inside the image, which Thufur keeps apart.
    vm_state: u32,
    /// The version 3 extra data: the large machine state size, the disk size
    /// and anything later versions add.
    extra: Vec<u8>,
}

/// A snapshot as the image's snapshot table lists it.
#[derive(Clone, Debug)]
pub struct Info {
    pub id: String,
    pub name: String,
    /// Seconds since the Unix epoch.
    pub date: u32,
    pub clock_ns: u64,
    pub disk_size: Option<u64>,
}

impl Snapshot {
    pub(super) fn info(&self) -> Info {
        Info {
            id: self.id.clone(),
            name: self.name.clone(),
            date: self.seconds,
            clock_ns: self.clock,
            disk_size: self.disk_size(),
        }
    }

    fn disk_size(&self) -> Option<u64> {
        (self.extra.len() >= 16).then(|| be64(&self.extra, 8))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend(self.l1_offset.to_be_bytes());
        out.extend(self.l1_size.to_be_bytes());
        out.extend((self.id.len() as u16).to_be_bytes());
        out.extend((self.name.len() as u16).to_be_bytes());
        out.extend(self.seconds.to_be_bytes());
        out.extend(self.nanoseconds.to_be_bytes());
        out.extend(self.clock.to_be_bytes());
        out.extend(self.vm_state.to_be_bytes());
        out.extend((self.extra.len() as u32).to_be_bytes());
        out.extend(&self.extra);
        out.extend(self.id.as_bytes());
        out.extend(self.name.as_bytes());
        out.resize(start + (out.len() - start).next_multiple_of(8), 0);
    }
}

/// Reads `count` snapshots from the table at `offset`, returning them and
/// the table's length.
pub(super) fn read(file: &File, offset: u64, count: u32) -> io::Result<(Vec<Snapshot>, u64)> {
    if count > MAX_SNAPSHOTS {
        return Err(invalid("too many qcow2 snapshots"));
    }
    let (mut snapshots, mut at) = (Vec::new(), offset);
    for _ in 0..count {
        let mut fixed = [0; FIXED];
        file.read_exact_at(&mut fixed, at)?;
        let id_len = usize::from(u16::from_be_bytes([fixed[12], fixed[13]]));
        let name_len = usize::from(u16::from_be_bytes([fixed[14], fixed[15]]));
        let extra_len = be32(&fixed, 36) as usize;
        let len = FIXED + extra_len + id_len + name_len;
        if at - offset + len as u64 > MAX_TABLE {
            return Err(invalid("the qcow2 snapshot table is too large"));
        }
        let mut rest = vec![0; len - FIXED];
        file.read_exact_at(&mut rest, at + FIXED as u64)?;
        let text = |bytes: &[u8]| {
            String::from_utf8(bytes.to_vec())
                .map_err(|_| invalid("a qcow2 snapshot name is not UTF-8"))
        };
        snapshots.push(Snapshot {
            l1_offset: be64(&fixed, 0),
            l1_size: be32(&fixed, 8),
            id: text(&rest[extra_len..extra_len + id_len])?,
            name: text(&rest[extra_len + id_len..])?,
            seconds: be32(&fixed, 16),
            nanoseconds: be32(&fixed, 20),
            clock: be64(&fixed, 24),
            vm_state: be32(&fixed, 32),
            extra: rest[..extra_len].to_vec(),
        });
        at += (len as u64).next_multiple_of(8);
    }
    Ok((snapshots, at - offset))
}

impl Qcow2 {
    pub fn create_snapshot(&self, name: &str) -> io::Result<()> {
        let mut inner = self.writable()?;
        if name.is_empty() || name.len() > usize::from(u16::MAX) {
            return Err(invalid("a qcow2 snapshot needs a name"));
        }
        if inner.snapshots.iter().any(|snapshot| snapshot.name == name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("the disk already has a snapshot named {name}"),
            ));
        }
        if inner.snapshots.len() as u32 >= MAX_SNAPSHOTS {
            return Err(invalid("too many qcow2 snapshots"));
        }
        self.flush_metadata(&mut inner)?;
        let l1 = inner.l1.clone();
        self.adjust_tree(&mut inner, &l1, 1)?;
        self.recompute_copied(&mut inner)?;
        let clusters = (l1.len() as u64 * 8).div_ceil(self.cluster());
        let l1_offset = if clusters == 0 {
            0
        } else {
            self.allocate_run(&mut inner, clusters)?
        };
        self.store(l1_offset, inner.l1.iter().copied(), true)?;
        // The copy, its references and the tables that now copy on write all
        // reach the disk before the table names the snapshot.
        self.flush_metadata(&mut inner)?;
        let id = inner
            .snapshots
            .iter()
            .filter_map(|snapshot| snapshot.id.parse::<u64>().ok())
            .max()
            .map_or(1, |id| id + 1);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut extra = vec![0; 16];
        extra[8..].copy_from_slice(&inner.size.to_be_bytes());
        inner.snapshots.push(Snapshot {
            l1_offset,
            l1_size: l1.len() as u32,
            id: id.to_string(),
            name: name.into(),
            seconds: now.as_secs() as u32,
            nanoseconds: now.subsec_nanos(),
            clock: 0,
            vm_state: 0,
            extra,
        });
        self.write_snapshots(&mut inner)?;
        file::full_sync(&self.file)
    }

    /// Makes the snapshot `name` the active image, discarding the current
    /// contents; the image takes the snapshot's size.
    pub fn apply_snapshot(&self, name: &str) -> io::Result<()> {
        let mut inner = self.writable()?;
        self.flush_metadata(&mut inner)?;
        let snapshot = Self::find(&inner, name)?;
        let (offset, size) = (snapshot.l1_offset, snapshot.disk_size());
        let l1 = read_table(&self.file, offset, snapshot.l1_size as usize)?;
        let size = size.unwrap_or(inner.size);
        self.adjust_tree(&mut inner, &l1, 1)?;
        let old = std::mem::replace(&mut inner.l1, l1);
        // The snapshot's tree is counted before the active L1 refers to it,
        // and the old tree loses its references only once nothing does.
        self.write_refcounts(&mut inner)?;
        self.place_l1(&mut inner, size)?;
        self.adjust_tree(&mut inner, &old, -1)?;
        self.recompute_copied(&mut inner)?;
        self.flush_metadata(&mut inner)?;
        file::full_sync(&self.file)
    }

    /// Deletes the snapshot `name`, freeing what only it referred to.
    pub fn delete_snapshot(&self, name: &str) -> io::Result<()> {
        let mut inner = self.writable()?;
        self.flush_metadata(&mut inner)?;
        Self::find(&inner, name)?;
        let position = inner
            .snapshots
            .iter()
            .position(|snapshot| snapshot.name == name)
            .unwrap();
        let snapshot = inner.snapshots.remove(position);
        let l1 = read_table(&self.file, snapshot.l1_offset, snapshot.l1_size as usize)?;
        self.write_snapshots(&mut inner)?;
        self.adjust_tree(&mut inner, &l1, -1)?;
        let first = snapshot.l1_offset >> self.cluster_bits;
        for index in first..first + (l1.len() as u64 * 8).div_ceil(self.cluster()) {
            self.unreference(&mut inner, index)?;
        }
        self.recompute_copied(&mut inner)?;
        self.flush_metadata(&mut inner)?;
        file::full_sync(&self.file)
    }

    fn writable(&self) -> io::Result<std::sync::MutexGuard<'_, Inner>> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.unflushed.wrote();
        Ok(self.inner.lock().unwrap())
    }

    fn find<'a>(inner: &'a Inner, name: &str) -> io::Result<&'a Snapshot> {
        inner
            .snapshots
            .iter()
            .find(|snapshot| snapshot.name == name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the disk has no snapshot named {name}"),
                )
            })
    }

    /// Adds `delta`, 1 or -1, to the refcount of every L2 table and data
    /// cluster the L1 table `l1` reaches. A cluster that loses its last
    /// reference is freed, so nothing on disk may still reach it through `l1`.
    fn adjust_tree(&self, inner: &mut Inner, l1: &[u64], delta: i64) -> io::Result<()> {
        let change = |inner: &mut Inner, index: u64| {
            if delta > 0 {
                self.adjust(inner, index, delta)
            } else {
                self.unreference(inner, index)
            }
        };
        for &entry in l1 {
            let l2 = entry & OFFSET_MASK;
            if l2 == 0 {
                continue;
            }
            let entries = self.l2_table(inner, l2)?.entries.clone();
            for slot in entries.chunks(self.stride()) {
                match self.decode(slot[0], slot.get(1).copied().unwrap_or(0))? {
                    Cluster::Plain { host: 0, .. } => {}
                    Cluster::Plain { host, .. } => change(inner, host >> self.cluster_bits)?,
                    Cluster::Compressed { host, len } => {
                        for index in self.compressed_clusters(host, len) {
                            change(inner, index)?;
                        }
                    }
                }
            }
            change(inner, l2 >> self.cluster_bits)?;
        }
        Ok(())
    }

    /// Sets the copied flag of every active L1 and L2 entry whose cluster has
    /// exactly one reference, and clears it elsewhere.
    fn recompute_copied(&self, inner: &mut Inner) -> io::Result<()> {
        for index in 0..inner.l1.len() {
            let l2 = inner.l1[index] & OFFSET_MASK;
            if l2 == 0 {
                continue;
            }
            let owned = self.refcount(inner, l2 >> self.cluster_bits)? == 1;
            let entry = l2 | if owned { COPIED } else { 0 };
            if inner.l1[index] != entry {
                inner.l1[index] = entry;
                inner.l1_dirty = true;
            }
            let mut entries = self.l2_table(inner, l2)?.entries.clone();
            let mut changed = false;
            for slot in entries.chunks_mut(self.stride()) {
                let host = slot[0] & OFFSET_MASK;
                if slot[0] & COMPRESSED != 0 || host == 0 {
                    continue;
                }
                let copied = if self.refcount(inner, host >> self.cluster_bits)? == 1 {
                    slot[0] | COPIED
                } else {
                    slot[0] & !COPIED
                };
                changed |= copied != slot[0];
                slot[0] = copied;
            }
            if changed {
                let table = self.l2_table(inner, l2)?;
                (table.entries, table.dirty) = (entries, true);
            }
        }
        Ok(())
    }

    /// Writes the snapshot table to new clusters, points the header at it and
    /// frees the old table.
    fn write_snapshots(&self, inner: &mut Inner) -> io::Result<()> {
        let mut bytes = Vec::new();
        for snapshot in &inner.snapshots {
            snapshot.encode(&mut bytes);
        }
        let clusters = (bytes.len() as u64).div_ceil(self.cluster());
        let offset = if clusters == 0 {
            0
        } else {
            self.allocate_run(inner, clusters)?
        };
        self.write_refcounts(inner)?;
        self.file.write_all_at(&bytes, offset)?;
        file::barrier(&self.file)?;
        let mut header = [0; 12];
        header[..4].copy_from_slice(&(inner.snapshots.len() as u32).to_be_bytes());
        header[4..].copy_from_slice(&offset.to_be_bytes());
        self.file.write_all_at(&header, 60)?;
        file::barrier(&self.file)?;
        let old = inner.snapshots_offset >> self.cluster_bits;
        inner.released.extend(old..old + inner.snapshots_clusters);
        (inner.snapshots_offset, inner.snapshots_clusters) = (offset, clusters);
        self.flush_metadata(inner)
    }
}
