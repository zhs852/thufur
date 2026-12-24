//! Guest memory: anonymous host mappings placed at guest-physical addresses
//! and mapped into the VM by the execution backend.
#[cfg(windows)]
pub use crate::host::windows::memory::{Memory, borrowed, new};
use crate::{Error, Result};
use std::io::{Read, Write};
#[cfg(unix)]
pub use vm_memory::GuestMemoryMmap as Memory;
pub use vm_memory::{ByteValued, Bytes, GuestAddress};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion, MemoryRegionAddress};

const CHUNK: usize = 1 << 20;

/// Creates zeroed memory for `(guest address, length)` ranges.
#[cfg(unix)]
pub fn new(ranges: &[(u64, usize)]) -> Result<Memory> {
    let ranges: Vec<_> = ranges
        .iter()
        .map(|&(base, len)| (GuestAddress(base), len))
        .collect();
    Memory::from_ranges(&ranges).map_err(|e| Error::Config(format!("guest memory: {e}")))
}

#[cfg(any(target_arch = "aarch64", windows))]
pub(crate) fn same_mapping(a: &Memory, b: &Memory) -> bool {
    a.iter()
        .map(|r| (r.start_addr(), r.len(), r.as_ptr()))
        .eq(b.iter().map(|r| (r.start_addr(), r.len(), r.as_ptr())))
}

/// Writes every region in address order.
pub fn save(memory: &Memory, output: &mut impl Write) -> Result<()> {
    let failed = |e: &dyn std::fmt::Display| Error::State(format!("saving guest memory: {e}"));
    let mut chunk = vec![0u8; CHUNK];
    for region in memory.iter() {
        let len = region.len() as usize;
        for start in (0..len).step_by(CHUNK) {
            let chunk = &mut chunk[..CHUNK.min(len - start)];
            region
                .read_slice(chunk, MemoryRegionAddress(start as u64))
                .map_err(|e| failed(&e))?;
            output.write_all(chunk).map_err(|e| failed(&e))?;
        }
    }
    Ok(())
}

/// Reads memory written by [`save`] into regions of the same layout.
pub fn restore(memory: &Memory, input: &mut impl Read) -> Result<()> {
    let failed = |e: &dyn std::fmt::Display| Error::State(format!("restoring guest memory: {e}"));
    let mut chunk = vec![0u8; CHUNK];
    for region in memory.iter() {
        let len = region.len() as usize;
        for start in (0..len).step_by(CHUNK) {
            let chunk = &mut chunk[..CHUNK.min(len - start)];
            input.read_exact(chunk).map_err(|e| failed(&e))?;
            region
                .write_slice(chunk, MemoryRegionAddress(start as u64))
                .map_err(|e| failed(&e))?;
        }
    }
    Ok(())
}

pub fn size(memory: &Memory) -> u64 {
    memory.iter().map(|region| region.len()).sum()
}
