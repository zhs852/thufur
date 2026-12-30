use std::{fs, path::PathBuf};
use thufur_vmm::block::{self, Block, Format, image, qcow2::Qcow2};

const MIB: usize = 1 << 20;

fn disk() -> Vec<u8> {
    let mut disk = vec![0; 8 * MIB];
    for (i, byte) in disk[MIB..MIB + 70_000].iter_mut().enumerate() {
        *byte = (i * 7 % 251) as u8;
    }
    disk[6 * MIB + 512..6 * MIB + 4608].fill(0x5a);
    disk[8 * MIB - 512..].fill(0xab);
    disk
}

fn put(file: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if file.len() < at + bytes.len() {
        file.resize(at + bytes.len(), 0);
    }
    file[at..at + bytes.len()].copy_from_slice(bytes);
}

fn used(chunk: &[u8]) -> bool {
    chunk.iter().any(|&byte| byte != 0)
}

fn vdi(disk: &[u8]) -> Vec<u8> {
    let mut file = vec![0; MIB];
    for (at, value) in [
        (0x40, 0xbeda_107f),
        (0x44, 0x0001_0001),
        (0x48, 0x190),
        (0x4c, 1),
    ] {
        put(&mut file, at, &u32::to_le_bytes(value));
    }
    for (at, value) in [
        (0x154, 512),
        (0x158, MIB),
        (0x168, 512),
        (0x178, MIB),
        (0x180, 8),
    ] {
        put(&mut file, at, &(value as u32).to_le_bytes());
    }
    put(&mut file, 0x170, &(disk.len() as u64).to_le_bytes());
    let mut next = 0;
    for (i, chunk) in disk.chunks(MIB).enumerate() {
        let entry = if used(chunk) {
            file.extend(chunk);
            next += 1;
            next - 1
        } else {
            u32::MAX
        };
        put(&mut file, 512 + i * 4, &entry.to_le_bytes());
    }
    file
}

fn vhd(disk: &[u8]) -> Vec<u8> {
    let block = 2 * MIB;
    let mut footer = vec![0; 512];
    put(&mut footer, 0, b"conectix");
    put(&mut footer, 0x10, &512u64.to_be_bytes());
    put(&mut footer, 0x30, &(disk.len() as u64).to_be_bytes());
    put(&mut footer, 0x3c, &3u32.to_be_bytes());
    let mut file = footer.clone();
    put(&mut file, 512, b"cxsparse");
    put(&mut file, 512 + 0x10, &1536u64.to_be_bytes());
    put(&mut file, 512 + 0x1c, &4u32.to_be_bytes());
    put(&mut file, 512 + 0x20, &(block as u32).to_be_bytes());
    file.resize(2048, 0xff);
    for (i, chunk) in disk.chunks(block).enumerate() {
        if !used(chunk) {
            continue;
        }
        let at = (file.len() / 512) as u32;
        put(&mut file, 1536 + i * 4, &at.to_be_bytes());
        // Sectors left out of the bitmap hold garbage that must read as zero.
        let mut bitmap = vec![0; 512];
        for (sector, data) in chunk.chunks(512).enumerate() {
            if used(data) {
                bitmap[sector / 8] |= 0x80 >> (sector % 8);
            }
        }
        file.extend(bitmap);
        for data in chunk.chunks(512) {
            file.extend(if used(data) { data } else { &[0xee; 512] });
        }
    }
    file.extend(footer);
    file
}

/// A GUID as VHDX stores it.
fn guid(text: &str) -> Vec<u8> {
    let hex: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&text.replace('-', "")[i * 2..i * 2 + 2], 16).unwrap())
        .collect();
    [&hex[..4], &hex[4..6], &hex[6..8]]
        .iter()
        .flat_map(|field| field.iter().rev())
        .chain(&hex[8..])
        .copied()
        .collect()
}

fn checksum(file: &mut [u8], at: usize, len: usize) {
    let crc = image::crc32c(&file[at..at + len]);
    file[at + 4..at + 8].copy_from_slice(&crc.to_le_bytes());
}

fn vhdx(disk: &[u8]) -> Vec<u8> {
    let (kib, block) = (1024, MIB);
    let mut file = b"vhdxfile".to_vec();
    put(&mut file, 64 * kib, b"head");
    put(&mut file, 64 * kib + 8, &1u64.to_le_bytes());
    put(&mut file, 64 * kib + 66, &1u16.to_le_bytes());
    file.resize(68 * kib, 0);
    checksum(&mut file, 64 * kib, 4 * kib);
    let region = 192 * kib;
    put(&mut file, region, b"regi");
    put(&mut file, region + 8, &2u32.to_le_bytes());
    for (i, (id, at)) in [
        ("2DC27766-F623-4200-9D64-115E9BFD4A08", 2 * MIB),
        ("8B7CA206-4790-4B9A-B8FE-575F050F886E", 3 * MIB),
    ]
    .into_iter()
    .enumerate()
    {
        let entry = region + 16 + i * 32;
        put(&mut file, entry, &guid(id));
        put(&mut file, entry + 16, &(at as u64).to_le_bytes());
        put(&mut file, entry + 24, &(MIB as u32).to_le_bytes());
        put(&mut file, entry + 28, &1u32.to_le_bytes());
    }
    file.resize(region + 64 * kib, 0);
    checksum(&mut file, region, 64 * kib);
    let metadata = 3 * MIB;
    put(&mut file, metadata, b"metadata");
    put(&mut file, metadata + 10, &3u16.to_le_bytes());
    for (i, (id, value)) in [
        ("CAA16737-FA36-4D43-B3B6-33F0AA44E76B", block as u64),
        ("2FA54224-CD1B-4876-B211-5DBED83BF4B8", disk.len() as u64),
        ("8141BF1D-A96F-4709-BA47-F233A8FAAB5F", 512),
    ]
    .into_iter()
    .enumerate()
    {
        let entry = metadata + 32 + i * 32;
        put(&mut file, entry, &guid(id));
        put(
            &mut file,
            entry + 16,
            &(64 * kib as u32 + 8 * i as u32).to_le_bytes(),
        );
        put(&mut file, entry + 20, &8u32.to_le_bytes());
        put(&mut file, entry + 24, &4u32.to_le_bytes());
        put(&mut file, metadata + 64 * kib + 8 * i, &value.to_le_bytes());
    }
    file.resize(4 * MIB, 0);
    for (i, chunk) in disk.chunks(block).enumerate() {
        if used(chunk) {
            let entry = file.len() as u64 | 6;
            put(&mut file, 2 * MIB + i * 8, &entry.to_le_bytes());
            file.extend(chunk);
        }
    }
    file
}

fn sparse(disk: &[u8], descriptor: Option<&str>, stream: bool) -> Vec<u8> {
    let (sector, grain) = (512, 64 << 10);
    let mut header = vec![0; sector];
    put(&mut header, 0, b"KDMV");
    put(&mut header, 4, &if stream { 3u32 } else { 1 }.to_le_bytes());
    put(
        &mut header,
        8,
        &if stream { 0x3_0001u32 } else { 1 }.to_le_bytes(),
    );
    put(&mut header, 12, &(disk.len() as u64 / 512).to_le_bytes());
    put(&mut header, 20, &128u64.to_le_bytes());
    put(&mut header, 44, &512u32.to_le_bytes());
    put(&mut header, 77, &u16::from(stream).to_le_bytes());
    let mut file = header.clone();
    if let Some(text) = descriptor {
        put(&mut file, 28, &1u64.to_le_bytes());
        put(&mut file, 36, &1u64.to_le_bytes());
        put(&mut file, sector, text.as_bytes());
    }
    file.resize(4 * sector, 0);
    let mut table = vec![0u8; 512 * 4];
    for (i, chunk) in disk.chunks(grain).enumerate() {
        if !used(chunk) {
            continue;
        }
        put(
            &mut table,
            i * 4,
            &((file.len() / sector) as u32).to_le_bytes(),
        );
        if stream {
            let deflated = miniz_oxide::deflate::compress_to_vec_zlib(chunk, 6);
            file.extend((i as u64 * 128).to_le_bytes());
            file.extend((deflated.len() as u32).to_le_bytes());
            file.extend(deflated);
            file.resize(file.len().next_multiple_of(sector), 0);
        } else {
            file.extend(chunk);
        }
    }
    let table_at = file.len() / sector;
    file.extend(table);
    let directory_at = file.len() / sector;
    file.extend((table_at as u32).to_le_bytes());
    file.resize(file.len().next_multiple_of(sector), 0);
    if stream {
        // The header's directory is in the footer, before the end marker.
        put(&mut file, 56, &u64::MAX.to_le_bytes());
        put(&mut header, 56, &(directory_at as u64).to_le_bytes());
        file.extend(vec![0; sector]);
        file.extend(header);
        file.extend(vec![0; sector]);
    } else {
        put(&mut file, 56, &(directory_at as u64).to_le_bytes());
    }
    file
}

fn path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("thufur-import-{}-{name}", std::process::id()))
}

fn read(image: &dyn Block) -> Vec<u8> {
    let mut data = vec![0; image.size() as usize];
    // Unaligned pieces cross blocks, grains and extents.
    for chunk in (0..data.len()).step_by(300_007) {
        let end = (chunk + 300_007).min(data.len());
        image.read(chunk as u64, &mut data[chunk..end]).unwrap();
    }
    data
}

#[test]
fn imports_read_back_their_disk() {
    let disk = disk();
    let descriptor = |extents: &str| {
        format!(
            "# Disk DescriptorFile\nversion=1\nparentCID=ffffffff\ncreateType=\"custom\"\n{extents}\n"
        )
    };
    let half = disk.len() / 2;
    let split = [
        ("split-flat.vmdk", disk[..half].to_vec()),
        ("split-sparse.vmdk", sparse(&disk[half..], None, false)),
        (
            "split.vmdk",
            descriptor(&format!(
                "RW {0} FLAT \"{1}\" 0\nRW {0} SPARSE \"{2}\"",
                half / 512,
                path("split-flat.vmdk").file_name().unwrap().display(),
                path("split-sparse.vmdk").file_name().unwrap().display(),
            ))
            .into_bytes(),
        ),
    ];
    let monolithic = descriptor(&format!("RW {} SPARSE \"self.vmdk\"", disk.len() / 512));
    let images = [
        ("image.vdi", vdi(&disk)),
        ("image.vhd", vhd(&disk)),
        ("image.vhdx", vhdx(&disk)),
        (
            "monolithic.vmdk",
            sparse(&disk, Some(monolithic.as_str()), false),
        ),
        ("stream.vmdk", sparse(&disk, None, true)),
    ];
    for (name, contents) in split.iter().chain(&images) {
        fs::write(path(name), contents).unwrap();
    }
    for name in images.iter().map(|(name, _)| *name).chain(["split.vmdk"]) {
        let image = image::open(&path(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(read(&*image) == disk, "{name}");
    }
    // An extent may name only a file beside its descriptor.
    let flat = path("split-flat.vmdk");
    let outside = [
        flat.display().to_string(),
        format!(
            "../{}/{}",
            flat.parent().unwrap().file_name().unwrap().display(),
            flat.file_name().unwrap().display()
        ),
    ];
    for extent in outside {
        let escape = path("escape.vmdk");
        let text = descriptor(&format!("RW {} FLAT \"{extent}\" 0", half / 512));
        fs::write(&escape, text).unwrap();
        assert!(image::open(&escape).is_err(), "{extent}");
        fs::remove_file(escape).unwrap();
    }

    let (raw, exported) = (path("disk.raw"), path("exported.qcow2"));
    fs::write(&raw, &disk).unwrap();
    block::convert(
        &*image::open(&raw).unwrap(),
        &exported,
        Format::CompressedQcow2,
        |_| (),
    )
    .unwrap();
    assert!(
        read(&Qcow2::open(&exported, true).unwrap()) == disk,
        "compressed export"
    );

    fs::write(path("image.qed"), b"QED\0").unwrap();
    assert!(image::open(&path("image.qed")).is_err());
    for name in split.iter().chain(&images).map(|(name, _)| *name) {
        fs::remove_file(path(name)).unwrap();
    }
    for name in ["disk.raw", "exported.qcow2", "image.qed"] {
        fs::remove_file(path(name)).unwrap();
    }
}
