//! A scripted agent and a recording desktop, with the loop that carries
//! bytes between the agent and a session as a carrier would.
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
};
use thufur_guest::{
    Agent as Connected, Desktop, Fault, Session,
    protocol::{
        INITIAL_CREDIT, Side, StreamId,
        frame::{self, Decoder, MAX_PAYLOAD},
        message::{
            Capability, Decoded, Fetch, FirmwareSetting, Hello, Hold, Item, Message, Offer,
            Outcome, Purpose, Representation,
        },
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Connected(Connected),
    Disconnected,
    GuestOffer(Offer),
    Opened(u32, u16),
    Fetched(StreamId, Outcome),
    PointerHeld(Option<Hold>),
    FirmwareRestart(FirmwareSetting),
}

/// A desktop that records what the session tells it and serves the host's
/// representations from memory.
#[derive(Default)]
pub struct Recorder {
    pub events: Vec<Event>,
    pub host: Vec<Vec<u8>>,
}

impl Desktop for Recorder {
    fn connected(&mut self, agent: &Connected) {
        self.events.push(Event::Connected(agent.clone()));
    }

    fn disconnected(&mut self) {
        self.events.push(Event::Disconnected);
    }

    fn guest_offer(&mut self, offer: &Offer) {
        self.events.push(Event::GuestOffer(offer.clone()));
    }

    fn guest_pointer_held(&mut self, held: Option<Hold>) {
        self.events.push(Event::PointerHeld(held));
    }

    fn guest_firmware_restart(&mut self, setting: FirmwareSetting) {
        self.events.push(Event::FirmwareRestart(setting));
    }

    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        let Item::Representation(index) = item else {
            return None;
        };
        self.events.push(Event::Opened(offer, index));
        let bytes = self.host.get(usize::from(index))?.clone();
        Some(Box::new(Cursor::new(bytes)))
    }

    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.events.push(Event::Fetched(stream, outcome));
    }
}

struct Sending {
    bytes: Vec<u8>,
    sent: usize,
    credit: u32,
}

/// An agent driven by the test: it answers fetches of its offers within the
/// host's credit, returns credit for what it receives unless told to hold it,
/// and records every control message.
pub struct Agent {
    decoder: Decoder,
    out: Vec<u8>,
    next_stream: u32,
    offers: BTreeMap<u32, Vec<Vec<u8>>>,
    sending: BTreeMap<StreamId, Sending>,
    pub received: Vec<Message>,
    pub data: BTreeMap<StreamId, Vec<u8>>,
    /// Holds credit back, so that the host's stream stalls.
    pub hold_credit: bool,
    /// Sends past the host's credit.
    pub ignore_credit: bool,
}

pub fn hello(capabilities: Vec<Capability>) -> Message {
    Message::Hello(Hello {
        major: 1,
        name: "Scripted".into(),
        version: "1".into(),
        capabilities,
    })
}

impl Agent {
    pub fn new() -> Self {
        Self {
            decoder: Decoder::default(),
            out: Vec::new(),
            next_stream: Side::Agent.first_stream().0,
            offers: BTreeMap::new(),
            sending: BTreeMap::new(),
            received: Vec::new(),
            data: BTreeMap::new(),
            hold_credit: false,
            ignore_credit: false,
        }
    }

    pub fn send(&mut self, message: Message) {
        message.encode(&mut self.out).unwrap();
    }

    pub fn raw(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    pub fn offer(&mut self, id: u32, representations: Vec<(&str, Vec<u8>)>) {
        let listed = representations
            .iter()
            .map(|(media_type, bytes)| Representation {
                media_type: (*media_type).into(),
                size: Some(bytes.len() as u64),
            })
            .collect();
        self.offers.insert(
            id,
            representations
                .into_iter()
                .map(|(_, bytes)| bytes)
                .collect(),
        );
        self.send(Message::Offer(Offer {
            id,
            purpose: Purpose::Clipboard,
            representations: listed,
            tree: None,
        }));
    }

    pub fn fetch(&mut self, offer: u32, index: u16) -> StreamId {
        let stream = StreamId(self.next_stream);
        self.next_stream += 2;
        let item = Item::Representation(index);
        self.send(Message::Fetch(Fetch {
            stream,
            offer,
            item,
        }));
        stream
    }

    pub fn closes(&self) -> Vec<(StreamId, Outcome)> {
        let closes = self.received.iter().filter_map(|message| match message {
            Message::Close { stream, outcome } => Some((*stream, *outcome)),
            _ => None,
        });
        closes.collect()
    }

    fn take(&mut self, bytes: &[u8]) {
        self.decoder.push(bytes);
        while let Some(frame) = self.decoder.next_frame().unwrap() {
            if frame.stream != StreamId::CONTROL {
                let length = frame.payload.len() as u32;
                self.data
                    .entry(frame.stream)
                    .or_default()
                    .extend(frame.payload);
                if !self.hold_credit {
                    self.send(Message::Credit {
                        stream: frame.stream,
                        bytes: length,
                    });
                }
                continue;
            }
            let Decoded::Message(message) = Message::decode(&frame.payload).unwrap() else {
                panic!("the host sent a kind its protocol lacks");
            };
            match &message {
                Message::Fetch(fetch) => {
                    let bytes = match fetch.item {
                        Item::Representation(index) => self
                            .offers
                            .get(&fetch.offer)
                            .and_then(|offer| offer.get(usize::from(index))),
                        Item::Tree | Item::File(_) => None,
                    };
                    match bytes {
                        Some(bytes) => {
                            let bytes = bytes.clone();
                            let credit = INITIAL_CREDIT;
                            self.sending.insert(
                                fetch.stream,
                                Sending {
                                    bytes,
                                    sent: 0,
                                    credit,
                                },
                            );
                        }
                        None => {
                            let (stream, outcome) = (fetch.stream, Outcome::Unavailable);
                            self.send(Message::Close { stream, outcome });
                        }
                    }
                }
                Message::Credit { stream, bytes } => {
                    if let Some(sending) = self.sending.get_mut(stream) {
                        sending.credit += bytes;
                    }
                }
                Message::Cancel(stream) if self.sending.remove(stream).is_some() => {
                    let (stream, outcome) = (*stream, Outcome::Cancelled);
                    self.send(Message::Close { stream, outcome });
                }
                _ => {}
            }
            self.received.push(message);
        }
    }

    fn pump(&mut self) -> Vec<u8> {
        let mut ended = Vec::new();
        for (&stream, sending) in &mut self.sending {
            while sending.sent < sending.bytes.len() && (sending.credit > 0 || self.ignore_credit) {
                let mut length = MAX_PAYLOAD.min(sending.bytes.len() - sending.sent);
                if !self.ignore_credit {
                    length = length.min(sending.credit as usize);
                    sending.credit -= length as u32;
                }
                frame::encode(
                    stream,
                    &sending.bytes[sending.sent..sending.sent + length],
                    &mut self.out,
                )
                .unwrap();
                sending.sent += length;
            }
            if sending.sent == sending.bytes.len() {
                ended.push(stream);
            }
        }
        for stream in ended {
            self.sending.remove(&stream);
            self.send(Message::Close {
                stream,
                outcome: Outcome::Complete,
            });
        }
        std::mem::take(&mut self.out)
    }
}

/// Carries bytes both ways until neither side has more, as the carrier does.
pub fn exchange(session: &mut Session<Recorder>, agent: &mut Agent) -> Result<(), Fault> {
    loop {
        let to_host = agent.pump();
        let to_agent = session.take_output();
        if to_host.is_empty() && to_agent.is_empty() {
            return Ok(());
        }
        agent.take(&to_agent);
        session.receive(&to_host)?;
    }
}
