pub mod display;
#[forbid(unsafe_code)]
pub mod network;
#[forbid(unsafe_code)]
pub mod pci;
#[forbid(unsafe_code)]
pub mod sound;
#[forbid(unsafe_code)]
pub mod storage;
#[forbid(unsafe_code)]
pub mod system;
#[forbid(unsafe_code)]
pub mod usb;
#[forbid(unsafe_code)]
pub mod vga;
#[forbid(unsafe_code)]
pub mod virtio;
#[forbid(unsafe_code)]
pub mod vmport;

use crate::{
    bus::Device,
    tree::{Describe, Section},
};
use std::sync::Arc;
use thufur_vmm_protocol::DETENT;

/// System-bus device placed at a board-chosen base; saved under `/NAME@base`.
pub trait Platform: Send + Sync + 'static {
    const NAME: &'static str;

    /// `(offset_from_base, size, device)` register windows.
    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)>;

    fn section(self: &Arc<Self>) -> Arc<dyn Section>;

    fn description(&self, _base: u64) -> Option<Arc<dyn Describe>> {
        None
    }
}

pub trait Paced: Send + Sync {
    /// Moves the device to the current time; false when nothing runs, so the
    /// thread may sleep until [`Paced::wake`] wakes it.
    fn advance(&self) -> bool;
    /// What the guest wakes the thread through; a device without one keeps
    /// the thread polling.
    fn wake(&self) -> Option<&Wake> {
        None
    }
}

#[derive(Default)]
pub struct Wake(std::sync::Mutex<Option<std::thread::Thread>>);

impl Wake {
    pub fn set(&self, thread: Option<std::thread::Thread>) {
        *self.0.lock().unwrap() = thread;
    }

    pub fn wake(&self) {
        if let Some(thread) = &*self.0.lock().unwrap() {
            thread.unpark();
        }
    }
}

pub fn value(data: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    bytes[..data.len()].copy_from_slice(data);
    u64::from_le_bytes(bytes)
}

pub fn reply(data: &mut [u8], value: u64) {
    let len = data.len();
    data.copy_from_slice(&value.to_le_bytes()[..len]);
}

#[derive(Clone, Copy, Default)]
struct Detents(i16);

impl Detents {
    fn add(&mut self, turn: i16) -> i16 {
        let sum = i32::from(self.0) + i32::from(turn);
        let detent = i32::from(DETENT);
        self.0 = (sum % detent) as i16;
        (sum / detent) as i16
    }
}

fn split(
    offset: u64,
    len: usize,
    layout: impl Fn(u64) -> (u64, u64),
    mut each: impl FnMut(u64, u32, u32),
) {
    let (mut at, end) = (offset, offset + len as u64);
    while at < end {
        let (base, size) = layout(at);
        let stop = end.min(base + size);
        let bits = 8 * (stop - at);
        let mask = ((u64::MAX >> (64 - bits)) << (8 * (at - base))) as u32;
        each(base, mask, (8 * (at - offset)) as u32);
        at = stop;
    }
}

fn read_split(
    offset: u64,
    data: &mut [u8],
    layout: impl Fn(u64) -> (u64, u64),
    mut read: impl FnMut(u64) -> u32,
) {
    let mut result = 0;
    split(offset, data.len(), layout, |base, mask, at| {
        result |= u64::from((read(base) & mask) >> mask.trailing_zeros()) << at;
    });
    reply(data, result);
}

fn write_split(
    offset: u64,
    data: &[u8],
    layout: impl Fn(u64) -> (u64, u64),
    mut write: impl FnMut(u64, u32, u32),
) {
    let bytes = value(data);
    split(offset, data.len(), layout, |base, mask, at| {
        write(
            base,
            ((bytes >> at) as u32) << mask.trailing_zeros() & mask,
            mask,
        );
    });
}

fn primecell_id(offset: u64, peripheral: [u8; 4]) -> Option<u64> {
    const CELL: [u8; 4] = [0x0d, 0xf0, 0x05, 0xb1];
    match offset {
        0xfe0..0xff0 => Some(u64::from(peripheral[(offset - 0xfe0) as usize / 4])),
        0xff0..0x1000 => Some(u64::from(CELL[(offset - 0xff0) as usize / 4])),
        _ => None,
    }
}

fn primecell_node(
    fdt: &mut vm_fdt::FdtWriter,
    (name, compatible): (&str, &str),
    (base, size): (u64, u64),
    clocks: &[&str],
    clock: u32,
    interrupt: Option<[u32; 3]>,
) -> std::result::Result<(), vm_fdt::Error> {
    let node = fdt.begin_node(&format!("{name}@{base:x}"))?;
    fdt.property_string_list(
        "compatible",
        vec![compatible.into(), "arm,primecell".into()],
    )?;
    fdt.property_array_u64("reg", &[base, size])?;
    if let Some(interrupt) = interrupt {
        fdt.property_array_u32("interrupts", &interrupt)?;
    }
    fdt.property_array_u32("clocks", &vec![clock; clocks.len()])?;
    fdt.property_string_list(
        "clock-names",
        clocks.iter().map(|&name| name.into()).collect(),
    )?;
    fdt.end_node(node)
}
