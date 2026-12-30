//! The Thufur Tools wire protocol, shared by the host session and every
//! agent: [frames](frame) on an ordered byte stream, the control
//! [messages](message) on stream 0.
//! Both sides are untrusted to each other, so everything here bounds and
//! validates what it decodes.
#![forbid(unsafe_code)]

pub mod frame;
pub mod listing;
pub mod message;
pub mod offers;
pub mod transfer;
pub mod tree;

use serde::{Deserialize, Serialize};
use std::fmt;

/// The protocol's major version; a side speaks only majors it knows.
pub const MAJOR: u16 = 1;
/// Use the app version when the Tools image changes so hosts also offer
/// driver-only updates.
pub const AGENT_VERSION: &str = "1.0.1";
/// The streams each side may hold open at once.
pub const MAX_STREAMS: usize = 64;
/// Per-item memory bounds for untrusted inputs collected in memory.
pub const MAX_CLIPBOARD: usize = 256 << 20;
pub const MAX_ARTWORK: usize = 16 << 20;
pub const MAX_LISTING: usize = 256 << 20;
/// The bytes a receiver accepts on a new stream before it returns credit.
pub const INITIAL_CREDIT: u32 = 256 * 1024;

pub fn agent_outdated(version: &str) -> bool {
    older(version, AGENT_VERSION)
}

fn older(a: &str, b: &str) -> bool {
    fn parts(version: &str) -> impl Iterator<Item = u32> {
        version.split('.').map(|part| part.parse().unwrap_or(0))
    }
    parts(a).lt(parts(b))
}

/// A stream: 0 carries control messages, and each transfer has its own,
/// numbered even by the host and odd by the agent.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct StreamId(pub u32);

impl StreamId {
    pub const CONTROL: Self = Self(0);

    pub fn opener(self) -> Option<Side> {
        match self.0 {
            0 => None,
            n if n % 2 == 0 => Some(Side::Host),
            _ => Some(Side::Agent),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Host,
    Agent,
}

impl Side {
    /// The first stream this side opens; later ones step by two.
    pub fn first_stream(self) -> StreamId {
        match self {
            Self::Host => StreamId(2),
            Self::Agent => StreamId(1),
        }
    }
}

/// Why input was refused. Every error is a protocol error, which resets the
/// channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    FrameTooLong,
    Malformed,
    Limit,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FrameTooLong => "frame longer than its limit",
            Self::Malformed => "malformed message",
            Self::Limit => "value beyond its limit",
        })
    }
}

impl std::error::Error for Error {}
