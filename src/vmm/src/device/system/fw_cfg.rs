use crate::device::reply;
use crate::{
    Result,
    bus::Device,
    memory::{Bytes, GuestAddress, Memory},
    snapshot::Snapshot,
    tree::{Describe, DeviceTree},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const SIZE: u64 = 0x18;

const DATA: u64 = 0x00;
const SELECTOR: u64 = 0x08;
const DMA: u64 = 0x10;

const SIGNATURE: u16 = 0x0000;
const ID: u16 = 0x0001;
const DIRECTORY: u16 = 0x0019;
const FIRST_FILE: u16 = 0x0020;
/// Traditional and DMA interfaces.
const FEATURES: u32 = 0b11;
const DMA_SIGNATURE: u64 = u64::from_be_bytes(*b"QEMU CFG");
const NAME: usize = 56;

const DMA_ERROR: u32 = 1 << 0;
const DMA_READ: u32 = 1 << 1;
const DMA_SKIP: u32 = 1 << 2;
const DMA_SELECT: u32 = 1 << 3;
const DMA_WRITE: u32 = 1 << 4;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    selector: u16,
    offset: usize,
    dma_high: u32,
}

pub struct FwCfg {
    memory: Memory,
    items: Vec<(u16, Vec<u8>)>,
    state: Mutex<State>,
}

impl FwCfg {
    pub fn new(
        memory: Memory,
        files: Vec<(String, Vec<u8>)>,
        numbered: Vec<(u16, Vec<u8>)>,
    ) -> Result<Self> {
        let mut directory = (files.len() as u32).to_be_bytes().to_vec();
        let mut items = vec![
            (SIGNATURE, b"QEMU".to_vec()),
            (ID, FEATURES.to_le_bytes().to_vec()),
        ];
        for (selector, (name, data)) in (FIRST_FILE..).zip(files) {
            if name.len() >= NAME {
                return Err(crate::Error::Config(format!(
                    "fw_cfg name {name} is too long"
                )));
            }
            directory.extend((data.len() as u32).to_be_bytes());
            directory.extend(selector.to_be_bytes());
            directory.extend([0; 2]);
            let mut field = [0; NAME];
            field[..name.len()].copy_from_slice(name.as_bytes());
            directory.extend(field);
            items.push((selector, data));
        }
        items.push((DIRECTORY, directory));
        items.extend(numbered);
        items.sort_by_key(|&(selector, _)| selector);
        Ok(Self {
            memory,
            items,
            state: Mutex::default(),
        })
    }

    fn item(&self, selector: u16) -> &[u8] {
        self.items
            .binary_search_by_key(&selector, |&(selector, _)| selector)
            .map_or(&[], |index| &self.items[index].1)
    }

    fn dma(&self, state: &mut State, address: u64) {
        let mut request = [0; 16];
        if self
            .memory
            .read_slice(&mut request, GuestAddress(address))
            .is_err()
        {
            return;
        }
        let control = u32::from_be_bytes(request[0..4].try_into().unwrap());
        let length = u32::from_be_bytes(request[4..8].try_into().unwrap()) as usize;
        let target = u64::from_be_bytes(request[8..16].try_into().unwrap());
        if control & DMA_SELECT != 0 {
            state.selector = (control >> 16) as u16;
            state.offset = 0;
        }
        let item = self.item(state.selector);
        let ok = if control & DMA_WRITE != 0 {
            false
        } else if control & DMA_READ != 0 {
            let start = state.offset.min(item.len());
            let end = state.offset.saturating_add(length).min(item.len());
            let zeros = [0; 4096];
            let tail = (end - start..length).step_by(zeros.len()).map(|at| {
                let len = (length - at).min(zeros.len());
                (at, &zeros[..len])
            });
            std::iter::once((0, &item[start..end]))
                .chain(tail)
                .all(|(at, bytes)| {
                    target
                        .checked_add(at as u64)
                        .is_some_and(|to| self.memory.write_slice(bytes, GuestAddress(to)).is_ok())
                })
        } else {
            true
        };
        if control & (DMA_READ | DMA_SKIP) != 0 {
            state.offset = state.offset.saturating_add(length);
        }
        let status = if ok { 0 } else { DMA_ERROR };
        // A request whose own address is unwritable has nowhere to report to.
        let _ = self
            .memory
            .write_slice(&status.to_be_bytes(), GuestAddress(address));
    }
}

impl Device for FwCfg {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        match offset {
            DATA..SELECTOR => {
                let item = self.item(state.selector);
                for byte in data.iter_mut() {
                    *byte = item.get(state.offset).copied().unwrap_or(0);
                    state.offset = state.offset.saturating_add(1);
                }
            }
            DMA => data.copy_from_slice(&DMA_SIGNATURE.to_be_bytes()[..data.len()]),
            _ => reply(data, 0),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        match (offset, data.len()) {
            (SELECTOR, 2) => {
                state.selector = u16::from_be_bytes(data.try_into().unwrap());
                state.offset = 0;
            }
            (DMA, 8) => self.dma(&mut state, u64::from_be_bytes(data.try_into().unwrap())),
            (DMA, 4) => state.dma_high = u32::from_be_bytes(data.try_into().unwrap()),
            (0x14, 4) => {
                let low = u32::from_be_bytes(data.try_into().unwrap());
                let address = u64::from(state.dma_high) << 32 | u64::from(low);
                self.dma(&mut state, address);
            }
            _ => {}
        }
    }
}

impl Snapshot for FwCfg {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

/// PC selector/data ports (selector is 16-bit little-endian, unlike MMIO).
pub const PORTS: u64 = 0x510;
pub const PORTS_SIZE: u64 = 2;
pub const DMA_PORTS: u64 = 0x514;
pub const DMA_PORTS_SIZE: u64 = 8;

pub struct Ports(pub Arc<FwCfg>);

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) {
        match offset {
            0 => data.fill(0),
            _ => self.0.read(DATA, data),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if offset == 0 && data.len() == 2 {
            self.0.write(SELECTOR, &[data[1], data[0]]);
        }
    }
}

pub struct DmaPorts(pub Arc<FwCfg>);

impl Device for DmaPorts {
    fn read(&self, offset: u64, data: &mut [u8]) {
        self.0.read(DMA + offset, data);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.0.write(DMA + offset, data);
    }
}

pub struct Description(pub u64);

impl Describe for Description {
    fn device_tree(
        &self,
        fdt: &mut vm_fdt::FdtWriter,
        _: &DeviceTree,
    ) -> std::result::Result<(), vm_fdt::Error> {
        let node = fdt.begin_node(&format!("fw-cfg@{:x}", self.0))?;
        fdt.property_string("compatible", "qemu,fw-cfg-mmio")?;
        fdt.property_array_u64("reg", &[self.0, SIZE])?;
        fdt.property_null("dma-coherent")?;
        fdt.end_node(node)
    }
}
