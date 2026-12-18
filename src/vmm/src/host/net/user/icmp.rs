//! ICMP: echo to the network's addresses and out through the host, and
//! IPv6 router advertisement and neighbor discovery.
use super::*;

const ECHO_REQUEST: u8 = 8;
const ECHO_REQUEST_V6: u8 = 128;
const ROUTER_SOLICITATION: u8 = 133;
const ROUTER_ADVERTISEMENT: u8 = 134;
const NEIGHBOR_SOLICITATION: u8 = 135;
const NEIGHBOR_ADVERTISEMENT: u8 = 136;
const ROUTER_LIFETIME: u16 = 1800;
/// The echo requests each socket waits for replies to; past it the oldest
/// is forgotten, whose reply has come long since unless it never will.
const ECHOES: usize = 4096;

/// What tells a request's replies from others': its identifier, or its
/// sequence number where the host's socket puts its own identifier in.
/// Requests of two guest programs to one address with one sequence number
/// then share their replies.
fn tag(message: &[u8]) -> u16 {
    let at = if echo::OWN_IDENTIFIER { 6 } else { 4 };
    u16::from_be_bytes([message[at], message[at + 1]])
}

impl Stack {
    /// Answers neighbor discovery for the network's own addresses and router
    /// solicitations, gives smoltcp the guest's neighbor advertisements and
    /// echo to those addresses, and sends other echo out.
    pub(super) fn icmpv6(&mut self, ip: &Ip) {
        let message = ip.payload();
        let IpAddr::V6(source) = ip.source else {
            return;
        };
        match message.first().copied() {
            Some(ROUTER_SOLICITATION) => self.advertise(),
            Some(NEIGHBOR_SOLICITATION) if message.len() >= 24 && !source.is_unspecified() => {
                let target = Ipv6Addr::from(<[u8; 16]>::try_from(&message[8..24]).unwrap());
                if self.config.own(target.into()) {
                    self.neighbor(source, target);
                    self.learn(source, target, &message[24..]);
                }
            }
            Some(NEIGHBOR_ADVERTISEMENT) => self.queue.incoming.push_back(ip.frame.to_vec()),
            Some(ECHO_REQUEST_V6) if self.config.own(ip.destination) => {
                self.queue.incoming.push_back(ip.frame.to_vec());
            }
            Some(ECHO_REQUEST_V6) => self.echo_out(ip),
            _ => {}
        }
    }

    /// Advertises the router, the prefix for stateless configuration and
    /// the name server to every node.
    pub(super) fn advertise(&mut self) {
        let mac = self.config.mac();
        // Hop limit 64, no managed or other configuration.
        let mut message = vec![ROUTER_ADVERTISEMENT, 0, 0, 0, 64, 0];
        message.extend(ROUTER_LIFETIME.to_be_bytes());
        message.extend([0; 8]);
        // Source link-layer address.
        message.extend([1, 1]);
        message.extend(mac);
        // The link's MTU.
        message.extend([5, 1, 0, 0]);
        message.extend(1500u32.to_be_bytes());
        // The prefix, on link and for autonomous configuration, valid for a
        // day and preferred for four hours.
        message.extend([3, 4, 64, 0xc0]);
        message.extend(86_400u32.to_be_bytes());
        message.extend(14_400u32.to_be_bytes());
        message.extend([0; 4]);
        message.extend(self.config.prefix.octets());
        // The recursive name server.
        message.extend([25, 3, 0, 0]);
        message.extend(u32::from(ROUTER_LIFETIME).to_be_bytes());
        message.extend(self.config.dns6().octets());
        let all = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        let packet = packet::icmpv6(self.config.router(), all, &message);
        self.reply([0x33, 0x33, 0, 0, 0, 1], &packet);
        self.advertised = Some(std::time::Instant::now());
    }

    /// Answers a neighbor solicitation for one of the network's addresses as
    /// the router, so that the guest keeps it as its default router.
    fn neighbor(&mut self, source: Ipv6Addr, target: Ipv6Addr) {
        // Router, solicited and override.
        let mut message = vec![NEIGHBOR_ADVERTISEMENT, 0, 0, 0, 0xe0, 0, 0, 0];
        message.extend(target.octets());
        // Target link-layer address.
        message.extend([2, 1]);
        message.extend(self.config.mac());
        let packet = packet::icmpv6(target, source, &message);
        self.reply(self.guest_mac, &packet);
    }

    /// Tells smoltcp the guest's hardware address from a solicitation's
    /// source option, as the advertisement smoltcp would otherwise wait
    /// for, so that its first answer to that address is not lost.
    fn learn(&mut self, source: Ipv6Addr, target: Ipv6Addr, mut options: &[u8]) {
        while let [kind, len, ..] = *options {
            let len = usize::from(len) * 8;
            if len == 0 || len > options.len() {
                return;
            }
            if kind == 1 && len == 8 {
                // Override, with the target's link-layer address.
                let mut message = vec![NEIGHBOR_ADVERTISEMENT, 0, 0, 0, 0x20, 0, 0, 0];
                message.extend(source.octets());
                message.extend([2, 1]);
                message.extend(&options[2..8]);
                let packet = packet::icmpv6(source, target, &message);
                let mac = options[2..8].try_into().unwrap();
                let frame = packet::ethernet_ip(self.config.mac(), mac, &packet);
                self.queue.incoming.push_back(frame);
                return;
            }
            options = &options[len..];
        }
    }

    /// Sends a guest's echo request to an outside address from the host.
    pub(super) fn echo_out(&mut self, ip: &Ip) {
        let message = ip.payload();
        let v6 = ip.destination.is_ipv6();
        let request = if v6 { ECHO_REQUEST_V6 } else { ECHO_REQUEST };
        let destination = SocketAddr::new(ip.destination, 0);
        // Unlike a connection, echo to the host's loopback reaches no
        // service, so it goes out as to any other address.
        if message.len() < 8 || message[0] != request || self.config.local(ip.destination) {
            return;
        }
        let token = match self.echo[usize::from(v6)] {
            Some(token) => token,
            None => {
                let Ok(mut socket) = echo::open(v6) else {
                    return;
                };
                let token = self.token();
                if self
                    .poll
                    .registry()
                    .register(echo::source(&mut socket), token, Interest::READABLE)
                    .is_err()
                {
                    return;
                }
                let requests = HashMap::new();
                let echo = Echo {
                    socket,
                    v6,
                    requests,
                };
                self.entries.insert(token, Entry::Echo(echo));
                self.echo[usize::from(v6)] = Some(token);
                token
            }
        };
        if let Some(Entry::Echo(echo)) = self.entries.get_mut(&token)
            && echo.socket.send_to(message, destination).is_ok()
        {
            let identifier = u16::from_be_bytes([message[4], message[5]]);
            let key = (ip.destination, tag(message));
            if echo.requests.len() >= ECHOES
                && !echo.requests.contains_key(&key)
                && let Some(oldest) = echo
                    .requests
                    .iter()
                    .min_by_key(|(_, (sent, ..))| *sent)
                    .map(|(key, _)| *key)
            {
                echo.requests.remove(&oldest);
            }
            let sent = (std::time::Instant::now(), ip.source, identifier);
            echo.requests.insert(key, sent);
        }
    }

    /// Passes echo replies to requests the guest sent on to it.
    pub(super) fn echo_in(&mut self, token: Token) {
        let mut buffer = [0u8; 65536];
        let mut replies = Vec::new();
        let Some(Entry::Echo(echo)) = self.entries.get_mut(&token) else {
            return;
        };
        let reply = echo::reply_type(echo.v6);
        while let Ok((len, from)) = echo.socket.recv_from(&mut buffer) {
            let header = match from {
                SocketAddr::V4(_) if echo::IPV4_HEADER => usize::from(buffer[0] & 0xf) * 4,
                _ => 0,
            };
            let Some(message) = buffer[..len].get_mut(header..).filter(|m| m.len() >= 8) else {
                continue;
            };
            let Some(&(_, guest, identifier)) = echo.requests.get(&(from.ip(), tag(message)))
            else {
                continue;
            };
            if message[0] != reply {
                continue;
            }
            if echo::OWN_IDENTIFIER {
                message[4..6].copy_from_slice(&identifier.to_be_bytes());
                // ICMPv6's checksum is made anew with the packet.
                if !echo.v6 {
                    message[2..4].fill(0);
                    let checksum = packet::fold(packet::sum(message, 0));
                    message[2..4].copy_from_slice(&checksum.to_be_bytes());
                }
            }
            replies.push(match (from.ip(), guest) {
                (IpAddr::V6(from), IpAddr::V6(guest)) => packet::icmpv6(from, guest, message),
                (from, guest) => packet::ip(from, guest, ICMP, message),
            });
        }
        for reply in replies {
            self.reply(self.guest_mac, &reply);
        }
    }
}
