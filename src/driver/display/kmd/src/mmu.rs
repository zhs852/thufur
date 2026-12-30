#![forbid(unsafe_code)]
use crate::protocol::registers::PAGE_BYTES;

pub const VA_BITS: u32 = 40;
pub const LEAF_BITS: u32 = 14;
pub const TABLE_BYTES: u32 = (1 << LEAF_BITS) * 8;

pub fn root_bytes(entries: u32) -> Option<u64> {
    if entries == 0 || entries > 1 << (VA_BITS - LEAF_BITS - 12) {
        return None;
    }
    Some((u64::from(entries) * 8).div_ceil(PAGE_BYTES) * PAGE_BYTES)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pte {
    Invalid,
    Local { address: u64, writable: bool },
    System { address: u64, writable: bool },
    Aperture { address: u64, writable: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Buffer,
}
