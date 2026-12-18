//! VMware VMDK images without a parent: a text descriptor lists extents,
//! which are flat files, zeros or sparse extents. A sparse extent maps
//! grains through a grain directory of grain tables; a stream-optimized one
//! stores each grain deflated after a small header and keeps its directory
//! in a footer. A monolithic image embeds its descriptor in its one extent.
use super::{Source, invalid, le16, le32, le64, read_up_to, read_vec, split, unsupported};
use std::{fs::File, io, path::Path, sync::Mutex};
use thufur_platform::FileExt;

pub const MAGIC: &[u8] = b"KDMV";
pub const DESCRIPTOR: &[u8] = b"# Disk DescriptorFile";
const SECTOR: u64 = 512;
/// The grain directory offset of a stream-optimized extent, whose footer
/// holds the real one.
const AT_END: u64 = u64::MAX;
/// Header flags: a grain table entry of 1 reads as zero; grains are
/// compressed.
const ZEROED_ENTRIES: u32 = 1 << 2;
const COMPRESSED: u32 = 1 << 16;
const DEFLATE: u16 = 1;
/// The largest grain, QEMU's bound too: a compressed one inflates whole in
/// memory.
const MAX_GRAIN: u64 = 1 << 30;

/// `sectors` in bytes, which a damaged header can make too many to count.
fn bytes(sectors: u64) -> io::Result<u64> {
    sectors
        .checked_mul(SECTOR)
        .ok_or_else(|| invalid("a VMDK size is out of range"))
}

pub struct Vmdk {
    size: u64,
    /// Each extent with its first byte in the disk.
    extents: Vec<(u64, Extent)>,
    /// One for the whole disk, as a descriptor may name a file many times.
    cache: Mutex<Cache>,
}

/// The last grain table and compressed grain read, keyed by extent index,
/// which sequential reads revisit.
#[derive(Default)]
struct Cache {
    table: Option<(usize, u64, Vec<u32>)>,
    grain: Option<(usize, u64, Vec<u8>)>,
}

enum Extent {
    Zero(u64),
    Flat { file: File, start: u64, len: u64 },
    Sparse(Sparse),
}

impl Extent {
    fn len(&self) -> u64 {
        match self {
            Self::Zero(len) | Self::Flat { len, .. } => *len,
            Self::Sparse(sparse) => sparse.capacity,
        }
    }
}

struct Sparse {
    file: File,
    capacity: u64,
    grain: u64,
    /// Grain table entries per table.
    entries: u64,
    directory: u64,
    zeroed: bool,
    compressed: bool,
}

impl Vmdk {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut head = [0; 4];
        let read = read_up_to(&file, &mut head, 0)?;
        let head = &head[..read];
        let (descriptor, embedded) = if head == MAGIC {
            let sparse = Sparse::open(file.try_clone()?)?;
            let header = read_vec(&file, 0, SECTOR)?;
            let (at, len) = (le64(&header, 28), le64(&header, 36));
            let descriptor = read_vec(&file, bytes(at)?, bytes(len)?.min(1 << 20))?;
            (descriptor, Some(sparse))
        } else {
            let len = file.metadata()?.len();
            (read_vec(&file, 0, len.min(1 << 20))?, None)
        };
        let descriptor = String::from_utf8_lossy(&descriptor);
        let descriptor = descriptor.trim_end_matches('\0');
        let value = |key: &str| {
            descriptor.lines().find_map(|line| {
                let (name, value) = line.split_once('=')?;
                (name.trim() == key).then(|| value.trim().trim_matches('"').to_string())
            })
        };
        if value("parentCID").is_some_and(|cid| cid.to_lowercase() != "ffffffff") {
            return Err(unsupported("differencing VMDK images cannot be imported"));
        }

        let mut extents = Vec::new();
        let mut embedded = embedded;
        let mut size: u64 = 0;
        for line in descriptor.lines().map(str::trim) {
            let Some((access, rest)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            if !["RW", "RDONLY", "NOACCESS"].contains(&access) {
                continue;
            }
            let mut fields = rest.split_whitespace();
            let (Some(sectors), Some(kind)) = (fields.next(), fields.next()) else {
                return Err(invalid("a VMDK extent line is malformed"));
            };
            let len = bytes(
                sectors
                    .parse::<u64>()
                    .map_err(|_| invalid("a VMDK extent size is malformed"))?,
            )?;
            let named = || -> io::Result<(File, u64)> {
                let quoted = rest
                    .split('"')
                    .nth(1)
                    .ok_or_else(|| invalid("a VMDK extent has no file"))?;
                let after = rest.rsplit('"').next().unwrap_or("").trim();
                let start = if after.is_empty() {
                    0
                } else {
                    after
                        .parse::<u64>()
                        .map_err(|_| invalid("a VMDK extent offset is malformed"))?
                };
                // An imported descriptor is untrusted: a path in it could
                // copy any file the user can read into the guest's disk.
                if Path::new(quoted).file_name() != Some(quoted.as_ref()) {
                    return Err(invalid(
                        "a VMDK extent names a file not beside its descriptor",
                    ));
                }
                let file = File::open(path.with_file_name(quoted))?;
                Ok((file, bytes(start)?))
            };
            let extent = match kind {
                "ZERO" => Extent::Zero(len),
                "FLAT" | "VMFS" => {
                    let (file, start) = named()?;
                    Extent::Flat { file, start, len }
                }
                "SPARSE" => match embedded.take() {
                    Some(sparse) => Extent::Sparse(sparse),
                    None => Extent::Sparse(Sparse::open(named()?.0)?),
                },
                _ => {
                    return Err(unsupported(&format!(
                        "VMDK {kind} extents cannot be imported"
                    )));
                }
            };
            if extent.len() < len {
                return Err(invalid("a VMDK extent is shorter than its descriptor says"));
            }
            extents.push((size, extent));
            size = size
                .checked_add(len)
                .ok_or_else(|| invalid("the VMDK extents are too large"))?;
        }
        // A sparse extent without a descriptor is the whole disk.
        if let Some(sparse) = embedded.filter(|_| extents.is_empty()) {
            size = sparse.capacity;
            extents.push((0, Extent::Sparse(sparse)));
        }
        if extents.is_empty() {
            return Err(invalid("the VMDK lists no extents"));
        }
        Ok(Self {
            size,
            extents,
            cache: Mutex::default(),
        })
    }
}

impl Source for Vmdk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        let mut cache = self.cache.lock().unwrap();
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let index = self.extents.partition_point(|(start, _)| *start <= at) - 1;
            let (start, extent) = &self.extents[index];
            let end = self.extents.get(index + 1).map_or(self.size, |next| next.0);
            let len = ((end - at) as usize).min(data.len() - done);
            let piece = &mut data[done..done + len];
            match extent {
                Extent::Zero(_) => piece.fill(0),
                Extent::Flat {
                    file, start: base, ..
                } => file.read_exact_at(piece, base + at - start)?,
                Extent::Sparse(sparse) => sparse.read(index, &mut cache, at - start, piece)?,
            }
            done += len;
        }
        Ok(())
    }
}

impl Sparse {
    fn open(file: File) -> io::Result<Self> {
        let mut header = read_vec(&file, 0, SECTOR)?;
        if !header.starts_with(MAGIC) {
            return Err(invalid("a VMDK sparse extent lacks its header"));
        }
        if le64(&header, 56) == AT_END {
            let len = file.metadata()?.len();
            header = read_vec(
                &file,
                len.checked_sub(2 * SECTOR)
                    .ok_or_else(|| invalid("the VMDK stream is truncated"))?,
                SECTOR,
            )?;
            if !header.starts_with(MAGIC) {
                return Err(invalid("the VMDK stream lacks its footer"));
            }
        }
        if !(1..=3).contains(&le32(&header, 4)) {
            return Err(unsupported("this VMDK version cannot be imported"));
        }
        let flags = le32(&header, 8);
        let compressed = flags & COMPRESSED != 0;
        if compressed && le16(&header, 77) != DEFLATE {
            return Err(unsupported("this VMDK compression cannot be imported"));
        }
        let capacity = bytes(le64(&header, 12))?;
        let grain = bytes(le64(&header, 20))?;
        let entries = u64::from(le32(&header, 44));
        if entries == 0 || !grain.is_power_of_two() || !(8 * SECTOR..=MAX_GRAIN).contains(&grain) {
            return Err(invalid("the VMDK header is inconsistent"));
        }
        Ok(Self {
            file,
            capacity,
            grain,
            entries,
            directory: bytes(le64(&header, 56))?,
            zeroed: flags & ZEROED_ENTRIES != 0,
            compressed,
        })
    }

    /// The grain table entry for `grain`, 0 when its table is absent.
    fn entry(&self, extent: usize, cache: &mut Cache, grain: u64) -> io::Result<u32> {
        let index = grain / self.entries;
        let table = match &mut cache.table {
            Some((cached, at, table)) if (*cached, *at) == (extent, index) => table,
            slot => {
                let at = le32(&read_vec(&self.file, self.directory + index * 4, 4)?, 0);
                let table = if at == 0 {
                    Vec::new()
                } else {
                    read_vec(&self.file, u64::from(at) * SECTOR, self.entries * 4)?
                        .chunks(4)
                        .map(|entry| le32(entry, 0))
                        .collect()
                };
                &mut slot.insert((extent, index, table)).2
            }
        };
        Ok(table
            .get((grain % self.entries) as usize)
            .copied()
            .unwrap_or(0))
    }

    /// A compressed grain: a sector number, a length and deflated bytes.
    fn inflate<'a>(
        &self,
        extent: usize,
        cache: &'a mut Cache,
        grain: u64,
        at: u64,
    ) -> io::Result<&'a [u8]> {
        let cached = matches!(&cache.grain, Some((e, g, _)) if (*e, *g) == (extent, grain));
        if !cached {
            let header = read_vec(&self.file, at, 12)?;
            let compressed = read_vec(&self.file, at + 12, u64::from(le32(&header, 8)))?;
            let mut data = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
                &compressed,
                self.grain as usize,
            )
            .map_err(|_| invalid("a VMDK grain does not inflate"))?;
            data.resize(self.grain as usize, 0);
            cache.grain = Some((extent, grain, data));
        }
        Ok(&cache.grain.as_ref().unwrap().2)
    }

    fn read(
        &self,
        extent: usize,
        cache: &mut Cache,
        offset: u64,
        data: &mut [u8],
    ) -> io::Result<()> {
        split(offset, data, self.grain, |grain, within, piece| {
            match self.entry(extent, cache, grain)? {
                0 => piece.fill(0),
                1 if self.zeroed => piece.fill(0),
                entry if self.compressed => {
                    let grain = self.inflate(extent, cache, grain, u64::from(entry) * SECTOR)?;
                    let within = within as usize;
                    piece.copy_from_slice(&grain[within..within + piece.len()]);
                }
                entry => self
                    .file
                    .read_exact_at(piece, u64::from(entry) * SECTOR + within)?,
            }
            Ok(())
        })
    }
}
