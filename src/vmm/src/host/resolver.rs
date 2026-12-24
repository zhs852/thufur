#[cfg(target_os = "macos")]
mod mdns;
#[cfg(target_os = "linux")]
mod stub;
#[cfg(windows)]
mod windows;
#[cfg(not(target_os = "macos"))]
mod wire;
use mio::{Interest, Registry, Token};
use std::io;

#[cfg(target_os = "macos")]
pub use mdns::Lookup;
#[cfg(target_os = "linux")]
pub use stub::Lookup;
#[cfg(windows)]
pub use windows::{Lookup, nameserver};

impl Lookup {
    pub fn register(&mut self, registry: &Registry, token: Token) -> io::Result<()> {
        #[cfg(unix)]
        let source = &mut mio::unix::SourceFd(&self.fd());
        #[cfg(windows)]
        let source = &mut self.answer.socket;
        registry.register(source, token, Interest::READABLE)
    }

    pub fn deregister(&mut self, registry: &Registry) {
        #[cfg(unix)]
        let source = &mut mio::unix::SourceFd(&self.fd());
        #[cfg(windows)]
        let source = &mut self.answer.socket;
        let _ = registry.deregister(source);
    }
}

/// The answer of a resolver that gives all records at once, or `None` if it
/// failed. Nothing follows, so aliases alone mean the type has no records.
#[cfg(not(target_os = "macos"))]
fn answer(records: Option<Vec<Record>>) -> Results {
    Results {
        negative: records.is_some().then_some(false),
        failed: records.is_none(),
        records: records.unwrap_or_default(),
        more: false,
    }
}

/// The largest message offered with EDNS, and the OPT record that offers it.
pub(super) const EDNS: usize = 4096;
pub(super) const OPT_RECORD: [u8; 11] = [0, 0, 41, (EDNS >> 8) as u8, EDNS as u8, 0, 0, 0, 0, 0, 0];

pub(super) fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The resolver's escaped presentation name as uncompressed DNS labels.
#[cfg(any(target_os = "macos", windows, test))]
pub(super) fn encode(name: &[u8]) -> Option<Vec<u8>> {
    let mut wire = vec![0u8];
    if name == b"." {
        return Some(wire);
    }
    let mut label = 0;
    let mut bytes = name.iter().copied();
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'.' => {
                if wire[label] == 0 {
                    return None;
                }
                label = wire.len();
                wire.push(0);
                continue;
            }
            b'\\' => match bytes.next()? {
                first @ b'0'..=b'9' => {
                    let digits = [first, bytes.next()?, bytes.next()?];
                    std::str::from_utf8(&digits).ok()?.parse::<u8>().ok()?
                }
                first => first,
            },
            byte => byte,
        };
        if wire[label] == 63 {
            return None;
        }
        wire[label] += 1;
        wire.push(byte);
    }
    if wire[label] != 0 {
        wire.push(0);
    }
    (wire.len() <= 255).then_some(wire)
}

/// A record with its owner and data in uncompressed wire form.
pub struct Record {
    pub name: Vec<u8>,
    pub kind: u16,
    pub class: u16,
    pub ttl: u32,
    pub data: Vec<u8>,
}

/// What the resolver has said so far.
#[derive(Default)]
pub struct Results {
    /// The records, CNAMEs first as it follows them.
    pub records: Vec<Record>,
    /// The batch it is sending is not over.
    pub more: bool,
    /// A negative answer and whether the resolver reported a cache hit.
    pub negative: Option<bool>,
    pub failed: bool,
}

/// The host's first name server, which carries name queries over TCP.
#[cfg(unix)]
pub fn nameserver() -> Option<std::net::IpAddr> {
    let config = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    config.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("nameserver")).then(|| words.next()?.parse().ok())?
    })
}
