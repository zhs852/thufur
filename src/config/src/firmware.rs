use crate::Architecture;
use std::{fs, path::Path};

pub fn copy(architecture: Architecture, source: &Path, destination: &Path) -> Result<(), String> {
    let mut input = fs::File::open(source).map_err(|e| e.to_string())?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| e.to_string())?;
    let size = std::io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
    if architecture == Architecture::Aarch64 {
        // The virt machine maps two 64 MiB flash banks. Packaged images omit
        // their zero padding; extending the file restores it as a sparse hole.
        const FLASH_SIZE: u64 = 64 * 1024 * 1024;
        if size > FLASH_SIZE {
            return Err("ARM64 firmware exceeds the virtual flash capacity.".into());
        }
        output.set_len(FLASH_SIZE).map_err(|e| e.to_string())?;
    }
    output.sync_all().map_err(|e| e.to_string())
}
