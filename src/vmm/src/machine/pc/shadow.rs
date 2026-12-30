use super::{HIGH_MEMORY, ONE_MIB};
use crate::{
    Error, Result,
    bus::Device,
    device::system::piix::{PAM_REGIONS, Shadow},
    exec::x86::X86Vm,
    memory::{self, Bytes, GuestAddress, Memory},
    report::{self, Source},
};
use std::sync::{Arc, Mutex};

pub(super) const SHADOW: u64 = 0xc_0000;
pub(super) const SHADOW_SIZE: u64 = ONE_MIB - SHADOW;
const BLOCK: u64 = 0x4000;
const ROM_ALIAS: u64 = 0xe_0000;
pub(super) const ROM_ALIAS_SIZE: u64 = ONE_MIB - ROM_ALIAS;

pub(super) struct Shadows<V> {
    vm: Arc<V>,
    ram: Memory,
    rom: Memory,
    empty: Memory,
    regions: Mutex<[Region; PAM_REGIONS]>,
}

#[derive(Default)]
struct Region {
    read: Option<bool>,
    write: bool,
}

fn region(index: usize) -> (u64, u64) {
    match index {
        0 => (0xf_0000, 0x1_0000),
        index => (SHADOW + (index as u64 - 1) * BLOCK, BLOCK),
    }
}

impl<V: X86Vm> Shadows<V> {
    pub(super) fn new(vm: Arc<V>, ram: Memory, rom: Memory) -> Result<Arc<Self>> {
        // Map empty option ROM slots directly because firmware scans can
        // use vector loads that the MMIO emulator cannot handle.
        let empty = memory::new(&[(0, BLOCK as usize)])?;
        empty
            .write_slice(&vec![0xff; BLOCK as usize], GuestAddress(0))
            .map_err(|e| Error::Config(format!("initializing the option ROM window: {e}")))?;
        let shadows = Arc::new(Self {
            vm,
            ram,
            rom,
            empty,
            regions: Mutex::default(),
        });
        for index in 0..PAM_REGIONS {
            shadows.remap(index, false, false)?;
        }
        Ok(shadows)
    }

    fn remap(&self, index: usize, read: bool, write: bool) -> Result<()> {
        let mut regions = self.regions.lock().unwrap();
        let state = &mut regions[index];
        if state.read == Some(read) && (!read || state.write == write) {
            state.write = write;
            return Ok(());
        }
        let (base, size) = region(index);
        if state.read.is_some() {
            self.vm.unmap_part(base)?;
            state.read = None;
        }
        state.write = write;
        let (memory, source) = if read {
            (&self.ram, base)
        } else if base >= ROM_ALIAS {
            (&self.rom, HIGH_MEMORY - ONE_MIB + base)
        } else {
            (&self.empty, 0)
        };
        // PAM can send writes to shadow RAM while reads still come from
        // ROM. Keep ROM read-only so the bus receives those writes.
        self.vm
            .map_part(memory, source, size, base, read && write)?;
        state.read = Some(read);
        Ok(())
    }
}

impl<V: X86Vm> Shadow for Shadows<V> {
    fn set(&self, index: usize, read: bool, write: bool) {
        if let Err(error) = self.remap(index, read, write) {
            report::error(
                Source::Vmm,
                format!("Mapping BIOS shadow memory failed: {error}"),
            );
        }
    }
}

impl<V: X86Vm> Device for Shadows<V> {
    fn read(&self, _: u64, data: &mut [u8]) {
        data.fill(0xff);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let address = SHADOW + offset;
        let index = match address {
            0xf_0000.. => 0,
            _ => 1 + (offset / BLOCK) as usize,
        };
        if self.regions.lock().unwrap()[index].write {
            let _ = self.ram.write_slice(data, GuestAddress(address));
        }
    }
}

#[test]
fn empty_option_rom_reads_stay_off_the_bus() {
    let vm = crate::exec::X86Backend::for_test();
    let ram = memory::new(&[(SHADOW, SHADOW_SIZE as usize)]).unwrap();
    let rom = memory::new(&[(HIGH_MEMORY - ROM_ALIAS_SIZE, ROM_ALIAS_SIZE as usize)]).unwrap();
    for (address, byte) in [(0xfffe_0000, 0xe0), (0xffff_0000, 0xf0)] {
        rom.write_slice(&[byte; 32], GuestAddress(address)).unwrap();
    }
    let shadows = Shadows::new(Arc::clone(&vm), ram, rom).unwrap();
    let translator = vm.translator();
    let read = |address| {
        let mut bytes = [0; 32];
        assert!(translator.peek(address, &mut bytes));
        bytes
    };

    assert_eq!(read(SHADOW), [0xff; 32]);
    assert_eq!(read(ROM_ALIAS - 32), [0xff; 32]);
    assert_eq!(read(ROM_ALIAS), [0xe0; 32]);
    assert_eq!(read(0xf_0000), [0xf0; 32]);
    shadows.set(1, false, true);
    assert!(!translator.poke(SHADOW, &[0x55]));
    shadows.write(0, &[0x55; 32]);
    assert_eq!(read(SHADOW), [0xff; 32]);
    shadows.set(1, false, false);
    shadows.write(0, &[0xaa; 32]);
    shadows.set(1, true, false);
    assert_eq!(read(SHADOW), [0x55; 32]);
    assert!(!translator.poke(SHADOW, &[0xaa]));
    shadows.set(1, true, true);
    assert!(translator.poke(SHADOW, &[0xaa]));
    shadows.set(1, false, false);
    assert_eq!(read(SHADOW), [0xff; 32]);
}
