#![forbid(unsafe_code)]
use crate::protocol::registers::PAGE_BYTES;
pub(crate) const PRIMARY_LIMIT: usize = 16;
/// Sized above one page because Windows keeps two DMA buffers per engine and
/// waits for the older to finish before handing over the next; a single page
/// closes render passes mid-frame and serializes host decode with GPU work.
pub(crate) const BATCH_BYTES: u64 = 4 * PAGE_BYTES;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Full,
    Invalid,
    Memory,
}
#[derive(Default)]
pub(crate) struct Batch {
    pub(crate) bytes: Vec<u8>,
    pub(crate) allocations: Vec<u32>,
    pub(crate) primaries: Vec<u32>,
}
impl Batch {
    #[cfg(test)]
    pub(crate) fn append(
        &mut self,
        opcode: u32,
        words: &[u32],
        allocations: &[u32],
    ) -> Result<(), Error> {
        self.append_many(&[(opcode, words)], allocations, &[])
    }
    pub(crate) fn append_many(
        &mut self,
        packets: &[(u32, &[u32])],
        allocations: &[u32],
        primaries: &[u32],
    ) -> Result<(), Error> {
        let bytes = packets
            .iter()
            .try_fold(0usize, |sum, (_, words)| {
                words
                    .len()
                    .checked_mul(4)
                    .and_then(|n| n.checked_add(8))
                    .and_then(|n| sum.checked_add(n))
            })
            .ok_or(Error::Invalid)?;
        if bytes > PAGE_BYTES as usize
            || allocations.contains(&0)
            || primaries.iter().any(|p| !allocations.contains(p))
        {
            return Err(Error::Invalid);
        }
        let distinct = primaries
            .iter()
            .enumerate()
            .filter(|(i, p)| !primaries[..*i].contains(p))
            .count();
        if distinct > PRIMARY_LIMIT {
            return Err(Error::Invalid);
        }
        let added = primaries
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                self.primaries.binary_search(p).is_err() && !primaries[..*i].contains(p)
            })
            .count();
        if self.bytes.len() + bytes > BATCH_BYTES as usize
            || self.primaries.len() + added > PRIMARY_LIMIT
        {
            return Err(Error::Full);
        }
        // Reserve every output before changing any logical list.
        self.bytes.try_reserve(bytes).map_err(|_| Error::Memory)?;
        self.allocations
            .try_reserve(allocations.len())
            .map_err(|_| Error::Memory)?;
        self.primaries
            .try_reserve(added)
            .map_err(|_| Error::Memory)?;
        for (opcode, words) in packets {
            self.bytes.extend_from_slice(&opcode.to_le_bytes());
            self.bytes
                .extend_from_slice(&((words.len() * 4) as u32).to_le_bytes());
            for word in *words {
                self.bytes.extend_from_slice(&word.to_le_bytes());
            }
        }
        for allocation in allocations {
            if let Err(index) = self.allocations.binary_search(allocation) {
                self.allocations.insert(index, *allocation);
            }
        }
        for primary in primaries {
            if let Err(index) = self.primaries.binary_search(primary) {
                self.primaries.insert(index, *primary);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames_packets_and_keeps_one_sorted_reference_per_allocation() {
        let mut batch = Batch::default();
        batch.append(1244, &[7, 8], &[20, 5, 20]).unwrap();
        batch.append(1104, &[8], &[5, 19]).unwrap();
        assert_eq!(batch.allocations, [5, 19, 20]);
        assert_eq!(
            batch.bytes,
            [1244u32, 8, 7, 8, 1104, 4, 8]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
        );
        assert!(crate::protocol::svga::framing_valid(&batch.bytes));
    }
    #[test]
    fn a_packet_group_is_never_partially_admitted() {
        let mut batch = Batch::default();
        for _ in 1..BATCH_BYTES / PAGE_BYTES {
            batch
                .append(1, &vec![0; (PAGE_BYTES as usize - 8) / 4], &[4])
                .unwrap();
        }
        batch
            .append(1, &vec![0; (PAGE_BYTES as usize - 20) / 4], &[4])
            .unwrap();
        let original = batch.bytes.clone();
        assert_eq!(
            batch.append_many(&[(1201, &[0, 1, 16]), (1203, &[3, 0, 9, 0])], &[8], &[]),
            Err(Error::Full)
        );
        assert_eq!(batch.bytes, original);
        assert_eq!(batch.allocations, [4]);
        batch.bytes.clear();
        batch
            .append_many(&[(1201, &[0, 1, 16]), (1203, &[3, 0, 9, 0])], &[8], &[])
            .unwrap();
        assert!(crate::protocol::svga::framing_valid(&batch.bytes));
        assert_eq!(batch.bytes.len(), 44);
    }
}
