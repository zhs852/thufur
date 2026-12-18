use super::{Record, Results, word};

pub(super) fn response(message: &[u8]) -> Results {
    match records(message) {
        Some(records) if records.is_empty() => Results {
            negative: Some(false),
            ..Results::default()
        },
        Some(records) => Results {
            records,
            ..Results::default()
        },
        None => Results {
            failed: true,
            ..Results::default()
        },
    }
}

/// The answer section of a response.
fn records(message: &[u8]) -> Option<Vec<Record>> {
    let questions = word(message, 4)?;
    let answers = word(message, 6)?;
    let mut at = 12;
    for _ in 0..questions {
        at = name(message, at, &mut Vec::new())? + 4;
    }
    let mut records = Vec::new();
    for _ in 0..answers {
        let mut wire = Vec::new();
        at = name(message, at, &mut wire)?;
        let kind = word(message, at)?;
        let class = word(message, at + 2)?;
        let ttl = u32::from_be_bytes(*message.get(at + 4..)?.first_chunk()?);
        let length = usize::from(word(message, at + 8)?);
        let start = at + 10;
        at = start + length;
        let data = message.get(start..at)?;
        records.push(Record {
            name: wire,
            kind,
            class,
            ttl,
            data: expanded(message, kind, start, data)?,
        });
    }
    Some(records)
}

/// Reads the name at `at`, appending it uncompressed in wire form to `wire`,
/// and returns where the record goes on.
fn name(message: &[u8], mut at: usize, wire: &mut Vec<u8>) -> Option<usize> {
    let start = wire.len();
    let mut after = None;
    // Each pointer must lead back, so a message cannot loop.
    let mut limit = at;
    loop {
        let length = *message.get(at)?;
        match length {
            0 => {
                wire.push(0);
                return Some(after.unwrap_or(at + 1));
            }
            0xc0.. => {
                let target = usize::from(word(message, at)? & 0x3fff);
                if target >= limit {
                    return None;
                }
                after.get_or_insert(at + 2);
                (at, limit) = (target, target);
            }
            64.. => return None,
            _ => {
                let label = message.get(at..at + 1 + usize::from(length))?;
                wire.extend_from_slice(label);
                // Each name gets 255 bytes, including the root label.
                if wire.len() - start >= 255 {
                    return None;
                }
                at += label.len();
            }
        }
    }
}

/// The record's data with the names RFC 1035's types may compress written
/// out, as the guest cannot follow pointers into a message it never sees.
fn expanded(message: &[u8], kind: u16, start: usize, data: &[u8]) -> Option<Vec<u8>> {
    // The names lead the data, after a fixed part, and the rest is copied.
    let (lead, names) = match kind {
        2 | 5 | 7 | 8 | 9 | 12 => (0, 1),
        6 | 14 => (0, 2),
        15 => (2, 1),
        _ => return Some(data.to_vec()),
    };
    let end = start + data.len();
    let mut out = data.get(..lead)?.to_vec();
    let mut at = start + lead;
    for _ in 0..names {
        at = name(message, at, &mut out)?;
    }
    out.extend_from_slice(message.get(at..end)?);
    Some(out)
}
