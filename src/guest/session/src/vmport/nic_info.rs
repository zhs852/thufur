//! The guest's addresses from the record of its network adapters that
//! VMware Tools send as `SetGuestInfo  10`: open-vm-tools' `nicinfo.x`,
//! version 3, in XDR. Only the adapters are read, each one's addresses
//! and what follows them, which must be passed over to reach the next.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const NIC_INFO_V3: u32 = 3;
const IPV4: u32 = 1;
const IPV6: u32 = 2;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u32(&mut self) -> Option<u32> {
        let (word, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_be_bytes(*word))
    }

    fn bool(&mut self) -> Option<bool> {
        match self.u32()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// Variable-length bytes, padded to a whole word.
    fn opaque(&mut self) -> Option<&'a [u8]> {
        let length = self.u32()? as usize;
        let padded = length.checked_add(3)? & !3;
        if padded > self.0.len() {
            return None;
        }
        let (bytes, rest) = self.0.split_at(padded);
        self.0 = rest;
        Some(&bytes[..length])
    }

    /// An optional item, as XDR gives a pointer.
    fn optional(&mut self, item: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        if self.bool()? { item(self) } else { Some(()) }
    }

    /// A variable-length array; each item takes a word at least.
    fn array(&mut self, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        let count = self.u32()? as usize;
        if count > self.0.len() / 4 {
            return None;
        }
        (0..count).try_for_each(|_| item(self))
    }

    /// `TypedIpAddress`: an address of the type it names.
    fn address(&mut self) -> Option<Option<IpAddr>> {
        let kind = self.u32()?;
        let bytes = self.opaque()?;
        Some(match (kind, bytes.len()) {
            (IPV4, 4) => Some(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).ok()?).into()),
            (IPV6, 16) => Some(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?).into()),
            _ => None,
        })
    }

    /// `DnsConfigInfo`: two optional names, servers and search suffixes.
    fn dns(&mut self) -> Option<()> {
        self.optional(|r| r.opaque().map(drop))?;
        self.optional(|r| r.opaque().map(drop))?;
        self.array(|r| r.address().map(drop))?;
        self.array(|r| r.opaque().map(drop))
    }

    /// `WinsConfigInfo`: a primary and a secondary server.
    fn wins(&mut self) -> Option<()> {
        self.address()?;
        self.address().map(drop)
    }

    /// `DhcpConfigInfo`: whether it is on, and its settings.
    fn dhcp(&mut self) -> Option<()> {
        self.bool()?;
        self.opaque().map(drop)
    }
}

/// The guest's addresses in the adapters' order, or none if `record` is no
/// version 3 record. A record cut short still gives those read before.
pub(super) fn addresses(record: &[u8]) -> Option<Vec<IpAddr>> {
    let mut reader = Reader(record);
    if reader.u32()? != NIC_INFO_V3 || !reader.bool()? {
        return None;
    }
    let mut addresses = Vec::new();
    let _ = reader.array(|r| {
        r.opaque()?;
        r.array(|r| {
            addresses.extend(r.address()?);
            r.u32()?;
            r.optional(|r| r.u32().map(drop))?;
            r.optional(|r| r.u32().map(drop))
        })?;
        r.optional(Reader::dns)?;
        r.optional(Reader::wins)?;
        r.optional(Reader::dhcp)?;
        r.optional(Reader::dhcp)
    });
    Some(addresses)
}

pub(super) fn primary(addresses: &[IpAddr]) -> Option<IpAddr> {
    let reachable = |address: &&IpAddr| match address {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
        IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unicast_link_local() && !v6.is_unspecified(),
    };
    let found = addresses.iter().filter(reachable);
    found
        .clone()
        .find(|address| address.is_ipv4())
        .or_else(|| found.clone().next())
        .copied()
}
