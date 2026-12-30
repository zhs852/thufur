//! Frames: an eight-byte header, the payload's length and then its stream,
//! each a little-endian `u32`, before at most [`MAX_PAYLOAD`] bytes.
use crate::{Error, StreamId};

pub const HEADER: usize = 8;
pub const MAX_PAYLOAD: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub stream: StreamId,
    pub payload: Vec<u8>,
}

pub fn encode(stream: StreamId, payload: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    if payload.len() > MAX_PAYLOAD {
        return Err(Error::FrameTooLong);
    }
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&stream.0.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Returns an oversized-length error as soon as the header arrives, without waiting for the payload.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, Error> {
        let Some(header) = self.buffer.get(..HEADER) else {
            return Ok(None);
        };
        let word = |at: usize| {
            u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let (length, stream) = (word(0) as usize, StreamId(word(4)));
        if length > MAX_PAYLOAD {
            return Err(Error::FrameTooLong);
        }
        if self.buffer.len() < HEADER + length {
            return Ok(None);
        }
        let payload = self.buffer[HEADER..HEADER + length].to_vec();
        self.buffer.drain(..HEADER + length);
        Ok(Some(Frame { stream, payload }))
    }

    pub fn pending(&self) -> usize {
        self.buffer.len()
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }
}
