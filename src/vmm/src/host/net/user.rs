use super::{
    Adapter, Backend, dns,
    names::{self, Outcome, Request, Search},
    packet::{self, ACK, ARP, ETHERNET, ICMP, ICMPV6, Ip, SYN, TCP, UDP, Unreachable},
};
use crate::host::echo;
use mio::{
    Events, Interest, Poll, Token, Waker,
    net::{TcpListener, TcpStream, UdpSocket},
};
use smoltcp::{
    iface::{Config as InterfaceConfig, Interface, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::tcp,
    time::Instant,
    wire::{
        ArpPacket, ArpRepr, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress, IpCidr,
        IpListenEndpoint,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub use thufur_vmm_protocol::{Forward, Protocol};

const WAKER: Token = Token(0);
const UDP_IDLE: Duration = Duration::from_secs(120);
const LOOKUPS: usize = 16;
const LOOKUP_WAIT: Duration = Duration::from_secs(2);
const LEASE: u32 = 24 * 60 * 60;
const LEGACY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const SHARED_HOSTS: std::ops::RangeInclusive<u8> = 16..=254;
const EPHEMERAL: u16 = 49152;
const ECHO_WAIT: Duration = Duration::from_secs(30);
const ADVERTISEMENT: Duration = Duration::from_secs(600);
/// Max queued guest frame bytes; excess frames are dropped without blocking the
/// adapter.
const QUEUED: usize = 8 << 20;
/// Cap on concurrent sockets, well below the worker's fd limit shared with
/// disks and state. Past this, the LRU UDP flow is evicted.
const ENTRIES: usize = 4096;

#[derive(Clone)]
pub struct Config {
    pub network: Ipv4Addr,
    pub guest: Ipv4Addr,
    pub prefix: Ipv6Addr,
    pub forwards: Vec<Forward>,
    shared: Option<Arc<Mutex<Shared>>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            network: Ipv4Addr::new(10, 0, 2, 0),
            guest: LEGACY,
            prefix: Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0),
            forwards: Vec::new(),
            shared: None,
        }
    }
}

impl Config {
    /// BlackBerry 10's fixed subnet, which the simulator's tools expect.
    pub fn blackberry() -> Self {
        Self {
            network: Ipv4Addr::new(192, 168, 80, 0),
            guest: Ipv4Addr::new(192, 168, 80, 129),
            ..Self::default()
        }
    }

    fn in_subnet(&self, ip: Ipv4Addr) -> bool {
        ip.octets()[..3] == self.network.octets()[..3]
    }

    fn peer_source(&self, source: IpAddr) -> bool {
        // A restored guest can still be using a lease reassigned to another VM.
        if let IpAddr::V4(ip) = source
            && self.in_subnet(ip)
            && SHARED_HOSTS.contains(&ip.octets()[3])
        {
            return ip == self.guest;
        }
        !self.own(source)
    }

    // Each guest has its own router and DHCP server, even on the shared LAN.
    fn to_peers(&self, frame: &[u8]) -> bool {
        if frame[12..14] == ARP.to_be_bytes() {
            let packet = ArpPacket::new_unchecked(&frame[ETHERNET..]);
            let Ok(ArpRepr::EthernetIpv4 {
                source_hardware_addr,
                source_protocol_addr,
                target_protocol_addr,
                ..
            }) = ArpRepr::parse(&packet)
            else {
                return false;
            };
            return source_hardware_addr.0 == frame[6..12]
                && self.peer_source(source_protocol_addr.into())
                && !self.own(target_protocol_addr.into());
        }
        let Some(ip) = Ip::header(frame) else {
            return false;
        };
        if !self.peer_source(ip.source) || self.own(ip.destination) {
            return false;
        }
        match ip.protocol {
            UDP if ip.first_fragment() => ip.ports().is_some_and(|(from, to)| {
                let dhcp = if from.is_ipv4() { [67, 68] } else { [546, 547] };
                !dhcp.contains(&from.port()) && !dhcp.contains(&to.port())
            }),
            ICMPV6 if ip.source.is_ipv6() => icmp::to_peers(self, ip.payload()),
            _ => true,
        }
    }

    fn address(&self, host: u8) -> Ipv4Addr {
        let [a, b, c, _] = self.network.octets();
        Ipv4Addr::new(a, b, c, host)
    }

    fn host(&self) -> Ipv4Addr {
        self.address(2)
    }

    fn dns(&self) -> Ipv4Addr {
        self.address(3)
    }

    fn host6(&self) -> Ipv6Addr {
        let [a, b, c, d, ..] = self.prefix.segments();
        Ipv6Addr::new(a, b, c, d, 0, 0, 0, 2)
    }

    fn dns6(&self) -> Ipv6Addr {
        let [a, b, c, d, ..] = self.prefix.segments();
        Ipv6Addr::new(a, b, c, d, 0, 0, 0, 3)
    }

    fn router(&self) -> Ipv6Addr {
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2)
    }

    fn own(&self, address: IpAddr) -> bool {
        [self.host(), self.dns()]
            .map(IpAddr::from)
            .contains(&address)
            || [self.host6(), self.dns6(), self.router()]
                .map(IpAddr::from)
                .contains(&address)
    }

    fn local(&self, address: IpAddr) -> bool {
        match address {
            IpAddr::V4(address) => {
                self.in_subnet(address) || address.is_broadcast() || address.is_multicast()
            }
            IpAddr::V6(address) => {
                address.segments()[..4] == self.prefix.segments()[..4]
                    || address.is_unicast_link_local()
                    || address.is_multicast()
                    || address.is_unspecified()
            }
        }
    }

    fn mac(&self) -> [u8; 6] {
        let [a, b, c, d] = self.host().octets();
        [0x52, 0x55, a, b, c, d]
    }
}

pub struct User {
    inbox: Sender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl User {
    pub fn start(config: Config, adapter: Weak<dyn Adapter>) -> io::Result<Arc<Self>> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKER)?);
        let (inbox, frames) = mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mut stack = Stack::new(config, poll, (frames, Arc::clone(&queued)), adapter)?;
        let thread = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("network".into())
                .spawn(move || stack.run(&stop))?
        };
        Ok(Arc::new(Self {
            inbox,
            queued,
            waker,
            stop,
            thread: Some(thread),
        }))
    }
}

impl Backend for User {
    fn send(&self, frame: Vec<u8>) {
        let len = frame.len();
        if self.queued.fetch_add(len, Ordering::Relaxed) + len > QUEUED {
            self.queued.fetch_sub(len, Ordering::Relaxed);
            return;
        }
        if self.inbox.send(frame).is_ok() {
            let _ = self.waker.wake();
        }
    }
}

impl Drop for User {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.waker.wake();
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Queue {
    incoming: VecDeque<Vec<u8>>,
    outgoing: Vec<Vec<u8>>,
}

struct Incoming(Vec<u8>);

impl RxToken for Incoming {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct Outgoing<'a>(&'a mut Vec<Vec<u8>>);

impl TxToken for Outgoing<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push(frame);
        result
    }
}

impl Device for Queue {
    type RxToken<'a> = Incoming;
    type TxToken<'a> = Outgoing<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Incoming, Outgoing<'_>)> {
        let frame = self.incoming.pop_front()?;
        Some((Incoming(frame), Outgoing(&mut self.outgoing)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Outgoing<'_>> {
        Some(Outgoing(&mut self.outgoing))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = ETHERNET + 1500;
        capabilities
    }
}

struct Pending {
    stream: TcpStream,
    /// The guest's SYN, replayed into smoltcp once the host accepts.
    syn: Vec<u8>,
    guest: SocketAddr,
    remote: SocketAddr,
    sequence: u32,
}

struct Flow {
    stream: TcpStream,
    socket: SocketHandle,
    outgoing: Vec<u8>,
    readable: bool,
    shut: bool,
    tuple: (SocketAddr, SocketAddr),
}

/// Unconnected socket for replies from hosts the guest has not sent to directly.
struct Udp {
    socket: UdpSocket,
    guest: SocketAddr,
    v6: bool,
    /// Host addresses standing in for network addresses, and those.
    aliases: HashMap<SocketAddr, SocketAddr>,
    peers: HashMap<SocketAddr, Token>,
    last: std::time::Instant,
}

/// Connected per-destination socket so send errors return as ICMP.
struct Peer {
    socket: UdpSocket,
    flow: Token,
    target: SocketAddr,
    destination: SocketAddr,
    /// The IP packet of the guest's last datagram, which an error quotes.
    sent: Vec<u8>,
}

struct Searching {
    search: Search,
    guest: SocketAddr,
    server: SocketAddr,
    watches: Vec<Token>,
    started: std::time::Instant,
}

struct Name {
    query: dns::Query,
    guest: SocketAddr,
    server: SocketAddr,
}

enum Entry {
    Pending(Pending),
    Flow(Flow),
    Udp(Udp),
    Peer(Peer),
    Name(Name),
    Searching(Searching),
    Watch(Token, usize),
    TcpListener(TcpListener, u16),
    UdpListener(UdpSocket, u16),
    Echo(Echo),
}

struct Echo {
    socket: echo::Socket,
    v6: bool,
    requests: HashMap<(IpAddr, u16), (std::time::Instant, IpAddr, u16)>,
}

struct Stack {
    config: Config,
    poll: Poll,
    frames: (Receiver<Vec<u8>>, Arc<AtomicUsize>),
    adapter: Weak<dyn Adapter>,
    interface: Interface,
    sockets: SocketSet<'static>,
    queue: Queue,
    replies: Vec<Vec<u8>>,
    entries: HashMap<Token, Entry>,
    tuples: HashMap<(SocketAddr, SocketAddr), Token>,
    udp: HashMap<(SocketAddr, bool), Token>,
    returns: HashMap<u16, (Token, SocketAddr)>,
    echo: [Option<Token>; 2],
    advertised: Option<std::time::Instant>,
    guest_mac: [u8; 6],
    forward_to: Ipv4Addr,
    next_token: usize,
    next_port: u16,
}

mod connections;
mod datagrams;
mod icmp;
mod lookup;
mod shared;

use connections::relay;
use shared::Shared;

impl Stack {
    fn new(
        config: Config,
        poll: Poll,
        frames: (Receiver<Vec<u8>>, Arc<AtomicUsize>),
        adapter: Weak<dyn Adapter>,
    ) -> io::Result<Self> {
        let mut queue = Queue::default();
        let mac = EthernetAddress(config.mac());
        let mut interface =
            Interface::new(InterfaceConfig::new(mac.into()), &mut queue, Instant::now());
        interface.update_ip_addrs(|addresses| {
            for address in [config.host(), config.dns()] {
                let _ = addresses.push(IpCidr::new(address.into(), 24));
            }
            // The prefix's host address keeps the guest on link, and the
            // router's sources smoltcp's own neighbor solicitations.
            for address in [config.host6(), config.router()] {
                let _ = addresses.push(IpCidr::new(address.into(), 64));
            }
        });
        // Every destination terminates here.
        interface.set_any_ip(true);
        let _ = interface.routes_mut().add_default_ipv4_route(config.host());
        let mut stack = Self {
            poll,
            frames,
            adapter,
            interface,
            sockets: SocketSet::new(Vec::new()),
            queue,
            replies: Vec::new(),
            entries: HashMap::new(),
            tuples: HashMap::new(),
            udp: HashMap::new(),
            returns: HashMap::new(),
            echo: [None; 2],
            advertised: None,
            forward_to: config.guest,
            guest_mac: packet::BROADCAST,
            next_token: 1,
            next_port: EPHEMERAL,
            config,
        };
        if let Some(shared) = &stack.config.shared {
            let link = shared.lock().unwrap();
            stack.guest_mac = link.mac;
            // Static guests may still use the original address without requesting a lease.
            stack.forward_to = LEGACY;
            stack.config.guest = stack.config.address(link.host);
            link.socket.connect(stack.adapter.clone());
        }
        for forward in stack.config.forwards.clone() {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, forward.host));
            let token = stack.token();
            let entry = match forward.protocol {
                Protocol::Tcp => {
                    let mut listener = TcpListener::bind(address)?;
                    stack
                        .poll
                        .registry()
                        .register(&mut listener, token, Interest::READABLE)?;
                    Entry::TcpListener(listener, forward.guest)
                }
                Protocol::Udp => {
                    let mut socket = UdpSocket::bind(address)?;
                    stack
                        .poll
                        .registry()
                        .register(&mut socket, token, Interest::READABLE)?;
                    Entry::UdpListener(socket, forward.guest)
                }
            };
            stack.entries.insert(token, entry);
        }
        Ok(stack)
    }

    fn room(&mut self) -> bool {
        if self.entries.len() < ENTRIES {
            return true;
        }
        let oldest = self
            .entries
            .iter()
            .filter_map(|(token, entry)| match entry {
                Entry::Udp(udp) => Some((udp.last, *token)),
                _ => None,
            })
            .min();
        let Some((_, token)) = oldest else {
            return false;
        };
        self.remove(token);
        self.entries.len() < ENTRIES
    }

    fn token(&mut self) -> Token {
        self.next_token += 1;
        Token(self.next_token)
    }

    fn port(&mut self) -> u16 {
        let port = self.next_port;
        self.next_port = port.checked_add(1).unwrap_or(EPHEMERAL);
        port
    }

    fn run(&mut self, stop: &AtomicBool) {
        let mut events = Events::with_capacity(256);
        while !stop.load(Ordering::Acquire) {
            let now = std::time::Instant::now();
            self.reconnect(now);
            let names = self.entries.values().filter_map(|entry| match entry {
                Entry::Name(name) => Some(name.query.deadline().saturating_duration_since(now)),
                Entry::Searching(searching) => searching
                    .search
                    .deadline()
                    .map(|at| at.saturating_duration_since(now)),
                _ => None,
            });
            let delay = self
                .interface
                .poll_delay(Instant::now(), &self.sockets)
                .map_or(Duration::from_secs(1), Duration::from)
                .min(Duration::from_secs(1))
                .min(names.min().unwrap_or(Duration::MAX));
            if let Err(error) = self.poll.poll(&mut events, Some(delay))
                && error.kind() != io::ErrorKind::Interrupted
            {
                return;
            }
            for event in &events {
                if event.token() != WAKER {
                    self.ready(event.token(), event.is_writable() || event.is_error());
                }
            }
            while let Ok(frame) = self.frames.0.try_recv() {
                self.frames.1.fetch_sub(frame.len(), Ordering::Relaxed);
                self.guest(frame);
            }
            self.pump();
            self.expire();
        }
    }

    fn pump(&mut self) {
        self.interface
            .poll(Instant::now(), &mut self.queue, &mut self.sockets);
        let tokens: Vec<Token> = self.entries.keys().copied().collect();
        for token in &tokens {
            if let Some(Entry::Flow(flow)) = self.entries.get_mut(token) {
                relay(flow, self.sockets.get_mut(flow.socket));
            }
        }
        self.interface
            .poll(Instant::now(), &mut self.queue, &mut self.sockets);
        for token in tokens {
            let Some(Entry::Flow(flow)) = self.entries.get(&token) else {
                continue;
            };
            let state = self.sockets.get::<tcp::Socket>(flow.socket).state();
            if matches!(state, tcp::State::Closed | tcp::State::TimeWait) {
                self.remove(token);
            }
        }
        let frames: Vec<Vec<u8>> = self
            .queue
            .outgoing
            .drain(..)
            .chain(self.replies.drain(..))
            .collect();
        if let Some(adapter) = self.adapter.upgrade() {
            for frame in frames {
                adapter.receive(&frame);
            }
        }
    }

    fn remove(&mut self, token: Token) {
        let Some(entry) = self.entries.remove(&token) else {
            return;
        };
        let registry = self.poll.registry();
        match entry {
            Entry::Flow(mut flow) => {
                let _ = registry.deregister(&mut flow.stream);
                self.sockets.remove(flow.socket);
                self.tuples.remove(&flow.tuple);
            }
            Entry::Pending(mut pending) => {
                let _ = registry.deregister(&mut pending.stream);
                self.tuples.remove(&(pending.guest, pending.remote));
            }
            Entry::Udp(mut udp) => {
                let _ = registry.deregister(&mut udp.socket);
                self.udp.remove(&(udp.guest, udp.v6));
                self.returns.retain(|_, (owner, _)| *owner != token);
                for peer in udp.peers.into_values() {
                    if let Some(Entry::Peer(mut peer)) = self.entries.remove(&peer) {
                        let _ = self.poll.registry().deregister(&mut peer.socket);
                    }
                }
            }
            Entry::Peer(mut peer) => {
                let _ = registry.deregister(&mut peer.socket);
                if let Some(Entry::Udp(udp)) = self.entries.get_mut(&peer.flow) {
                    udp.peers.remove(&peer.target);
                }
            }
            Entry::Name(mut name) => name.query.lookup.deregister(registry),
            Entry::Searching(mut searching) => {
                for lookup in searching.search.lookups() {
                    lookup.deregister(registry);
                }
                for watch in searching.watches {
                    self.entries.remove(&watch);
                }
            }
            Entry::Watch(..) => {}
            Entry::Echo(mut echo) => {
                let _ = registry.deregister(echo::source(&mut echo.socket));
                self.echo[usize::from(echo.v6)] = None;
            }
            Entry::TcpListener(..) | Entry::UdpListener(..) => {}
        }
    }

    fn expire(&mut self) {
        let now = std::time::Instant::now();
        let idle: Vec<Token> = self
            .entries
            .iter()
            .filter_map(|(token, entry)| match entry {
                Entry::Udp(udp) if now - udp.last > UDP_IDLE => Some(*token),
                Entry::Searching(searching) if now - searching.started >= LOOKUP_WAIT => {
                    Some(*token)
                }
                _ => None,
            })
            .collect();
        for token in self.echo.into_iter().flatten() {
            if let Some(Entry::Echo(echo)) = self.entries.get_mut(&token) {
                echo.requests
                    .retain(|_, (sent, ..)| now - *sent < ECHO_WAIT);
            }
        }
        for token in idle {
            self.remove(token);
        }
        let names: Vec<Token> = self
            .entries
            .iter()
            .filter_map(|(token, entry)| match entry {
                Entry::Name(name) if name.query.deadline() <= now => Some(*token),
                _ => None,
            })
            .collect();
        for token in names {
            if let Some(Entry::Name(name)) = self.entries.get_mut(&token)
                && let Some(answer) = name.query.expire(now)
            {
                self.answer_name(token, answer);
            }
        }
        let settled: Vec<(Token, Outcome)> = self
            .entries
            .iter()
            .filter_map(|(token, entry)| match entry {
                Entry::Searching(searching) => Some((*token, searching.search.settle(now))),
                _ => None,
            })
            .collect();
        for (token, outcome) in settled {
            self.conclude(token, outcome);
        }
        if self.advertised.is_some_and(|at| now - at >= ADVERTISEMENT) {
            self.advertise();
        }
    }

    fn reply(&mut self, destination: [u8; 6], packet: &[u8]) {
        let frame = packet::ethernet_ip(destination, self.config.mac(), packet);
        self.replies.push(frame);
    }

    fn guest(&mut self, frame: Vec<u8>) {
        if frame.len() < ETHERNET {
            return;
        }
        let source: [u8; 6] = frame[6..12].try_into().unwrap();
        if source[0] & 1 != 0 || source == [0; 6] {
            return;
        }
        if let Some(shared) = &self.config.shared
            && frame[..6] != self.config.mac()
        {
            let group = frame[0] & 1 != 0;
            let link = shared.lock().unwrap();
            if source == link.mac && self.config.to_peers(&frame) {
                if !group {
                    return link.socket.send(frame);
                }
                link.socket.send(frame.clone());
            }
            if !group {
                return;
            }
        }
        self.guest_mac = source;
        let kind = u16::from_be_bytes([frame[12], frame[13]]);
        if kind == ARP {
            // Only the network's own addresses answer, so the guest's
            // duplicate-address probes stay unanswered.
            if frame.len() >= ETHERNET + 28 {
                let target = Ipv4Addr::from(<[u8; 4]>::try_from(&frame[38..42]).unwrap());
                if target == self.config.host() || target == self.config.dns() {
                    self.queue.incoming.push_back(frame);
                }
            }
            return;
        }
        let Some(ip) = Ip::parse(&frame) else {
            return;
        };
        match ip.protocol {
            UDP => self.udp_out(&ip),
            TCP => self.tcp_out(&ip),
            ICMP if ip.source.is_ipv4() && self.config.own(ip.destination) => {
                self.queue.incoming.push_back(frame.clone());
            }
            ICMP if ip.source.is_ipv4() => self.echo_out(&ip),
            ICMPV6 if ip.source.is_ipv6() => self.icmpv6(&ip),
            _ => {}
        }
    }

    fn target(&self, destination: SocketAddr) -> Option<SocketAddr> {
        let (address, port) = (destination.ip(), destination.port());
        if address == IpAddr::from(self.config.host()) {
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        } else if address == IpAddr::from(self.config.host6()) {
            Some(SocketAddr::from((Ipv6Addr::LOCALHOST, port)))
        } else if address == IpAddr::from(self.config.dns())
            || address == IpAddr::from(self.config.dns6())
        {
            Some(SocketAddr::new(crate::host::resolver::nameserver()?, port))
        } else if self.config.local(address) || loopback(address) {
            None
        } else {
            Some(destination)
        }
    }

    fn dhcp(&mut self, payload: &[u8]) {
        let Ok(packet) = DhcpPacket::new_checked(payload) else {
            return;
        };
        let Ok(request) = DhcpRepr::parse(&packet) else {
            return;
        };
        let lease = self.config.guest;
        let kind = match request.message_type {
            DhcpMessageType::Discover => DhcpMessageType::Offer,
            DhcpMessageType::Request
                if request.requested_ip.is_none_or(|ip| ip == lease)
                    && (request.client_ip.is_unspecified() || request.client_ip == lease) =>
            {
                DhcpMessageType::Ack
            }
            DhcpMessageType::Request => DhcpMessageType::Nak,
            DhcpMessageType::Inform => DhcpMessageType::Ack,
            _ => return,
        };
        let host = self.config.host();
        let offered = kind != DhcpMessageType::Nak;
        let reply = DhcpRepr {
            message_type: kind,
            transaction_id: request.transaction_id,
            secs: 0,
            client_hardware_address: request.client_hardware_address,
            client_ip: Ipv4Addr::UNSPECIFIED,
            your_ip: if offered && request.message_type != DhcpMessageType::Inform {
                lease
            } else {
                Ipv4Addr::UNSPECIFIED
            },
            server_ip: host,
            router: offered.then_some(host),
            subnet_mask: offered.then_some(Ipv4Addr::new(255, 255, 255, 0)),
            relay_agent_ip: Ipv4Addr::UNSPECIFIED,
            broadcast: false,
            requested_ip: None,
            client_identifier: None,
            server_identifier: Some(host),
            parameter_request_list: None,
            dns_servers: offered.then(|| [self.config.dns()].into_iter().collect()),
            max_size: None,
            lease_duration: offered.then_some(LEASE),
            renew_duration: None,
            rebind_duration: None,
            additional_options: &[],
        };
        let mut bytes = vec![0; reply.buffer_len()];
        if reply
            .emit(&mut DhcpPacket::new_unchecked(&mut bytes))
            .is_err()
        {
            return;
        }
        let datagram = packet::udp(
            SocketAddr::from((host, 67)),
            SocketAddr::from((Ipv4Addr::BROADCAST, 68)),
            &bytes,
        );
        self.reply(request.client_hardware_address.0, &datagram);
        if request.message_type == DhcpMessageType::Request
            && kind == DhcpMessageType::Ack
            && (request.requested_ip == Some(lease) || request.client_ip == lease)
            && request.client_hardware_address.0 == self.guest_mac
        {
            self.forward_to = lease;
        }
    }

    fn ready(&mut self, token: Token, writable: bool) {
        match self.entries.get_mut(&token) {
            Some(Entry::Flow(flow)) => flow.readable = true,
            Some(Entry::Pending(pending)) if writable => {
                let failed = pending.stream.take_error().ok().flatten().is_some();
                let connected = pending.stream.peer_addr().is_ok();
                let reset = packet::reset(
                    pending.remote,
                    pending.guest,
                    pending.sequence.wrapping_add(1),
                );
                if failed {
                    self.remove(token);
                    self.reply(self.guest_mac, &reset);
                } else if connected {
                    self.connected(token);
                }
            }
            Some(Entry::Udp(udp)) => {
                let mut buffer = [0u8; 65536];
                while let Ok((len, from)) = udp.socket.recv_from(&mut buffer) {
                    let source = udp.aliases.get(&from).copied().unwrap_or(from);
                    if source.is_ipv4() != udp.guest.is_ipv4() {
                        continue;
                    }
                    let datagram = packet::udp(source, udp.guest, &buffer[..len]);
                    let frame = packet::ethernet_ip(self.guest_mac, self.config.mac(), &datagram);
                    self.replies.push(frame);
                }
            }
            Some(Entry::Peer(..)) => self.peer_in(token),
            Some(&mut Entry::Watch(search, index)) => self.found(search, index),
            Some(Entry::Name(name)) => {
                if let Some(answer) = name.query.process() {
                    self.answer_name(token, answer);
                }
            }
            Some(Entry::TcpListener(..)) => self.accept(token),
            Some(Entry::UdpListener(..)) => self.forward_datagrams(token),
            Some(Entry::Echo(..)) => self.echo_in(token),
            _ => {}
        }
    }
}

/// Whether a host socket connected to `address` would reach the host's own
/// loopback, as the unspecified address and the IPv4-mapped forms do too.
fn loopback(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback() || address.is_unspecified()
}

fn reason(error: &io::Error) -> Option<Unreachable> {
    match error.kind() {
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset => {
            Some(Unreachable::Port)
        }
        io::ErrorKind::HostUnreachable => Some(Unreachable::Host),
        io::ErrorKind::NetworkUnreachable => Some(Unreachable::Network),
        _ => None,
    }
}
