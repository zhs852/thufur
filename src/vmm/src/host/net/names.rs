//! The user network's answers to a guest's single-label name lookups, which
//! a LAN answers by multicast or broadcast and which therefore never leave
//! the network: LLMNR queries and NetBIOS name queries. Each name goes to
//! the host's resolver as itself and with `.local`, the name an Avahi or
//! Bonjour host announces, and the first address found answers as the LAN's
//! owner of the name would; an LLMNR query for a type the name has no
//! address of gets the owner's empty answer, so the guest need not wait for
//! one. A name the host cannot resolve gets no answer, as on a LAN where no
//! one has it, so the guest falls back when its own wait ends.
use super::dns::{self, Question};
use crate::host::resolver::{Lookup, Record, word};
use std::time::{Duration, Instant};

pub const LLMNR: u16 = 5355;
pub const NETBIOS: u16 = 137;
const A: u16 = 1;
const AAAA: u16 = 28;
const ANY: u16 = 255;
const IN: u16 = 1;
/// NetBIOS's general name service record.
const NB: u16 = 0x20;
/// How long an address of the other type stands for the name's existence
/// before an LLMNR query for this type gets its empty answer: mDNS gives no
/// negative answer, so its silence is all there is.
const SETTLE: Duration = Duration::from_millis(100);

/// A name lookup a guest broadcast.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Llmnr(Question),
    /// A NetBIOS name query: its identifier, the encoded question name it
    /// repeats and the name.
    Netbios {
        id: u16,
        encoded: Vec<u8>,
        name: String,
    },
}

impl Request {
    /// A standard LLMNR query for an address of a single-label name.
    pub fn llmnr(message: &[u8]) -> Option<Self> {
        let question = dns::parse(message).ok()?;
        let single = question.name.trim_end_matches('.');
        (matches!(question.kind, A | AAAA | ANY) && !single.is_empty() && !single.contains('.'))
            .then_some(Self::Llmnr(question))
    }

    /// A NetBIOS name query for a workstation or file server name.
    pub fn netbios(message: &[u8]) -> Option<Self> {
        let flags = word(message, 2)?;
        // A request with opcode QUERY, one question and nothing else.
        if flags & 0xf800 != 0 || dns::additional(message)? != 0 {
            return None;
        }
        // The first-level encoding without a scope: 32 letters for 16 bytes.
        let encoded = message.get(12..46)?;
        if encoded[0] != 32
            || encoded[33] != 0
            || word(message, 46)? != NB
            || word(message, 48)? != IN
        {
            return None;
        }
        let mut bytes = [0u8; 16];
        for (byte, pair) in bytes.iter_mut().zip(encoded[1..33].chunks(2)) {
            let nibble = |letter: u8| letter.checked_sub(b'A').filter(|value| *value < 16);
            *byte = nibble(pair[0])? << 4 | nibble(pair[1])?;
        }
        // The workstation and file server services of a machine's name.
        if !matches!(bytes[15], 0x00 | 0x20) {
            return None;
        }
        let name = std::str::from_utf8(&bytes[..15]).ok()?.trim_end();
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        let id = word(message, 0)?;
        (!name.is_empty() && name.chars().all(valid)).then(|| Self::Netbios {
            id,
            encoded: encoded.to_vec(),
            name: name.to_ascii_lowercase(),
        })
    }

    /// The names to ask the host's resolver, in its escaped form.
    pub fn names(&self) -> [String; 2] {
        let name = match self {
            Self::Llmnr(question) => question.name.trim_end_matches('.').to_ascii_lowercase(),
            Self::Netbios { name, .. } => name.clone(),
        };
        [format!("{name}."), format!("{name}.local.")]
    }

    pub fn kind(&self) -> u16 {
        match self {
            Self::Llmnr(question) if question.kind == AAAA => AAAA,
            _ => A,
        }
    }

    /// The answer from `records`, if they hold an address of the type asked,
    /// each address once.
    pub fn answer(&self, records: &[Record]) -> Option<Vec<u8>> {
        let kind = self.kind();
        let mut found: Vec<&Record> = Vec::new();
        for record in records {
            if record.kind == kind
                && record.class == IN
                && !found.iter().any(|other| other.data == record.data)
            {
                found.push(record);
            }
        }
        let first = found.first()?;
        match self {
            Self::Llmnr(question) => {
                // Owned by the name asked, whatever name the resolver found.
                let records: Vec<Record> = found
                    .iter()
                    .map(|record| Record {
                        name: question.wire_name().to_vec(),
                        kind,
                        class: IN,
                        ttl: record.ttl,
                        data: record.data.clone(),
                    })
                    .collect();
                Some(dns::reply(question, 0x8000, &records))
            }
            Self::Netbios { id, encoded, .. } => {
                let address: [u8; 4] = first.data.as_slice().try_into().ok()?;
                let mut message = id.to_be_bytes().to_vec();
                // A response, authoritative, with recursion desired; one
                // answer: the name, its NB record, a unique B-node name.
                message.extend([0x85, 0x00, 0, 0, 0, 1, 0, 0, 0, 0]);
                message.extend(encoded);
                message.extend(NB.to_be_bytes());
                message.extend(IN.to_be_bytes());
                message.extend(first.ttl.to_be_bytes());
                message.extend(6u16.to_be_bytes());
                message.extend([0, 0]);
                message.extend(address);
                Some(message)
            }
        }
    }
}

/// A request's lookups in the host's resolver: each of its names for the
/// type asked, and for an LLMNR query of IPv6 addresses also for IPv4 ones,
/// which tell that the name exists.
pub struct Search {
    request: Request,
    lookups: Vec<(Lookup, u16, bool)>,
    /// When an address of the other type turned up.
    exists: Option<Instant>,
}

pub enum Outcome {
    Answer(Vec<u8>),
    Waiting,
    /// Every lookup ended without the name.
    Nothing,
}

impl Search {
    pub fn start(request: Request) -> Option<Self> {
        let asked = request.kind();
        let kinds: &[u16] = if asked == AAAA { &[AAAA, A] } else { &[A] };
        let lookups: Vec<(Lookup, u16, bool)> = request
            .names()
            .iter()
            .flat_map(|name| kinds.iter().map(move |&kind| (name, kind)))
            .filter_map(|(name, kind)| Some((Lookup::start(name, kind, IN).ok()?, kind, false)))
            .collect();
        (!lookups.is_empty()).then_some(Self {
            request,
            lookups,
            exists: None,
        })
    }

    pub fn request(&self) -> &Request {
        &self.request
    }

    pub fn lookups(&mut self) -> impl Iterator<Item = &mut Lookup> {
        self.lookups.iter_mut().map(|(lookup, ..)| lookup)
    }

    /// When [`Search::settle`] may have an answer.
    pub fn deadline(&self) -> Option<Instant> {
        self.exists.map(|at| at + SETTLE)
    }

    /// Takes what lookup `index` has found.
    pub fn read(&mut self, index: usize) -> Outcome {
        let asked = self.request.kind();
        let Some((lookup, kind, ended)) = self.lookups.get_mut(index) else {
            return Outcome::Waiting;
        };
        let results = lookup.read();
        if *kind == asked
            && let Some(answer) = self.request.answer(&results.records)
        {
            return Outcome::Answer(answer);
        }
        let found = results.records.iter().any(|record| record.kind == *kind);
        if found && *kind != asked {
            self.exists.get_or_insert_with(Instant::now);
        }
        *ended |= !results.more && (found || results.negative.is_some() || results.failed);
        self.settle(Instant::now())
    }

    /// The empty answer once the name is known to have only the other type,
    /// or nothing once every lookup has ended without it.
    pub fn settle(&self, now: Instant) -> Outcome {
        let asked = self.request.kind();
        let open = self
            .lookups
            .iter()
            .any(|(_, kind, ended)| *kind == asked && !ended);
        match (&self.request, self.exists) {
            (Request::Llmnr(question), Some(at)) if !open || now >= at + SETTLE => {
                Outcome::Answer(dns::reply(question, 0x8000, &[]))
            }
            _ if self.lookups.iter().all(|(.., ended)| *ended) => Outcome::Nothing,
            _ => Outcome::Waiting,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NetBIOS query for a server name, encoded as Windows sends it.
    fn netbios(name: &str, suffix: u8) -> Vec<u8> {
        let mut bytes = [b' '; 16];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        bytes[15] = suffix;
        let mut message = vec![0x80, 0x01, 0x01, 0x10, 0, 1, 0, 0, 0, 0, 0, 0, 32];
        for byte in bytes {
            message.extend([b'A' + (byte >> 4), b'A' + (byte & 0xf)]);
        }
        message.extend([0, 0, 0x20, 0, 1]);
        message
    }

    /// Queries read for single-label names only, both names go to the
    /// resolver, and the answers carry the address found under the name
    /// asked.
    #[test]
    fn single_label_lookups_answer_with_addresses() {
        let query = netbios("SMBBOX", 0x20);
        let request = Request::netbios(&query).unwrap();
        assert_eq!(request.names(), ["smbbox.", "smbbox.local."]);
        assert_eq!(Request::netbios(&netbios("WORKGROUP", 0x1c)), None);
        let record = |kind: u16, data: Vec<u8>| Record {
            name: b"\x06smbbox\x05local\0".to_vec(),
            kind,
            class: IN,
            ttl: 120,
            data,
        };
        assert_eq!(request.answer(&[record(AAAA, vec![0; 16])]), None);
        let answer = request.answer(&[record(A, vec![192, 168, 1, 5])]).unwrap();
        assert_eq!(answer[..12], [0x80, 0x01, 0x85, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(answer[12..46], query[12..46]);
        assert_eq!(answer[answer.len() - 6..], [0, 0, 192, 168, 1, 5]);

        let mut llmnr = vec![0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        llmnr.extend(b"\x06smbbox\x00\x00\x01\x00\x01");
        let request = Request::llmnr(&llmnr).unwrap();
        let answer = request.answer(&[record(A, vec![192, 168, 1, 5])]).unwrap();
        assert_eq!(answer[..8], [0x12, 0x34, 0x80, 0, 0, 1, 0, 1]);
        assert_eq!(answer[llmnr.len()..llmnr.len() + 2], [0xc0, 12]);
        let mut dotted = vec![0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        dotted.extend(b"\x01a\x01b\x00\x00\x01\x00\x01");
        assert_eq!(Request::llmnr(&dotted), None);
    }
}
