pub fn first(words: &[u64], bits: u32) -> u32 {
    let count = bits.div_ceil(64) as usize;
    if words.len() < count {
        return bits;
    }
    for (index, &word) in words[..count].iter().enumerate() {
        let remaining = (bits - index as u32 * 64).min(64);
        let free = !word & (u64::MAX >> (64 - remaining));
        if free != 0 {
            return index as u32 * 64 + free.trailing_zeros();
        }
    }
    bits
}

pub fn test(words: &[u64], bits: u32, slot: u32) -> bool {
    slot < bits
        && words
            .get(slot as usize / 64)
            .is_some_and(|word| word & (1 << (slot % 64)) != 0)
}

pub fn update(words: &mut [u64], bits: u32, slot: u32, occupied: bool) -> bool {
    if slot >= bits {
        return false;
    }
    let Some(word) = words.get_mut(slot as usize / 64) else {
        return false;
    };
    let mask = 1 << (slot % 64);
    let changed = (*word & mask != 0) != occupied;
    if occupied {
        *word |= mask;
    } else {
        *word &= !mask;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_or_short_views_preserve_occupancy() {
        let mut words = [u64::MAX];
        assert_eq!(first(&[], 0), 0);
        assert_eq!(first(&words, 63), 63);
        assert_eq!(first(&words, 65), 65);
        for slot in [64, 65, u32::MAX] {
            assert!(!test(&words, 64, slot));
            assert!(!update(&mut words, 64, slot, true));
            assert_eq!(words, [u64::MAX]);
        }
        assert!(!update(&mut [], 1, 0, true));
    }
}
