//! PCnet stays in dword I/O across reset as BlackBerry 10 needs.
mod common;

use common::Attached;
use smoltcp::wire::{DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use thufur_vmm::{
    bus::Bus,
    clock::Clock,
    device::{
        network::pcnet::Pcnet,
        network::rtl8139::Rtl8139,
        network::vmxnet3::Vmxnet3,
        pci::{Function, PciDevice},
    },
    host::net::{
        Adapter, Backend,
        packet::{self, ACK, ARP, ICMPV6, IPV4, IPV6, Ip, RST, SYN},
        user::{self, User},
    },
    memory::{self, Bytes, GuestAddress, Memory},
};

const MMIO: u64 = 0x1000_0000;
const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const SHARED: u64 = 0x1000;
const QUEUES: u64 = 0x2000;
const TX_RING: u64 = 0x10000;
const TX_COMPLETION: u64 = 0x11000;
const RX_RING: u64 = 0x12000;
const RX_COMPLETION: u64 = 0x14000;
const RX_BUFFERS: u64 = 0x20000;
const TX_BUFFERS: u64 = 0x40000;
const SLOTS: u32 = 32;
const BUFFER: u32 = 2048;
const ADDRESS6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0x5054, 0xff, 0xfe12, 0x3456);
const ROUTER: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
const HOST6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2);
const MAC_ALL_ROUTERS: [u8; 6] = [0x33, 0x33, 0, 0, 0, 2];
const MAC_SOLICITED: [u8; 6] = [0x33, 0x33, 0xff, 0, 0, 2];

struct Guest {
    ram: Memory,
    mmio: Arc<Bus>,
    level: Arc<AtomicBool>,
    sent: u32,
    received: u32,
    address: SocketAddr,
}

impl Guest {
    fn write(&self, bar: u64, offset: u64, value: u32) {
        assert!(
            self.mmio
                .view()
                .write(MMIO + bar * 0x1000 + offset, &value.to_le_bytes())
        );
    }

    fn read(&self, bar: u64, offset: u64) -> u32 {
        let mut data = [0; 4];
        assert!(
            self.mmio
                .view()
                .read(MMIO + bar * 0x1000 + offset, &mut data)
        );
        u32::from_le_bytes(data)
    }

    fn send(&mut self, frame: &[u8], mode: u32, header: u32, position: u32) {
        let index = self.sent % SLOTS;
        let generation = 1 - (self.sent / SLOTS) % 2;
        let buffer = TX_BUFFERS + 0x10000 * u64::from(index % 4);
        self.ram.write_slice(frame, GuestAddress(buffer)).unwrap();
        let words = [
            buffer as u32,
            0,
            frame.len() as u32 | generation << 14 | position << 18,
            header | mode << 10 | 1 << 12 | 1 << 13,
        ];
        self.ram
            .write_obj(words, GuestAddress(TX_RING + 16 * u64::from(index)))
            .unwrap();
        self.sent += 1;
        self.write(0, 0x600, self.sent % SLOTS);
        let completion: [u32; 4] = self
            .ram
            .read_obj(GuestAddress(TX_COMPLETION + 16 * u64::from(index)))
            .unwrap();
        assert_eq!((completion[0], completion[3] >> 31), (index, generation));
    }

    #[track_caller]
    fn receive(&mut self) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let index = self.received % (2 * SLOTS);
            let generation = 1 - (self.received / (2 * SLOTS)) % 2;
            let at = GuestAddress(RX_COMPLETION + 16 * u64::from(index));
            let completion: [u32; 4] = self.ram.read_obj(at).unwrap();
            // The interrupt follows the completion.
            if completion[3] >> 31 != generation || !self.level.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "no frame arrived");
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            assert_eq!(self.read(1, 0x38), 1);
            self.received += 1;
            // Single-buffer frames whose checksums the driver verifies.
            assert_eq!(completion[0] >> 14 & 3, 3);
            assert_eq!(completion[0] >> 30 & 1, 1);
            let slot = completion[0] & 0xfff;
            let mut frame = vec![0; (completion[2] & 0x3fff) as usize];
            let buffer = RX_BUFFERS + u64::from(BUFFER * slot);
            self.ram
                .read_slice(&mut frame, GuestAddress(buffer))
                .unwrap();
            // The next pass through the ring flips the generation.
            self.give(slot, (self.received - 1) / SLOTS % 2);
            let IpAddr::V4(own) = self.address.ip() else {
                unreachable!()
            };
            let source: [u8; 6] = frame[6..12].try_into().unwrap();
            let arp = u16::from_be_bytes([frame[12], frame[13]]) == ARP;
            if arp && frame[21] == 1 && frame[38..42] == own.octets() {
                let mut reply = frame[14..42].to_vec();
                reply[7] = 2;
                reply.copy_within(8..18, 18);
                reply[8..14].copy_from_slice(&MAC);
                reply[14..18].copy_from_slice(&own.octets());
                self.send(&packet::ethernet(source, MAC, ARP, &reply), 0, 0, 0);
                continue;
            }
            if let Some(ip) = Ip::parse(&frame)
                && ip.protocol == ICMPV6
                && ip.payload()[0] == 135
                && ip.payload()[8..24] == ADDRESS6.octets()
                && let IpAddr::V6(asking) = ip.source
            {
                let reply = advertisement(ADDRESS6, asking, 0x60, MAC);
                self.send(&packet::ethernet_ip(source, MAC, &reply), 0, 0, 0);
                continue;
            }
            return frame;
        }
    }

    /// Skips trailing packets from earlier connections.
    #[track_caller]
    fn next(&mut self, protocol: u8) -> Vec<u8> {
        loop {
            let frame = self.receive();
            if Ip::parse(&frame).is_some_and(|ip| ip.protocol == protocol) {
                return frame;
            }
        }
    }

    fn give(&self, slot: u32, generation: u32) {
        let address = RX_BUFFERS + u64::from(BUFFER * slot);
        let words = [address as u32, 0, BUFFER | generation << 31, 0];
        self.ram
            .write_obj(words, GuestAddress(RX_RING + 16 * u64::from(slot)))
            .unwrap();
    }
}

fn attach<D: PciDevice<Options = [u8; 6]>>(bytes: usize) -> (Memory, Attached<D>) {
    let ram = memory::new(&[(0, bytes)]).unwrap();
    let card = common::attach(&ram, &Arc::new(Clock::paused_at(0)), MAC);
    (ram, card)
}

fn vmxnet3() -> (Memory, Attached<Vmxnet3>) {
    let (ram, card) = attach::<Vmxnet3>(0x10_0000);
    for (index, base) in [MMIO, MMIO + 0x1000].into_iter().enumerate() {
        card.endpoint
            .write_config(0x10 + 4 * index as u16, &(base as u32).to_le_bytes());
    }
    card.endpoint.write_config(0x04, &6u16.to_le_bytes());
    let weak = Arc::downgrade(&card.device);
    card.device
        .connect(User::start(user::Config::default(), weak).unwrap());
    (ram, card)
}

const PORT: u64 = 0x1000;

impl<D> Attached<D> {
    fn write(&self, offset: u64, value: &[u8]) {
        assert!(self.pio.view().write(PORT + offset, value));
    }

    fn read(&self, offset: u64, len: usize) -> u32 {
        let mut data = [0; 4];
        assert!(self.pio.view().read(PORT + offset, &mut data[..len]));
        u32::from_le_bytes(data)
    }
}

fn port_adapter<D: PciDevice<Options = [u8; 6]> + Adapter + 'static>(
    connect: fn(&D, Arc<dyn Backend>),
) -> (Memory, Attached<D>) {
    let (ram, card) = attach::<D>(0x40000);
    card.endpoint
        .write_config(0x10, &(PORT as u32).to_le_bytes());
    card.endpoint.write_config(0x04, &5u16.to_le_bytes());
    let weak = Arc::downgrade(&card.device);
    connect(
        &card.device,
        User::start(user::Config::default(), weak).unwrap(),
    );
    (ram, card)
}

fn ip(address: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::from(address), port))
}

fn arp_request(source: Ipv4Addr, target: Ipv4Addr) -> Vec<u8> {
    use smoltcp::wire::{ArpOperation, ArpPacket, ArpRepr};
    let request = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: EthernetAddress(MAC),
        source_protocol_addr: source,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: target,
    };
    let mut bytes = vec![0; request.buffer_len()];
    request.emit(&mut ArpPacket::new_unchecked(&mut bytes));
    packet::ethernet(packet::BROADCAST, MAC, ARP, &bytes)
}

fn advertisement(target: Ipv6Addr, to: Ipv6Addr, flags: u8, mac: [u8; 6]) -> Vec<u8> {
    let mut message = vec![136, 0, 0, 0, flags, 0, 0, 0];
    message.extend(target.octets());
    message.extend([2, 1]);
    message.extend(mac);
    packet::icmpv6(target, to, &message)
}

fn check_icmpv6(ip: &Ip) {
    let start = packet::pseudo(ip.source, ip.destination, ICMPV6, ip.payload().len());
    assert_eq!(packet::fold(packet::sum(ip.payload(), start)), 0);
}

fn connect(guest: &mut Guest, gateway: [u8; 6], local: SocketAddr, host: IpAddr, loopback: &str) {
    let listener = TcpListener::bind(loopback).unwrap();
    listener.set_nonblocking(true).unwrap();
    let remote = SocketAddr::new(host, listener.local_addr().unwrap().port());
    let tcp = |sequence, acknowledge, flags, payload: &[u8]| {
        let segment = packet::tcp(local, remote, sequence, acknowledge, flags, payload);
        packet::ethernet_ip(gateway, MAC, &segment)
    };
    guest.send(&tcp(1000, 0, SYN, &[]), 0, 0, 0);
    let frame = guest.receive();
    let (flags, server) = Ip::parse(&frame).unwrap().tcp().unwrap();
    assert_eq!(flags & (SYN | ACK), SYN | ACK);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();

    let payload: Vec<u8> = (0..3000).map(|n| n as u8).collect();
    let large = tcp(1001, server.wrapping_add(1), ACK, &payload);
    let header = if local.is_ipv4() { 54 } else { 74 };
    guest.send(&large, 3, header, 1000);
    let mut received = vec![0; payload.len()];
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.read_exact(&mut received).unwrap();
    assert_eq!(received, payload);

    stream.write_all(b"pong").unwrap();
    let data = loop {
        let frame = guest.receive();
        let segment = Ip::parse(&frame).unwrap();
        let header = usize::from(segment.payload()[12] >> 4) * 4;
        let data = segment.payload()[header..].to_vec();
        if !data.is_empty() {
            break data;
        }
    };
    assert_eq!(data, b"pong");
}

struct Received(std::sync::mpsc::Sender<Vec<u8>>);

impl Adapter for Received {
    fn receive(&self, frame: &[u8]) {
        let _ = self.0.send(frame.to_vec());
    }
}

#[test]
fn loopback_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, received) = std::sync::mpsc::channel();
    let adapter: Arc<dyn Adapter> = Arc::new(Received(sender));
    for (config, to) in [
        (user::Config::default(), [127, 0, 0, 1]),
        (user::Config::default(), [0, 0, 0, 0]),
    ] {
        let network = User::start(config, Arc::downgrade(&adapter)).unwrap();
        let syn = packet::tcp(ip([10, 0, 2, 15], 40000), ip(to, port), 1000, 0, SYN, &[]);
        network.send(packet::ethernet_ip(packet::BROADCAST, MAC, &syn));
        let frame = received.recv_timeout(Duration::from_secs(5)).unwrap();
        let (flags, _) = Ip::parse(&frame).unwrap().tcp().unwrap();
        assert_eq!(flags & RST, RST);
    }
    assert!(listener.accept().is_err());
}

/// Dropping the socket must still stop cleanly after its directory is removed.
#[test]
fn socket_exchanges_frames() {
    use thufur_vmm::host::net::socket::Socket;
    let peer =
        thufur_platform::socket_path(&format!("thufur-net-{}/bridge", std::process::id())).unwrap();
    let directory = peer.parent().unwrap();
    std::fs::create_dir_all(directory).unwrap();
    let local = directory.join("vm");
    #[cfg(unix)]
    let bridge = std::os::unix::net::UnixDatagram::bind(&peer).unwrap();
    #[cfg(windows)]
    let listener = thufur_platform::listen(&peer).unwrap();
    let (sender, received) = std::sync::mpsc::channel();
    let adapter: Arc<dyn Adapter> = Arc::new(Received(sender));
    let socket = Socket::start(&local, &peer, Arc::downgrade(&adapter)).unwrap();
    #[cfg(windows)]
    let bridge = listener.accept().unwrap().0;
    bridge
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let frame: Vec<u8> = (0..1514).map(|byte| byte as u8).collect();
    socket.send(frame.clone());
    #[cfg(unix)]
    {
        let mut buffer = [0; 2048];
        let size = bridge.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..size], frame);
        bridge.send_to(&frame, &local).unwrap();
    }
    #[cfg(windows)]
    {
        use thufur_platform::packet;
        let mut buffer = [0; packet::MAX_FRAME];
        assert_eq!(packet::receive(&bridge, &mut buffer).unwrap(), frame);
        packet::send(&bridge, &frame).unwrap();
        drop(listener);
    }
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        frame
    );

    std::fs::remove_dir_all(directory).unwrap();
    drop(socket);
}

#[test]
fn shared_nat_keeps_dhcp_local_and_passes_peer_frames() {
    use thufur_platform::{LocalStream, packet as wire};
    let timeout = Duration::from_secs(5);
    let (sender, received) = std::sync::mpsc::channel();
    let adapter: Arc<dyn Adapter> = Arc::new(Received(sender));
    let (connected, ports) = std::sync::mpsc::channel();
    let (renew, changed) = std::sync::mpsc::channel();
    let mut config = user::Config::default();
    config
        .join(
            MAC,
            move |previous| {
                let (stream, peer) = LocalStream::pair()?;
                peer.set_read_timeout(Some(timeout))?;
                connected.send(peer).unwrap();
                let host = match previous {
                    None => 32,
                    Some(32) => 34,
                    _ => unreachable!(),
                };
                Ok((stream, host))
            },
            move || renew.send(()).unwrap(),
        )
        .unwrap();
    let peer = ports.recv_timeout(timeout).unwrap();
    let network = User::start(config, Arc::downgrade(&adapter)).unwrap();
    network.send(discover());
    let frame = received.recv_timeout(timeout).unwrap();
    let offer = Ip::parse(&frame).unwrap();
    let packet = DhcpPacket::new_checked(offer.udp().unwrap()).unwrap();
    let lease = DhcpRepr::parse(&packet).unwrap().your_ip;
    assert_eq!(lease, Ipv4Addr::new(10, 0, 2, 32));

    let legacy = Ipv4Addr::new(10, 0, 2, 15);
    network.send(dhcp_request(DhcpMessageType::Request, legacy));
    let frame = received.recv_timeout(timeout).unwrap();
    let nak = DhcpPacket::new_checked(Ip::parse(&frame).unwrap().udp().unwrap()).unwrap();
    assert_eq!(
        DhcpRepr::parse(&nak).unwrap().message_type,
        DhcpMessageType::Nak
    );

    let other = [0x52, 0x54, 0, 0, 0, 1];
    let from = SocketAddr::from((lease, 1234));
    let neighbor = Ipv4Addr::new(10, 0, 2, 33);
    let to = SocketAddr::from((neighbor, 4321));
    let datagram = |source| packet::ethernet(other, MAC, IPV4, &packet::udp(source, to, b"hello"));
    let stale = Ipv4Addr::new(10, 0, 2, 31);
    network.send(arp_request(stale, neighbor));
    network.send(datagram((stale, 1234).into()));
    let frame = datagram(from);
    network.send(frame.clone());
    let mut buffer = [0; wire::MAX_FRAME];
    assert_eq!(wire::receive(&peer, &mut buffer).unwrap(), frame);
    let mut fragment = frame;
    fragment[packet::ETHERNET + 6] = 0x20;
    network.send(fragment.clone());
    assert_eq!(wire::receive(&peer, &mut buffer).unwrap(), fragment);
    let mut tail = packet::ethernet(
        other,
        MAC,
        IPV4,
        &packet::ipv4(lease, neighbor, packet::UDP, b"tail"),
    );
    tail[packet::ETHERNET + 6..packet::ETHERNET + 8].copy_from_slice(&1u16.to_be_bytes());
    network.send(tail.clone());
    assert_eq!(wire::receive(&peer, &mut buffer).unwrap(), tail);
    let reply = packet::ethernet(MAC, other, IPV4, &packet::udp(to, from, b"world"));
    wire::send(&peer, &reply).unwrap();
    assert_eq!(received.recv_timeout(timeout).unwrap(), reply);

    drop(peer);
    let peer = ports.recv_timeout(timeout).unwrap();
    changed.recv_timeout(timeout).unwrap();
    let next = Ipv4Addr::new(10, 0, 2, 34);
    network.send(fragment);
    network.send(arp_request(lease, neighbor));
    let request = arp_request(legacy, neighbor);
    network.send(request.clone());
    assert_eq!(wire::receive(&peer, &mut buffer).unwrap(), request);
    network.send(dhcp_request(DhcpMessageType::Request, next));
    let frame = datagram((next, 1234).into());
    network.send(frame.clone());
    assert_eq!(wire::receive(&peer, &mut buffer).unwrap(), frame);
}

#[test]
fn forwarding_tracks_the_guest_mac_and_last_confirmed_lease() {
    let (sender, received) = std::sync::mpsc::channel();
    let adapter: Arc<dyn Adapter> = Arc::new(Received(sender));
    let mut config = user::Config::default();
    let legacy = config.guest;
    let registered = [0x52, 0x54, 0, 0, 0, 1];
    let (stream, _peer) = thufur_platform::LocalStream::pair().unwrap();
    config
        .join(
            registered,
            move |_| Ok((stream.try_clone()?, 32)),
            || unreachable!(),
        )
        .unwrap();
    let lease = config.guest;
    let host = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    config.forwards.push(user::Forward {
        protocol: user::Protocol::Udp,
        host: host.port(),
        guest: 80,
    });
    let network = User::start(config, Arc::downgrade(&adapter)).unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let receive = || received.recv_timeout(Duration::from_secs(5)).unwrap();
    let forward = |mac: [u8; 6], address| {
        client.send_to(b"data", host).unwrap();
        let frame = receive();
        assert_eq!(frame[..6], mac);
        let ip = Ip::parse(&frame).unwrap();
        assert_eq!(ip.destination, IpAddr::V4(address));
        assert_eq!(ip.udp().unwrap(), b"data");
    };
    forward(registered, legacy);
    network.send(dhcp_request(DhcpMessageType::Inform, legacy));
    receive();
    forward(MAC, legacy);
    network.send(dhcp_request(DhcpMessageType::Request, lease));
    receive();
    forward(MAC, lease);
}

#[test]
fn guest_reaches_the_host() {
    let (ram, card) = vmxnet3();
    // The shared area: one queue each way, unicast, multicast and broadcast
    // frames.
    ram.write_obj(0xbabe_fee1u32, GuestAddress(SHARED)).unwrap();
    ram.write_obj(QUEUES, GuestAddress(SHARED + 40)).unwrap();
    ram.write_obj([1u8, 1], GuestAddress(SHARED + 62)).unwrap();
    ram.write_obj(7u32, GuestAddress(SHARED + 120)).unwrap();
    for (offset, value) in [
        (16, TX_RING),
        (32, TX_COMPLETION),
        (0x100 + 16, RX_RING),
        (0x100 + 32, RX_COMPLETION),
    ] {
        ram.write_obj(value, GuestAddress(QUEUES + offset)).unwrap();
    }
    for (offset, value) in [
        (56, SLOTS),
        (64, SLOTS),
        (0x100 + 56, SLOTS),
        (0x100 + 64, 2 * SLOTS),
    ] {
        ram.write_obj(value, GuestAddress(QUEUES + offset)).unwrap();
    }
    let mut guest = Guest {
        ram,
        mmio: card.mmio,
        level: card.level,
        sent: 0,
        received: 0,
        address: ip([10, 0, 2, 15], 40000),
    };
    for slot in 0..SLOTS {
        guest.give(slot, 1);
    }
    guest.write(1, 0x10, SHARED as u32);
    guest.write(1, 0x20, 0xcafe_0000);
    guest.write(1, 0x20, 0xf00d_0002);
    assert_eq!(guest.read(1, 0x20), 10_000 << 16 | 1);
    // Interrupt 0 unmasked.
    guest.write(0, 0, 0);

    guest.send(&discover(), 0, 0, 0);
    let frame = guest.receive();
    check_offer(&frame);
    let gateway: [u8; 6] = frame[6..12].try_into().unwrap();

    let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = echo.local_addr().unwrap().port();
    // Its checksum is offloaded: the driver seeds the field with the
    // pseudo-header sum, and the adapter completes it in place.
    let message: Vec<u8> = (0..64).collect();
    let target = ip([10, 0, 2, 2], port);
    let mut datagram = packet::udp(guest.address, target, &message);
    let seed = packet::pseudo(
        guest.address.ip(),
        target.ip(),
        packet::UDP,
        8 + message.len(),
    );
    datagram[26..28].copy_from_slice(&(!packet::fold(seed)).to_be_bytes());
    guest.send(&packet::ethernet(gateway, MAC, IPV4, &datagram), 2, 34, 40);
    let mut buffer = [0; 128];
    echo.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (len, from) = echo.recv_from(&mut buffer).unwrap();
    assert_eq!(&buffer[..len], message);
    echo.send_to(b"pong", from).unwrap();
    let frame = guest.receive();
    let answer = Ip::parse(&frame).unwrap();
    assert_eq!(
        answer.ports(),
        Some((ip([10, 0, 2, 2], port), guest.address))
    );
    assert_eq!(answer.udp(), Some(&b"pong"[..]));

    let resolver = ip([10, 0, 2, 3], 53);
    let asking = ip([10, 0, 2, 15], 40053);
    let mut query = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    query.extend(b"\x09localhost\x00\x00\x01\x00\x01");
    let datagram = packet::udp(asking, resolver, &query);
    guest.send(&packet::ethernet(gateway, MAC, IPV4, &datagram), 0, 0, 0);
    let frame = guest.next(packet::UDP);
    let answer = Ip::parse(&frame).unwrap();
    assert_eq!(answer.ports(), Some((resolver, asking)));
    let message = answer.udp().unwrap();
    // The query's answer, holding 127.0.0.1; the resolver's unit tests own
    // the rest of the message.
    assert_eq!(message[..2], [0xab, 0xcd]);
    assert_eq!(message[message.len() - 4..], [127, 0, 0, 1]);

    let mut netbios = vec![0x80, 0x01, 0x01, 0x10, 0, 1, 0, 0, 0, 0, 0, 0, 32];
    for byte in *b"LOCALHOST      \x20" {
        netbios.extend([b'A' + (byte >> 4), b'A' + (byte & 0xf)]);
    }
    netbios.extend([0, 0, 0x20, 0, 1]);
    let mut llmnr = vec![0x56, 0x78, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    llmnr.extend(b"\x09localhost\x00\x00\x01\x00\x01");
    for (to, message) in [
        (ip([10, 0, 2, 255], 137), netbios),
        (ip([224, 0, 0, 252], 5355), llmnr),
    ] {
        let asking = ip([10, 0, 2, 15], to.port());
        let datagram = packet::udp(asking, to, &message);
        guest.send(
            &packet::ethernet(packet::BROADCAST, MAC, IPV4, &datagram),
            0,
            0,
            0,
        );
        let frame = guest.next(packet::UDP);
        let answer = Ip::parse(&frame).unwrap();
        assert_eq!(answer.ports(), Some((ip([10, 0, 2, 2], to.port()), asking)));
        let reply = answer.udp().unwrap();
        assert_eq!((reply[..2] == message[..2], reply[2] & 0x80), (true, 0x80));
        assert_eq!(reply[reply.len() - 4..], [127, 0, 0, 1]);
    }

    // A datagram to a closed host port comes back as ICMP port unreachable,
    // quoting its header, as a refusal does on a wire.
    let closed = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let sender = ip([10, 0, 2, 15], 40002);
    let datagram = packet::udp(sender, ip([10, 0, 2, 2], port), b"anyone");
    guest.send(&packet::ethernet(gateway, MAC, IPV4, &datagram), 0, 0, 0);
    let frame = guest.next(packet::ICMP);
    let refusal = Ip::parse(&frame).unwrap();
    assert_eq!(refusal.source, IpAddr::from([10, 0, 2, 2]));
    assert_eq!(refusal.payload()[..2], [3, 3]);
    assert_eq!(packet::fold(packet::sum(refusal.payload(), 0)), 0);
    assert_eq!(refusal.payload()[8..36], datagram[..28]);

    // The host address answers echo itself; an address outside the network
    // answers through the host.
    let mut request = vec![8, 0, 0, 0, 0x54, 0x48, 0, 1];
    request.extend(b"thufur");
    let checksum = packet::fold(packet::sum(&request, 0));
    request[2..4].copy_from_slice(&checksum.to_be_bytes());
    guest.send(
        &arp_request([10, 0, 2, 15].into(), [10, 0, 2, 2].into()),
        0,
        0,
        0,
    );
    let frame = guest.receive();
    assert_eq!((&frame[12..14], frame[21]), (&[8, 6][..], 2));
    for target in [Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::LOCALHOST] {
        let target = IpAddr::from(target);
        let echo = packet::ip(guest.address.ip(), target, packet::ICMP, &request);
        guest.send(&packet::ethernet(gateway, MAC, IPV4, &echo), 0, 0, 0);
        let frame = guest.next(packet::ICMP);
        let reply = Ip::parse(&frame).unwrap();
        assert_eq!(reply.source, target);
        assert_eq!(reply.payload()[0], 0);
        assert_eq!(reply.payload()[4..], request[4..]);
    }

    let local = guest.address;
    connect(
        &mut guest,
        gateway,
        local,
        ip([10, 0, 2, 2], 0).ip(),
        "127.0.0.1:0",
    );

    let link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x5054, 0xff, 0xfe12, 0x3456);
    let routers = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
    let solicitation = packet::icmpv6(link_local, routers, &[133, 0, 0, 0, 0, 0, 0, 0]);
    let frame = packet::ethernet(MAC_ALL_ROUTERS, MAC, IPV6, &solicitation);
    guest.send(&frame, 0, 0, 0);
    let frame = guest.next(ICMPV6);
    let advertised = Ip::parse(&frame).unwrap();
    assert_eq!(frame[..6], [0x33, 0x33, 0, 0, 0, 1]);
    assert_eq!(advertised.source, IpAddr::from(ROUTER));
    check_icmpv6(&advertised);
    let message = advertised.payload();
    assert_eq!(message[0], 134);
    // After the header, the source address and the MTU: the prefix, on
    // link and autonomous, then the name server.
    assert_eq!(message[32..36], [3, 4, 64, 0xc0]);
    assert_eq!(
        message[48..64],
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0).octets()
    );
    assert_eq!(message[64..66], [25, 3]);
    assert_eq!(
        message[72..88],
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3).octets()
    );

    // The router answers for itself as a router.
    let mut solicitation = vec![135, 0, 0, 0, 0, 0, 0, 0];
    solicitation.extend(ROUTER.octets());
    solicitation.extend([1, 1]);
    solicitation.extend(MAC);
    let node = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 2);
    let solicitation = packet::icmpv6(link_local, node, &solicitation);
    let frame = packet::ethernet(MAC_SOLICITED, MAC, IPV6, &solicitation);
    guest.send(&frame, 0, 0, 0);
    let frame = guest.next(ICMPV6);
    let answer = Ip::parse(&frame).unwrap();
    check_icmpv6(&answer);
    assert_eq!(answer.destination, IpAddr::from(link_local));
    assert_eq!(answer.payload()[..1], [136]);
    assert_eq!(answer.payload()[4], 0xe0);
    assert_eq!(answer.payload()[8..24], ROUTER.octets());
    assert_eq!(answer.payload()[26..32], gateway);

    let echo = UdpSocket::bind("[::1]:0").unwrap();
    let port = echo.local_addr().unwrap().port();
    let local = SocketAddr::from((ADDRESS6, 40000));
    let target = SocketAddr::from((HOST6, port));
    let datagram = packet::udp(local, target, b"ping6");
    guest.send(&packet::ethernet_ip(gateway, MAC, &datagram), 0, 0, 0);
    echo.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (len, from) = echo.recv_from(&mut buffer).unwrap();
    assert_eq!(&buffer[..len], b"ping6");
    echo.send_to(b"pong6", from).unwrap();
    let frame = guest.next(packet::UDP);
    let answer = Ip::parse(&frame).unwrap();
    assert_eq!(answer.ports(), Some((target, local)));
    assert_eq!(answer.udp(), Some(&b"pong6"[..]));

    let mut solicitation = vec![135, 0, 0, 0, 0, 0, 0, 0];
    solicitation.extend(HOST6.octets());
    solicitation.extend([1, 1]);
    solicitation.extend(MAC);
    let solicitation = packet::icmpv6(ADDRESS6, node, &solicitation);
    let frame = packet::ethernet(MAC_SOLICITED, MAC, IPV6, &solicitation);
    guest.send(&frame, 0, 0, 0);
    assert_eq!(Ip::parse(&guest.next(ICMPV6)).unwrap().payload()[0], 136);
    let mut request = vec![128, 0, 0, 0, 0x54, 0x48, 0, 2];
    request.extend(b"thufur");
    for target in [HOST6, Ipv6Addr::LOCALHOST] {
        let echo = packet::icmpv6(ADDRESS6, target, &request);
        guest.send(&packet::ethernet_ip(gateway, MAC, &echo), 0, 0, 0);
        let frame = guest.next(ICMPV6);
        let reply = Ip::parse(&frame).unwrap();
        check_icmpv6(&reply);
        assert_eq!(reply.source, IpAddr::from(target));
        assert_eq!(reply.payload()[0], 129);
        assert_eq!(reply.payload()[4..], request[4..]);
    }

    connect(
        &mut guest,
        gateway,
        SocketAddr::from((ADDRESS6, 40001)),
        HOST6.into(),
        "[::1]:0",
    );
}

fn discover() -> Vec<u8> {
    dhcp_request(DhcpMessageType::Discover, Ipv4Addr::UNSPECIFIED)
}

fn dhcp_request(message_type: DhcpMessageType, client_ip: Ipv4Addr) -> Vec<u8> {
    let request = DhcpRepr {
        message_type,
        transaction_id: 0x1234,
        secs: 0,
        client_hardware_address: EthernetAddress(MAC),
        client_ip,
        your_ip: Ipv4Addr::UNSPECIFIED,
        server_ip: Ipv4Addr::UNSPECIFIED,
        router: None,
        subnet_mask: None,
        relay_agent_ip: Ipv4Addr::UNSPECIFIED,
        broadcast: true,
        requested_ip: None,
        client_identifier: Some(EthernetAddress(MAC)),
        server_identifier: None,
        parameter_request_list: None,
        dns_servers: None,
        max_size: None,
        lease_duration: None,
        renew_duration: None,
        rebind_duration: None,
        additional_options: &[],
    };
    let mut bytes = vec![0; request.buffer_len()];
    request
        .emit(&mut DhcpPacket::new_unchecked(&mut bytes))
        .unwrap();
    let datagram = packet::udp(SocketAddr::from((client_ip, 68)), ip([255; 4], 67), &bytes);
    packet::ethernet(packet::BROADCAST, MAC, IPV4, &datagram)
}

fn check_offer(frame: &[u8]) {
    let offer = Ip::parse(frame).unwrap();
    let offer = DhcpPacket::new_checked(offer.udp().unwrap()).unwrap();
    let offer = DhcpRepr::parse(&offer).unwrap();
    assert_eq!(offer.message_type, DhcpMessageType::Offer);
    assert_eq!(offer.your_ip, Ipv4Addr::new(10, 0, 2, 15));
    assert_eq!(offer.router, Some(Ipv4Addr::new(10, 0, 2, 2)));
    assert_eq!(
        offer.dns_servers.unwrap().as_slice(),
        [Ipv4Addr::new(10, 0, 2, 3)]
    );
}

struct Registers(Arc<Bus>);
struct Block(Memory);

const CONTROL: u64 = 0x1000;
const BUFFERS: u64 = 0x10000;
const PACKET: u64 = 0xa0000;

impl thufur_net::device::Registers for Registers {
    fn read(&self, bar: thufur_net::device::Bar, offset: u32) -> u32 {
        let mut data = [0; 4];
        let address = MMIO + bar as u64 * 0x1000 + u64::from(offset);
        assert!(self.0.view().read(address, &mut data));
        u32::from_le_bytes(data)
    }

    fn write(&self, bar: thufur_net::device::Bar, offset: u32, value: u32) {
        let address = MMIO + bar as u64 * 0x1000 + u64::from(offset);
        assert!(self.0.view().write(address, &value.to_le_bytes()));
    }
}

impl thufur_net::device::Control for Block {
    fn physical(&self) -> u64 {
        CONTROL
    }

    fn read(&self, offset: usize, out: &mut [u8]) {
        let address = GuestAddress(CONTROL + offset as u64);
        self.0.read_slice(out, address).unwrap();
    }

    fn write(&mut self, offset: usize, data: &[u8]) {
        let address = GuestAddress(CONTROL + offset as u64);
        self.0.write_slice(data, address).unwrap();
    }

    fn barrier(&self) {
        std::sync::atomic::fence(Ordering::SeqCst);
    }
}

#[test]
fn the_miniport_leases_an_address_and_wraps_its_rings() {
    use thufur_net::device::{self, Device, Offload, Packet};
    let (ram, card) = vmxnet3();
    let (registers, mut block) = (Registers(card.mmio), Block(ram.clone()));
    let buffer = |slot: u32| BUFFERS + u64::from(slot * device::RX_BUFFER);
    let mode = device::RX_UNICAST | device::RX_BROADCAST;
    let mut nic = Device::start(&registers, &mut block, buffer, mode).unwrap();
    assert_eq!(nic.mac, MAC);
    assert_eq!(Device::link(&registers), (true, 10_000));

    let send = |nic: &mut Device, block: &mut Block, frame: &[u8], offload| {
        ram.write_slice(frame, GuestAddress(PACKET)).unwrap();
        let length = frame.len();
        let packet = Packet {
            physical: PACKET,
            length,
            offload,
        };
        assert!(nic.transmit.send(block, packet, 7));
        nic.transmit.kick(&registers);
        let mut done = Vec::new();
        nic.transmit.complete(block, |token| done.push(token));
        assert_eq!(done, [7]);
    };
    let receive = |nic: &mut Device, block: &mut Block, wanted: &dyn Fn(&[u8]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if card.level.load(Ordering::SeqCst) {
                assert!(Device::acknowledge(&registers));
            }
            let mut frames = Vec::new();
            let taken = nic.receive.receive(block, usize::MAX, |slot, length| {
                let mut frame = vec![0; length];
                ram.read_slice(&mut frame, GuestAddress(buffer(slot)))
                    .unwrap();
                frames.push(frame);
            });
            nic.receive.repost(block, buffer, taken);
            nic.receive.refill(&registers);
            // The device masked its interrupt as it raised it.
            Device::mask(&registers, false);
            if let Some(frame) = frames.into_iter().find(|frame| wanted(frame)) {
                return frame;
            }
            assert!(Instant::now() < deadline, "no frame arrived");
            thread::sleep(Duration::from_millis(1));
        }
    };

    send(&mut nic, &mut block, &discover(), Offload::None);
    let dhcp = |frame: &[u8]| Ip::parse(frame).is_some_and(|ip| ip.udp().is_some());
    let offer = receive(&mut nic, &mut block, &dhcp);
    check_offer(&offer);
    let gateway: [u8; 6] = offer[6..12].try_into().unwrap();

    let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
    echo.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let port = echo.local_addr().unwrap().port();
    let (local, target) = (ip([10, 0, 2, 15], 40000), ip([10, 0, 2, 2], port));
    for round in 0..device::RING + 44 {
        let message = round.to_le_bytes();
        let mut datagram = packet::udp(local, target, &message);
        let seed = packet::pseudo(local.ip(), target.ip(), packet::UDP, 8 + message.len());
        datagram[26..28].copy_from_slice(&(!packet::fold(seed)).to_be_bytes());
        let frame = packet::ethernet(gateway, MAC, IPV4, &datagram);
        send(
            &mut nic,
            &mut block,
            &frame,
            device::checksum(&frame).unwrap(),
        );
        let mut bytes = [0; 16];
        let (len, from) = echo.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..len], message);
        echo.send_to(&message, from).unwrap();
        let answer = |frame: &[u8]| Ip::parse(frame).and_then(|ip| ip.udp()) == Some(&message[..]);
        receive(&mut nic, &mut block, &answer);
    }

    for plugged in [false, true] {
        card.device.plug(plugged);
        assert!(card.level.load(Ordering::SeqCst));
        assert!(Device::acknowledge(&registers));
        assert!(Device::link_changed(&registers));
        assert!(!Device::link_changed(&registers));
        let speed = if plugged { 10_000 } else { 0 };
        assert_eq!(Device::link(&registers), (plugged, speed));
        Device::mask(&registers, false);
    }
    Device::stop(&registers);
}

#[test]
fn rtl8139_exchanges_dhcp() {
    const RING: u64 = 0x10000;
    const TX: u64 = 0x20000;
    let (ram, card) = port_adapter(Rtl8139::connect);

    // The station address, read from the EEPROM a bit at a time: chip
    // select, a read command for each word, then sixteen clocked bits. As in
    // Windows' driver, each step changes its line in what it reads back.
    let set = |line: u8, on: bool| {
        let lines = card.read(0x50, 1) as u8 & !line;
        card.write(0x50, &[lines | if on { line } else { 0 }]);
    };
    let mut mac = Vec::new();
    for word in 7..10u32 {
        let command = 0b110 << 6 | word;
        card.write(0x50, &[0x88]);
        for bit in (0..9).rev() {
            set(1 << 1, command >> bit & 1 != 0);
            set(1 << 2, true);
            set(1 << 2, false);
        }
        let mut value = 0u16;
        for _ in 0..16 {
            set(1 << 2, true);
            value = value << 1 | (card.read(0x50, 1) & 1) as u16;
            set(1 << 2, false);
        }
        card.write(0x50, &[0]);
        mac.extend(value.to_le_bytes());
    }
    assert_eq!(mac, MAC);

    // Auto-load finishes at once, with the station address restored.
    card.write(0x00, &[0xff]);
    card.write(0x50, &[0x40]);
    assert_eq!(card.read(0x50, 1), 0);
    assert_eq!(card.read(0x00, 1), u32::from(MAC[0]));

    // An 8 KiB ring taking broadcast and matching frames, interrupts for
    // both directions, then both directions on.
    card.write(0x30, &(RING as u32).to_le_bytes());
    card.write(0x44, &0x0au32.to_le_bytes());
    card.write(0x3c, &0x05u16.to_le_bytes());
    card.write(0x37, &[0x0c]);
    let frame = discover();
    ram.write_slice(&frame, GuestAddress(TX)).unwrap();
    card.write(0x20, &(TX as u32).to_le_bytes());
    card.write(0x10, &(frame.len() as u32).to_le_bytes());
    assert_eq!(card.read(0x10, 4) & (1 << 15 | 1 << 13), 1 << 15 | 1 << 13);
    assert_eq!(card.read(0x3e, 2) & 0x04, 0x04);
    card.write(0x3e, &0x04u16.to_le_bytes());

    let deadline = Instant::now() + Duration::from_secs(5);
    while card.read(0x3e, 2) & 1 == 0 {
        assert!(Instant::now() < deadline, "no frame arrived");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(card.level.load(Ordering::SeqCst));
    let header: [u16; 2] = ram.read_obj(GuestAddress(RING)).unwrap();
    // Received well, a physical-address match, and the length with the CRC.
    assert_eq!(header[0], 1 | 1 << 14);
    let mut received = vec![0; usize::from(header[1])];
    ram.read_slice(&mut received, GuestAddress(RING + 4))
        .unwrap();
    let (frame, crc) = received.split_at(received.len() - 4);
    check_offer(frame);
    let mut expected = !0u32;
    for &byte in frame {
        expected ^= u32::from(byte);
        for _ in 0..8 {
            expected = if expected & 1 != 0 {
                expected >> 1 ^ 0xedb8_8320
            } else {
                expected >> 1
            };
        }
    }
    assert_eq!(crc, (!expected).to_le_bytes());
    // Consuming the frame empties the ring.
    let next = (4 + received.len() as u32 + 3) & !3;
    assert_eq!(card.read(0x3a, 2), next);
    card.write(0x38, &((next - 16) as u16).to_le_bytes());
    assert_eq!(card.read(0x37, 1) & 1, 1);

    // A burst larger than the ring waits its turn instead of being lost:
    // eight frames of a thousand bytes fill 8 KiB, and the other four
    // arrive in order as the guest reads on.
    let burst: Vec<u8> = MAC
        .into_iter()
        .chain([2; 8])
        .chain(0..=255)
        .cycle()
        .take(1000)
        .collect();
    for _ in 0..12 {
        card.device.receive(&burst);
    }
    let mut at = next;
    for frame in 0..12 {
        assert_eq!(card.read(0x37, 1) & 1, 0, "frame {frame} is in the ring");
        let header: [u16; 2] = ram
            .read_obj(GuestAddress(RING + u64::from(at % 0x2000)))
            .unwrap();
        assert_eq!(header, [1 | 1 << 14, 1004], "frame {frame}");
        at += 1008;
        card.write(0x38, &((at - 16) as u16).to_le_bytes());
    }
    assert_eq!(card.read(0x37, 1) & 1, 1);

    // A pulled cable reports a link change and a failed link and passes no
    // frame; plugged back, the link is up again.
    card.device.plug(false);
    assert_eq!(card.read(0x3e, 2) & 0x20, 0x20);
    assert_eq!(card.read(0x58, 1) & 0x04, 0x04);
    assert_eq!(card.read(0x64, 2) & 0x04, 0);
    assert_eq!(card.read(0x74, 2) & 0x0c00, 0x0800);
    assert_eq!(card.read(0x74, 2) & 0x0800, 0);
    card.device.receive(&burst);
    assert_eq!(card.read(0x37, 1) & 1, 1);
    card.write(0x3e, &0x20u16.to_le_bytes());
    card.device.plug(true);
    assert_eq!(card.read(0x58, 1) & 0x04, 0);
    assert_eq!(card.read(0x64, 2) & 0x04, 0x04);
    assert_eq!(card.read(0x74, 2) & 0x0c00, 0x0c00);
}

#[test]
fn pcnet_exchanges_dhcp_in_dword_io() {
    const INIT: u64 = 0x1000;
    const RX_RING: u64 = 0x2000;
    const TX_RING: u64 = 0x3000;
    const RX_BUFFERS: u64 = 0x10000;
    const TX_BUFFER: u64 = 0x20000;
    let (ram, card) = port_adapter(Pcnet::connect);

    // The address PROM in word I/O, with the signature AMD drivers check.
    let prom: Vec<u8> = (0..8)
        .flat_map(|word| (card.read(2 * word, 2) as u16).to_le_bytes())
        .collect();
    assert_eq!(prom[..6], MAC);
    assert_eq!(prom[14..], *b"WW");
    // A dword write to the data port switches to dword I/O, which a software
    // reset keeps.
    card.write(0x10, &0u32.to_le_bytes());
    assert_eq!(card.read(0x12, 2), 0xffff);
    assert_eq!(card.read(0x18, 4), 0);
    let csr = |register: u32| {
        card.write(0x14, &register.to_le_bytes());
        card.read(0x10, 4)
    };
    let set_csr = |register: u32, value: u32| {
        card.write(0x14, &register.to_le_bytes());
        card.write(0x10, &value.to_le_bytes());
    };
    assert_eq!(csr(88), 0x0262_1003);
    // Software style 2: 32-bit descriptors and initialization block.
    card.write(0x14, &20u32.to_le_bytes());
    card.write(0x1c, &2u32.to_le_bytes());

    // Eight receive descriptors of 1536 bytes and eight transmit ones.
    let mut block = vec![0u8; 28];
    block[2] = 3 << 4;
    block[3] = 3 << 4;
    block[4..10].copy_from_slice(&MAC);
    block[20..24].copy_from_slice(&(RX_RING as u32).to_le_bytes());
    block[24..28].copy_from_slice(&(TX_RING as u32).to_le_bytes());
    ram.write_slice(&block, GuestAddress(INIT)).unwrap();
    let count = |bytes: usize| u32::from((bytes as u16).wrapping_neg() & 0x0fff | 0xf000);
    for index in 0..8u64 {
        let buffer = (RX_BUFFERS + 0x800 * index) as u32;
        ram.write_obj(
            [buffer, count(1536) | 0x8000 << 16, 0, 0],
            GuestAddress(RX_RING + 16 * index),
        )
        .unwrap();
        ram.write_obj([0, count(0), 0, 0], GuestAddress(TX_RING + 16 * index))
            .unwrap();
    }
    set_csr(1, INIT as u32);
    set_csr(2, 0);
    // Initialize with interrupts enabled, then start.
    set_csr(0, 0x0041);
    assert_eq!(csr(0) & 0x0180, 0x0180);
    assert!(card.level.load(Ordering::SeqCst));
    set_csr(0, 0x0142);
    assert!(!card.level.load(Ordering::SeqCst));
    assert_eq!(csr(0) & 0x0032, 0x0032);

    let frame = discover();
    ram.write_slice(&frame, GuestAddress(TX_BUFFER)).unwrap();
    // One descriptor holding the whole frame, then the transmit demand.
    let status = 0x8000 | 0x0200 | 0x0100;
    ram.write_obj(
        [TX_BUFFER as u32, count(frame.len()) | status << 16, 0, 0],
        GuestAddress(TX_RING),
    )
    .unwrap();
    set_csr(0, 0x0048);
    let descriptor: [u32; 4] = ram.read_obj(GuestAddress(TX_RING)).unwrap();
    assert_eq!(descriptor[1] >> 31, 0);
    assert_eq!(csr(0) & 0x0200, 0x0200);
    set_csr(0, 0x0240);

    let deadline = Instant::now() + Duration::from_secs(5);
    while csr(0) & 0x0400 == 0 {
        assert!(Instant::now() < deadline, "no frame arrived");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(card.level.load(Ordering::SeqCst));
    let descriptor: [u32; 4] = ram.read_obj(GuestAddress(RX_RING)).unwrap();
    // Handed back whole, matching the station address, with the FCS counted.
    assert_eq!(descriptor[1] >> 16, 0x0200 | 0x0100 | 0x0040);
    let len = (descriptor[2] & 0x0fff) as usize;
    let mut received = vec![0; len - 4];
    ram.read_slice(&mut received, GuestAddress(RX_BUFFERS))
        .unwrap();
    check_offer(&received);
}
