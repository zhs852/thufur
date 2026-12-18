//! qcow2 images, from the published format specification: version 3 read and
//! written, version 2 read for import. Reads cover normal, zero, unallocated
//! and zlib-compressed clusters and extended L2 subclusters; writes go in
//! place to clusters the active image owns alone and copy every other cluster
//! to a newly allocated one, so [internal snapshots](snapshot) stay intact.
//! Refcount counts references per L1 tree: a data cluster in an L2 table two
//! trees share counts twice.
//!
//! Metadata is cached and written back on flush in dependency order: new
//! refcounts, then L2 tables and the L1 table, then the refcount decrements
//! of clusters they stopped referencing, each kind ordered before the next
//! refers to it. A crash can leak clusters but never leaves a reference to a
//! free or shared cluster, and a freed cluster is reused, or its storage
//! punched out, only once nothing on disk points to it.
mod snapshot;

use super::{Block, Unflushed};
use crate::host::file;
pub use snapshot::Info as SnapshotInfo;
use snapshot::Snapshot;
use std::{
    collections::{HashMap, hash_map::Entry},
    fs::File,
    io,
    path::Path,
    sync::Mutex,
};
use thufur_platform::FileExt;

const MAGIC: u32 = 0x5146_49fb;
const HEADER_V2: usize = 72;
const HEADER_V3: usize = 104;
/// Incompatible features: the dirty and corrupt bits, which make an image
/// refused, and extended L2 entries, the only one implemented.
const INCOMPATIBLE_DIRTY: u64 = 1 << 0;
const INCOMPATIBLE_CORRUPT: u64 = 1 << 1;
const INCOMPATIBLE_EXTENDED_L2: u64 = 1 << 4;
/// L1 and L2 entries: the cluster is referenced once, so it may be written in
/// place.
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const ZERO: u64 = 1 << 0;
const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
/// The bytes of released clusters a write lets wait for the guest's next
/// flush before it writes the metadata back to free them: a guest that
/// discards and writes without flushing grows the file by at most this
/// much, and one that flushes, as guests do every few seconds, pays for
/// none of the barriers the write-back takes.
const RELEASED_BYTES: u64 = 16 << 20;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn be64(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn read_table(file: &File, offset: u64, count: usize) -> io::Result<Vec<u64>> {
    // A header field sizes the table; allocating one past the file's end
    // before the read fails can abort the process.
    let len = file.metadata()?.len();
    if offset
        .checked_add(count as u64 * 8)
        .is_none_or(|end| end > len)
    {
        return Err(invalid("a qcow2 table lies past the end of the image"));
    }
    let mut bytes = vec![0; count * 8];
    file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes.chunks(8).map(|entry| be64(entry, 0)).collect())
}

/// Subclusters `first..=last` as a bitmap.
fn span(first: u64, last: u64) -> u32 {
    (u64::MAX >> (63 - (last - first)) << first) as u32
}

/// How a new image lays out its clusters.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub cluster_bits: u32,
    /// Extended L2 entries, with 32 subclusters per cluster.
    pub extended: bool,
}

impl Default for Layout {
    /// 64 KiB clusters with 2 KiB subclusters.
    fn default() -> Self {
        Self {
            cluster_bits: 16,
            extended: true,
        }
    }
}

/// Where one guest cluster's data lives.
#[derive(Clone, Copy)]
enum Cluster {
    /// A host cluster, or 0 for none, with the subclusters that hold data
    /// and those that read as zero; a standard L2 entry has one subcluster.
    /// Without a backing file every other subcluster reads as zero too.
    Plain {
        host: u64,
        copied: bool,
        data: u32,
        zero: u32,
    },
    Compressed {
        host: u64,
        len: usize,
    },
}

const UNALLOCATED: Cluster = Cluster::Plain {
    host: 0,
    copied: false,
    data: 0,
    zero: 0,
};

struct Table {
    entries: Vec<u64>,
    dirty: bool,
}

struct Inner {
    size: u64,
    l1: Vec<u64>,
    l1_offset: u64,
    /// The clusters the L1 table occupies, which may exceed its entries.
    l1_clusters: u64,
    l1_dirty: bool,
    /// L2 tables by host offset, loaded on first use and kept.
    l2: HashMap<u64, Table>,
    refcount_table: Vec<u64>,
    refcount_table_offset: u64,
    refcount_table_dirty: bool,
    /// Refcount blocks by host offset, 16-bit entries.
    refcounts: HashMap<u64, Table>,
    /// Clusters to release once the tables that dropped them are on disk.
    released: Vec<u64>,
    /// The first host cluster that may be free.
    free: u64,
    snapshots: Vec<Snapshot>,
    /// Where the snapshot table lives and the clusters it occupies.
    snapshots_offset: u64,
    snapshots_clusters: u64,
    /// The next free byte of the host cluster compressed clusters are being
    /// packed into, or 0.
    packing: u64,
}

pub struct Qcow2 {
    file: File,
    read_only: bool,
    cluster_bits: u32,
    extended: bool,
    inner: Mutex<Inner>,
    /// Whether data or metadata written under `inner` awaits a flush.
    unflushed: Unflushed,
}

pub struct Info {
    pub size: u64,
    /// Host bytes the file occupies.
    pub allocated: u64,
    pub cluster_size: u64,
    pub extended: bool,
    pub snapshots: Vec<SnapshotInfo>,
}

impl Qcow2 {
    pub fn is_qcow2(header: &[u8]) -> bool {
        header.len() >= 4 && be32(header, 0) == MAGIC
    }

    /// Creates an empty version 3 image of `size` bytes, whole sectors: the
    /// header, one refcount table cluster and block, then the L1 table.
    pub fn create(path: &Path, size: u64, layout: Layout) -> io::Result<()> {
        if size == 0 || !size.is_multiple_of(512) {
            return Err(invalid("a qcow2 image holds whole sectors"));
        }
        let bits = layout.cluster_bits;
        if !(9..=21).contains(&bits) || layout.extended && bits < 14 {
            return Err(invalid("unsupported qcow2 cluster size"));
        }
        let cluster = 1u64 << bits;
        let entry = if layout.extended { 16 } else { 8 };
        let l1_size = size.div_ceil(cluster * (cluster / entry));
        let l1_clusters = (l1_size * 8).div_ceil(cluster).max(1);
        let used = 3 + l1_clusters;
        if used > cluster / 2 || l1_size > u64::from(u32::MAX) {
            return Err(invalid("the qcow2 image is too large to create"));
        }
        let mut header = vec![0; HEADER_V3 + 8];
        header[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        header[4..8].copy_from_slice(&3u32.to_be_bytes());
        header[20..24].copy_from_slice(&bits.to_be_bytes());
        header[24..32].copy_from_slice(&size.to_be_bytes());
        header[36..40].copy_from_slice(&(l1_size as u32).to_be_bytes());
        header[40..48].copy_from_slice(&(3 * cluster).to_be_bytes());
        header[48..56].copy_from_slice(&cluster.to_be_bytes());
        header[56..60].copy_from_slice(&1u32.to_be_bytes());
        if layout.extended {
            header[72..80].copy_from_slice(&INCOMPATIBLE_EXTENDED_L2.to_be_bytes());
        }
        header[96..100].copy_from_slice(&4u32.to_be_bytes());
        header[100..104].copy_from_slice(&(HEADER_V3 as u32).to_be_bytes());
        let file = file::create_sparse(path)?;
        file.write_all_at(&header, 0)?;
        file.write_all_at(&(2 * cluster).to_be_bytes(), cluster)?;
        let counts: Vec<u8> = (0..used).flat_map(|_| 1u16.to_be_bytes()).collect();
        file.write_all_at(&counts, 2 * cluster)?;
        file.set_len(used * cluster)?;
        file::full_sync(&file)
    }

    /// Opens an image; version 2 images only for reading.
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let file = File::options().read(true).write(!read_only).open(path)?;
        let mut header = vec![0; HEADER_V3];
        file.read_exact_at(&mut header[..HEADER_V2], 0)?;
        let version = if Self::is_qcow2(&header) {
            be32(&header, 4)
        } else {
            0
        };
        match version {
            3 => file.read_exact_at(&mut header[HEADER_V2..], HEADER_V2 as u64)?,
            2 if read_only => {
                // Version 2 has no feature bits and 16-bit refcounts.
                header[96..100].copy_from_slice(&4u32.to_be_bytes());
            }
            2 => return Err(invalid("qcow2 version 2 images open only for import")),
            _ => return Err(invalid("not a qcow2 image")),
        }
        if be64(&header, 8) != 0 {
            return Err(invalid("qcow2 backing files are not supported"));
        }
        let cluster_bits = be32(&header, 20);
        if !(9..=21).contains(&cluster_bits) {
            return Err(invalid("unsupported qcow2 cluster size"));
        }
        if be32(&header, 32) != 0 {
            return Err(invalid("encrypted qcow2 images are not supported"));
        }
        let incompatible = be64(&header, 72);
        if incompatible & (INCOMPATIBLE_DIRTY | INCOMPATIBLE_CORRUPT) != 0 {
            return Err(invalid("the qcow2 image needs repair"));
        }
        if incompatible & !INCOMPATIBLE_EXTENDED_L2 != 0 {
            return Err(invalid(format!(
                "unsupported qcow2 features {incompatible:#x}"
            )));
        }
        let extended = incompatible & INCOMPATIBLE_EXTENDED_L2 != 0;
        if extended && cluster_bits < 14 {
            return Err(invalid("qcow2 subclusters smaller than 512 bytes"));
        }
        if be32(&header, 96) != 4 {
            return Err(invalid("only 16-bit qcow2 refcounts are supported"));
        }
        let cluster = 1u64 << cluster_bits;
        let l1_size = be32(&header, 36) as usize;
        let l1_offset = be64(&header, 40);
        let refcount_table_offset = be64(&header, 48);
        let refcount_clusters = u64::from(be32(&header, 56));
        let l1 = read_table(&file, l1_offset, l1_size)?;
        let refcount_table = read_table(
            &file,
            refcount_table_offset,
            (refcount_clusters * cluster / 8) as usize,
        )?;
        let (snapshots, snapshots_len) =
            snapshot::read(&file, be64(&header, 64), be32(&header, 60))?;
        let image = Self {
            read_only,
            cluster_bits,
            extended,
            inner: Mutex::new(Inner {
                size: be64(&header, 24),
                l1,
                l1_offset,
                l1_clusters: (l1_size as u64 * 8).div_ceil(cluster),
                l1_dirty: false,
                l2: HashMap::new(),
                refcount_table,
                refcount_table_offset,
                refcount_table_dirty: false,
                refcounts: HashMap::new(),
                released: Vec::new(),
                free: 0,
                snapshots,
                snapshots_offset: be64(&header, 64),
                snapshots_clusters: snapshots_len.div_ceil(cluster),
                packing: 0,
            }),
            file,
            unflushed: Unflushed::default(),
        };
        // A writer clears the autoclear features it does not maintain.
        if !read_only && be64(&header, 88) != 0 {
            image.file.write_all_at(&0u64.to_be_bytes(), 88)?;
        }
        Ok(image)
    }

    pub fn info(&self) -> io::Result<Info> {
        let inner = self.inner.lock().unwrap();
        Ok(Info {
            size: inner.size,
            allocated: file::allocated(&self.file)?,
            cluster_size: self.cluster(),
            extended: self.extended,
            snapshots: inner.snapshots.iter().map(Snapshot::info).collect(),
        })
    }

    /// Grows the image to `size` bytes, moving the L1 table when it outgrows
    /// its clusters.
    pub fn resize(&self, size: u64) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if size < inner.size || !size.is_multiple_of(512) {
            return Err(invalid("a qcow2 image grows only, by whole sectors"));
        }
        self.unflushed.wrote();
        self.flush_metadata(&mut inner)?;
        let entries = size.div_ceil(self.cluster() * self.l2_entries());
        if entries > u64::from(u32::MAX) {
            return Err(invalid("the qcow2 image would be too large"));
        }
        inner.l1.resize(entries as usize, 0);
        self.place_l1(&mut inner, size)?;
        self.flush_metadata(&mut inner)?;
        file::full_sync(&self.file)
    }

    /// Writes the active L1 table and then the header fields that describe
    /// it and the image's size, moving the table to new clusters when it no
    /// longer fits its own.
    fn place_l1(&self, inner: &mut Inner, size: u64) -> io::Result<()> {
        let clusters = (inner.l1.len() as u64 * 8).div_ceil(self.cluster());
        let old = (inner.l1_offset, inner.l1_clusters);
        if clusters > inner.l1_clusters {
            inner.l1_offset = self.allocate_run(inner, clusters)?;
            inner.l1_clusters = clusters;
            self.write_refcounts(inner)?;
        }
        self.store(inner.l1_offset, inner.l1.iter().copied(), true)?;
        inner.l1_dirty = false;
        file::barrier(&self.file)?;
        let mut header = [0; 24];
        header[0..8].copy_from_slice(&size.to_be_bytes());
        header[12..16].copy_from_slice(&(inner.l1.len() as u32).to_be_bytes());
        header[16..24].copy_from_slice(&inner.l1_offset.to_be_bytes());
        self.file.write_all_at(&header, 24)?;
        file::barrier(&self.file)?;
        inner.size = size;
        if inner.l1_offset != old.0 {
            let first = old.0 >> self.cluster_bits;
            inner.released.extend(first..first + old.1);
        }
        Ok(())
    }

    fn cluster(&self) -> u64 {
        1 << self.cluster_bits
    }

    /// 64-bit words per L2 entry.
    fn stride(&self) -> usize {
        if self.extended { 2 } else { 1 }
    }

    fn l2_entries(&self) -> u64 {
        self.cluster() / 8 / self.stride() as u64
    }

    fn subclusters(&self) -> u64 {
        if self.extended { 32 } else { 1 }
    }

    fn subcluster(&self) -> u64 {
        self.cluster() / self.subclusters()
    }

    fn load<'a>(
        &self,
        tables: &'a mut HashMap<u64, Table>,
        offset: u64,
        decode: fn(&[u8]) -> Vec<u64>,
    ) -> io::Result<&'a mut Table> {
        Ok(match tables.entry(offset) {
            Entry::Occupied(table) => table.into_mut(),
            Entry::Vacant(slot) => {
                let mut bytes = vec![0; self.cluster() as usize];
                self.file.read_exact_at(&mut bytes, offset)?;
                slot.insert(Table {
                    entries: decode(&bytes),
                    dirty: false,
                })
            }
        })
    }

    fn l2_table<'a>(&self, inner: &'a mut Inner, offset: u64) -> io::Result<&'a mut Table> {
        self.load(&mut inner.l2, offset, |bytes| {
            bytes.chunks(8).map(|entry| be64(entry, 0)).collect()
        })
    }

    fn refcount_block<'a>(
        &self,
        inner: &'a mut Inner,
        index: u64,
    ) -> io::Result<Option<&'a mut Table>> {
        let per_block = self.cluster() / 2;
        let Some(&offset) = inner.refcount_table.get((index / per_block) as usize) else {
            return Ok(None);
        };
        let offset = offset & OFFSET_MASK;
        if offset == 0 {
            return Ok(None);
        }
        self.load(&mut inner.refcounts, offset, |bytes| {
            bytes
                .chunks(2)
                .map(|entry| u64::from(u16::from_be_bytes([entry[0], entry[1]])))
                .collect()
        })
        .map(Some)
    }

    fn refcount(&self, inner: &mut Inner, index: u64) -> io::Result<u64> {
        let slot = (index % (self.cluster() / 2)) as usize;
        Ok(self
            .refcount_block(inner, index)?
            .map_or(0, |block| block.entries[slot]))
    }

    fn adjust(&self, inner: &mut Inner, index: u64, delta: i64) -> io::Result<()> {
        let slot = (index % (self.cluster() / 2)) as usize;
        let block = self
            .refcount_block(inner, index)?
            .ok_or_else(|| invalid("qcow2 cluster without a refcount block"))?;
        let count = block.entries[slot]
            .checked_add_signed(delta)
            .filter(|&count| count <= u64::from(u16::MAX))
            .ok_or_else(|| invalid("qcow2 refcount out of range"))?;
        block.entries[slot] = count;
        block.dirty = true;
        Ok(())
    }

    /// Drops one reference to host cluster `index`, which nothing on disk
    /// refers to through it any more; a cluster left unreferenced is freed and
    /// its storage punched out.
    fn unreference(&self, inner: &mut Inner, index: u64) -> io::Result<()> {
        self.adjust(inner, index, -1)?;
        if self.refcount(inner, index)? == 0 {
            inner.l2.remove(&(index << self.cluster_bits));
            inner.free = inner.free.min(index);
            file::punch(&self.file, index << self.cluster_bits, self.cluster());
        }
        Ok(())
    }

    /// Whether host cluster `index` is free. A missing refcount block is
    /// created inside the range it covers, counting itself, after growing the
    /// refcount table when the range lies beyond it.
    fn is_free(&self, inner: &mut Inner, index: u64) -> io::Result<bool> {
        let per_block = self.cluster() / 2;
        if self.refcount_block(inner, index)?.is_none() {
            let table = (index / per_block) as usize;
            while table >= inner.refcount_table.len() {
                self.grow_refcount_table(inner)?;
            }
            if self.refcount_block(inner, index)?.is_none() {
                let offset = index * self.cluster();
                inner.refcount_table[table] = offset;
                inner.refcount_table_dirty = true;
                let mut entries = vec![0; per_block as usize];
                entries[(index % per_block) as usize] = 1;
                inner.refcounts.insert(
                    offset,
                    Table {
                        entries,
                        dirty: true,
                    },
                );
            }
        }
        Ok(self.refcount(inner, index)? == 0)
    }

    /// Moves the refcount table to twice its size just past the clusters it
    /// covers, with a new block there counting the table and itself. Blocks
    /// it refers to are written first and the header switches last, so the
    /// old table stays valid until then.
    fn grow_refcount_table(&self, inner: &mut Inner) -> io::Result<()> {
        let cluster = self.cluster();
        let per_block = cluster / 2;
        let slots = inner.refcount_table.len() as u64;
        let clusters = (slots * 2 * 8).div_ceil(cluster).max(1);
        let start = slots * per_block;
        let block = start + clusters;
        if clusters >= per_block {
            return Err(invalid("the qcow2 refcount table is full"));
        }
        let mut counts = vec![0; per_block as usize];
        counts[..=clusters as usize].fill(1);
        self.write_dirty(&mut inner.refcounts, false)?;
        self.store(block * cluster, counts.iter().copied(), false)?;
        let mut table = inner.refcount_table.clone();
        table.resize((clusters * cluster / 8) as usize, 0);
        table[slots as usize] = block * cluster;
        self.store(start * cluster, table.iter().copied(), true)?;
        file::barrier(&self.file)?;
        let mut header = [0; 12];
        header[..8].copy_from_slice(&(start * cluster).to_be_bytes());
        header[8..].copy_from_slice(&(clusters as u32).to_be_bytes());
        self.file.write_all_at(&header, 48)?;
        file::barrier(&self.file)?;
        let old = inner.refcount_table_offset >> self.cluster_bits;
        inner
            .released
            .extend(old..old + (slots * 8).div_ceil(cluster));
        inner.refcounts.insert(
            block * cluster,
            Table {
                entries: counts,
                dirty: false,
            },
        );
        inner.refcount_table = table;
        inner.refcount_table_offset = start * cluster;
        inner.refcount_table_dirty = false;
        Ok(())
    }

    fn allocate(&self, inner: &mut Inner) -> io::Result<u64> {
        self.allocate_run(inner, 1)
    }

    fn allocate_run(&self, inner: &mut Inner, count: u64) -> io::Result<u64> {
        let (mut start, mut index) = (inner.free, inner.free);
        while index < start + count {
            index += 1;
            if !self.is_free(inner, index - 1)? {
                start = index;
            }
        }
        for index in start..start + count {
            self.adjust(inner, index, 1)?;
        }
        if count == 1 || start == inner.free {
            inner.free = start + count;
        }
        Ok(start << self.cluster_bits)
    }

    /// The L2 entry for guest cluster `index`, as a descriptor and, with
    /// extended entries, its subcluster bitmap.
    fn entry(&self, inner: &mut Inner, index: u64) -> io::Result<Cluster> {
        let l1 = (index / self.l2_entries()) as usize;
        let l2_offset = inner.l1.get(l1).copied().unwrap_or(0) & OFFSET_MASK;
        if l2_offset == 0 {
            return Ok(UNALLOCATED);
        }
        let slot = (index % self.l2_entries()) as usize * self.stride();
        let table = &self.l2_table(inner, l2_offset)?.entries;
        let bitmap = if self.extended { table[slot + 1] } else { 0 };
        self.decode(table[slot], bitmap)
    }

    fn decode(&self, entry: u64, bitmap: u64) -> io::Result<Cluster> {
        if entry & COMPRESSED != 0 {
            let bits = 62 - (self.cluster_bits - 8);
            let host = entry & ((1 << bits) - 1);
            let sectors = (entry & !COMPRESSED & !COPIED) >> bits;
            let len = ((sectors + 1) * 512 - (host & 511)) as usize;
            return Ok(Cluster::Compressed { host, len });
        }
        let host = entry & OFFSET_MASK;
        let copied = entry & COPIED != 0;
        let (data, zero) = if self.extended {
            (bitmap as u32, (bitmap >> 32) as u32)
        } else if entry & ZERO != 0 {
            (0, 1)
        } else {
            (u32::from(host != 0), 0)
        };
        if data & zero != 0 || host == 0 && data != 0 {
            return Err(invalid("corrupt qcow2 subcluster bitmap"));
        }
        Ok(Cluster::Plain {
            host,
            copied,
            data,
            zero,
        })
    }

    fn encode(&self, cluster: Cluster) -> (u64, u64) {
        let Cluster::Plain {
            host,
            copied,
            data,
            zero,
        } = cluster
        else {
            let Cluster::Compressed { host, len } = cluster else {
                unreachable!()
            };
            // The sectors after the first that the deflated bytes touch.
            let sectors = ((host & 511) + len as u64 - 1) / 512;
            return (
                COMPRESSED | sectors << (62 - (self.cluster_bits - 8)) | host,
                0,
            );
        };
        let host = host | if copied { COPIED } else { 0 };
        if self.extended {
            (host, u64::from(data) | u64::from(zero) << 32)
        } else if data != 0 {
            (host, 0)
        } else if zero != 0 {
            (host | ZERO, 0)
        } else {
            (0, 0)
        }
    }

    /// Points guest cluster `index` at `cluster`, in an L2 table the active
    /// image owns.
    fn set(&self, inner: &mut Inner, index: u64, cluster: Cluster) -> io::Result<()> {
        let l2 = self.writable_l2(inner, index)?;
        let (entry, bitmap) = self.encode(cluster);
        let slot = (index % self.l2_entries()) as usize * self.stride();
        let table = inner.l2.get_mut(&l2).unwrap();
        table.entries[slot] = entry;
        if self.extended {
            table.entries[slot + 1] = bitmap;
        }
        table.dirty = true;
        Ok(())
    }

    fn read_cluster(&self, cluster: Cluster, within: u64, data: &mut [u8]) -> io::Result<()> {
        match cluster {
            Cluster::Plain {
                host, data: bits, ..
            } => {
                let sub = self.subcluster();
                let mut done = 0;
                // Runs of subclusters that alike hold data or not.
                while done < data.len() {
                    let position = within + done as u64;
                    let present = bits >> (position / sub) & 1 != 0;
                    let mut end = (position / sub + 1) * sub;
                    while end < within + data.len() as u64
                        && (bits >> (end / sub) & 1 != 0) == present
                    {
                        end += sub;
                    }
                    let count = ((end - position) as usize).min(data.len() - done);
                    let piece = &mut data[done..done + count];
                    if present {
                        self.file.read_exact_at(piece, host + position)?;
                    } else {
                        piece.fill(0);
                    }
                    done += count;
                }
                Ok(())
            }
            Cluster::Compressed { host, len } => {
                let mut compressed = vec![0; len];
                // The last compressed cluster may end short of its sectors.
                let read = self.file.read_at(&mut compressed, host)?;
                let plain = miniz_oxide::inflate::decompress_to_vec_with_limit(
                    &compressed[..read],
                    self.cluster() as usize,
                )
                .map_err(|_| invalid("corrupt compressed qcow2 cluster"))?;
                let within = within as usize;
                if plain.len() < within + data.len() {
                    return Err(invalid("short compressed qcow2 cluster"));
                }
                data.copy_from_slice(&plain[within..within + data.len()]);
                Ok(())
            }
        }
    }

    fn compressed_clusters(&self, host: u64, len: usize) -> impl Iterator<Item = u64> {
        let first = host >> self.cluster_bits;
        let last = (host + len as u64 - 1) >> self.cluster_bits;
        first..=last
    }

    fn release(&self, inner: &mut Inner, cluster: Cluster) {
        match cluster {
            Cluster::Plain { host: 0, .. } => {}
            Cluster::Plain { host, .. } => inner.released.push(host >> self.cluster_bits),
            Cluster::Compressed { host, len } => {
                let clusters: Vec<_> = self.compressed_clusters(host, len).collect();
                inner.released.extend(clusters);
            }
        }
    }

    /// The L2 table for guest cluster `index`, owned by the active image
    /// alone, allocating or copying it as needed.
    fn writable_l2(&self, inner: &mut Inner, index: u64) -> io::Result<u64> {
        let l1 = (index / self.l2_entries()) as usize;
        let entry = *inner
            .l1
            .get(l1)
            .ok_or_else(|| invalid("write beyond the qcow2 L1 table"))?;
        if entry & COPIED != 0 {
            return Ok(entry & OFFSET_MASK);
        }
        let old = entry & OFFSET_MASK;
        let entries = if old == 0 {
            vec![0; (self.cluster() / 8) as usize]
        } else {
            self.l2_table(inner, old)?.entries.clone()
        };
        let new = self.allocate(inner)?;
        inner.l2.insert(
            new,
            Table {
                entries,
                dirty: true,
            },
        );
        inner.l1[l1] = new | COPIED;
        inner.l1_dirty = true;
        if old != 0 {
            inner.released.push(old >> self.cluster_bits);
        }
        Ok(new)
    }

    /// Writes `data` at `within` in the guest cluster at `guest`. Subclusters
    /// that held no data read as zero around it.
    fn write_cluster(
        &self,
        inner: &mut Inner,
        guest: u64,
        within: u64,
        data: &[u8],
    ) -> io::Result<()> {
        let index = guest >> self.cluster_bits;
        let cluster = self.entry(inner, index)?;
        let sub = self.subcluster();
        let end = within + data.len() as u64;
        let touched = span(within / sub, (end - 1) / sub);
        if let Cluster::Plain {
            host,
            copied: true,
            data: bits,
            zero,
        } = cluster
            && host != 0
        {
            if touched & !bits == 0 {
                return self.file.write_all_at(data, host + within);
            }
            let start = within / sub * sub;
            let mut region = vec![0; (end.next_multiple_of(sub) - start) as usize];
            self.read_cluster(cluster, start, &mut region)?;
            region[(within - start) as usize..][..data.len()].copy_from_slice(data);
            self.file.write_all_at(&region, host + start)?;
            return self.set(
                inner,
                index,
                Cluster::Plain {
                    host,
                    copied: true,
                    data: bits | touched,
                    zero: zero & !touched,
                },
            );
        }
        let (bits, zero) = match cluster {
            Cluster::Plain { data, zero, .. } => (data | touched, zero & !touched),
            Cluster::Compressed { .. } => (span(0, self.subclusters() - 1), 0),
        };
        // The subclusters from the first to the last that will hold data.
        let first = u64::from(bits.trailing_zeros()) * sub;
        let last = (32 - u64::from(bits.leading_zeros())).min(self.subclusters()) * sub;
        // A write that is all the cluster will hold goes out as it came.
        let merged = if touched == bits && within.is_multiple_of(sub) && end.is_multiple_of(sub) {
            None
        } else {
            let mut contents = vec![0; (last - first) as usize];
            self.read_cluster(cluster, first, &mut contents)?;
            contents[(within - first) as usize..][..data.len()].copy_from_slice(data);
            Some(contents)
        };
        let host = self.allocate(inner)?;
        match &merged {
            Some(contents) => self.file.write_all_at(contents, host + first)?,
            None => self.file.write_all_at(data, host + within)?,
        }
        self.release(inner, cluster);
        self.set(
            inner,
            index,
            Cluster::Plain {
                host,
                copied: true,
                data: bits,
                zero,
            },
        )
    }

    /// Forgets the whole subclusters of the guest cluster at `guest` that
    /// `within..end` covers, releasing the host cluster once none holds data.
    fn discard_cluster(
        &self,
        inner: &mut Inner,
        guest: u64,
        within: u64,
        end: u64,
    ) -> io::Result<()> {
        let sub = self.subcluster();
        let (first, last) = (within.div_ceil(sub), end / sub);
        if first >= last {
            return Ok(());
        }
        let covered = span(first, last - 1);
        let index = guest >> self.cluster_bits;
        let cluster = self.entry(inner, index)?;
        let (host, copied, data, zero) = match cluster {
            Cluster::Plain {
                host,
                copied,
                data,
                zero,
            } => (host, copied, data & !covered, zero & !covered),
            Cluster::Compressed { .. } if covered == span(0, self.subclusters() - 1) => {
                (0, false, 0, 0)
            }
            Cluster::Compressed { .. } => return Ok(()),
        };
        let changed = match cluster {
            Cluster::Plain {
                data: old,
                zero: old_zero,
                ..
            } => old != data || old_zero != zero,
            Cluster::Compressed { .. } => true,
        };
        if !changed {
            return Ok(());
        }
        let replacement = if data == 0 {
            self.release(inner, cluster);
            Cluster::Plain {
                host: 0,
                copied: false,
                data,
                zero,
            }
        } else {
            Cluster::Plain {
                host,
                copied,
                data,
                zero,
            }
        };
        self.set(inner, index, replacement)
    }

    fn pieces(&self, offset: u64, len: u64) -> impl Iterator<Item = (u64, u64, usize, usize)> {
        let cluster = self.cluster();
        let mut done = 0;
        std::iter::from_fn(move || {
            (done < len).then(|| {
                let position = offset + done;
                let within = position % cluster;
                let count = (cluster - within).min(len - done);
                let piece = (position - within, within, done as usize, count as usize);
                done += count;
                piece
            })
        })
    }

    fn store(&self, offset: u64, entries: impl Iterator<Item = u64>, wide: bool) -> io::Result<()> {
        let bytes: Vec<u8> = if wide {
            entries.flat_map(u64::to_be_bytes).collect()
        } else {
            entries
                .flat_map(|count| (count as u16).to_be_bytes())
                .collect()
        };
        self.file.write_all_at(&bytes, offset)
    }

    /// Writes dirty refcount blocks, or with `l2` dirty L2 tables.
    fn write_dirty(&self, tables: &mut HashMap<u64, Table>, l2: bool) -> io::Result<bool> {
        let mut wrote = false;
        for (&offset, table) in tables.iter_mut().filter(|(_, table)| table.dirty) {
            self.store(offset, table.entries.iter().copied(), l2)?;
            (table.dirty, wrote) = (false, true);
        }
        Ok(wrote)
    }

    /// Writes the refcount blocks and table, ordered before whatever comes
    /// next; whether there was any.
    fn write_refcounts(&self, inner: &mut Inner) -> io::Result<bool> {
        let mut wrote = self.write_dirty(&mut inner.refcounts, false)?;
        if inner.refcount_table_dirty {
            self.store(
                inner.refcount_table_offset,
                inner.refcount_table.iter().copied(),
                true,
            )?;
            (inner.refcount_table_dirty, wrote) = (false, true);
        }
        if wrote {
            file::barrier(&self.file)?;
        }
        Ok(wrote)
    }

    /// Writes metadata back, each kind ordered before the next refers to it:
    /// the data copied into new clusters with the refcounts that allocated
    /// them, L2 tables, the L1 table, and last the releases they made possible.
    fn flush_metadata(&self, inner: &mut Inner) -> io::Result<()> {
        let ordered = self.write_refcounts(inner)?;
        if inner.l2.values().any(|table| table.dirty) {
            // Data written in place before a bitmap marks it present.
            if !ordered {
                file::barrier(&self.file)?;
            }
            self.write_dirty(&mut inner.l2, true)?;
            file::barrier(&self.file)?;
        }
        if inner.l1_dirty {
            self.store(inner.l1_offset, inner.l1.iter().copied(), true)?;
            inner.l1_dirty = false;
            file::barrier(&self.file)?;
        }
        // One release per reference: compressed clusters share host clusters.
        for index in std::mem::take(&mut inner.released) {
            self.unreference(inner, index)?;
        }
        self.write_dirty(&mut inner.refcounts, false)?;
        Ok(())
    }
}

impl Qcow2 {
    /// Stores the whole, still unallocated guest cluster `index` deflated,
    /// packed after the previous one, for export; returns false, leaving it
    /// unallocated, when deflating would not save a sector.
    pub fn write_compressed(&self, index: u64, data: &[u8]) -> io::Result<bool> {
        let cluster = self.cluster();
        if data.len() as u64 != cluster {
            return Err(invalid("a compressed write covers one whole cluster"));
        }
        let deflated = miniz_oxide::deflate::compress_to_vec(data, 6);
        if deflated.len() as u64 > cluster - 512 {
            return Ok(false);
        }
        let mut inner = self.inner.lock().unwrap();
        let unallocated = matches!(
            self.entry(&mut inner, index)?,
            Cluster::Plain {
                host: 0,
                data: 0,
                zero: 0,
                ..
            }
        );
        if !unallocated || self.read_only {
            return Err(invalid("compressed writes go only to unallocated clusters"));
        }
        self.unflushed.wrote();
        let len = deflated.len() as u64;
        let host = match inner.packing {
            at if at != 0 && (at + len - 1) >> self.cluster_bits == at >> self.cluster_bits => {
                self.adjust(&mut inner, at >> self.cluster_bits, 1)?;
                at
            }
            _ => self.allocate(&mut inner)?,
        };
        self.file.write_all_at(&deflated, host)?;
        inner.packing = if (host + len).is_multiple_of(cluster) {
            0
        } else {
            host + len
        };
        let len = len as usize;
        self.set(&mut inner, index, Cluster::Compressed { host, len })?;
        Ok(true)
    }
}

impl Block for Qcow2 {
    fn size(&self) -> u64 {
        self.inner.lock().unwrap().size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        for (guest, within, at, count) in self.pieces(offset, data.len() as u64) {
            let cluster = self.entry(&mut inner, guest >> self.cluster_bits)?;
            self.read_cluster(cluster, within, &mut data[at..at + count])?;
        }
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut inner = self.inner.lock().unwrap();
        if offset + data.len() as u64 > inner.size {
            return Err(invalid("write beyond the qcow2 image"));
        }
        self.unflushed.wrote();
        // A released cluster is free for reuse only once the metadata that
        // dropped it is on disk; a guest that discards and writes again
        // without flushing would otherwise grow the file without end.
        if (inner.released.len() as u64) << self.cluster_bits >= RELEASED_BYTES {
            self.flush_metadata(&mut inner)?;
        }
        for (guest, within, at, count) in self.pieces(offset, data.len() as u64) {
            self.write_cluster(&mut inner, guest, within, &data[at..at + count])?;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        self.unflushed.flush(|| {
            self.flush_metadata(&mut inner)?;
            file::full_sync(&self.file)
        })
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut inner = self.inner.lock().unwrap();
        if offset + len > inner.size {
            return Err(invalid("discard beyond the qcow2 image"));
        }
        self.unflushed.wrote();
        for (guest, within, _, count) in self.pieces(offset, len) {
            self.discard_cluster(&mut inner, guest, within, within + count as u64)?;
        }
        Ok(())
    }

    fn snapshot(&self, name: &str) -> io::Result<()> {
        self.create_snapshot(name)
    }
}

impl Drop for Qcow2 {
    fn drop(&mut self) {
        if !self.read_only {
            // Unflushed metadata only leaks the clusters it allocated.
            let _ = self.flush();
        }
    }
}
