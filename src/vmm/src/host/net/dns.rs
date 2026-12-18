//! The user network's name server: each query the guest sends to the
//! network's DNS address is answered through the host's own resolver, so the
//! guest sees the names the host sees: its search of split DNS, VPN resolvers, `/etc/hosts`, `.local`
//! names and the router's names for the LAN. Any record type passes, its data
//! as the resolver gives it; CNAMEs come first as the resolver follows them,
//! and the answer waits for the end of their chain.
//! The resolver tells no missing name from a name without that type, so a
//! negative answer is an empty NOERROR, which leaves the guest's cache of the
//! name's other types alone.
use crate::host::resolver::{Lookup, Record, Results, word};
use std::time::{Duration, Instant};

/// The longest wait for the resolver, after which the guest hears SERVFAIL.
const TIMEOUT: Duration = Duration::from_secs(4);
/// How long a negative answer from the resolver's cache waits for a fresh
/// one, which mDNSResponder may send right after it.
const GRACE: Duration = Duration::from_millis(250);
/// The answer size every resolver takes, and the largest offered with EDNS.
const CLASSIC: usize = 512;
const EDNS: usize = 4096;

const CNAME: u16 = 5;
const OPT: u16 = 41;
const ANY: u16 = 255;
const FORMERR: u8 = 1;
const SERVFAIL: u8 = 2;
const NOTIMP: u8 = 4;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Question {
    id: u16,
    /// The query's opcode and recursion-desired bits, which the answer keeps.
    flags: u16,
    /// The question as it came, which the answer repeats.
    raw: Vec<u8>,
    /// Its name in the resolver's escaped form.
    pub(super) name: String,
    pub(super) kind: u16,
    class: u16,
    /// The answer size the guest takes.
    size: usize,
}

impl Question {
    pub(super) fn wire_name(&self) -> &[u8] {
        &self.raw[..self.raw.len() - 4]
    }
}

pub struct Query {
    pub(super) lookup: Lookup,
    question: Question,
    started: Instant,
    /// When a negative answer from the cache stands.
    settles: Option<Instant>,
}

impl Query {
    /// Starts resolving `message`; an answer at once when it asks for
    /// nothing the resolver can take.
    pub fn start(message: &[u8]) -> Result<Self, Option<Vec<u8>>> {
        let question = parse(message).map_err(|(id, rcode)| id.map(|id| refusal(id, rcode)))?;
        let Ok(lookup) = Lookup::start(&question.name, question.kind, question.class) else {
            return Err(Some(answer(&question, SERVFAIL, &[])));
        };
        Ok(Self {
            lookup,
            question,
            started: Instant::now(),
            settles: None,
        })
    }

    /// The guest's query identifier, which tells its retransmissions.
    pub fn id(&self) -> u16 {
        self.question.id
    }

    /// When [`Query::expire`] has an answer.
    pub fn deadline(&self) -> Instant {
        self.settles.unwrap_or(self.started + TIMEOUT)
    }

    /// Takes what the resolver sent; the answer once it is complete.
    pub fn process(&mut self) -> Option<Vec<u8>> {
        let results = self.lookup.read();
        if results.failed {
            return Some(answer(&self.question, SERVFAIL, &[]));
        }
        if results.more {
            return None;
        }
        if !results.records.is_empty() {
            return ended(self.question.kind, results)
                .then(|| answer(&self.question, 0, &results.records));
        }
        match results.negative {
            Some(true) if self.settles.is_none() => {
                self.settles = Some(Instant::now() + GRACE);
                None
            }
            Some(true) | None => None,
            Some(false) => Some(answer(&self.question, 0, &[])),
        }
    }

    /// The answer once the deadline has passed: what the resolver said, or
    /// SERVFAIL if it said nothing.
    pub fn expire(&mut self, now: Instant) -> Option<Vec<u8>> {
        if now < self.deadline() {
            return None;
        }
        self.process().or_else(|| {
            Some(match self.lookup.read().negative {
                Some(_) => answer(&self.question, 0, &[]),
                None => answer(&self.question, SERVFAIL, &[]),
            })
        })
    }
}

/// Whether `results` end the CNAME chain they follow: with a record of
/// another type, a negative answer for its last name, or a query for the
/// CNAMEs themselves. The resolver may end a batch with the CNAMEs it had
/// cached and send the addresses in a later one; answering then would tell
/// the guest the name has none.
fn ended(kind: u16, results: &Results) -> bool {
    [CNAME, ANY].contains(&kind)
        || results.negative.is_some()
        || results.records.iter().any(|record| record.kind != CNAME)
}

/// The additional record count for a single question without answers.
pub(super) fn additional(message: &[u8]) -> Option<u16> {
    if word(message, 4)? != 1 || word(message, 6)? != 0 || word(message, 8)? != 0 {
        return None;
    }
    word(message, 10)
}

/// Reads a standard query of one question, with at most an EDNS record
/// beside it. A malformed or other query fails with its identifier, if it
/// has one, and the code to answer.
pub(super) fn parse(message: &[u8]) -> Result<Question, (Option<u16>, u8)> {
    let id = word(message, 0).ok_or((None, FORMERR))?;
    let flags = word(message, 2).ok_or((None, FORMERR))?;
    // A response, or an opcode other than QUERY.
    if flags & 0x8000 != 0 {
        return Err((None, FORMERR));
    }
    if flags & 0x7800 != 0 {
        return Err((Some(id), NOTIMP));
    }
    let malformed = (Some(id), FORMERR);
    let additional = additional(message).filter(|&n| n <= 1).ok_or(malformed)?;
    let mut at = 12;
    let mut name = String::new();
    loop {
        let len = usize::from(*message.get(at).ok_or(malformed)?);
        at += 1;
        if len == 0 {
            break;
        }
        // A query's name is never compressed.
        let label = message
            .get(at..at + len)
            .filter(|_| len < 64)
            .ok_or(malformed)?;
        at += len;
        if at >= 12 + 255 {
            return Err(malformed);
        }
        for &byte in label {
            match byte {
                b'.' | b'\\' => {
                    name.push('\\');
                    name.push(byte.into());
                }
                0x21..0x7f => name.push(byte.into()),
                _ => name.push_str(&format!("\\{byte:03}")),
            }
        }
        name.push('.');
    }
    if name.is_empty() {
        name.push('.');
    }
    let kind = word(message, at).ok_or(malformed)?;
    let class = word(message, at + 2).ok_or(malformed)?;
    let raw = message[12..at + 4].to_vec();
    at += 4;
    let mut size = CLASSIC;
    if additional == 1 {
        // The EDNS record: the root name, its type and the size it takes.
        if message.get(at) != Some(&0) || word(message, at + 1) != Some(OPT) {
            return Err(malformed);
        }
        size = usize::from(word(message, at + 3).ok_or(malformed)?).clamp(CLASSIC, EDNS);
    }
    Ok(Question {
        id,
        flags: flags & 0x7900,
        raw,
        name,
        kind,
        class,
        size,
    })
}

/// An answer that repeats no question, for a query that could not be read.
fn refusal(id: u16, rcode: u8) -> Vec<u8> {
    let mut message = id.to_be_bytes().to_vec();
    message.extend((0x8080 | u16::from(rcode)).to_be_bytes());
    message.extend([0; 8]);
    message
}

/// The answer to `question` with `rcode` and `records`, with recursion
/// available.
fn answer(question: &Question, rcode: u8, records: &[Record]) -> Vec<u8> {
    reply(
        question,
        0x8080 | question.flags | u16::from(rcode),
        records,
    )
}

/// A response to `question` with header `flags` and `records`, cut to the
/// size the guest takes, with the truncation bit if that left records out.
pub(super) fn reply(question: &Question, flags: u16, records: &[Record]) -> Vec<u8> {
    let edns = question.size > CLASSIC;
    let opt: &[u8] = &[0, 0, 41, (EDNS >> 8) as u8, EDNS as u8, 0, 0, 0, 0, 0, 0];
    let room = question.size - if edns { opt.len() } else { 0 };
    let mut message = question.id.to_be_bytes().to_vec();
    message.extend(flags.to_be_bytes());
    message.extend(1u16.to_be_bytes());
    message.extend([0; 4]);
    message.extend(u16::from(edns).to_be_bytes());
    message.extend(&question.raw);

    // The question, owners and CNAME targets can all serve as pointers.
    let mut written = vec![(question.wire_name(), 12)];
    let mut count = 0u16;
    for record in records {
        let Ok(length) = u16::try_from(record.data.len()) else {
            continue;
        };
        let at = message.len();
        let name = record.name.as_slice();
        match written
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
        {
            Some(&(_, offset)) => message.extend((0xc000 | offset as u16).to_be_bytes()),
            None => {
                written.push((name, at));
                message.extend(name);
            }
        }
        if message.len() + 10 + record.data.len() > room {
            message.truncate(at);
            message[2] |= 0x02;
            break;
        }
        message.extend(record.kind.to_be_bytes());
        message.extend(record.class.to_be_bytes());
        message.extend(record.ttl.to_be_bytes());
        message.extend(length.to_be_bytes());
        if record.kind == CNAME {
            written.push((&record.data, message.len()));
        }
        message.extend(&record.data);
        count += 1;
    }
    message[6..8].copy_from_slice(&count.to_be_bytes());
    if edns {
        message.extend(opt);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::resolver::encode;

    fn query(name: &[u8], kind: u16, edns: bool) -> Vec<u8> {
        let mut message = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, u8::from(edns)];
        message.extend(name);
        message.extend(kind.to_be_bytes());
        message.extend(1u16.to_be_bytes());
        if edns {
            message.extend([0, 0, 41, 0x04, 0xd0, 0, 0, 0, 0, 0, 0]);
        }
        message
    }

    /// A query reads with its name escaped for the resolver, names go back
    /// to wire form, and an answer points at the question's name and the
    /// CNAMEs' targets and cuts what does not fit with the truncation bit.
    #[test]
    fn queries_and_answers_round_trip() {
        let message = query(b"\x03a.b\x06thufur\x00", 1, false);
        let question = parse(&message).unwrap();
        assert_eq!(question.name, "a\\.b.thufur.");
        assert_eq!(
            (question.id, question.flags, question.size),
            (0x1234, 0x0100, 512)
        );
        assert_eq!(
            encode(question.name.as_bytes()).unwrap(),
            b"\x03a.b\x06thufur\x00"
        );
        assert_eq!(encode(b"x\\032y.").unwrap(), b"\x03x y\x00");
        assert_eq!(parse(&query(b"\x00", 2, true)).unwrap().size, 1232);

        let record = |data: Vec<u8>| Record {
            name: encode(b"a\\.b.THUFUR.").unwrap(),
            kind: 1,
            class: 1,
            ttl: 60,
            data,
        };
        let answered = answer(&question, 0, &[record(vec![10, 0, 2, 2])]);
        assert_eq!(
            &answered[..12],
            [0x12, 0x34, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]
        );
        assert_eq!(&answered[12..12 + question.raw.len()], question.raw);
        assert_eq!(&answered[12 + question.raw.len()..][..2], [0xc0, 12]);

        // A chain's next name points at the CNAME's target.
        let target = Record {
            name: encode(b"c.thufur.").unwrap(),
            ..record(vec![10, 0, 2, 3])
        };
        let cname = Record {
            kind: CNAME,
            ..record(b"\x01c\x06thufur\x00".to_vec())
        };
        let chain = answer(&question, 0, &[cname, target]);
        let first = 12 + question.raw.len();
        let pointer = (0xc000 | (first + 12) as u16).to_be_bytes();
        assert_eq!(chain[first + 22..][..2], pointer);
        assert_eq!(chain.len(), first + 22 + 16);

        let many: Vec<Record> = (0..40).map(|_| record(vec![0; 16])).collect();
        let cut = answer(&question, 0, &many);
        assert!(cut.len() <= 512);
        assert_eq!(cut[2] & 0x02, 0x02);
        assert_eq!(refusal(7, NOTIMP)[..4], [0, 7, 0x80, 0x84]);
        let status = query(b"\x00", 1, false);
        let mut status = status;
        status[2] = 0x10;
        assert_eq!(parse(&status), Err((Some(0x1234), NOTIMP)));
    }

    /// An answer waits past a batch that ends with the CNAMEs alone, until
    /// the chain reaches a record of the type asked or a negative answer.
    #[test]
    fn cname_chains_end_before_answering() {
        let record = |kind| Record {
            name: encode(b"storeedgefd.dsx.mp.microsoft.com.").unwrap(),
            kind,
            class: 1,
            ttl: 60,
            data: vec![0; 4],
        };
        let mut results = Results {
            records: vec![record(CNAME), record(CNAME)],
            ..Results::default()
        };
        assert!(!ended(1, &results));
        assert!(!ended(28, &results));
        assert!(ended(CNAME, &results));
        results.records.push(record(1));
        assert!(ended(1, &results));
        results.records.pop();
        results.negative = Some(false);
        assert!(ended(28, &results));
    }
}
