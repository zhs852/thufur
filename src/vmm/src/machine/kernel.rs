//! Exposes direct-boot kernel, initrd, and cmdline via fw_cfg so the
//! firmware's EFI stub loads them.
use crate::{Error, Result};
use thufur_vmm_protocol::Kernel;

const KERNEL_SIZE: u16 = 0x08;
const INITRD_SIZE: u16 = 0x0b;
const KERNEL_DATA: u16 = 0x11;
const INITRD_DATA: u16 = 0x12;
const CMDLINE_SIZE: u16 = 0x14;
const CMDLINE_DATA: u16 = 0x15;
const SETUP_SIZE: u16 = 0x17;
const SETUP_DATA: u16 = 0x18;

const SETUP_SECTS: usize = 0x1f1;
const HEADER: usize = 0x202;

/// On PC, splits a bzImage's real-mode setup so OVMF's legacy loader can boot
/// kernels its EFI stub cannot.
pub fn items(kernel: &Kernel, pc: bool) -> Result<Vec<(u16, Vec<u8>)>> {
    let read = |path: &std::path::Path| {
        std::fs::read(path).map_err(|e| Error::Config(format!("reading {}: {e}", path.display())))
    };
    let mut image = read(&kernel.image)?;
    let mut items = Vec::new();
    let mut add = |size: u16, data: u16, bytes: Vec<u8>| -> Result<()> {
        let length = u32::try_from(bytes.len())
            .map_err(|_| Error::Config("a kernel file is larger than 4 GiB".into()))?;
        items.push((size, length.to_le_bytes().to_vec()));
        items.push((data, bytes));
        Ok(())
    };
    if pc && image.get(HEADER..HEADER + 4) == Some(b"HdrS") {
        let sectors = match image[SETUP_SECTS] {
            0 => 4,
            sectors => usize::from(sectors),
        };
        let setup = (sectors + 1) * 512;
        if setup > image.len() {
            return Err(Error::Config("the kernel's setup is truncated".into()));
        }
        let rest = image.split_off(setup);
        add(SETUP_SIZE, SETUP_DATA, image)?;
        image = rest;
    }
    add(KERNEL_SIZE, KERNEL_DATA, image)?;
    if let Some(initrd) = &kernel.initrd {
        add(INITRD_SIZE, INITRD_DATA, read(initrd)?)?;
    }
    if !kernel.cmdline.is_empty() {
        let mut cmdline = kernel.cmdline.clone().into_bytes();
        cmdline.push(0);
        add(CMDLINE_SIZE, CMDLINE_DATA, cmdline)?;
    }
    Ok(items)
}
