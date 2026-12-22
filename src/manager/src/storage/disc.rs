//! What an installation disc installs, from the files its tree holds: the
//! removable-media boot files of UEFI name the architectures it boots on,
//! or else its El Torito boot catalog tells a PC's, Windows Setup's image
//! names Windows, and a Linux kernel where
//! installers keep one names Linux. Windows discs keep their files in UDF
//! behind an ISO 9660 tree with only a notice; other discs keep them in
//! ISO 9660, whose Rock Ridge names are read where they are recorded.
use crate::config::{Architecture, Guest};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const SECTOR: u64 = 2048;
/// The most of a directory, or of a run of descriptors, read from a disc,
/// whatever a damaged one claims.
const LIMIT: u64 = 1 << 20;

/// ISO 9660's primary volume descriptor, and its root directory's record.
const PRIMARY_VOLUME: u64 = 16;
const ROOT_RECORD: usize = 156;
/// The volume descriptors read for El Torito's boot record, whose boot
/// catalog's sector follows its system identifier.
const VOLUME_DESCRIPTORS: u64 = 16;
const EL_TORITO: &[u8] = b"\0CD001\x01EL TORITO SPECIFICATION";
const BOOT_CATALOG: usize = 0x47;
/// The boot catalog's platforms: a PC's BIOS, and UEFI.
const BIOS: u8 = 0;
const UEFI: u8 = 0xef;

/// UDF's anchor volume descriptor pointer, and the main volume descriptor
/// sequence's extent in it.
const ANCHOR: u64 = 256;
const MAIN_SEQUENCE: usize = 16;
/// Where the partition descriptor keeps the partition's first sector, the
/// logical volume descriptor its file set's block, and the file set
/// descriptor its root directory's.
const PARTITION_START: usize = 188;
const LOGICAL_VOLUME_FILE_SET: usize = 252;
const FILE_SET_ROOT: usize = 404;
/// A file entry's ICB flags, which hold its allocation descriptors' kind,
/// and its contents' length.
const ICB_FLAGS: usize = 34;
const INFORMATION_LENGTH: usize = 56;
/// A file identifier descriptor's fields.
const CHARACTERISTICS: usize = 18;
const IDENTIFIER_LENGTH: usize = 19;
const IDENTIFIER_LOCATION: usize = 24;
const IMPLEMENTATION_LENGTH: usize = 36;
const IDENTIFIER_HEADER: usize = 38;
/// File characteristics: a directory, a deleted entry, the parent.
const DIRECTORY: u8 = 2;
const DELETED: u8 = 4;
const PARENT: u8 = 8;

/// The architectures UEFI's removable-media boot files name.
const BOOT_FILES: [(&str, Architecture); 2] = [
    ("bootaa64.efi", Architecture::Aarch64),
    ("bootx64.efi", Architecture::X86_64),
];
/// The directories whose files may be a Linux installer's kernel,
/// `vmlinuz` or a name starting with it, and openSUSE's architectures,
/// whose kernel is `boot/ARCH/linux` or `boot/ARCH/loader/linux`.
const KERNEL_DIRECTORIES: [&[&str]; 4] =
    [&["casper"], &["live"], &["boot"], &["images", "pxeboot"]];
const SUSE_ARCHITECTURES: [&str; 3] = ["aarch64", "x86_64", "i386"];
/// The system a disc installs, as far as its files tell: the architectures
/// it boots on, ARM64 first.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct System {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest: Option<Guest>,
    pub architectures: Vec<Architecture>,
}

/// What the disc at `path` installs; none when it holds no tree to read.
pub fn detect(path: &Path) -> Option<System> {
    system(File::open(path).ok()?)
}

/// A disc without a removable-media boot file tells its architecture by its
/// boot catalog: BIOS alone is the x86 BIOS machine's, as 32-bit and older
/// systems boot; BIOS and UEFI together a 64-bit PC's, as Windows discs
/// keep their UEFI loader in the catalog's image; UEFI alone, whose image
/// is not read, may be any.
fn system(reader: impl Read + Seek) -> Option<System> {
    let (mut disc, root) = Disc::open(reader)?;
    let boot = disc.names(root, &["efi", "boot"]);
    let mut architectures: Vec<_> = BOOT_FILES
        .into_iter()
        .filter(|(name, _)| boot.iter().any(|file| file == name))
        .map(|(_, architecture)| architecture)
        .collect();
    if architectures.is_empty() {
        let platforms = disc.boot_platforms();
        if platforms.contains(&BIOS) {
            architectures.push(if platforms.contains(&UEFI) {
                Architecture::X86_64
            } else {
                Architecture::X86
            });
        }
    }
    let sources = disc.names(root, &["sources"]);
    let guest = if ["install.wim", "install.esd", "install.swm"]
        .iter()
        .any(|name| sources.iter().any(|source| source == name))
    {
        Some(Guest::Windows)
    } else {
        disc.has_kernel(root).then_some(Guest::Linux)
    };
    Some(System {
        guest,
        architectures,
    })
}

/// The UDF descriptors read, by their tags' identifiers.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tag {
    Anchor = 2,
    Partition = 5,
    LogicalVolume = 6,
    Terminator = 8,
    FileSet = 256,
    FileIdentifier = 257,
    FileEntry = 261,
    ExtendedFileEntry = 266,
}

impl Tag {
    /// The tag `data` starts with, when its checksum holds and it is one
    /// read.
    fn of(data: &[u8]) -> Option<Self> {
        let bytes = data.get(..16)?;
        let sum = bytes
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != 4)
            .fold(0u8, |sum, (_, byte)| sum.wrapping_add(*byte));
        if sum != bytes[4] {
            return None;
        }
        [
            Self::Anchor,
            Self::Partition,
            Self::LogicalVolume,
            Self::Terminator,
            Self::FileSet,
            Self::FileIdentifier,
            Self::FileEntry,
            Self::ExtendedFileEntry,
        ]
        .into_iter()
        .find(|tag| Some(*tag as u16) == le16(bytes, 0))
    }
}

fn le16(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

/// The little-endian 32-bit field at `offset`, widened for sector
/// arithmetic.
fn le32(data: &[u8], offset: usize) -> Option<u64> {
    Some(u32::from_le_bytes(data.get(offset..offset + 4)?.try_into().ok()?).into())
}

enum Tree {
    Iso9660,
    /// The sector the files' partition starts at.
    Udf {
        partition: u64,
    },
}

/// A directory: in ISO 9660 its extent, in UDF the sector of its file
/// entry.
#[derive(Clone, Copy)]
struct Node {
    sector: u64,
    length: u64,
}

struct Entry {
    /// The name in lower case, without ISO 9660's version.
    name: String,
    directory: bool,
    node: Node,
}

struct Disc<R> {
    reader: R,
    tree: Tree,
}

impl<R: Read + Seek> Disc<R> {
    /// The disc in `reader` with its tree's root: UDF's, or else ISO 9660's.
    fn open(reader: R) -> Option<(Self, Node)> {
        let mut disc = Self {
            reader,
            tree: Tree::Iso9660,
        };
        let root = match disc.udf_root() {
            Some((partition, root)) => {
                disc.tree = Tree::Udf { partition };
                root
            }
            None => disc.iso9660_root()?,
        };
        Some((disc, root))
    }

    fn read(&mut self, sector: u64, length: u64) -> Option<Vec<u8>> {
        self.reader
            .seek(SeekFrom::Start(sector.checked_mul(SECTOR)?))
            .ok()?;
        let mut data = Vec::new();
        (&mut self.reader)
            .take(length.min(LIMIT))
            .read_to_end(&mut data)
            .ok()?;
        Some(data)
    }

    fn iso9660_root(&mut self) -> Option<Node> {
        let descriptor = self.read(PRIMARY_VOLUME, SECTOR)?;
        if descriptor.get(..6)? != b"\x01CD001" {
            return None;
        }
        Record(descriptor.get(ROOT_RECORD..)?).extent()
    }

    /// The partition's first sector and the root of its file set, through
    /// the anchor and the partition and logical volume it leads to.
    fn udf_root(&mut self) -> Option<(u64, Node)> {
        let anchor = self.read(ANCHOR, SECTOR)?;
        if Tag::of(&anchor)? != Tag::Anchor {
            return None;
        }
        let sequence = self.read(
            le32(&anchor, MAIN_SEQUENCE + 4)?,
            le32(&anchor, MAIN_SEQUENCE)?,
        )?;
        let (mut partition, mut file_set) = (None, None);
        for descriptor in sequence.chunks(SECTOR as usize) {
            match Tag::of(descriptor) {
                Some(Tag::Partition) => partition = le32(descriptor, PARTITION_START),
                Some(Tag::LogicalVolume) => {
                    file_set = le32(descriptor, LOGICAL_VOLUME_FILE_SET);
                }
                Some(Tag::Terminator) => break,
                _ => {}
            }
        }
        let partition = partition?;
        let file_set = self.read(partition + file_set?, SECTOR)?;
        if Tag::of(&file_set)? != Tag::FileSet {
            return None;
        }
        let root = Node {
            sector: partition + le32(&file_set, FILE_SET_ROOT)?,
            length: 0,
        };
        Some((partition, root))
    }

    /// The names in the directory `path` leads to from `root`.
    fn names(&mut self, root: Node, path: &[&str]) -> Vec<String> {
        let mut node = root;
        for name in path {
            let child = self.list(node).and_then(|entries| {
                entries
                    .into_iter()
                    .find(|entry| entry.directory && entry.name == *name)
            });
            match child {
                Some(entry) => node = entry.node,
                None => return Vec::new(),
            }
        }
        self.list(node)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    /// The platforms of the boot catalog the El Torito boot record names:
    /// the validation entry's and each section header's.
    fn boot_platforms(&mut self) -> Vec<u8> {
        let catalog = (PRIMARY_VOLUME..PRIMARY_VOLUME + VOLUME_DESCRIPTORS)
            .map_while(|sector| self.read(sector, SECTOR))
            .take_while(|descriptor| descriptor.first() != Some(&255))
            .find(|descriptor| descriptor.starts_with(EL_TORITO))
            .and_then(|record| le32(&record, BOOT_CATALOG))
            .and_then(|sector| self.read(sector, SECTOR));
        let Some(catalog) = catalog else {
            return Vec::new();
        };
        let mut entries = catalog.as_chunks::<32>().0.iter();
        let Some(validation) = entries
            .next()
            .filter(|entry| entry[0] == 1 && entry[30..] == [0x55, 0xaa])
        else {
            return Vec::new();
        };
        let mut platforms = vec![validation[1]];
        // The default entry, then sections, each a header and its entries.
        let mut entries = entries.skip(1);
        while let Some(header) = entries.next() {
            if !matches!(header[0], 0x90 | 0x91) {
                break;
            }
            platforms.push(header[1]);
            let count = usize::from(le16(header, 2).unwrap_or_default());
            entries.by_ref().take(count).for_each(drop);
            if header[0] == 0x91 {
                break;
            }
        }
        platforms
    }

    /// Whether a Linux kernel is where installers keep one: `vmlinuz*` in
    /// `KERNEL_DIRECTORIES`, `vmlinuz` in a top-level `install*` directory,
    /// or openSUSE's `boot/ARCH/linux` or `boot/ARCH/loader/linux`.
    fn has_kernel(&mut self, root: Node) -> bool {
        let kernel = |names: Vec<String>| names.iter().any(|name| name.starts_with("vmlinuz"));
        if KERNEL_DIRECTORIES
            .iter()
            .any(|path| kernel(self.names(root, path)))
        {
            return true;
        }
        let installers = self.names(root, &[]);
        installers
            .iter()
            .filter(|name| name.starts_with("install"))
            .any(|name| {
                self.names(root, &[name])
                    .iter()
                    .any(|file| file == "vmlinuz")
            })
            || SUSE_ARCHITECTURES.iter().any(|architecture| {
                [
                    &["boot", architecture][..],
                    &["boot", architecture, "loader"],
                ]
                .iter()
                .any(|path| self.names(root, path).iter().any(|file| file == "linux"))
            })
    }

    fn list(&mut self, node: Node) -> Option<Vec<Entry>> {
        match self.tree {
            Tree::Iso9660 => {
                let data = self.read(node.sector, node.length)?;
                Some(iso9660_entries(&data))
            }
            Tree::Udf { partition } => {
                let data = self.udf_contents(partition, node.sector)?;
                Some(udf_entries(&data, partition))
            }
        }
    }

    /// The contents of the file whose entry is at `sector`: embedded in
    /// the entry, or in the recorded extents its short or long allocation
    /// descriptors list, up to the first that continues the list elsewhere.
    fn udf_contents(&mut self, partition: u64, sector: u64) -> Option<Vec<u8>> {
        let entry = self.read(sector, SECTOR)?;
        // The lengths of the extended attributes and of the allocation
        // descriptors that follow them.
        let (attributes, base) = match Tag::of(&entry)? {
            Tag::FileEntry => (168, 176),
            Tag::ExtendedFileEntry => (208, 216),
            _ => return None,
        };
        let start = base + usize::try_from(le32(&entry, attributes)?).ok()?;
        let length = usize::try_from(le32(&entry, attributes + 4)?).ok()?;
        let descriptors = entry.get(start..start.checked_add(length)?)?;
        let size = le32(&entry, INFORMATION_LENGTH)?.min(LIMIT);
        let step = match le16(&entry, ICB_FLAGS)? & 7 {
            0 => 8,
            1 => 16,
            3 => return Some(descriptors.to_vec()),
            _ => return None,
        };
        let mut data = Vec::new();
        for extent in descriptors.chunks_exact(step) {
            let field = le32(extent, 0)?;
            let length = field & 0x3fff_ffff;
            if length == 0 || data.len() as u64 >= size {
                break;
            }
            // Recorded, allocated but unrecorded, unallocated, or the next
            // extent of descriptors.
            match field >> 30 {
                0 => data.extend(self.read(partition + le32(extent, 4)?, length)?),
                1 | 2 => {}
                _ => break,
            }
        }
        data.truncate(size as usize);
        Some(data)
    }
}

struct Record<'a>(&'a [u8]);

impl Record<'_> {
    fn extent(&self) -> Option<Node> {
        Some(Node {
            sector: le32(self.0, 2)?,
            length: le32(self.0, 10)?,
        })
    }

    fn is_directory(&self) -> bool {
        self.0.get(25).is_some_and(|flags| flags & 2 != 0)
    }

    /// The name in lower case, Rock Ridge's where recorded, or else ISO
    /// 9660's without its version; none for the directory itself and its
    /// parent.
    fn name(&self) -> Option<String> {
        let length = usize::from(*self.0.get(32)?);
        let name = self.0.get(33..33 + length)?;
        if matches!(name, [] | [0] | [1]) {
            return None;
        }
        if let Some(alternate) = self.alternate_name() {
            return Some(alternate.to_lowercase());
        }
        let name = String::from_utf8_lossy(name);
        let name = name.split(';').next()?.trim_end_matches('.');
        Some(name.to_lowercase())
    }

    /// Rock Ridge's name, from the `NM` entries in the system use area that
    /// follows the identifier and its padding to an even offset.
    fn alternate_name(&self) -> Option<String> {
        let length = usize::from(*self.0.get(32)?);
        let mut area = self.0.get((33 + length).next_multiple_of(2)..)?;
        let mut name = Vec::new();
        while let [first, second, size, _, ..] = *area {
            let size = usize::from(size);
            let Some(entry) = area.get(..size).filter(|_| size >= 4) else {
                break;
            };
            // The flags byte, then the name's part.
            if [first, second] == *b"NM" {
                name.extend(entry.get(5..).unwrap_or_default());
            }
            area = &area[size..];
        }
        (!name.is_empty()).then(|| String::from_utf8_lossy(&name).into_owned())
    }
}

/// The directory records in `data`, which never cross a sector.
fn iso9660_entries(data: &[u8]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut offset = 0;
    while let Some(&length) = data.get(offset) {
        let length = usize::from(length);
        if length == 0 {
            offset = (offset / SECTOR as usize + 1) * SECTOR as usize;
            continue;
        }
        let Some(record) = data.get(offset..offset + length).map(Record) else {
            break;
        };
        offset += length;
        if let (Some(name), Some(node)) = (record.name(), record.extent()) {
            entries.push(Entry {
                name,
                directory: record.is_directory(),
                node,
            });
        }
    }
    entries
}

/// The file identifier descriptors in `data`, but the parent's and deleted
/// ones.
fn udf_entries(data: &[u8], partition: u64) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut rest = data;
    while let Some((entry, length)) = udf_entry(rest, partition) {
        entries.extend(entry);
        rest = rest.get(length..).unwrap_or_default();
    }
    entries
}

/// The file identifier descriptor `data` starts with, none for the parent
/// or a deleted one, and its length.
fn udf_entry(data: &[u8], partition: u64) -> Option<(Option<Entry>, usize)> {
    if Tag::of(data)? != Tag::FileIdentifier {
        return None;
    }
    let characteristics = *data.get(CHARACTERISTICS)?;
    let location = le32(data, IDENTIFIER_LOCATION)?;
    let start = IDENTIFIER_HEADER + usize::from(le16(data, IMPLEMENTATION_LENGTH)?);
    let end = start + usize::from(*data.get(IDENTIFIER_LENGTH)?);
    let name: String = match data.get(start..end)? {
        [8, name @ ..] => name.iter().map(|&byte| char::from(byte)).collect(),
        [16, name @ ..] => {
            let units = name
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair));
            char::decode_utf16(units)
                .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }
        _ => String::new(),
    };
    let entry = (characteristics & (PARENT | DELETED) == 0).then(|| Entry {
        name: name.to_lowercase(),
        directory: characteristics & DIRECTORY != 0,
        node: Node {
            sector: partition + location,
            length: 0,
        },
    });
    Some((entry, (end + 3) & !3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn put(image: &mut [u8], sector: u64, offset: usize, bytes: &[u8]) {
        let start = sector as usize * SECTOR as usize + offset;
        image[start..start + bytes.len()].copy_from_slice(bytes);
    }

    /// A UDF descriptor's tag, with its checksum.
    fn udf_tag(tag: Tag) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..2].copy_from_slice(&(tag as u16).to_le_bytes());
        bytes[4] = bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        bytes
    }

    /// An ISO 9660 directory record for `name` at `sector`.
    fn record(name: &[u8], sector: u32, directory: bool) -> Vec<u8> {
        rock_ridge(name, None, sector, directory)
    }

    /// An ISO 9660 directory record for `name`, with Rock Ridge's
    /// `alternate` in its system use area if given.
    fn rock_ridge(name: &[u8], alternate: Option<&str>, sector: u32, directory: bool) -> Vec<u8> {
        let mut record = vec![0; 33];
        record.extend(name);
        record.resize(record.len().next_multiple_of(2), 0);
        if let Some(alternate) = alternate {
            record.extend([b'N', b'M', 5 + alternate.len() as u8, 1, 0]);
            record.extend(alternate.as_bytes());
            record.resize(record.len().next_multiple_of(2), 0);
        }
        record[0] = record.len() as u8;
        record[2..6].copy_from_slice(&sector.to_le_bytes());
        record[10..14].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        record[25] = if directory { 2 } else { 0 };
        record[32] = name.len() as u8;
        record
    }

    /// A UDF file identifier for `name` whose entry is at `location`.
    fn identifier(name: &str, location: u32, characteristics: u8) -> Vec<u8> {
        let mut descriptor = udf_tag(Tag::FileIdentifier).to_vec();
        descriptor.resize(IDENTIFIER_HEADER, 0);
        descriptor[CHARACTERISTICS] = characteristics;
        descriptor[IDENTIFIER_LOCATION..IDENTIFIER_LOCATION + 4]
            .copy_from_slice(&location.to_le_bytes());
        if !name.is_empty() {
            descriptor.push(8);
            descriptor.extend(name.as_bytes());
        }
        descriptor[IDENTIFIER_LENGTH] = (descriptor.len() - IDENTIFIER_HEADER) as u8;
        descriptor.resize(descriptor.len().next_multiple_of(4), 0);
        descriptor
    }

    /// A UDF file entry at `sector` whose contents are embedded.
    fn file_entry(image: &mut [u8], sector: u64, contents: &[u8]) {
        put(image, sector, 0, &udf_tag(Tag::FileEntry));
        put(image, sector, ICB_FLAGS, &3u16.to_le_bytes());
        put(
            image,
            sector,
            INFORMATION_LENGTH,
            &(contents.len() as u64).to_le_bytes(),
        );
        put(image, sector, 172, &(contents.len() as u32).to_le_bytes());
        put(image, sector, 176, contents);
    }

    /// Both boot files in ISO 9660, ARM64's first; Windows Setup's image and
    /// ARM64's boot file in UDF, as a Windows disc keeps them, beside a
    /// deleted x86-64 one; a BIOS Linux disc's kernel under its Rock Ridge
    /// name; and nothing on a disc without a tree.
    #[test]
    fn detects_boot_files_and_windows_setup() {
        let mut iso9660 = vec![0; 24 * SECTOR as usize];
        put(&mut iso9660, PRIMARY_VOLUME, 0, b"\x01CD001\x01");
        put(
            &mut iso9660,
            PRIMARY_VOLUME,
            ROOT_RECORD,
            &record(b"\0", 20, true),
        );
        let entries = |records: &[Vec<u8>]| records.concat();
        put(
            &mut iso9660,
            20,
            0,
            &entries(&[record(b"\0", 20, true), record(b"EFI", 21, true)]),
        );
        put(&mut iso9660, 21, 0, &entries(&[record(b"BOOT", 22, true)]));
        put(
            &mut iso9660,
            22,
            0,
            &entries(&[
                record(b"BOOTX64.EFI;1", 23, false),
                record(b"BOOTAA64.EFI;1", 23, false),
            ]),
        );

        let mut udf = vec![0; 272 * SECTOR as usize];
        put(&mut udf, ANCHOR, 0, &udf_tag(Tag::Anchor));
        put(
            &mut udf,
            ANCHOR,
            MAIN_SEQUENCE,
            &(2 * SECTOR as u32).to_le_bytes(),
        );
        put(&mut udf, ANCHOR, MAIN_SEQUENCE + 4, &257u32.to_le_bytes());
        put(&mut udf, 257, 0, &udf_tag(Tag::Partition));
        put(&mut udf, 257, PARTITION_START, &260u32.to_le_bytes());
        put(&mut udf, 258, 0, &udf_tag(Tag::LogicalVolume));
        put(&mut udf, 260, 0, &udf_tag(Tag::FileSet));
        put(&mut udf, 260, FILE_SET_ROOT, &1u32.to_le_bytes());
        let directory = |entries: &[(&str, u32, u8)]| -> Vec<u8> {
            let mut data = identifier("", 0, DIRECTORY | PARENT);
            for (name, location, characteristics) in entries {
                data.extend(identifier(name, *location, *characteristics));
            }
            data
        };
        let root = [("efi", 2, DIRECTORY), ("sources", 4, DIRECTORY)];
        file_entry(&mut udf, 261, &directory(&root));
        file_entry(&mut udf, 262, &directory(&[("boot", 3, DIRECTORY)]));
        let boot = [("bootx64.efi", 5, DELETED), ("BOOTAA64.EFI", 5, 0)];
        file_entry(&mut udf, 263, &directory(&boot));
        file_entry(&mut udf, 264, &directory(&[("install.esd", 5, 0)]));

        assert_eq!(
            system(Cursor::new(iso9660)),
            Some(System {
                guest: None,
                architectures: vec![Architecture::Aarch64, Architecture::X86_64]
            })
        );
        assert_eq!(
            system(Cursor::new(udf)),
            Some(System {
                guest: Some(Guest::Windows),
                architectures: vec![Architecture::Aarch64]
            })
        );
        let mut linux = vec![0; 24 * SECTOR as usize];
        put(&mut linux, PRIMARY_VOLUME, 0, b"\x01CD001\x01");
        put(
            &mut linux,
            PRIMARY_VOLUME,
            ROOT_RECORD,
            &record(b"\0", 20, true),
        );
        put(&mut linux, 20, 0, &record(b"CASPER", 21, true));
        let kernel = rock_ridge(b"VMLINUZ_.;1", Some("vmlinuz-6.8.0"), 22, false);
        put(&mut linux, 21, 0, &kernel);
        // A boot record whose catalog has only BIOS's validation entry.
        put(&mut linux, PRIMARY_VOLUME + 1, 0, EL_TORITO);
        put(
            &mut linux,
            PRIMARY_VOLUME + 1,
            BOOT_CATALOG,
            &23u32.to_le_bytes(),
        );
        put(&mut linux, 23, 0, &[1, BIOS]);
        put(&mut linux, 23, 30, &[0x55, 0xaa]);
        assert_eq!(
            system(Cursor::new(linux)),
            Some(System {
                guest: Some(Guest::Linux),
                architectures: vec![Architecture::X86]
            })
        );
        assert_eq!(system(Cursor::new(vec![0; 300 * SECTOR as usize])), None);
    }
}
