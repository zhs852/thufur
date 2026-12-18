//! UDP: guest flows out through host sockets, with the refusals that come
//! back as ICMP, and host clients of forwarded ports in to the guest.
use super::*;

/// The destinations a UDP flow reaches through sockets of their own, which
/// bring their errors back; datagrams to more leave from the flow's socket,
/// as many as a guest sends, without them.
const PEERS: usize = 16;

impl Stack {
    pub(super) fn udp_out(&mut self, ip: &Ip) {
        let (Some(payload), Some((guest, destination))) = (ip.udp(), ip.ports()) else {
            return;
        };
        if destination.port() == 67 && destination.is_ipv4() {
            self.dhcp(payload);
            return;
        }
        if destination.port() == 53
            && [self.config.dns().into(), self.config.dns6().into()].contains(&destination.ip())
        {
            self.resolve(guest, destination, payload);
            return;
        }
        if let Some((request, server)) = self.broadcast_lookup(destination, payload) {
            self.look_up(guest, server, request);
            return;
        }
        if destination.ip() == IpAddr::from(self.config.host())
            && let Some(&(listener, client)) = self.returns.get(&destination.port())
        {
            if let Some(Entry::UdpListener(socket, _)) = self.entries.get(&listener) {
                let _ = socket.send_to(payload, client);
            }
            return;
        }
        let Some(target) = self.target(destination) else {
            return;
        };
        let v6 = target.is_ipv6();
        let flow = match self.udp.get(&(guest, v6)) {
            Some(&token) => token,
            None => {
                if !self.room() {
                    return;
                }
                let unspecified = match v6 {
                    false => IpAddr::from(Ipv4Addr::UNSPECIFIED),
                    true => IpAddr::from(Ipv6Addr::UNSPECIFIED),
                };
                let Ok(socket) = crate::host::file::udp_socket((unspecified, 0).into()) else {
                    return;
                };
                let mut socket = UdpSocket::from_std(socket);
                let token = self.token();
                if self
                    .poll
                    .registry()
                    .register(&mut socket, token, Interest::READABLE)
                    .is_err()
                {
                    return;
                }
                self.udp.insert((guest, v6), token);
                let udp = Udp {
                    socket,
                    guest,
                    v6,
                    aliases: HashMap::new(),
                    peers: HashMap::new(),
                    last: std::time::Instant::now(),
                };
                self.entries.insert(token, Entry::Udp(udp));
                token
            }
        };
        let sent = ip.frame[ip.ip..ip.end].to_vec();
        let peer = match self.peer(flow, target, destination) {
            Ok(peer) => peer,
            Err(reason) => return self.unreachable(destination, &sent, reason),
        };
        let result = match peer.and_then(|peer| self.entries.get_mut(&peer)) {
            Some(Entry::Peer(peer)) => {
                peer.sent.clone_from(&sent);
                peer.socket.send(payload)
            }
            _ => match self.entries.get_mut(&flow) {
                Some(Entry::Udp(udp)) => {
                    if target != destination {
                        udp.aliases.insert(target, destination);
                    }
                    udp.socket.send_to(payload, target)
                }
                _ => return,
            },
        };
        if let Some(Entry::Udp(udp)) = self.entries.get_mut(&flow) {
            udp.last = std::time::Instant::now();
        }
        if let Some(reason) = result.err().as_ref().and_then(reason) {
            self.unreachable(destination, &sent, reason);
        }
    }

    /// The socket of `flow` connected to `target`, which the guest knows as
    /// `destination`, sharing the flow's port where possible. None past
    /// [`PEERS`] or [`ENTRIES`] or if the host has no socket to spare, and
    /// the refusal if connecting fails as sending would.
    fn peer(
        &mut self,
        flow: Token,
        target: SocketAddr,
        destination: SocketAddr,
    ) -> Result<Option<Token>, Unreachable> {
        let full = self.entries.len() >= ENTRIES;
        let Some(Entry::Udp(udp)) = self.entries.get(&flow) else {
            return Ok(None);
        };
        if let Some(&peer) = udp.peers.get(&target) {
            return Ok(Some(peer));
        }
        if udp.peers.len() >= PEERS || full {
            return Ok(None);
        }
        let Ok(socket) = udp
            .socket
            .local_addr()
            .and_then(crate::host::file::udp_socket)
        else {
            return Ok(None);
        };
        if let Err(error) = socket.connect(target) {
            return reason(&error).map_or(Ok(None), Err);
        }
        let mut socket = UdpSocket::from_std(socket);
        let token = self.token();
        if self
            .poll
            .registry()
            .register(&mut socket, token, Interest::READABLE)
            .is_err()
        {
            return Ok(None);
        }
        if let Some(Entry::Udp(udp)) = self.entries.get_mut(&flow) {
            udp.peers.insert(target, token);
            if target != destination {
                udp.aliases.insert(target, destination);
            }
        }
        let peer = Peer {
            socket,
            flow,
            target,
            destination,
            sent: Vec::new(),
        };
        self.entries.insert(token, Entry::Peer(peer));
        Ok(Some(token))
    }

    /// Tells the guest that its datagram `sent` to `destination` went
    /// nowhere: from the destination when it refused, else from the router.
    fn unreachable(&mut self, destination: SocketAddr, sent: &[u8], reason: Unreachable) {
        let from = match (reason, destination) {
            (Unreachable::Port, destination) => destination.ip(),
            (_, SocketAddr::V4(_)) => self.config.host().into(),
            (_, SocketAddr::V6(_)) => self.config.router().into(),
        };
        if let Some(message) = packet::unreachable(from, sent, reason) {
            self.reply(self.guest_mac, &message);
        }
    }

    /// Passes a connected socket's datagrams to the guest, and its errors
    /// as ICMP about the guest's last datagram to it.
    pub(super) fn peer_in(&mut self, token: Token) {
        let mut buffer = [0u8; 65536];
        let mut failure = None;
        let Some(Entry::Peer(peer)) = self.entries.get(&token) else {
            return;
        };
        let destination = peer.destination;
        let Some(Entry::Udp(udp)) = self.entries.get(&peer.flow) else {
            return;
        };
        let guest = udp.guest;
        let Some(Entry::Peer(peer)) = self.entries.get_mut(&token) else {
            return;
        };
        let mut datagrams = Vec::new();
        // An error is reported once, and datagrams may follow it.
        loop {
            match peer.socket.recv(&mut buffer) {
                Ok(len) => datagrams.push(packet::udp(destination, guest, &buffer[..len])),
                Err(error) => match reason(&error) {
                    Some(reason) => failure = Some((reason, peer.sent.clone())),
                    None => break,
                },
            }
        }
        for datagram in datagrams {
            self.reply(self.guest_mac, &datagram);
        }
        if let Some((reason, sent)) = failure {
            self.unreachable(destination, &sent, reason);
        }
    }

    /// Passes datagrams from host clients of a forwarded UDP port to the
    /// guest, each client behind its own network port.
    pub(super) fn forward_datagrams(&mut self, listener: Token) {
        let mut buffer = [0u8; 65536];
        loop {
            let Some(Entry::UdpListener(socket, guest_port)) = self.entries.get(&listener) else {
                return;
            };
            let guest_port = *guest_port;
            let Ok((len, client)) = socket.recv_from(&mut buffer) else {
                return;
            };
            let port = match self
                .returns
                .iter()
                .find(|(_, (owner, from))| *owner == listener && *from == client)
            {
                Some((&port, _)) => port,
                None => {
                    let port = self.port();
                    self.returns.insert(port, (listener, client));
                    port
                }
            };
            let source = SocketAddr::from((self.config.host(), port));
            let datagram = packet::udp(
                source,
                SocketAddr::from((self.config.guest, guest_port)),
                &buffer[..len],
            );
            self.reply(self.guest_mac, &datagram);
        }
    }
}
