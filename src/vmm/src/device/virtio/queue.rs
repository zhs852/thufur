use crate::device::pci::Dma;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};
use vm_memory::GuestAddress;

pub const MAX_SIZE: u16 = 256;
const MAX_INDIRECT: u32 = 1024;
const MAX_BYTES: u64 = 4 << 20;

const NEXT: u16 = 1;
const WRITE: u16 = 2;
const INDIRECT: u16 = 4;
const NO_INTERRUPT: u16 = 1;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Queue {
    pub size: u16,
    pub enabled: bool,
    pub descriptors: u64,
    pub available: u64,
    pub used: u64,
    next_available: u16,
    next_used: u16,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            size: MAX_SIZE,
            enabled: false,
            descriptors: 0,
            available: 0,
            used: 0,
            next_available: 0,
            next_used: 0,
        }
    }
}

pub struct Chain {
    pub head: u16,
    pub resets: u32,
    readable: Vec<(u64, u32)>,
    writable: Vec<(u64, u32)>,
}

struct Descriptor {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}

fn descriptor(dma: &Dma, table: u64, index: u32) -> Option<Descriptor> {
    let mut bytes = [0; 16];
    dma.read_slice(&mut bytes, GuestAddress(table + u64::from(index) * 16))
        .ok()?;
    Some(Descriptor {
        address: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        length: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        flags: u16::from_le_bytes([bytes[12], bytes[13]]),
        next: u16::from_le_bytes([bytes[14], bytes[15]]),
    })
}

impl Queue {
    pub fn pop(&mut self, dma: &Dma, indirect: bool, resets: u32) -> Option<Chain> {
        if !self.enabled || self.size == 0 {
            return None;
        }
        let made: u16 = dma.read_obj(GuestAddress(self.available + 2)).ok()?;
        if made == self.next_available {
            return None;
        }
        // The ring's entries before its index.
        fence(Ordering::Acquire);
        let slot = u64::from(self.next_available % self.size);
        let head: u16 = dma
            .read_obj(GuestAddress(self.available + 4 + 2 * slot))
            .ok()?;
        self.next_available = self.next_available.wrapping_add(1);
        let mut chain = Chain {
            head,
            resets,
            readable: Vec::new(),
            writable: Vec::new(),
        };
        if self.walk(dma, indirect, &mut chain).is_none() {
            chain.readable.clear();
            chain.writable.clear();
        }
        Some(chain)
    }

    fn walk(&self, dma: &Dma, indirect: bool, chain: &mut Chain) -> Option<()> {
        let (mut table, mut count) = (self.descriptors, u32::from(self.size));
        let mut index = u32::from(chain.head);
        let mut nested = false;
        let mut total = 0u64;
        for _ in 0..MAX_INDIRECT + u32::from(MAX_SIZE) {
            if index >= count {
                return None;
            }
            let found = descriptor(dma, table, index)?;
            if found.flags & INDIRECT != 0 {
                if !indirect || nested || found.length % 16 != 0 {
                    return None;
                }
                let entries = found.length / 16;
                if entries == 0 || entries > MAX_INDIRECT {
                    return None;
                }
                (table, count, index, nested) = (found.address, entries, 0, true);
                continue;
            }
            total += u64::from(found.length);
            if total > MAX_BYTES {
                return None;
            }
            let buffer = (found.address, found.length);
            if found.flags & WRITE != 0 {
                chain.writable.push(buffer);
            } else if chain.writable.is_empty() {
                chain.readable.push(buffer);
            } else {
                return None;
            }
            if found.flags & NEXT == 0 {
                return Some(());
            }
            index = u32::from(found.next);
        }
        None
    }

    pub fn push(&mut self, dma: &Dma, head: u16, written: u32) -> bool {
        if !self.enabled || self.size == 0 {
            return false;
        }
        let slot = u64::from(self.next_used % self.size);
        let mut element = [0; 8];
        element[..4].copy_from_slice(&u32::from(head).to_le_bytes());
        element[4..].copy_from_slice(&written.to_le_bytes());
        let at = GuestAddress(self.used + 4 + 8 * slot);
        if dma.write_slice(&element, at).is_err() {
            return false;
        }
        self.next_used = self.next_used.wrapping_add(1);
        // The entry before the index that publishes it.
        fence(Ordering::Release);
        if dma
            .write_obj(self.next_used, GuestAddress(self.used + 2))
            .is_err()
        {
            return false;
        }
        // The index before the driver's flags, which it may have set as it
        // stopped looking.
        fence(Ordering::SeqCst);
        let flags: u16 = dma
            .read_obj(GuestAddress(self.available))
            .unwrap_or_default();
        flags & NO_INTERRUPT == 0
    }
}

impl Chain {
    pub fn read(&self, dma: &Dma) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        for &(address, length) in &self.readable {
            let start = bytes.len();
            bytes.resize(start + length as usize, 0);
            dma.read_slice(&mut bytes[start..], GuestAddress(address))
                .ok()?;
        }
        Some(bytes)
    }

    pub fn room(&self) -> usize {
        self.writable
            .iter()
            .map(|&(_, length)| length as usize)
            .sum()
    }

    pub fn write(&self, dma: &Dma, mut bytes: &[u8]) -> u32 {
        let mut written = 0;
        for &(address, length) in &self.writable {
            if bytes.is_empty() {
                break;
            }
            let part = bytes.len().min(length as usize);
            if dma
                .write_slice(&bytes[..part], GuestAddress(address))
                .is_err()
            {
                break;
            }
            written += part as u32;
            bytes = &bytes[part..];
        }
        written
    }
}
