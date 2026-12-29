use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
use thufur_config::bundle;

struct Contents {
    is_iso: bool,
    is_vmdk_descriptor: bool,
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
    let is_iso = bundle::is_iso(&file).map_err(|e| e.to_string())?;
    Ok(Contents {
        is_iso,
        is_vmdk_descriptor,
        is_container,
        size: metadata.len(),
    })
}

/// File indices preserve selection order. Size alone cannot identify a floppy.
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
    let mut selected: BTreeSet<_> = images.iter().cloned().collect();
    let mut floppy_names = floppies.iter().map(|name| name.to_lowercase()).collect();
    let contents = paths
        .iter()
        .map(|path| inspect(path))
        .collect::<Result<Vec<_>, _>>()?;
    // Import VMDK extents only through their selected descriptor.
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
            let name = bundle::image_entry(path)?;
            if !selected.insert(name.clone()) {
                continue;
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
        let name = bundle::external_image(&paths[1]).unwrap();
        assert!(
            select(&paths[1..2], std::slice::from_ref(&name), &[])
                .unwrap()
                .images
                .is_empty()
        );
        let selection = select(&paths, &[], &["boot.img".into()]).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(
            selection,
            MediaSelection {
                disks: vec![0, 2, 4],
                images: vec![SelectedImage {
                    index: 1,
                    name,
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
