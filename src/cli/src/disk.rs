use clap::Subcommand;
use std::path::PathBuf;
use thufur_vmm::block::{
    self, Format, image,
    qcow2::{Layout, Qcow2},
};

#[derive(Subcommand)]
pub enum Command {
    /// Creates a qcow2 image.
    Create {
        path: PathBuf,
        /// Bytes, or K, M, G or T, rounded up to whole 512-byte sectors.
        #[arg(value_parser = size)]
        size: u64,
    },
    /// Grows a qcow2 image.
    Resize {
        path: PathBuf,
        /// Bytes, or K, M, G or T, rounded up to whole 512-byte sectors.
        #[arg(value_parser = size)]
        size: u64,
    },
    /// Prints a qcow2 image's virtual size and allocated bytes as JSON.
    Info { path: PathBuf },
    /// Imports a qcow2, raw, VMDK, VHDX, VHD or VDI image into a new qcow2
    /// image, or exports it raw.
    Convert {
        /// Stores every cluster that deflating shrinks deflated.
        #[arg(long, conflicts_with = "raw")]
        compress: bool,
        /// Writes a raw image.
        #[arg(long)]
        raw: bool,
        /// Prints the source's bytes done and its size, a line each time
        /// another hundredth is done.
        #[arg(long)]
        progress: bool,
        source: PathBuf,
        destination: PathBuf,
    },
}

/// A disk's size in bytes, with an optional K, M, G or T suffix of powers
/// of 1024, rounded up to whole 512-byte sectors.
pub fn size(text: &str) -> Result<u64, String> {
    let (digits, shift) = match text.char_indices().last() {
        Some((at, 'K' | 'k')) => (&text[..at], 10),
        Some((at, 'M' | 'm')) => (&text[..at], 20),
        Some((at, 'G' | 'g')) => (&text[..at], 30),
        Some((at, 'T' | 't')) => (&text[..at], 40),
        _ => (text, 0),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(1 << shift)?.checked_next_multiple_of(512))
        .filter(|&size| size > 0)
        .ok_or_else(|| format!("not a disk size: {text}"))
}

pub fn disk(command: Command) -> Result<(), String> {
    let result = match command {
        Command::Create { path, size } => Qcow2::create(&path, size, Layout::default()),
        Command::Resize { path, size } => {
            Qcow2::open(&path, false).and_then(|image| image.resize(size))
        }
        Command::Info { path } => {
            Qcow2::open(&path, true)
                .and_then(|image| image.info())
                .map(|info| {
                    println!(
                        "{{\"size\":{},\"allocated\":{}}}",
                        info.size, info.allocated
                    )
                })
        }
        Command::Convert {
            compress,
            raw,
            progress,
            source,
            destination,
        } => {
            let format = match (compress, raw) {
                (true, _) => Format::CompressedQcow2,
                (_, true) => Format::Raw,
                _ => Format::Qcow2,
            };
            image::open(&source).and_then(|source| {
                let size = source.size();
                let mut shown = None;
                block::convert(&*source, &destination, format, |done| {
                    let hundredth = done * 100 / size.max(1);
                    if progress && shown.replace(hundredth) != Some(hundredth) {
                        println!("{done} {size}");
                    }
                })
            })
        }
    };
    result.map_err(|e| e.to_string())
}
