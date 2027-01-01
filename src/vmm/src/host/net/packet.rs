use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const ETHERNET: usize = 14;
pub const IPV4: u16 = 0x0800;
pub const ARP: u16 = 0x0806;
pub const IPV6: u16 = 0x86dd;
pub const TCP: u8 = 6;
pub const UDP: u8 = 17;
pub const ICMP: u8 = 1;
pub const ICMPV6: u8 = 58;
pub const BROADCAST: [u8; 6] = [0xff; 6];
pub const FIN: u8 = 1 << 0;
pub const SYN: u8 = 1 << 1;
pub const RST: u8 = 1 << 2;
pub const PSH: u8 = 1 << 3;
pub const ACK: u8 = 1 << 4;

fn word(data: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([data[at], data[at + 1]])
}

pub fn sum(data: &[u8], mut sum: u32) -> u32 {
    let (pairs, remainder) = data.as_chunks::<2>();
    for pair in pairs {
        sum += u32::from(u16::from_be_bytes(*pair));
    }
    if let [last] = remainder {
        sum += u32::from(*last) << 8;
    }
    sum
}

pub fn fold(mut sum: u32) -> u16 {
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Returns `Some(true)` for valid IPv6, `Some(false)` for valid IPv4 TCP/UDP
/// frames, or `None`.
pub fn verified(frame: &[u8]) -> Option<bool> {
    let packet = Ip::parse(frame)?;
    let v6 = packet.source.is_ipv6();
    if !v6 && fold(sum(&frame[packet.ip..packet.transport], 0)) != 0 {
        return None;
    }
    let segment = packet.payload();
    let minimum = match packet.protocol {
        TCP => 20,
        UDP => 8,
        _ => return None,
    };
    if segment.len() < minimum {
        return None;
    }
    // An IPv4 UDP datagram may carry no checksum at all.
    let unchecked = packet.protocol == UDP && !v6 && word(segment, 6) == 0;
    let start = pseudo(
        packet.source,
        packet.destination,
        packet.protocol,
        segment.len(),
    );
    (unchecked || fold(sum(segment, start)) == 0).then_some(v6)
}

pub fn pseudo(source: IpAddr, destination: IpAddr, protocol: u8, len: usize) -> u32 {
    match (source, destination) {
        (IpAddr::V6(source), IpAddr::V6(destination)) => {
            let mut header = [0u8; 40];
            header[..16].copy_from_slice(&source.octets());
            header[16..32].copy_from_slice(&destination.octets());
            header[32..36].copy_from_slice(&(len as u32).to_be_bytes());
            header[39] = protocol;
            sum(&header, 0)
        }
        _ => {
            let mut header = [0u8; 12];
            header[..4].copy_from_slice(&v4(source).octets());
            header[4..8].copy_from_slice(&v4(destination).octets());
            header[9] = protocol;
            header[10..].copy_from_slice(&(len as u16).to_be_bytes());
            sum(&header, 0)
        }
    }
}

fn v4(address: IpAddr) -> Ipv4Addr {
    match address {
        IpAddr::V4(address) => address,
        IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
    }
}

/// IPv6 extension headers are not followed; a packet with one reports its
/// header type as `protocol`.
pub struct Ip<'a> {
    pub frame: &'a [u8],
    pub ip: usize,
    pub transport: usize,
    pub protocol: u8,
    pub source: IpAddr,
    pub destination: IpAddr,
    pub end: usize,
}

impl<'a> Ip<'a> {
    pub fn parse(frame: &'a [u8]) -> Option<Self> {
        // Only the guests can reassemble fragments. NAT needs a whole datagram.
        let header = Self::header(frame)?;
        (header.fragments() == 0).then_some(header)
    }

    fn fragments(&self) -> u16 {
        if self.source.is_ipv4() {
            word(self.frame, self.ip + 6) & 0x3fff
        } else {
            0
        }
    }

    pub(super) fn first_fragment(&self) -> bool {
        self.fragments() & 0x1fff == 0
    }

    pub(super) fn header(frame: &'a [u8]) -> Option<Self> {
        let ip = ETHERNET;
        if frame.len() >= ETHERNET + 40 && word(frame, 12) == IPV6 {
            let end = ip + 40 + usize::from(word(frame, ip + 4));
            if frame[ip] >> 4 != 6 || end > frame.len() {
                return None;
            }
            let address = |at: usize| {
                let octets: [u8; 16] = frame[at..at + 16].try_into().unwrap();
                IpAddr::from(octets)
            };
            return Some(Self {
                frame,
                ip,
                transport: ip + 40,
                protocol: frame[ip + 6],
                source: address(ip + 8),
                destination: address(ip + 24),
                end,
            });
        }
        if frame.len() < ETHERNET + 20 || word(frame, 12) != IPV4 {
            return None;
        }
        let header = usize::from(frame[ip] & 0xf) * 4;
        let end = ip + usize::from(word(frame, ip + 2));
        if frame[ip] >> 4 != 4 || header < 20 || end > frame.len() || ip + header > end {
            return None;
        }
        let address = |at: usize| {
            IpAddr::from(Ipv4Addr::new(
                frame[at],
                frame[at + 1],
                frame[at + 2],
                frame[at + 3],
            ))
        };
        Some(Self {
            frame,
            ip,
            transport: ip + header,
            protocol: frame[ip + 9],
            source: address(ip + 12),
            destination: address(ip + 16),
            end,
        })
    }

    pub fn payload(&self) -> &'a [u8] {
        &self.frame[self.transport..self.end]
    }

    pub fn ports(&self) -> Option<(SocketAddr, SocketAddr)> {
        let payload = self.payload();
        (payload.len() >= 8).then(|| {
            (
                SocketAddr::new(self.source, word(payload, 0)),
                SocketAddr::new(self.destination, word(payload, 2)),
            )
        })
    }

    pub fn udp(&self) -> Option<&'a [u8]> {
        let payload = self.payload();
        if self.protocol != UDP || payload.len() < 8 {
            return None;
        }
        let len = usize::from(word(payload, 4));
        (8..=payload.len()).contains(&len).then(|| &payload[8..len])
    }

    pub fn tcp(&self) -> Option<(u8, u32)> {
        let payload = self.payload();
        (self.protocol == TCP && payload.len() >= 20).then(|| {
            let sequence = u32::from_be_bytes(payload[4..8].try_into().unwrap());
            (payload[13], sequence)
        })
    }
}

pub fn ethernet(destination: [u8; 6], source: [u8; 6], kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(ETHERNET + payload.len());
    frame.extend(destination);
    frame.extend(source);
    frame.extend(kind.to_be_bytes());
    frame.extend(payload);
    frame
}

pub fn ethernet_ip(destination: [u8; 6], source: [u8; 6], packet: &[u8]) -> Vec<u8> {
    let kind = if packet[0] >> 4 == 6 { IPV6 } else { IPV4 };
    ethernet(destination, source, kind, packet)
}

pub fn ip(source: IpAddr, destination: IpAddr, protocol: u8, payload: &[u8]) -> Vec<u8> {
    match (source, destination) {
        (IpAddr::V6(source), IpAddr::V6(destination)) => {
            ipv6(source, destination, protocol, payload)
        }
        _ => ipv4(v4(source), v4(destination), protocol, payload),
    }
}

/// Uses hop limit 255 as required by IPv6 neighbor discovery.
pub fn ipv6(source: Ipv6Addr, destination: Ipv6Addr, protocol: u8, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x60, 0, 0, 0];
    packet.extend((payload.len() as u16).to_be_bytes());
    packet.extend([protocol, 255]);
    packet.extend(source.octets());
    packet.extend(destination.octets());
    packet.extend(payload);
    packet
}

pub fn icmpv6(source: Ipv6Addr, destination: Ipv6Addr, message: &[u8]) -> Vec<u8> {
    let mut message = message.to_vec();
    message[2..4].fill(0);
    let start = pseudo(source.into(), destination.into(), ICMPV6, message.len());
    let checksum = fold(sum(&message, start));
    message[2..4].copy_from_slice(&checksum.to_be_bytes());
    ipv6(source, destination, ICMPV6, &message)
}

pub fn ipv4(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x45, 0];
    packet.extend(((20 + payload.len()) as u16).to_be_bytes());
    // No fragmentation, 64 hops.
    packet.extend([0, 0, 0x40, 0, 64, protocol, 0, 0]);
    packet.extend(source.octets());
    packet.extend(destination.octets());
    let checksum = fold(sum(&packet, 0));
    packet[10..12].copy_from_slice(&checksum.to_be_bytes());
    packet.extend(payload);
    packet
}

pub fn udp(source: SocketAddr, destination: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut datagram = Vec::with_capacity(8 + payload.len());
    datagram.extend(source.port().to_be_bytes());
    datagram.extend(destination.port().to_be_bytes());
    datagram.extend(((8 + payload.len()) as u16).to_be_bytes());
    datagram.extend([0, 0]);
    datagram.extend(payload);
    let start = pseudo(source.ip(), destination.ip(), UDP, datagram.len());
    let checksum = match fold(sum(&datagram, start)) {
        0 => 0xffff,
        checksum => checksum,
    };
    datagram[6..8].copy_from_slice(&checksum.to_be_bytes());
    ip(source.ip(), destination.ip(), UDP, &datagram)
}

pub fn tcp(
    source: SocketAddr,
    destination: SocketAddr,
    sequence: u32,
    acknowledge: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut segment = Vec::with_capacity(20 + payload.len());
    segment.extend(source.port().to_be_bytes());
    segment.extend(destination.port().to_be_bytes());
    segment.extend(sequence.to_be_bytes());
    segment.extend(acknowledge.to_be_bytes());
    // A 64 KiB window.
    segment.extend([5 << 4, flags, 0xff, 0xff, 0, 0, 0, 0]);
    segment.extend(payload);
    let start = pseudo(source.ip(), destination.ip(), TCP, segment.len());
    let checksum = fold(sum(&segment, start));
    segment[16..18].copy_from_slice(&checksum.to_be_bytes());
    ip(source.ip(), destination.ip(), TCP, &segment)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unreachable {
    Network,
    Host,
    Port,
}

pub fn unreachable(from: IpAddr, original: &[u8], reason: Unreachable) -> Option<Vec<u8>> {
    match (from, original.first()? >> 4) {
        (IpAddr::V4(from), 4) => {
            let header = usize::from(original[0] & 0xf) * 4;
            let to: [u8; 4] = original.get(12..16)?.try_into().ok()?;
            let code = match reason {
                Unreachable::Network => 0,
                Unreachable::Host => 1,
                Unreachable::Port => 3,
            };
            let mut message = vec![3, code, 0, 0, 0, 0, 0, 0];
            message.extend(&original[..(header + 8).min(original.len())]);
            let checksum = fold(sum(&message, 0));
            message[2..4].copy_from_slice(&checksum.to_be_bytes());
            Some(ipv4(from, to.into(), ICMP, &message))
        }
        (IpAddr::V6(from), 6) => {
            let to: [u8; 16] = original.get(8..24)?.try_into().ok()?;
            let code = match reason {
                Unreachable::Network => 0,
                Unreachable::Host => 3,
                Unreachable::Port => 4,
            };
            let mut message = vec![1, code, 0, 0, 0, 0, 0, 0];
            message.extend(&original[..48.min(original.len())]);
            Some(icmpv6(from, to.into(), &message))
        }
        _ => None,
    }
}

pub fn reset(source: SocketAddr, destination: SocketAddr, acknowledge: u32) -> Vec<u8> {
    tcp(source, destination, 0, acknowledge, RST | ACK, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_frames_carry_good_checksums() {
        let frame = |source: &str, destination: &str| {
            let datagram = udp(
                source.parse().unwrap(),
                destination.parse().unwrap(),
                b"thufur",
            );
            ethernet_ip([2; 6], [4; 6], &datagram)
        };
        let v4 = frame("10.0.2.2:53", "10.0.2.15:4000");
        let v6 = frame("[fec0::2]:53", "[fec0::15]:4000");
        assert_eq!((verified(&v4), verified(&v6)), (Some(false), Some(true)));
        for mut changed in [v4, v6] {
            *changed.last_mut().unwrap() ^= 1;
            assert_eq!(verified(&changed), None);
        }
    }
}
