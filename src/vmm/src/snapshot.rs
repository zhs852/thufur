//! Saved state. Every device keeps its state in a serde structure apart from
//! its runtime handles; the machine encodes them together with postcard, under
//! the saved machine's format version, so a device's structure is part of that
//! format and changes only with a migration.
use crate::{Error, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// A device whose state survives save and restore.
pub trait Snapshot {
    type State: Serialize + DeserializeOwned;
    fn save(&self) -> Self::State;
    fn restore(&self, state: Self::State) -> Result<()>;
}

pub fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    postcard::to_allocvec(value).map_err(|e| Error::State(format!("encoding saved state: {e}")))
}

/// Decodes `bytes` whole: a structure that lost a field leaves bytes over,
/// which is as much a different layout as one that gained a field.
pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    match postcard::take_from_bytes(bytes) {
        Ok((value, [])) => Ok(value),
        Ok((_, rest)) => Err(Error::State(format!(
            "decoding saved state: {} bytes over",
            rest.len()
        ))),
        Err(e) => Err(Error::State(format!("decoding saved state: {e}"))),
    }
}
