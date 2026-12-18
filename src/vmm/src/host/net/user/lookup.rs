//! Name queries the guest sends to the network's name server or broadcasts
//! as LLMNR and NetBIOS, answered through the host's resolver.
use super::*;

impl Stack {
    /// Starts resolving a guest's name query through the host's resolver,
    /// unless it repeats one under way or the network holds too many
    /// entries.
    pub(super) fn resolve(&mut self, guest: SocketAddr, server: SocketAddr, message: &[u8]) {
        let id = message
            .get(..2)
            .map(|id| u16::from_be_bytes([id[0], id[1]]));
        let repeated = self.entries.values().any(|entry| {
            matches!(entry, Entry::Name(name)
                if name.guest == guest && Some(name.query.id()) == id)
        });
        if repeated || !self.room() {
            return;
        }
        let mut query = match dns::Query::start(message) {
            Ok(query) => query,
            Err(answer) => {
                if let Some(answer) = answer {
                    self.reply(self.guest_mac, &packet::udp(server, guest, &answer));
                }
                return;
            }
        };
        let token = self.token();
        if query.lookup.register(self.poll.registry(), token).is_err() {
            return;
        }
        let name = Name {
            query,
            guest,
            server,
        };
        self.entries.insert(token, Entry::Name(name));
    }

    /// The LLMNR or NetBIOS name lookup a datagram to `destination` makes,
    /// and the address its answer comes from.
    pub(super) fn broadcast_lookup(
        &self,
        destination: SocketAddr,
        payload: &[u8],
    ) -> Option<(Request, SocketAddr)> {
        let llmnr = [
            IpAddr::from(Ipv4Addr::new(224, 0, 0, 252)),
            IpAddr::from(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 3)),
        ];
        let broadcast = [self.config.address(255), Ipv4Addr::BROADCAST].map(IpAddr::from);
        match destination.port() {
            names::LLMNR if llmnr.contains(&destination.ip()) => {
                let from = match destination {
                    SocketAddr::V4(_) => IpAddr::from(self.config.host()),
                    SocketAddr::V6(_) => IpAddr::from(self.config.router()),
                };
                Some((
                    Request::llmnr(payload)?,
                    SocketAddr::new(from, names::LLMNR),
                ))
            }
            names::NETBIOS if broadcast.contains(&destination.ip()) => {
                let from = SocketAddr::from((self.config.host(), names::NETBIOS));
                Some((Request::netbios(payload)?, from))
            }
            _ => None,
        }
    }

    /// Asks the host's resolver for each name of `request`, unless the guest
    /// repeats a lookup under way or too many wait.
    pub(super) fn look_up(&mut self, guest: SocketAddr, server: SocketAddr, request: Request) {
        let mut waiting = 0;
        for entry in self.entries.values() {
            if let Entry::Searching(searching) = entry {
                let other = searching.search.request();
                if searching.guest == guest
                    && other.names() == request.names()
                    && other.kind() == request.kind()
                {
                    return;
                }
                waiting += 1;
            }
        }
        if waiting >= LOOKUPS {
            return;
        }
        let Some(mut search) = Search::start(request) else {
            return;
        };
        let token = self.token();
        let mut watches = Vec::new();
        for (index, lookup) in search.lookups().enumerate() {
            let watch = self.token();
            if lookup.register(self.poll.registry(), watch).is_ok() {
                self.entries.insert(watch, Entry::Watch(token, index));
                watches.push(watch);
            }
        }
        let searching = Searching {
            search,
            guest,
            server,
            watches,
            started: std::time::Instant::now(),
        };
        self.entries.insert(token, Entry::Searching(searching));
    }

    pub(super) fn found(&mut self, token: Token, index: usize) {
        if let Some(Entry::Searching(searching)) = self.entries.get_mut(&token) {
            let outcome = searching.search.read(index);
            self.conclude(token, outcome);
        }
    }

    /// Answers or ends the search behind `token` as its outcome says.
    pub(super) fn conclude(&mut self, token: Token, outcome: Outcome) {
        match outcome {
            Outcome::Answer(answer) => {
                if let Some(Entry::Searching(searching)) = self.entries.get(&token) {
                    let datagram = packet::udp(searching.server, searching.guest, &answer);
                    self.reply(self.guest_mac, &datagram);
                }
                self.remove(token);
            }
            Outcome::Nothing => self.remove(token),
            Outcome::Waiting => {}
        }
    }

    /// Sends the answer to the query behind `token`, which ends it.
    pub(super) fn answer_name(&mut self, token: Token, answer: Vec<u8>) {
        if let Some(Entry::Name(name)) = self.entries.get(&token) {
            let datagram = packet::udp(name.server, name.guest, &answer);
            self.reply(self.guest_mac, &datagram);
        }
        self.remove(token);
    }
}
