//! VMware's copy and paste, version 4, as the user service of VMware Tools
//! and open-vm-tools speaks it over the guest RPC: packets of a 56-byte
//! header of little-endian words and up to 65,380 bytes of a message, which
//! a receiver takes one packet at a time, asking for the next. The host
//! pushes its clipboard as the guest's window gains focus and asks for the
//! guest's as it loses it; the guest never offers its own.
use thufur_vmm_protocol::Relay;

pub(super) const TRANSPORT: &[u8] = b"copypaste.transport";

const HEADER: usize = 56;
const MAX_PAYLOAD: usize = (1 << 16) - 100 - HEADER;
const MAX_MESSAGE: usize = 1 << 22;
const MAJOR: u32 = 4;

const PING: u32 = 1;
const PING_REPLY: u32 = 2;
const REQUEST_NEXT: u32 = 3;
const REQUEST_CLIPBOARD: u32 = 2000;
const RECEIVE_CLIPBOARD: u32 = 2002;
const SEND_CLIPBOARD: u32 = 2003;
const COPY_PASTE: u32 = 2;
const HOST: u32 = 1;
/// The host's capabilities: valid, copy and paste of plain text and images.
const CAPABILITIES: u32 = 1 | 1 << 2 | 1 << 4 | 1 << 8;

const TEXT: usize = 1;
const PNG: usize = 6;
const FORMATS: u32 = 11;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Clip {
    pub text: Option<String>,
    pub png: Option<Vec<u8>>,
}

impl Clip {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.png.is_none()
    }

    /// The clipboard as the guest serializes it: the format count, then each
    /// format's presence, size and bytes, then whether it changed. Text ends
    /// with a NUL.
    fn encode(&self) -> Vec<u8> {
        let mut out = FORMATS.to_le_bytes().to_vec();
        for format in 1..FORMATS as usize {
            let bytes: Option<Vec<u8>> = match format {
                TEXT => self.text.as_ref().map(|text| {
                    let mut bytes = text.as_bytes().to_vec();
                    bytes.push(0);
                    bytes
                }),
                PNG => self.png.clone(),
                _ => None,
            };
            out.push(u8::from(bytes.is_some()));
            let bytes = bytes.unwrap_or_default();
            out.extend((bytes.len() as u32).to_le_bytes());
            out.extend(bytes);
        }
        out.push(1);
        out
    }

    fn decode(mut bytes: &[u8]) -> Option<(Self, bool)> {
        let mut take = |count: usize| -> Option<&[u8]> {
            let (taken, rest) = bytes.split_at_checked(count)?;
            bytes = rest;
            Some(taken)
        };
        let word = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap_or_default());
        let formats = word(take(4)?).min(FORMATS);
        let mut clip = Self::default();
        for format in 1..formats as usize {
            let exists = take(1)?[0] != 0;
            let size = word(take(4)?) as usize;
            let data = take(if exists { size } else { 0 })?;
            match format {
                TEXT if exists => {
                    let text = data.strip_suffix(&[0]).unwrap_or(data);
                    clip.text = String::from_utf8(text.to_vec()).ok();
                }
                PNG if exists => clip.png = Some(data.to_vec()),
                _ => {}
            }
        }
        // An older guest leaves the flag out, which means it changed.
        let changed = take(1).is_none_or(|flag| flag[0] != 0);
        Some((clip, changed))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Header {
    command: u32,
    session: u32,
    params: [u32; 6],
    size: u32,
    offset: u32,
    length: u32,
}

impl Header {
    fn encode(&self, payload: &[u8]) -> Vec<u8> {
        let words = [
            self.command,
            COPY_PASTE,
            HOST,
            self.session,
            0,
            self.params[0],
            self.params[1],
            self.params[2],
            self.params[3],
            self.params[4],
            self.params[5],
            self.size,
            self.offset,
            payload.len() as u32,
        ];
        let mut packet: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        packet.extend_from_slice(payload);
        packet
    }

    fn decode(packet: &[u8]) -> Option<(Self, &[u8])> {
        let (head, payload) = packet.split_at_checked(HEADER)?;
        let word = |index: usize| {
            u32::from_le_bytes(
                head[index * 4..index * 4 + 4]
                    .try_into()
                    .unwrap_or_default(),
            )
        };
        let header = Self {
            command: word(0),
            session: word(3),
            params: [word(5), word(6), word(7), word(8), word(9), word(10)],
            size: word(11),
            offset: word(12),
            length: word(13),
        };
        let (size, offset, length) = (
            header.size as usize,
            header.offset as usize,
            header.length as usize,
        );
        let fits = length == payload.len()
            && length <= MAX_PAYLOAD
            && size <= MAX_MESSAGE
            && offset + length <= size;
        fits.then_some((header, payload))
    }
}

struct Message {
    command: u32,
    session: u32,
    params: [u32; 6],
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct CopyPaste {
    channel: Option<u16>,
    ready: bool,
    /// Whether the host asked for the guest's clipboard, which the guest
    /// sends only then: one it sends unasked would reach the host's
    /// clipboard without the user leaving the machine.
    requested: bool,
    next_session: u32,
    sending: Option<Message>,
    receiving: Option<Message>,
}

impl CopyPaste {
    pub fn attach(&mut self, channel: u16) {
        *self = Self {
            channel: Some(channel),
            next_session: self.next_session,
            ..Self::default()
        };
    }

    pub fn detach(&mut self, channel: u16) {
        if self.channel == Some(channel) {
            *self = Self {
                next_session: self.next_session,
                ..Self::default()
            };
        }
    }

    pub fn ready(&self) -> bool {
        self.ready && self.channel.is_some()
    }

    pub fn push(&mut self, clip: &Clip, out: &mut Vec<Relay>) {
        let message = self.message(RECEIVE_CLIPBOARD, clip.encode());
        self.sending = Some(message);
        self.send_from(0, out);
    }

    pub fn request(&mut self, out: &mut Vec<Relay>) {
        let message = self.message(REQUEST_CLIPBOARD, Vec::new());
        self.send(&message, 0, out);
        self.requested = self.channel.is_some();
    }

    pub fn packet(&mut self, packet: &[u8], out: &mut Vec<Relay>) -> Option<(Clip, bool)> {
        let (header, payload) = Header::decode(packet)?;
        match header.command {
            PING => {
                self.ready = true;
                let reply = Message {
                    command: PING_REPLY,
                    session: header.session,
                    params: [MAJOR, 0, CAPABILITIES, 0, 0, 0],
                    bytes: Vec::new(),
                };
                self.send(&reply, 0, out);
                None
            }
            REQUEST_NEXT => {
                let current = self.sending.as_ref().is_some_and(|sending| {
                    sending.session == header.session && sending.command == header.params[0]
                });
                if current {
                    self.send_from(header.params[2] as usize, out);
                }
                None
            }
            SEND_CLIPBOARD => {
                let receiving = match self.receiving.take() {
                    Some(receiving)
                        if receiving.session == header.session
                            && receiving.bytes.len() == header.offset as usize =>
                    {
                        receiving
                    }
                    _ if header.offset == 0 && self.requested => Message {
                        command: SEND_CLIPBOARD,
                        session: header.session,
                        params: [0; 6],
                        bytes: Vec::with_capacity(header.size as usize),
                    },
                    _ => return None,
                };
                let mut receiving = receiving;
                receiving.bytes.extend_from_slice(payload);
                if receiving.bytes.len() < header.size as usize {
                    let next = Message {
                        command: REQUEST_NEXT,
                        session: header.session,
                        params: [
                            SEND_CLIPBOARD,
                            header.size,
                            receiving.bytes.len() as u32,
                            0,
                            0,
                            0,
                        ],
                        bytes: Vec::new(),
                    };
                    self.send(&next, 0, out);
                    self.receiving = Some(receiving);
                    return None;
                }
                self.requested = false;
                Clip::decode(&receiving.bytes)
            }
            _ => None,
        }
    }

    fn message(&mut self, command: u32, bytes: Vec<u8>) -> Message {
        self.next_session = self.next_session.wrapping_add(1);
        Message {
            command,
            session: self.next_session,
            // The version, and the window active on the host.
            params: [MAJOR, 0, 0, 1, 0, 0],
            bytes,
        }
    }

    fn send_from(&mut self, offset: usize, out: &mut Vec<Relay>) {
        let Some(sending) = self.sending.take() else {
            return;
        };
        self.send(&sending, offset, out);
        if offset + MAX_PAYLOAD < sending.bytes.len() {
            self.sending = Some(sending);
        }
    }

    fn send(&self, message: &Message, offset: usize, out: &mut Vec<Relay>) {
        let (Some(channel), Some(rest)) = (self.channel, message.bytes.get(offset..)) else {
            return;
        };
        let payload = &rest[..rest.len().min(MAX_PAYLOAD)];
        let header = Header {
            command: message.command,
            session: message.session,
            params: message.params,
            size: message.bytes.len() as u32,
            offset: offset as u32,
            length: payload.len() as u32,
        };
        let mut text = TRANSPORT.to_vec();
        text.push(b' ');
        text.extend(header.encode(payload));
        out.push(Relay::Command { channel, text });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(relay: &Relay) -> (Header, Vec<u8>) {
        let Relay::Command { text, .. } = relay else {
            panic!("not a command");
        };
        let packet = &text[TRANSPORT.len() + 1..];
        let (header, payload) = Header::decode(packet).unwrap();
        (header, payload.to_vec())
    }

    fn guest(command: u32, session: u32, size: u32, offset: u32, payload: &[u8]) -> Vec<u8> {
        let header = Header {
            command,
            session,
            params: [MAJOR, 0, 0x1555, 0, 0, 0],
            size,
            offset,
            length: payload.len() as u32,
        };
        header.encode(payload)
    }

    #[test]
    fn clipboards_cross_in_packets() {
        let mut copy_paste = CopyPaste::default();
        copy_paste.attach(3);
        let mut out = Vec::new();
        copy_paste.packet(&guest(PING, 7, 0, 0, &[]), &mut out);
        assert!(copy_paste.ready());
        let (reply, _) = packet(&out.remove(0));
        assert_eq!((reply.command, reply.params[2]), (PING_REPLY, CAPABILITIES));

        let clip = Clip {
            text: Some("héllo".into()),
            png: Some(vec![7; 100_000]),
        };
        copy_paste.push(&clip, &mut out);
        let mut sent = Vec::new();
        loop {
            let (header, payload) = packet(&out.remove(0));
            sent.extend(payload);
            if sent.len() == header.size as usize {
                break;
            }
            let next = Header {
                command: REQUEST_NEXT,
                session: header.session,
                params: [header.command, header.size, sent.len() as u32, 0, 0, 0],
                ..Header::default()
            };
            copy_paste.packet(&next.encode(&[]), &mut out);
        }
        assert_eq!(Clip::decode(&sent), Some((clip.clone(), true)));

        copy_paste.request(&mut out);
        let (request, _) = packet(&out.remove(0));
        assert_eq!(request.command, REQUEST_CLIPBOARD);
        let size = sent.len() as u32;
        let first = guest(SEND_CLIPBOARD, 9, size, 0, &sent[..MAX_PAYLOAD]);
        assert_eq!(copy_paste.packet(&first, &mut out), None);
        let (next, _) = packet(&out.remove(0));
        assert_eq!(
            (next.command, next.params[2]),
            (REQUEST_NEXT, MAX_PAYLOAD as u32)
        );
        let mut received = None;
        let mut offset = MAX_PAYLOAD;
        while received.is_none() {
            let end = (offset + MAX_PAYLOAD).min(sent.len());
            let part = guest(SEND_CLIPBOARD, 9, size, offset as u32, &sent[offset..end]);
            received = copy_paste.packet(&part, &mut out);
            out.clear();
            offset = end;
        }
        assert_eq!(received, Some((clip, true)));

        let mut unchanged = Clip::default().encode();
        *unchanged.last_mut().unwrap() = 0;
        let part = guest(SEND_CLIPBOARD, 10, unchanged.len() as u32, 0, &unchanged);
        assert_eq!(copy_paste.packet(&part, &mut out), None);
        copy_paste.request(&mut out);
        assert_eq!(
            copy_paste.packet(&part, &mut out),
            Some((Clip::default(), false))
        );
    }
}
