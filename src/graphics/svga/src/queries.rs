#![forbid(unsafe_code)]
use std::{cell::Cell, rc::Rc};
use zerocopy::FromZeros;

#[derive(Clone, Copy, Default, FromZeros)]
#[repr(C)]
pub struct StreamCount {
    pub written: u64,
    pub needed: u64,
}

#[derive(Clone, Copy, Default, FromZeros)]
#[repr(C)]
pub struct StreamState {
    pub cursor: [u64; 4],
    pub written: u64,
    pub needed: u64,
    pub additional: [StreamCount; 3],
}

impl StreamCount {
    pub fn valid(self) -> bool {
        self.written <= self.needed
    }
}

impl StreamState {
    pub fn counts(&self) -> [StreamCount; 4] {
        let first = StreamCount {
            written: self.written,
            needed: self.needed,
        };
        [
            first,
            self.additional[0],
            self.additional[1],
            self.additional[2],
        ]
    }

    pub fn set_counts(&mut self, counts: [StreamCount; 4]) {
        (self.written, self.needed) = (counts[0].written, counts[0].needed);
        self.additional.copy_from_slice(&counts[1..]);
    }

    pub fn guest_counts(&self) -> [u8; 64] {
        let mut data = [0; 64];
        for (count, bytes) in self.counts().iter().zip(data.as_chunks_mut::<16>().0) {
            bytes[..8].copy_from_slice(&count.written.to_le_bytes());
            bytes[8..].copy_from_slice(&count.needed.to_le_bytes());
        }
        data
    }

    pub fn set_guest_counts(&mut self, data: &[u8; 64]) -> bool {
        let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let counts: [StreamCount; 4] = std::array::from_fn(|stream| StreamCount {
            written: word(stream * 16),
            needed: word(stream * 16 + 8),
        });
        let valid = counts.iter().all(|count| count.valid());
        if valid {
            self.set_counts(counts);
        }
        valid
    }
}

#[derive(Clone, Copy, Default, FromZeros)]
#[repr(C)]
pub struct QueryDelta {
    pub streams: [StreamCount; 4],
    pub statistics: [u64; 11],
}

#[derive(Clone, Default)]
pub struct Counters(Rc<Cell<QueryDelta>>);

impl Counters {
    pub fn snapshot(
        &self,
        stream: Option<&StreamState>,
        statistics: Option<&[u64; 11]>,
    ) -> QueryDelta {
        let mut totals = self.0.get();
        let mut delta = QueryDelta::default();
        if let Some(stream) = stream {
            let counts = delta.streams.iter_mut().zip(&mut totals.streams);
            for ((delta, prior), value) in counts.zip(stream.counts()) {
                *delta = StreamCount {
                    written: value.written.wrapping_sub(prior.written),
                    needed: value.needed.wrapping_sub(prior.needed),
                };
                *prior = value;
            }
        }
        if let Some(statistics) = statistics {
            let counts = delta.statistics.iter_mut().zip(&mut totals.statistics);
            for ((delta, prior), &value) in counts.zip(statistics) {
                *delta = value.wrapping_sub(*prior);
                *prior = value;
            }
        }
        self.0.set(totals);
        delta
    }

    pub fn streams(&self) -> [StreamCount; 4] {
        self.0.get().streams
    }

    /// Counters restored from saved stream-output totals; pipeline
    /// statistics restart at zero with the GPU's.
    pub fn restored(streams: [StreamCount; 4]) -> Self {
        Self(Rc::new(Cell::new(QueryDelta {
            streams,
            statistics: [0; 11],
        })))
    }
}

enum StreamQuery {
    Statistics(usize),
    Overflow(Option<usize>),
}

impl StreamQuery {
    fn from_type(kind: u32) -> Option<Self> {
        match kind {
            5 => Some(Self::Statistics(0)),
            6 => Some(Self::Overflow(None)),
            8..=11 => Some(Self::Statistics((kind - 8) as usize)),
            12..=15 => Some(Self::Overflow(Some((kind - 12) as usize))),
            _ => None,
        }
    }
}

pub fn stream_bytes(kind: u32) -> u32 {
    match StreamQuery::from_type(kind) {
        Some(StreamQuery::Statistics(_)) => 16,
        Some(StreamQuery::Overflow(_)) => 4,
        None => 0,
    }
}

pub fn stream_delta(kind: u32, delta: &QueryDelta) -> StreamCount {
    let streams = &delta.streams;
    match StreamQuery::from_type(kind) {
        Some(StreamQuery::Statistics(stream)) => streams[stream],
        Some(StreamQuery::Overflow(stream)) => StreamCount {
            written: 0,
            needed: u64::from(match stream {
                Some(stream) => streams[stream].written != streams[stream].needed,
                None => streams.iter().any(|s| s.written != s.needed),
            }),
        },
        None => StreamCount::default(),
    }
}
