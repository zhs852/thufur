use super::Range;
use zerocopy::FromZeros;

const WORK_LIMIT: u32 = 1 << 20;

#[repr(C)]
#[derive(Clone, Copy, Default, FromZeros)]
pub struct Cursor {
    pub offset: u64,
    pub range: u32,
}

fn charge(work: &mut Option<&mut u32>) -> bool {
    let Some(work) = work.as_deref_mut() else {
        return true;
    };
    if *work >= WORK_LIMIT {
        return false;
    }
    *work += 1;
    true
}

pub fn access(
    ranges: &[Range],
    length: u64,
    cursor: &mut Cursor,
    mut offset: u64,
    mut bytes: u64,
    mut work: Option<&mut u32>,
    mut visit: impl FnMut(u64, u64, u64, Option<&mut u32>) -> bool,
) -> bool {
    if offset > length || bytes > length - offset {
        return false;
    }
    let requested_offset = offset;
    let mut first = 0;
    if bytes != 0 && (cursor.range as usize) < ranges.len() && offset >= cursor.offset {
        first = cursor.range as usize;
        offset -= cursor.offset;
    }
    let mut located = false;
    let mut transferred = 0;
    let mut index = first;
    while bytes != 0 && index < ranges.len() {
        let range = &ranges[index];
        if !charge(&mut work) {
            return false;
        }
        if offset >= range.length {
            offset -= range.length;
            index += 1;
            continue;
        }
        if !located {
            cursor.range = index as u32;
            cursor.offset = requested_offset - offset;
            located = true;
        }
        let mut chunk = bytes.min(range.length - offset);
        let Some(address) = range.address.checked_add(offset) else {
            return false;
        };
        if address.checked_add(chunk).is_none() {
            return false;
        }
        while chunk < bytes && index + 1 < ranges.len() {
            let next = &ranges[index + 1];
            if Some(next.address) != address.checked_add(chunk)
                || next.address.checked_add(next.length).is_none()
            {
                break;
            }
            if !charge(&mut work) {
                return false;
            }
            chunk += (bytes - chunk).min(next.length);
            index += 1;
        }
        if !visit(address, transferred, chunk, work.as_deref_mut()) {
            return false;
        }
        transferred += chunk;
        bytes -= chunk;
        offset = 0;
        index += 1;
    }
    bytes == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_spans_and_exhausted_work_never_reach_the_host() {
        let ranges = [Range {
            address: 0x1000,
            length: 16,
        }];
        let mut cursor = Cursor::default();
        for (offset, bytes) in [(15, 2), (17, 0), (u64::MAX, 2)] {
            assert!(!access(
                &ranges,
                16,
                &mut cursor,
                offset,
                bytes,
                None,
                |_, _, _, _| { panic!("out-of-bounds transfer reached the host") }
            ));
        }
        for mut work in [WORK_LIMIT, u32::MAX] {
            assert!(!access(
                &ranges,
                16,
                &mut cursor,
                0,
                16,
                Some(&mut work),
                |_, _, _, _| { panic!("exhausted transfer reached the host") }
            ));
            assert!(work >= WORK_LIMIT);
        }
        let overflowing = [Range {
            address: u64::MAX - 3,
            length: 8,
        }];
        assert!(!access(
            &overflowing,
            8,
            &mut cursor,
            0,
            8,
            None,
            |_, _, _, _| { panic!("overflowing physical address reached the host") }
        ));
        assert!(access(&[], 0, &mut cursor, 0, 0, None, |_, _, _, _| {
            panic!("empty transfer reached the host")
        }));
    }
}
