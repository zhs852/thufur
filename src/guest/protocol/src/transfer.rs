//! The streams that carry fetched items, with each direction's credit, for
//! either side: a side sends an item on a stream the other opened with a
//! Fetch, and receives one on a stream it opened.
use crate::{
    INITIAL_CREDIT, StreamId,
    frame::{self, MAX_PAYLOAD},
    message::{Decoded, Message, Outcome},
};
use std::{
    collections::BTreeMap,
    io::{self, ErrorKind, Read, Write},
    sync::{Arc, Mutex, MutexGuard},
};

pub type Sink = Box<dyn Write + Send>;

/// A sink that holds a fetched item in memory, up to a limit past which it
/// fails, which abandons the stream; clones share the bytes.
#[derive(Clone)]
pub struct Bytes {
    held: Arc<Mutex<Held>>,
    limit: usize,
}

#[derive(Default)]
struct Held {
    bytes: Vec<u8>,
    overflowed: bool,
}

impl Bytes {
    pub fn new(limit: usize) -> Self {
        Self {
            held: Arc::default(),
            limit,
        }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.held().bytes)
    }

    pub fn overflowed(&self) -> bool {
        self.held().overflowed
    }
}

impl Write for Bytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let limit = self.limit;
        let mut held = self.held();
        if held.bytes.len() + bytes.len() > limit {
            held.overflowed = true;
            held.bytes = Vec::new();
            return Err(ErrorKind::FileTooLarge.into());
        }
        held.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Bytes a receiver consumes before it returns their credit in one message.
const CREDIT_BATCH: u32 = INITIAL_CREDIT / 2;
const MAX_CREDIT: u32 = 64 << 20;

struct Outgoing {
    source: Box<dyn Read + Send>,
    credit: u32,
}

/// An abandoned stream keeps its outcome and discards in-flight data until the sender closes it.
struct Incoming {
    sink: Option<Sink>,
    abandoned: Option<Outcome>,
    credit: u32,
    consumed: u32,
}

#[derive(Default)]
pub struct Transfers {
    outgoing: BTreeMap<StreamId, Outgoing>,
    incoming: BTreeMap<StreamId, Incoming>,
}

fn control(message: Message, out: &mut Vec<u8>) {
    message
        .encode(out)
        .expect("stream messages satisfy their bounds");
}

impl Transfers {
    /// Handles stream data and unknown control messages directly; returns known control messages for the caller.
    pub fn frame<F: From<crate::Error>>(
        &mut self,
        frame: frame::Frame,
        out: &mut Vec<u8>,
        violation: fn(&'static str) -> F,
    ) -> Result<Option<Message>, F> {
        if frame.stream != StreamId::CONTROL {
            self.data(frame.stream, &frame.payload, out)
                .map_err(violation)?;
            return Ok(None);
        }
        match Message::decode(&frame.payload)? {
            Decoded::Unknown(kind) => {
                control(Message::Unsupported(kind), out);
                Ok(None)
            }
            Decoded::Message(message) => Ok(Some(message)),
        }
    }

    pub fn outgoing(&self) -> usize {
        self.outgoing.len()
    }

    pub fn incoming(&self) -> usize {
        self.incoming.len()
    }

    pub fn send(&mut self, stream: StreamId, source: Box<dyn Read + Send>) {
        let credit = INITIAL_CREDIT;
        self.outgoing.insert(stream, Outgoing { source, credit });
    }

    /// Ignores credit for an already-closed stream, which raced with its Close.
    pub fn credit(&mut self, stream: StreamId, bytes: u32) -> Result<(), &'static str> {
        let Some(outgoing) = self.outgoing.get_mut(&stream) else {
            return Ok(());
        };
        outgoing.credit = outgoing.credit.saturating_add(bytes);
        match outgoing.credit <= MAX_CREDIT {
            true => Ok(()),
            false => Err("credit beyond its bound"),
        }
    }

    pub fn cancel(&mut self, stream: StreamId, out: &mut Vec<u8>) {
        if self.outgoing.remove(&stream).is_some() {
            let outcome = Outcome::Cancelled;
            control(Message::Close { stream, outcome }, out);
        }
    }

    /// Emits batched credit (accounting it only once sent) and writes up to `budget` bytes of outgoing streams.
    pub fn pump(&mut self, out: &mut Vec<u8>, mut budget: usize) {
        for (&stream, incoming) in &mut self.incoming {
            if incoming.sink.is_some() && incoming.consumed >= CREDIT_BATCH {
                let bytes = std::mem::take(&mut incoming.consumed);
                incoming.credit += bytes;
                control(Message::Credit { stream, bytes }, out);
            }
        }
        let mut chunk = vec![0; MAX_PAYLOAD];
        let mut ended = Vec::new();
        for (&stream, outgoing) in &mut self.outgoing {
            while budget > 0 && outgoing.credit > 0 {
                let length = MAX_PAYLOAD.min(outgoing.credit as usize).min(budget);
                match outgoing.source.read(&mut chunk[..length]) {
                    Ok(0) => {
                        ended.push((stream, Outcome::Complete));
                        break;
                    }
                    Ok(read) => {
                        frame::encode(stream, &chunk[..read], out).expect("chunks fit a frame");
                        outgoing.credit -= read as u32;
                        budget = budget.saturating_sub(read);
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        ended.push((stream, Outcome::Failed));
                        break;
                    }
                }
            }
        }
        for (stream, outcome) in ended {
            self.outgoing.remove(&stream);
            control(Message::Close { stream, outcome }, out);
        }
    }

    pub fn receive_into(&mut self, stream: StreamId, sink: Sink) {
        let incoming = Incoming {
            sink: Some(sink),
            abandoned: None,
            credit: INITIAL_CREDIT,
            consumed: 0,
        };
        self.incoming.insert(stream, incoming);
    }

    /// A failing sink abandons the stream rather than returning a protocol error.
    pub fn data(
        &mut self,
        stream: StreamId,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str> {
        let incoming = self
            .incoming
            .get_mut(&stream)
            .ok_or("data on a stream that is not open")?;
        let length = payload.len() as u32;
        if length > incoming.credit {
            return Err("data beyond its credit");
        }
        incoming.credit -= length;
        let Some(sink) = &mut incoming.sink else {
            return Ok(());
        };
        if sink.write_all(payload).is_err() {
            incoming.sink = None;
            incoming.abandoned = Some(Outcome::Failed);
            control(Message::Cancel(stream), out);
            return Ok(());
        }
        incoming.consumed += length;
        Ok(())
    }

    /// Gives up an incoming stream with `outcome`, which its Close reports.
    pub fn abandon(&mut self, stream: StreamId, outcome: Outcome, out: &mut Vec<u8>) {
        if let Some(incoming) = self.incoming.get_mut(&stream)
            && incoming.abandoned.is_none()
        {
            incoming.sink = None;
            incoming.abandoned = Some(outcome);
            control(Message::Cancel(stream), out);
        }
    }

    pub fn close(&mut self, stream: StreamId, outcome: Outcome) -> Result<Outcome, &'static str> {
        let mut incoming = self
            .incoming
            .remove(&stream)
            .ok_or("Close of a stream that is not open")?;
        if let Some(abandoned) = incoming.abandoned {
            return Ok(abandoned);
        }
        match incoming.sink.as_mut().map(|sink| sink.flush()) {
            Some(Err(_)) => Ok(Outcome::Failed),
            _ => Ok(outcome),
        }
    }

    /// Drops every stream, returning the incoming ones this side still waits
    /// on.
    pub fn clear(&mut self) -> Vec<StreamId> {
        self.outgoing.clear();
        let streams = self.incoming.keys().copied().collect();
        self.incoming.clear();
        streams
    }
}
