//! Transitions are serialized by the binding layer before publishing or freeing handles.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    InUse,
    Exhausted,
}

pub struct Lifetime {
    references: u32,
    live: bool,
}

/// The binding owns zeroed bitmap storage and returns IDs only after their
/// last device use has retired.
#[derive(Default)]
pub struct Ids {
    cursor: usize,
}
impl Ids {
    pub fn take(&mut self, bits: &mut [u8]) -> Result<u32, Error> {
        let words = bits.len() / 8;
        if words == 0 || words > u32::MAX as usize / 64 {
            return Err(Error::Invalid);
        }
        let start = self.cursor.min(words - 1);
        for at in (start..words).chain(0..start) {
            let word = u64::from_le_bytes(bits[at * 8..at * 8 + 8].try_into().unwrap());
            if word != u64::MAX {
                let bit = (!word).trailing_zeros();
                bits[at * 8..at * 8 + 8].copy_from_slice(&(word | 1 << bit).to_le_bytes());
                self.cursor = at;
                return Ok(at as u32 * 64 + bit);
            }
        }
        Err(Error::Exhausted)
    }
    pub fn release(&mut self, bits: &mut [u8], id: u32) -> Result<(), Error> {
        let at = id as usize / 64;
        let bytes = bits.get_mut(at * 8..at * 8 + 8).ok_or(Error::Invalid)?;
        let word = u64::from_le_bytes((*bytes).try_into().unwrap());
        let bit = 1 << (id % 64);
        if word & bit == 0 {
            return Err(Error::Invalid);
        }
        bytes.copy_from_slice(&(word & !bit).to_le_bytes());
        self.cursor = self.cursor.min(at);
        Ok(())
    }
}
impl Default for Lifetime {
    fn default() -> Self {
        Self::new()
    }
}
impl Lifetime {
    pub const fn new() -> Self {
        Self {
            references: 0,
            live: true,
        }
    }
    pub fn count(&self) -> u32 {
        self.references
    }
    pub fn retain(&mut self, count: u32) -> Result<(), Error> {
        if !self.live {
            return Err(Error::Invalid);
        }
        self.references = self.references.checked_add(count).ok_or(Error::Exhausted)?;
        Ok(())
    }
    pub fn release(&mut self, count: u32) -> Result<(), Error> {
        if !self.live {
            return Err(Error::Invalid);
        }
        self.references = self.references.checked_sub(count).ok_or(Error::Invalid)?;
        Ok(())
    }
    pub fn retire(&mut self) -> Result<(), Error> {
        self.retire_children(0)
    }
    pub fn retire_children(&mut self, count: u32) -> Result<(), Error> {
        if !self.live {
            return Err(Error::Invalid);
        }
        if self.references != count {
            return Err(Error::InUse);
        }
        self.live = false;
        Ok(())
    }
    pub fn restore(&mut self) {
        assert!(!self.live);
        self.live = true;
    }
    pub fn finish_children(&mut self, count: u32) {
        assert!(!self.live && self.references == count);
        self.references = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_owners_prevent_retirement_and_failed_batches_can_roll_back() {
        let mut allocation = Lifetime::new();
        allocation.retain(2).unwrap();
        assert_eq!(allocation.retire(), Err(Error::InUse));
        allocation.release(1).unwrap();
        assert_eq!(allocation.retire(), Err(Error::InUse));
        allocation.release(1).unwrap();
        allocation.retire().unwrap();
        assert_eq!(allocation.retire(), Err(Error::Invalid));
        allocation.restore();
        allocation.retain(1).unwrap();
        assert_eq!(allocation.count(), 1);
    }
}
