//! Thufur device/driver wire contract. All addresses and words are little endian.
#![no_std]
#![forbid(unsafe_code)]

pub mod allocation;
pub mod clear;
pub mod context;
pub mod cursor;
pub mod display;
pub mod dx12;
pub mod kernel;
pub mod node;
pub mod paging;
pub mod pipeline;
pub mod registers;
pub mod svga;
pub mod svga3d;
use core::sync::atomic::{AtomicU64, Ordering};
use registers::*;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AdapterInfo {
    pub device_fences: u32,
    pub fl11_formats: u32,
    /// The bits of a D3D12 VA window; zero without D3D12.
    pub window_bits: u32,
    pub binding_tier: u32,
    pub d3d12_features: u32,
    pub capabilities: [u32; TRADITIONAL_CAPABILITIES],
    pub d3d12_formats: [u8; D3D12_FORMATS],
}

/// The traditional capability indices, below the DX ones.
pub const TRADITIONAL_CAPABILITIES: usize = 95;

pub const D3D12_FORMATS: usize = 152;

impl Default for AdapterInfo {
    fn default() -> Self {
        Self {
            device_fences: 0,
            fl11_formats: 0,
            window_bits: 0,
            binding_tier: 0,
            d3d12_features: 0,
            capabilities: [0; TRADITIONAL_CAPABILITIES],
            d3d12_formats: [0; D3D12_FORMATS],
        }
    }
}

/// Host publication and the KMD's ISR use the same little-endian fence word.
pub fn publish_fence(word: &AtomicU64, serial: u64) {
    word.store(serial.to_le(), Ordering::Release);
}

pub fn completed_fence(word: &AtomicU64) -> u64 {
    u64::from_le(word.load(Ordering::Acquire))
}

fn word(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}
fn wide(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

/// A snapshot of one ring descriptor. OS IDs have no ordering meaning.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Descriptor {
    pub serial: u64,
    pub address: u64,
    pub context: u32,
    pub os_id: u32,
    pub flags: u32,
    pub bytes: u32,
}

impl Descriptor {
    pub fn decode(data: &[u8; DESCRIPTOR_BYTES]) -> Self {
        Self {
            serial: wide(data, 0),
            os_id: word(data, 8),
            context: word(data, 12),
            flags: word(data, 16),
            address: wide(data, 24),
            bytes: word(data, 32),
        }
    }

    pub fn encode(self) -> [u8; DESCRIPTOR_BYTES] {
        let mut data = [0; DESCRIPTOR_BYTES];
        data[0..8].copy_from_slice(&self.serial.to_le_bytes());
        data[8..12].copy_from_slice(&self.os_id.to_le_bytes());
        data[12..16].copy_from_slice(&self.context.to_le_bytes());
        data[16..20].copy_from_slice(&self.flags.to_le_bytes());
        data[24..32].copy_from_slice(&self.address.to_le_bytes());
        data[32..36].copy_from_slice(&self.bytes.to_le_bytes());
        data
    }

    /// Only a matching serial is consumed, even if another field is invalid.
    pub fn validate(data: &[u8; DESCRIPTOR_BYTES], last: u64) -> Result<Self, u32> {
        let d = Self::decode(data);
        if last.checked_add(1) != Some(d.serial) {
            return Err(FAULT_SERIAL);
        }
        if d.flags & !FLAGS != 0
            || word(data, 20) != 0 // The ring selects the node.
            || data[36..].iter().any(|&b| b != 0)
            || d.bytes > MAX_DMA_BYTES
            || (d.address | u64::from(d.bytes)) & 3 != 0
            || d.address.checked_add(u64::from(d.bytes)).is_none()
        {
            return Err(FAULT_DESCRIPTOR);
        }
        Ok(d)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub serial: u64,
    pub context: u32,
    pub offset: u32,
    pub reason: u32,
    pub kind: u32,
    pub request: u32,
}

impl Record {
    pub fn decode(data: &[u8; RECORD_BYTES]) -> Option<Self> {
        let r = Self {
            serial: wide(data, 0),
            context: word(data, 8),
            offset: word(data, 12),
            reason: word(data, 16),
            kind: word(data, 20),
            request: word(data, 24),
        };
        (data[28..].iter().all(|&b| b == 0) && (RECORD_FAULT..=RECORD_RESET).contains(&r.kind))
            .then_some(r)
    }

    pub fn encode(self) -> [u8; RECORD_BYTES] {
        let mut data = [0; RECORD_BYTES];
        data[..8].copy_from_slice(&self.serial.to_le_bytes());
        for (i, value) in [
            self.context,
            self.offset,
            self.reason,
            self.kind,
            self.request,
        ]
        .into_iter()
        .enumerate()
        {
            data[8 + i * 4..12 + i * 4].copy_from_slice(&value.to_le_bytes());
        }
        data
    }
}

pub fn ring_valid(base: u64, entries: u32, stride: u64) -> bool {
    base != 0
        && base & 63 == 0
        && entries.is_power_of_two()
        && (2..=MAX_RING_ENTRIES).contains(&entries)
        && base.checked_add(u64::from(entries) * stride).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_descriptor_cannot_alias_node_or_payload() {
        let d = Descriptor {
            serial: 1,
            address: 0x1000,
            bytes: 4,
            ..Descriptor::default()
        };
        for offset in [20, 36, 63] {
            let mut data = d.encode();
            data[offset] = 1;
            assert_eq!(Descriptor::validate(&data, 0), Err(FAULT_DESCRIPTOR));
        }
        assert!(ring_valid(0x1000, 256, 64));
        assert!(!ring_valid(u64::MAX - 63, 2, 64));
    }
}
