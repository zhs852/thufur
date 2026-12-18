//! The machine's saved state: one Zstd stream holding a magic, the format
//! version and the postcard-encoded header (the clock, the vCPUs and the backend's
//! interrupt controller, and every device's section by its path in the
//! machine tree), then RAM and the memory devices save after it. RAM
//! layout, vCPU count and the tree must match the machine restoring it.
use super::{arm, device_path, pc};
use crate::{
    Error, Result,
    device::{pci, system::tpm_tis::TpmTis},
    memory::{self, Memory},
    snapshot,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufReader, Read, Write},
    path::Path,
};
use thufur_vmm_protocol::{Machine, Platform};

const MAGIC: &[u8; 8] = b"THUFURVM";
/// The version of the format this build writes and reads: the stream's
/// layout and every section's encoding. A later version adds a migration
/// from every released one beside it.
pub const FORMAT: u32 = 1;

/// What the vCPU threads resume from: their states and the VM's, each
/// encoded by the backend's own type, captured while they existed.
#[derive(Deserialize, Serialize)]
pub(super) struct Resume<V = Vec<u8>> {
    pub vcpus: Vec<Vec<u8>>,
    pub vm: V,
}

/// A saved machine apart from its RAM; written from a borrowed [`Resume`].
#[derive(Deserialize, Serialize)]
pub(super) struct Saved<R = Resume> {
    pub ram: u64,
    pub clock: u64,
    pub resume: R,
    pub sections: Vec<(String, Vec<u8>)>,
}

/// Writes the machine, with `memory` after its RAM.
pub(super) fn write(
    path: &Path,
    saved: &Saved<&Resume>,
    ram: &Memory,
    memory: &[Memory],
) -> Result<()> {
    let failed = |e: std::io::Error| Error::State(format!("writing {}: {e}", path.display()));
    let header = snapshot::encode(saved)?;
    let file = File::create(path).map_err(failed)?;
    let mut stream = zstd::stream::Encoder::new(file, 0).map_err(failed)?;
    stream.include_checksum(true).map_err(failed)?;
    stream.write_all(MAGIC).map_err(failed)?;
    stream.write_all(&FORMAT.to_le_bytes()).map_err(failed)?;
    stream
        .write_all(&(header.len() as u64).to_le_bytes())
        .map_err(failed)?;
    stream.write_all(&header).map_err(failed)?;
    for memory in std::iter::once(ram).chain(memory) {
        memory::save(memory, &mut stream)?;
    }
    stream.finish().map_err(failed)?.sync_all().map_err(failed)
}

/// A saved machine with the stream positioned at the start of RAM.
pub struct Image {
    pub(super) header: Saved,
    pub(super) tail: Tail,
}

impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        let failed = |e: std::io::Error| Error::State(format!("reading {}: {e}", path.display()));
        let mut stream =
            zstd::stream::Decoder::new(File::open(path).map_err(failed)?).map_err(failed)?;
        let mut prefix = [0; 20];
        stream.read_exact(&mut prefix).map_err(failed)?;
        if &prefix[..8] != MAGIC {
            return Err(Error::State(format!(
                "{} is not a saved machine",
                path.display()
            )));
        }
        let format = u32::from_le_bytes(prefix[8..12].try_into().unwrap());
        if format != FORMAT {
            return Err(Error::State(match format > FORMAT {
                true => {
                    format!("the machine was saved by a newer version of Thufur (format {format})")
                }
                false => format!("the saved machine has an unknown format, {format}"),
            }));
        }
        let len = u64::from_le_bytes(prefix[12..].try_into().unwrap());
        let mut header = Vec::new();
        stream
            .by_ref()
            .take(len)
            .read_to_end(&mut header)
            .map_err(failed)?;
        if header.len() as u64 != len {
            return Err(Error::State("incomplete saved machine header".into()));
        }
        Ok(Self {
            header: snapshot::decode(&header)?,
            tail: Tail { stream },
        })
    }

    // Only the translator encodes the VM as ().
    pub(crate) fn translated(&self) -> bool {
        self.header.resume.vm.is_empty()
    }

    pub(crate) fn check_machine(&self, machine: &Machine) -> Result<()> {
        self.check(u64::from(machine.memory_mib) << 20, machine.cpus)?;
        let base = match machine.platform {
            Platform::Arm64 { .. } => arm::TPM,
            Platform::Pc { .. } => pc::TPM,
            Platform::Flat { .. } => return Ok(()),
        };
        match (self.section(&device_path::<TpmTis>(base)), &machine.tpm) {
            (None, None) => Ok(()),
            (Some(section), Some(path)) => TpmTis::validate(path, section),
            _ => Err(Error::State("the saved TPM configuration differs".into())),
        }
    }

    pub(super) fn check(&self, ram: u64, cpus: u32) -> Result<()> {
        if self.header.ram != ram {
            return Err(Error::State(format!(
                "guest memory differs (saved {} MiB, configured {} MiB)",
                self.header.ram >> 20,
                ram >> 20
            )));
        }
        let count = self.header.resume.vcpus.len();
        if count != cpus as usize {
            return Err(Error::State(format!(
                "vCPU count differs (saved {count}, configured {cpus})"
            )));
        }
        Ok(())
    }

    pub(super) fn section(&self, path: &str) -> Option<&[u8]> {
        self.header
            .sections
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, data)| data.as_slice())
    }

    /// The fixed storage controller identifies the board even without a display.
    pub fn display(&self, platform: &Platform) -> Result<Option<&[u8]>> {
        let (storage, display) = match platform {
            Platform::Arm64 { .. } => arm::storage_and_display(),
            Platform::Pc { chipset, .. } => pc::storage_and_display(*chipset),
            Platform::Flat { .. } => return Ok(None),
        };
        if self.section(&storage).is_none() {
            return Err(Error::State(
                "the saved machine has a different board".into(),
            ));
        }
        self.section(&display)
            .map(|state| pci::split_state(state).map(|(_, device)| device))
            .transpose()
    }
}

/// The memory a saved machine holds after its RAM, read in the order it
/// was written.
pub(super) struct Tail {
    stream: zstd::stream::read::Decoder<'static, BufReader<File>>,
}

impl Tail {
    pub fn fill(&mut self, memory: &Memory) -> Result<()> {
        memory::restore(memory, &mut self.stream)
    }

    /// Consumes the checksum and rejects any memory left after the devices.
    pub fn finish(mut self) -> Result<()> {
        if self
            .stream
            .read(&mut [0])
            .map_err(|e| Error::State(format!("reading saved memory: {e}")))?
            != 0
        {
            return Err(Error::State("saved machine has extra memory".into()));
        }
        Ok(())
    }
}
