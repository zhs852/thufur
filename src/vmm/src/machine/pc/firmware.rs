use super::{Config, HIGH_MEMORY, ONE_MIB, shadow::ROM_ALIAS_SIZE};
use crate::{
    Error, Result,
    bus::Bus,
    device::{
        storage::fdc::Fdc,
        system::{
            pflash::{self, Pflash},
            rtc::Rtc,
        },
    },
    exec::{Access, Vm},
    machine::{kernel, place},
    memory::{self, Bytes, GuestAddress, Memory},
    tree::Tree,
};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::Path,
    sync::Arc,
};
use thufur_vmm_protocol::Kernel;

const FW_RAM_SIZE: u16 = 0x03;
const FW_CPUS: u16 = 0x05;
const FW_BOOT_MENU: u16 = 0x0e;
const FW_MAX_CPUS: u16 = 0x0f;
const E820_RAM: u32 = 1;

const CMOS_SHUTDOWN: u8 = 0x0f;
const CMOS_FLOPPY: u8 = 0x10;
const CMOS_EQUIPMENT: u8 = 0x14;
const CMOS_BASE: u8 = 0x15;
const CMOS_EXTENDED: u8 = 0x17;
const CMOS_DISK_TRANSLATION: u8 = 0x39;
const CMOS_EXTENDED2: u8 = 0x30;
const CMOS_ABOVE_16M: u8 = 0x34;
const CMOS_BOOT_THIRD: u8 = 0x38;
const CMOS_BOOT: u8 = 0x3d;
const CMOS_ABOVE_4G: u8 = 0x5b;
const CMOS_CPUS: u8 = 0x5f;

pub(super) fn cmos(rtc: &Rtc, config: &Config, low: u64, high: u64) {
    rtc.set(CMOS_SHUTDOWN, 0);
    // A VGA and a coprocessor, and drive A: where the machine has it.
    let floppy = config
        .floppy
        .as_ref()
        .map(|floppy| Fdc::cmos_type(floppy.drive));
    rtc.set(CMOS_FLOPPY, floppy.map_or(0, |drive| drive << 4));
    rtc.set(CMOS_EQUIPMENT, 0x06 | u8::from(floppy.is_some()));
    rtc.set(CMOS_BASE, 0x80);
    rtc.set(CMOS_BASE + 1, 0x02);
    let extended = (low.saturating_sub(ONE_MIB) >> 10).min(0xffff);
    for register in [CMOS_EXTENDED, CMOS_EXTENDED2] {
        rtc.set(register, extended as u8);
        rtc.set(register + 1, (extended >> 8) as u8);
    }
    let above_16m = (low.saturating_sub(16 * ONE_MIB) >> 16).min(0xffff);
    rtc.set(CMOS_ABOVE_16M, above_16m as u8);
    rtc.set(CMOS_ABOVE_16M + 1, (above_16m >> 8) as u8);
    for byte in 0..3 {
        rtc.set(CMOS_ABOVE_4G + byte, (high >> (16 + 8 * byte)) as u8);
    }
    rtc.set(CMOS_CPUS, (config.cpus - 1) as u8);
    // Addressing by LBA on the first disk; the boot order, which the
    // bootorder file gives for every device, falls back to the hard disk,
    // then the optical drive.
    rtc.set(CMOS_DISK_TRANSLATION, 1);
    rtc.set(CMOS_BOOT, 0x32);
    rtc.set(CMOS_BOOT_THIRD, 1);
}

/// Returns the firmware image aliased below 1 MiB.
pub(super) fn map(
    vm: &Arc<impl Vm + Send + 'static>,
    config: &Config,
    mmio: &Bus,
    tree: &mut Tree,
) -> Result<Memory> {
    let read_error = |path: &Path, e| Error::Config(format!("reading {}: {e}", path.display()));
    let Some(variables) = &config.variables else {
        let bios = fs::read(&config.firmware).map_err(|e| read_error(&config.firmware, e))?;
        if bios.len() < ROM_ALIAS_SIZE as usize || !bios.len().is_power_of_two() {
            return Err(Error::Config("the BIOS image has the wrong size".into()));
        }
        let base = HIGH_MEMORY - bios.len() as u64;
        let rom = memory::new(&[(base, bios.len())])?;
        rom.write_slice(&bios, GuestAddress(base))
            .map_err(|e| Error::Config(format!("loading the BIOS: {e}")))?;
        vm.map(&rom, Access::ReadOnly)?;
        return Ok(rom);
    };
    let code = File::open(&config.firmware).map_err(|e| read_error(&config.firmware, e))?;
    let store = OpenOptions::new()
        .read(true)
        .write(true)
        .open(variables)
        .map_err(|e| read_error(variables, e))?;
    let mut top = HIGH_MEMORY;
    let mut rom = None;
    for (mut file, writable) in [(code, false), (store, true)] {
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)
            .map_err(|e| Error::Config(format!("reading flash contents: {e}")))?;
        let size = contents.len() as u64;
        top -= size;
        let flash = memory::new(&[(top, contents.len())])?;
        flash
            .write_slice(&contents, GuestAddress(top))
            .map_err(|e| Error::Config(format!("loading flash: {e}")))?;
        let romd: pflash::Romd = {
            let (vm, flash) = (Arc::clone(vm), flash.clone());
            Box::new(move |mapped| match mapped {
                true => vm.map(&flash, Access::ReadOnly),
                false => vm.unmap(&flash),
            })
        };
        let file = writable.then_some(file);
        let bank = Arc::new(Pflash::new(flash.clone(), top, pflash::PC, file, romd)?);
        place(mmio, tree, top, &bank)?;
        rom.get_or_insert(flash);
    }
    Ok(rom.expect("two banks"))
}

pub(super) fn e820(low: u64, high: u64) -> Vec<u8> {
    let mut map = Vec::new();
    for (base, size) in [(0, low), (HIGH_MEMORY, high)] {
        if size != 0 {
            map.extend(base.to_le_bytes());
            map.extend(size.to_le_bytes());
            map.extend(E820_RAM.to_le_bytes());
        }
    }
    map
}

pub(super) fn items(
    cpus: u32,
    memory: u64,
    kernel: Option<&Kernel>,
) -> Result<Vec<(u16, Vec<u8>)>> {
    let cpus = (cpus as u16).to_le_bytes().to_vec();
    let mut numbered = vec![
        (FW_RAM_SIZE, memory.to_le_bytes().to_vec()),
        (FW_CPUS, cpus.clone()),
        (FW_MAX_CPUS, cpus),
        (FW_BOOT_MENU, vec![0, 0]),
    ];
    if let Some(kernel) = kernel {
        numbered.extend(kernel::items(kernel, true)?);
    }
    Ok(numbered)
}
