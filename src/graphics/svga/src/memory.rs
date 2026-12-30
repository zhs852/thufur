use zerocopy::FromZeros;
mod access;
#[forbid(unsafe_code)]
mod index;
mod objects;
pub use access::{Cursor, access};
pub use index::Index;
pub use objects::{
    ENTRY_BYTES, Mob, ObjectCommand, entry_offset, object_command, table_admit, table_contents,
};
use std::{ffi::CStr, mem::MaybeUninit};
const PAGE: u64 = 4096;
/// D3D11 resource ceiling; every buffer, image and memory object fits it.
pub use thufur_driver_protocol::allocation::{RESOURCE_BYTES, resource_limit};
/// Host-only storage for derived images and transient operation inputs.
pub const WORKING_SET_BYTES: u64 = 768 << 20;
pub const TRANSIENT_BYTES: u64 = 1 << 30;

/// Whether `bytes` replacing `replaced` of the `resident` bytes stay within
/// `budget`, and the old and new storage together within twice it while
/// both exist.
pub fn resource_fits(budget: u64, resident: u64, replaced: u64, bytes: u64) -> bool {
    replaced <= resident
        && resident
            .checked_sub(replaced)
            .and_then(|used| used.checked_add(bytes))
            .is_some_and(|total| total <= budget)
        && resident
            .checked_add(bytes)
            .is_some_and(|peak| peak <= budget.saturating_mul(2))
}

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct Range {
    pub address: u64,
    pub length: u64,
}
pub fn gmr(
    base: u32,
    output: &mut [MaybeUninit<Range>],
    mut read: impl FnMut(u64, &mut [u8]) -> bool,
) -> Result<(usize, u64), &'static CStr> {
    let (mut table, mut offset, mut count, mut length) = (u64::from(base) * PAGE, 0, 0, 0u64);
    for _ in 0..4096 {
        if offset + 8 > PAGE {
            return Err(c"descriptor page has no link entry");
        }
        let mut bytes = [0; 8];
        if !read(table + offset, &mut bytes) {
            return Err(c"could not read descriptor from guest memory");
        }
        let ppn = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let pages = u32::from_le_bytes(bytes[4..].try_into().unwrap());
        match (ppn, pages) {
            (0, 0) => return Ok((count, length)),
            (ppn, 0) => {
                table = u64::from(ppn) * PAGE;
                offset = 0;
            }
            (0, _) => return Err(c"zero PPN with a nonzero page count"),
            _ => {
                let range = Range {
                    address: u64::from(ppn) * PAGE,
                    length: u64::from(pages) * PAGE,
                };
                length = length
                    .checked_add(range.length)
                    .ok_or(c"GMR byte length overflow")?;
                output
                    .get_mut(count)
                    .ok_or(c"descriptor chain did not terminate")?
                    .write(range);
                count += 1;
                offset += 8;
            }
        }
    }
    Err(c"descriptor chain did not terminate")
}
pub fn mob(
    base: u64,
    bytes: u32,
    format: u32,
    output: &mut [MaybeUninit<Range>],
    mut read: impl FnMut(u64, &mut [u8]) -> bool,
) -> Option<(usize, u64)> {
    let stride = if format >= 4 { 8 } else { 4 };
    let depth = if format >= 4 { format - 4 } else { format };
    if bytes == 0
        || bytes > RESOURCE_BYTES
        || format > 6
        || base > u64::MAX / PAGE
        || (depth == 0 && u64::from(bytes) > PAGE)
        || (depth == 1 && u64::from(bytes) > PAGE * PAGE / stride)
    {
        return None;
    }
    if format == 3 {
        let address = base.checked_mul(PAGE)?;
        address.checked_add(u64::from(bytes))?;
        output.get_mut(0)?.write(Range {
            address,
            length: u64::from(bytes),
        });
        return Some((1, u64::from(bytes)));
    }
    let pages = u64::from(bytes).div_ceil(PAGE);
    if output.len() < pages as usize {
        return None;
    }
    let mut leaf = base;
    let entries = PAGE / stride;
    let entry = |data: &[u8]| {
        if stride == 8 {
            u64::from_le_bytes(data.try_into().unwrap())
        } else {
            u64::from(u32::from_le_bytes(data.try_into().unwrap()))
        }
    };
    let mut table = [0; PAGE as usize];
    for index in 0..pages {
        let page = if depth > 0 {
            if index % entries == 0 {
                if depth == 2 {
                    let address = base
                        .checked_mul(PAGE)?
                        .checked_add(index / entries * stride)?;
                    let mut data = [0; 8];
                    address.checked_add(stride)?;
                    if !read(address, &mut data[..stride as usize]) {
                        return None;
                    }
                    leaf = entry(&data[..stride as usize]);
                }
                let bytes = (pages - index).min(entries) * stride;
                let address = leaf.checked_mul(PAGE)?;
                address.checked_add(bytes)?;
                if !read(address, &mut table[..bytes as usize]) {
                    return None;
                }
            }
            let at = (index % entries * stride) as usize;
            entry(&table[at..at + stride as usize])
        } else {
            base
        };
        let address = page.checked_mul(PAGE)?;
        let length = PAGE.min(u64::from(bytes) - index * PAGE);
        address.checked_add(length)?;
        output[index as usize].write(Range { address, length });
    }
    Some((pages as usize, u64::from(bytes)))
}

pub fn remap(
    words: &[u32],
    stride: usize,
    single: bool,
    output: &mut [MaybeUninit<Range>],
) -> bool {
    if !matches!(stride, 1 | 2) || words.len() != stride * if single { 1 } else { output.len() } {
        return false;
    }
    for (i, out) in output.iter_mut().enumerate() {
        let at = if single { 0 } else { i * stride };
        let ppn = u64::from(words[at])
            | if stride == 2 {
                u64::from(words[at + 1]) << 32
            } else {
                0
            };
        if ppn > (u64::MAX - PAGE) / PAGE {
            return false;
        }
        out.write(Range {
            address: if ppn == 0 { u64::MAX } else { ppn * PAGE },
            length: PAGE,
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mob_leaf_batches_preserve_page_addresses_and_tail() {
        for stride in [4, 8] {
            let entries = PAGE / stride;
            let pages = entries + 3;
            let bytes = ((pages - 1) * PAGE + 13) as u32;
            let mut output = vec![MaybeUninit::uninit(); pages as usize];
            let mut reads = Vec::new();
            let result = mob(
                1,
                bytes,
                if stride == 8 { 6 } else { 2 },
                &mut output,
                |address, data| {
                    reads.push((address, data.len()));
                    let words: Vec<_> = match address {
                        PAGE => vec![2],
                        at if at == PAGE + stride => vec![3],
                        at if at == 2 * PAGE => (0..entries).map(|i| 0x800 + i * 3).collect(),
                        at if at == 3 * PAGE => (entries..pages).map(|i| 0x800 + i * 3).collect(),
                        _ => return false,
                    };
                    if data.len() != words.len() * stride as usize {
                        return false;
                    }
                    for (out, word) in data.chunks_exact_mut(stride as usize).zip(words) {
                        out.copy_from_slice(&word.to_le_bytes()[..stride as usize]);
                    }
                    true
                },
            );
            assert_eq!(result, Some((pages as usize, u64::from(bytes))));
            assert_eq!(
                reads,
                [
                    (PAGE, stride as usize),
                    (2 * PAGE, PAGE as usize),
                    (PAGE + stride, stride as usize),
                    (3 * PAGE, 3 * stride as usize)
                ]
            );
            for (i, range) in output.iter().enumerate() {
                // SAFETY: Success initializes exactly the returned page count.
                let range = unsafe { range.assume_init_ref() };
                assert_eq!(range.address, (0x800 + i as u64 * 3) * PAGE);
                assert_eq!(
                    range.length,
                    if i + 1 == pages as usize { 13 } else { PAGE }
                );
            }
            assert!(
                mob(
                    1,
                    bytes,
                    if stride == 8 { 6 } else { 2 },
                    &mut output,
                    |_, _| false
                )
                .is_none()
            );
        }
    }
}
