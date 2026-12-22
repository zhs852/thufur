use super::ImageSource;
use crate::transfer::Transfer;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub use thufur_config::bundle::image as path;

/// The files `sources` name: a new one at its path, a kept one where
/// `kept` finds it in the package.
pub(super) fn sources(
    sources: &[ImageSource],
    kept: impl Fn(&str) -> Result<PathBuf, String>,
) -> Result<Vec<PathBuf>, String> {
    sources
        .iter()
        .map(|image| match &image.path {
            Some(path) => Ok(path.clone()),
            None => kept(&image.name),
        })
        .collect()
}

/// Puts into `destination` the images `sources` name from `paths`, each
/// new one checked by `validate`.
pub(super) fn prepare(
    destination: &Path,
    sources: &[ImageSource],
    paths: &[PathBuf],
    validate: impl Fn(&Path) -> Result<(), String>,
    transfer: &Transfer,
) -> Result<(), String> {
    fs::create_dir(destination).map_err(|e| e.to_string())?;
    for (image, source) in sources.iter().zip(paths) {
        if image.path.is_some() {
            validate(source)?;
        }
        let file = destination.join(&image.name);
        if file.exists() {
            return Err("Image filenames must be distinct on this filesystem.".into());
        }
        // A kept image is the package's own, linked as its kept disks are.
        match image.path {
            Some(_) => transfer.copy(source, &file)?,
            None => fs::hard_link(source, file).map_err(|e| e.to_string())?,
        }
    }
    Ok(())
}

/// What a file's first bytes and size say it is.
struct Contents {
    is_iso: bool,
    is_vmdk_descriptor: bool,
    /// A disk image format that carries its own header.
    is_container: bool,
    size: u64,
}

fn inspect(path: &Path) -> Result<Contents, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("Choose an image file.".into());
    }
    let mut header = [0; 128];
    let count = file.read(&mut header).map_err(|e| e.to_string())?;
    let header = &header[..count];
    let is_vmdk_descriptor = header.starts_with(b"# Disk DescriptorFile");
    // qcow2, a VMDK extent, a dynamic VHD, VHDX, and VDI's signature.
    let is_container = is_vmdk_descriptor
        || [&b"QFI\xfb"[..], b"KDMV", b"conectix", b"vhdxfile"]
            .iter()
            .any(|magic| header.starts_with(magic))
        || header.get(0x40..0x44) == Some(&[0x7f, 0x10, 0xda, 0xbe]);
    file.seek(SeekFrom::Start(16 * 2048))
        .map_err(|e| e.to_string())?;
    let mut descriptor = [0; 7];
    let is_iso = match file.read_exact(&mut descriptor) {
        Ok(()) => &descriptor[1..6] == b"CD001" && descriptor[6] == 1,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(error.to_string()),
    };
    Ok(Contents {
        is_iso,
        is_vmdk_descriptor,
        is_container,
        size: metadata.len(),
    })
}

/// What a choice of files holds, in the order chosen: its disk images; its
/// optical images, which ISO 9660 marks, with the system each installs; and
/// the raw images of a floppy disk's size, which only their size tells from
/// a disk, so the user says which they are. Each image has the name it takes
/// beside the machine's own of its kind.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MediaSelection {
    pub disks: Vec<usize>,
    pub images: Vec<SelectedImage>,
    pub floppies: Vec<SelectedImage>,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SelectedImage {
    pub index: usize,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<super::disc::System>,
}

/// A name for the file at `path` that none of `names` has, which it then
/// takes.
fn unique(path: &Path, names: &mut BTreeSet<String>) -> Result<String, String> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("Invalid image filename.")?;
    let mut name = filename.to_string();
    let mut suffix = 2;
    while names.contains(&name.to_lowercase()) {
        let stem = path.file_stem().and_then(|name| name.to_str()).unwrap();
        name = format!("{stem} {suffix}");
        if let Some(extension) = path.extension().and_then(|name| name.to_str()) {
            name.push('.');
            name.push_str(extension);
        }
        suffix += 1;
    }
    if !crate::config::image_name(&name) {
        return Err("Invalid image filename.".into());
    }
    names.insert(name.to_lowercase());
    Ok(name)
}

/// Sorts `paths` into disks, optical images and possible floppy images,
/// beside the machine's optical `images` and `floppies`. Every disk image
/// imports, but not the extents a chosen VMDK descriptor names, which come
/// with it.
pub fn select(
    paths: &[PathBuf],
    images: &[String],
    floppies: &[String],
) -> Result<MediaSelection, String> {
    let mut selection = MediaSelection {
        disks: Vec::new(),
        images: Vec::new(),
        floppies: Vec::new(),
    };
    let taken = |names: &[String]| -> BTreeSet<_> {
        names.iter().map(|name| name.to_lowercase()).collect()
    };
    let (mut image_names, mut floppy_names) = (taken(images), taken(floppies));
    let contents = paths
        .iter()
        .map(|path| inspect(path))
        .collect::<Result<Vec<_>, _>>()?;
    // A split VMDK's extents come with its descriptor and import through it.
    let extents: BTreeSet<PathBuf> = paths
        .iter()
        .zip(&contents)
        .filter(|(_, contents)| contents.is_vmdk_descriptor)
        .flat_map(|(path, _)| {
            let folder = path.parent().unwrap_or(Path::new(""));
            extents(path).into_iter().map(move |name| folder.join(name))
        })
        .collect();
    for (index, (path, contents)) in paths.iter().zip(&contents).enumerate() {
        if contents.is_iso {
            let name = unique(path, &mut image_names)?;
            let system = super::disc::detect(path);
            selection.images.push(SelectedImage {
                index,
                name,
                system,
            });
        } else if !contents.is_container
            && thufur_vmm_protocol::FloppyMedia::of_size(contents.size).is_some()
        {
            let name = unique(path, &mut floppy_names)?;
            selection.floppies.push(SelectedImage {
                index,
                name,
                system: None,
            });
        } else if !extents.contains(path) {
            selection.disks.push(index);
        }
    }
    Ok(selection)
}

/// The files a VMDK descriptor names as its extents, from lines such as
/// `RW 4192256 SPARSE "disk-s001.vmdk"`; none when it cannot be read.
fn extents(descriptor: &Path) -> Vec<String> {
    let mut text = String::new();
    let read =
        File::open(descriptor).and_then(|file| file.take(64 * 1024).read_to_string(&mut text));
    if read.is_err() {
        return Vec::new();
    }
    text.lines()
        .map(str::trim_start)
        .filter(|line| {
            ["RW ", "RDONLY ", "NOACCESS "]
                .iter()
                .any(|access| line.starts_with(access))
        })
        .filter_map(|line| line.split('"').nth(1))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn validate(path: &Path) -> Result<(), String> {
    if !inspect(path)?.is_iso {
        return Err(not_iso(path));
    }
    Ok(())
}

fn not_iso(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("“{name}” is not an ISO 9660 image.")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every disk image chosen together imports, but the extents a chosen
    /// VMDK descriptor names come with it; ISO 9660 makes an optical image,
    /// and a raw file of a floppy disk's size a possible floppy image.
    #[test]
    fn every_chosen_disk_imports() {
        let folder = std::env::temp_dir().join(format!("thufur-select-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = folder.join(name);
            fs::write(&path, bytes).unwrap();
            path
        };
        let mut iso = vec![0; 16 * 2048 + 7];
        iso[16 * 2048..].copy_from_slice(b"\x01CD001\x01");
        let mut qcow2 = vec![0; 1_474_560];
        qcow2[..4].copy_from_slice(b"QFI\xfb");
        let paths = [
            write("one.qcow2", &qcow2),
            write("guest.iso", &iso),
            write(
                "two.vmdk",
                b"# Disk DescriptorFile\nRW 8 SPARSE \"two-s001.vmdk\"\n",
            ),
            write("two-s001.vmdk", b"KDMV"),
            write("three.img", &[0; 512]),
            write("Boot.img", &vec![0; 1_474_560]),
        ];
        let selection = select(&paths, &["guest.iso".into()], &["boot.img".into()]).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(
            selection,
            MediaSelection {
                disks: vec![0, 2, 4],
                images: vec![SelectedImage {
                    index: 1,
                    name: "guest 2.iso".into(),
                    system: None,
                }],
                floppies: vec![SelectedImage {
                    index: 5,
                    name: "Boot 2.img".into(),
                    system: None,
                }],
            }
        );
    }
}
