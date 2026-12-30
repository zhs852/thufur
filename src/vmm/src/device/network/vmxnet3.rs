use crate::device::{
    network::{Held, Locked},
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice, msix},
    reply, value,
};
use crate::{
    Result,
    bus::Device,
    host::net::{
        Adapter, Backend,
        packet::{self, ETHERNET, IPV4, IPV6, TCP},
    },
    memory::GuestAddress,
    snapshot::Snapshot,
    tree::Section,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

const REGISTERS_SIZE: u64 = 0x1000;
const MSIX_SIZE: u64 = 0x2000;
const MSIX_PENDING: u32 = 0x1000;

const MAGIC: u32 = 0xbabe_fee1;
const INTERRUPTS: usize = 25;
const BACKLOG: usize = 256;
const MAX_PACKET: usize = 64 * 1024 + 256;
/// The largest transmit ring the specification allows, as drivers and
/// QEMU have it; a larger size is taken as this, so one doorbell scans at
/// most this many descriptors.
const TX_RING_MAX: u32 = 4096;
/// The smallest segment TSO cuts, Linux's TCP_MIN_SND_MSS, below which no
/// guest's TCP goes. A smaller one would make one packet of 64 KiB into
/// tens of thousands of frames, each carrying the headers again.
const MIN_MSS: usize = 48;

const ACTIVATE: u32 = 0xcafe_0000;
const QUIESCE: u32 = 0xcafe_0001;
const RESET: u32 = 0xcafe_0002;
const RX_MODE: u32 = 0xcafe_0003;
const FEATURES: u32 = 0xcafe_0009;
const GET_LINK: u32 = 0xf00d_0002;
const GET_MAC_LOW: u32 = 0xf00d_0003;
const GET_MAC_HIGH: u32 = 0xf00d_0004;

const RX_UNICAST: u32 = 1 << 0;
const RX_MULTICAST: u32 = 1 << 1;
const RX_BROADCAST: u32 = 1 << 2;
const RX_ALL_MULTICAST: u32 = 1 << 3;
const RX_PROMISCUOUS: u32 = 1 << 4;

const EVENT_LINK: u32 = 1 << 2;

const SHARED_QUEUES: u64 = 40;
const SHARED_QUEUE_COUNTS: u64 = 62;
const SHARED_AUTOMASK: u64 = 80;
const SHARED_EVENT_INTERRUPT: u64 = 82;
/// The event causes in the shared area, which Linux reads there rather
/// than from the register.
const SHARED_EVENTS: u64 = 696;
const SHARED_RX_MODE: u64 = 120;
const SHARED_FEATURES: u64 = 24;
const RX_CHECKSUM: u64 = 1;
const RX_TRANSPORT_OK: u32 = 1 << 16;
const RX_TCP: u32 = 1 << 17;
const RX_UDP: u32 = 1 << 18;
const RX_IP_OK: u32 = 1 << 19;
const RX_V6: u32 = 1 << 20;
const RX_V4: u32 = 1 << 21;
const QUEUE_SIZE: u64 = 256;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Ring {
    base: u64,
    size: u32,
    index: u32,
    generation: bool,
}

impl Ring {
    fn new(base: u64, size: u32) -> Self {
        Self {
            base,
            size,
            index: 0,
            generation: true,
        }
    }

    fn slot(&self) -> GuestAddress {
        GuestAddress(self.base + 16 * u64::from(self.index))
    }

    fn advance(&mut self) {
        self.index += 1;
        if self.index >= self.size {
            self.index = 0;
            self.generation = !self.generation;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Transmit {
    ring: Ring,
    completion: Ring,
    interrupt: u8,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Receive {
    rings: [Ring; 2],
    completion: Ring,
    interrupt: u8,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Interrupt {
    masked: bool,
    asserted: bool,
    pending: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct State {
    shared: u64,
    mac: [u8; 6],
    command: u32,
    active: bool,
    automask: bool,
    rx_mode: u32,
    features: u64,
    events: u32,
    transmit: Vec<Transmit>,
    receive: Vec<Receive>,
    interrupts: [Interrupt; INTERRUPTS],
}

impl State {
    fn raise(&mut self, index: u8) {
        let Some(interrupt) = self.interrupts.get_mut(usize::from(index)) else {
            return;
        };
        if interrupt.masked {
            interrupt.pending = true;
        } else {
            interrupt.asserted = true;
            interrupt.masked |= self.automask;
        }
    }

    fn line(&self) -> bool {
        self.interrupts.iter().any(|interrupt| interrupt.asserted)
    }

    /// Signals what is asserted: each as its own message while the guest
    /// has enabled MSI-X, which needs no acknowledging, else on INTx.
    fn signal(&mut self, link: &Link) {
        if link.messages() {
            for (vector, interrupt) in (0..).zip(&mut self.interrupts) {
                if std::mem::take(&mut interrupt.asserted) {
                    link.message(vector);
                }
            }
        }
        link.interrupt(self.line());
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        let destination = &frame[..6];
        let mode = self.rx_mode;
        mode & RX_PROMISCUOUS != 0
            || destination == packet::BROADCAST && mode & RX_BROADCAST != 0
            || destination[0] & 1 != 0
                && destination != packet::BROADCAST
                && mode & (RX_MULTICAST | RX_ALL_MULTICAST) != 0
            || destination == self.mac && mode & RX_UNICAST != 0
    }
}

pub struct Inner {
    saved: State,
    backlog: VecDeque<Vec<u8>>,
}

pub struct Vmxnet3 {
    memory: Dma,
    link: Arc<Link>,
    permanent: [u8; 6],
    backend: OnceLock<Arc<dyn Backend>>,
    plugged: AtomicBool,
    inner: Mutex<Inner>,
}

struct Window(Arc<Vmxnet3>, u8);

impl Vmxnet3 {
    fn new(memory: Dma, link: Arc<Link>, mac: [u8; 6]) -> Arc<Self> {
        Arc::new(Self {
            memory,
            link,
            permanent: mac,
            backend: OnceLock::new(),
            plugged: AtomicBool::new(true),
            inner: Mutex::new(Inner {
                saved: State {
                    mac,
                    ..State::default()
                },
                backlog: VecDeque::new(),
            }),
        })
    }

    pub fn connect(&self, backend: Arc<dyn Backend>) {
        let _ = self.backend.set(backend);
    }

    pub fn plug(&self, plugged: bool) {
        let mut inner = self.inner.lock().unwrap();
        if self.plugged.swap(plugged, Ordering::AcqRel) == plugged {
            return;
        }
        inner.backlog.clear();
        let saved = &mut inner.saved;
        if saved.active {
            let index = self
                .memory
                .read_obj::<u8>(GuestAddress(saved.shared + SHARED_EVENT_INTERRUPT))
                .unwrap_or(0);
            saved.events |= EVENT_LINK;
            self.publish_events(saved);
            saved.raise(index);
            saved.signal(&self.link);
        }
    }

    fn plugged(&self) -> bool {
        self.plugged.load(Ordering::Acquire)
    }

    fn publish_events(&self, saved: &State) {
        let _ = self
            .memory
            .write_obj(saved.events, GuestAddress(saved.shared + SHARED_EVENTS));
    }

    fn read_u32(&self, address: u64) -> u32 {
        self.memory.read_obj(GuestAddress(address)).unwrap_or(0)
    }

    fn read_u64(&self, address: u64) -> u64 {
        self.memory.read_obj(GuestAddress(address)).unwrap_or(0)
    }

    fn activate(&self, saved: &mut State) {
        let shared = saved.shared;
        if self.read_u32(shared) != MAGIC {
            return;
        }
        let queues = self.read_u64(shared + SHARED_QUEUES);
        let counts: [u8; 2] = self
            .memory
            .read_obj(GuestAddress(shared + SHARED_QUEUE_COUNTS))
            .unwrap_or([0; 2]);
        let byte = |address: u64| {
            self.memory
                .read_obj::<u8>(GuestAddress(address))
                .unwrap_or(0)
        };
        saved.automask = byte(shared + SHARED_AUTOMASK) != 0;
        saved.rx_mode = self.read_u32(shared + SHARED_RX_MODE);
        saved.features = self.read_u64(shared + SHARED_FEATURES);
        saved.transmit = (0..u64::from(counts[0]))
            .map(|index| {
                let queue = queues + QUEUE_SIZE * index;
                Transmit {
                    ring: Ring::new(
                        self.read_u64(queue + 16),
                        self.read_u32(queue + 56).min(TX_RING_MAX),
                    ),
                    completion: Ring::new(self.read_u64(queue + 32), self.read_u32(queue + 64)),
                    interrupt: byte(queue + 72),
                }
            })
            .collect();
        let receive = queues + QUEUE_SIZE * u64::from(counts[0]);
        saved.receive = (0..u64::from(counts[1]))
            .map(|index| {
                let queue = receive + QUEUE_SIZE * index;
                Receive {
                    rings: [
                        Ring::new(self.read_u64(queue + 16), self.read_u32(queue + 56)),
                        Ring::new(self.read_u64(queue + 24), self.read_u32(queue + 60)),
                    ],
                    completion: Ring::new(self.read_u64(queue + 32), self.read_u32(queue + 64)),
                    interrupt: byte(queue + 72),
                }
            })
            .collect();
        saved.interrupts = Default::default();
        saved.active = true;
    }

    fn command(&self, inner: &mut Inner, command: u32) {
        let saved = &mut inner.saved;
        saved.command = command;
        match command {
            ACTIVATE => self.activate(saved),
            QUIESCE => saved.active = false,
            RESET => {
                *saved = State {
                    shared: saved.shared,
                    mac: saved.mac,
                    ..State::default()
                };
                inner.backlog.clear();
            }
            RX_MODE => saved.rx_mode = self.read_u32(saved.shared + SHARED_RX_MODE),
            FEATURES => saved.features = self.read_u64(saved.shared + SHARED_FEATURES),
            _ => {}
        }
    }

    fn command_result(&self, saved: &State) -> u32 {
        let mac = self.permanent;
        match saved.command {
            // Up at 10 Gb/s, or down.
            GET_LINK if self.plugged() => 10_000 << 16 | 1,
            GET_LINK => 0,
            GET_MAC_LOW => u32::from_le_bytes(mac[..4].try_into().unwrap()),
            GET_MAC_HIGH => u32::from(u16::from_le_bytes([mac[4], mac[5]])),
            // Queue status, statistics, device IDs and extra information
            // report nothing; the interrupt configuration is automatic.
            _ => 0,
        }
    }

    fn transmit(&self, saved: &mut State, index: usize) {
        let Some(mut queue) = saved.transmit.get(index).copied() else {
            return;
        };
        if !saved.active || !self.link.master() || queue.ring.size == 0 {
            return;
        }
        loop {
            let mut ring = queue.ring;
            let mut data = Vec::new();
            let (mut mode, mut header, mut position) = (0, 0, 0);
            let mut end = None;
            for count in 0..queue.ring.size {
                let words: [u32; 4] = self.memory.read_obj(ring.slot()).unwrap_or([0; 4]);
                if (words[2] >> 14 & 1 != 0) != ring.generation {
                    break;
                }
                if count == 0 {
                    header = (words[3] & 0x3ff) as usize;
                    mode = words[3] >> 10 & 3;
                    position = (words[2] >> 18) as usize;
                }
                let len = match words[2] & 0x3fff {
                    0 => 0x4000,
                    len => len as usize,
                };
                let address = u64::from(words[0]) | u64::from(words[1]) << 32;
                if data.len() + len <= MAX_PACKET {
                    let start = data.len();
                    data.resize(start + len, 0);
                    let _ = self
                        .memory
                        .read_slice(&mut data[start..], GuestAddress(address));
                }
                let slot = ring.index;
                ring.advance();
                if words[3] >> 12 & 1 != 0 {
                    end = Some(slot);
                    break;
                }
            }
            // A packet still being written stays for the next doorbell.
            let Some(last) = end else { break };
            queue.ring = ring;
            let words = [last, 0, 0, u32::from(queue.completion.generation) << 31];
            self.complete(&mut queue.completion, words);
            if let Some(backend) = self.backend.get().filter(|_| self.plugged()) {
                for frame in offload(data, mode, header, position) {
                    backend.send(frame);
                }
            }
            saved.raise(queue.interrupt);
        }
        saved.transmit[index] = queue;
    }

    /// Writes a completion descriptor, its generation word last.
    fn complete(&self, ring: &mut Ring, words: [u32; 4]) {
        let slot = ring.slot();
        let _ = self.memory.write_obj([words[0], words[1], words[2]], slot);
        let _ = self.memory.write_obj(words[3], GuestAddress(slot.0 + 12));
        ring.advance();
    }

    fn deliver(&self, inner: &mut Inner) {
        let saved = &mut inner.saved;
        let queues = saved.receive.len() as u32;
        let Some(mut queue) = saved.receive.first().copied() else {
            return;
        };
        if !saved.active || !self.link.master() {
            return;
        }
        while let Some(frame) = inner.backlog.front() {
            // The head buffer from the first ring, then body buffers from the
            // second, all available before any is used.
            let mut buffers = Vec::new();
            let mut rings = queue.rings;
            let mut covered = 0;
            let mut possible = true;
            for ring in [0, 1, 1, 1, 1, 1, 1, 1] {
                if covered >= frame.len() {
                    break;
                }
                let current = &mut rings[ring];
                if current.size == 0 {
                    possible = false;
                    break;
                }
                let words: [u32; 4] = self.memory.read_obj(current.slot()).unwrap_or([0; 4]);
                if (words[2] >> 31 != 0) != current.generation {
                    break;
                }
                let address = u64::from(words[0]) | u64::from(words[1]) << 32;
                let len = (words[2] & 0x3fff) as usize;
                buffers.push((ring, current.index, address, len));
                covered += len;
                current.advance();
            }
            if covered < frame.len() {
                // A frame larger than every buffer the driver set up is
                // dropped; otherwise it waits for buffers.
                if !possible || buffers.len() == 8 {
                    inner.backlog.pop_front();
                    continue;
                }
                break;
            }
            let frame = inner.backlog.pop_front().unwrap();
            // Verify checksums here so the guest can skip them; otherwise report "not calculated".
            let checked = match packet::verified(&frame) {
                Some(v6) if saved.features & RX_CHECKSUM != 0 => {
                    let transport = if frame[if v6 { ETHERNET + 6 } else { ETHERNET + 9 }] == TCP {
                        RX_TCP
                    } else {
                        RX_UDP
                    };
                    RX_TRANSPORT_OK | transport | if v6 { RX_V6 } else { RX_V4 | RX_IP_OK }
                }
                _ => 0,
            };
            let mut offset = 0;
            let count = buffers.len();
            for (number, (ring, slot, address, len)) in buffers.into_iter().enumerate() {
                let chunk = len.min(frame.len() - offset);
                let _ = self
                    .memory
                    .write_slice(&frame[offset..offset + chunk], GuestAddress(address));
                offset += chunk;
                let qid = if ring == 0 { 0 } else { queues };
                // No checksum verified, type receive completion.
                let first = slot
                    | u32::from(number + 1 == count) << 14
                    | u32::from(number == 0) << 15
                    | qid << 16
                    | u32::from(checked == 0) << 30;
                let last = checked | 3 << 24 | u32::from(queue.completion.generation) << 31;
                self.complete(&mut queue.completion, [first, 0, chunk as u32, last]);
            }
            queue.rings = rings;
            saved.raise(queue.interrupt);
        }
        saved.receive[0] = queue;
    }
}

/// Applies the transmit offload a packet asks for: the checksum from
/// `header` stored at offset `position` of the packet, over a field the
/// driver seeded with the pseudo-header sum, or TCP segmentation of what
/// follows `header` into segments of `position` bytes.
fn offload(mut data: Vec<u8>, mode: u32, header: usize, position: usize) -> Vec<Vec<u8>> {
    match mode {
        2 if header <= position && position + 2 <= data.len() => {
            let checksum = packet::fold(packet::sum(&data[header..], 0));
            data[position..position + 2].copy_from_slice(&checksum.to_be_bytes());
            vec![data]
        }
        3 => segment(&data, header, position),
        // Encapsulation offload is not offered.
        1 | 2 => Vec::new(),
        _ => vec![data],
    }
}

/// Splits a TCP packet over IPv4 or IPv6, without IPv6 extension headers,
/// whose headers fill `header` bytes into segments of at most `mss` bytes.
fn segment(data: &[u8], header: usize, mss: usize) -> Vec<Vec<u8>> {
    let ip = ETHERNET;
    if mss < MIN_MSS || data.len() < header || header < ip + 40 {
        return Vec::new();
    }
    let v4 = match u16::from_be_bytes([data[12], data[13]]) {
        IPV4 => true,
        IPV6 => false,
        _ => return Vec::new(),
    };
    let (tcp, protocol, source, destination) = if v4 {
        let address = |at: usize| IpAddr::from(<[u8; 4]>::try_from(&data[at..at + 4]).unwrap());
        let tcp = ip + usize::from(data[ip] & 0xf) * 4;
        (tcp, data[ip + 9], address(ip + 12), address(ip + 16))
    } else {
        let address = |at: usize| IpAddr::from(<[u8; 16]>::try_from(&data[at..at + 16]).unwrap());
        (ip + 40, data[ip + 6], address(ip + 8), address(ip + 24))
    };
    if protocol != TCP || tcp + 20 > header {
        return Vec::new();
    }
    let identification = u16::from_be_bytes([data[ip + 4], data[ip + 5]]);
    let sequence = u32::from_be_bytes(data[tcp + 4..tcp + 8].try_into().unwrap());
    let payload = &data[header..];
    let count = payload.len().div_ceil(mss).max(1);
    (0..count)
        .map(|index| {
            let chunk =
                &payload[(index * mss).min(payload.len())..((index + 1) * mss).min(payload.len())];
            let mut segment = data[..header].to_vec();
            segment.extend(chunk);
            if v4 {
                let total = (segment.len() - ip) as u16;
                segment[ip + 2..ip + 4].copy_from_slice(&total.to_be_bytes());
                let id = identification.wrapping_add(index as u16);
                segment[ip + 4..ip + 6].copy_from_slice(&id.to_be_bytes());
                segment[ip + 10..ip + 12].fill(0);
                let checksum = packet::fold(packet::sum(&segment[ip..tcp], 0));
                segment[ip + 10..ip + 12].copy_from_slice(&checksum.to_be_bytes());
            } else {
                let len = (segment.len() - tcp) as u16;
                segment[ip + 4..ip + 6].copy_from_slice(&len.to_be_bytes());
            }
            let offset = sequence.wrapping_add((index * mss) as u32);
            segment[tcp + 4..tcp + 8].copy_from_slice(&offset.to_be_bytes());
            if index + 1 < count {
                segment[tcp + 13] &= !(packet::FIN | packet::PSH);
            }
            segment[tcp + 16..tcp + 18].fill(0);
            let len = segment.len() - tcp;
            let start = packet::pseudo(source, destination, TCP, len);
            let checksum = packet::fold(packet::sum(&segment[tcp..], start));
            segment[tcp + 16..tcp + 18].copy_from_slice(&checksum.to_be_bytes());
            segment
        })
        .collect()
}

impl Adapter for Vmxnet3 {
    fn receive(&self, frame: &[u8]) {
        let mut inner = self.inner.lock().unwrap();
        if frame.len() < 6 || !self.plugged() || !inner.saved.active || !inner.saved.accepts(frame)
        {
            return;
        }
        if inner.backlog.len() == BACKLOG {
            inner.backlog.pop_front();
        }
        let mut frame = frame.to_vec();
        // Short frames arrive padded to the Ethernet minimum.
        frame.resize(frame.len().max(60), 0);
        inner.backlog.push_back(frame);
        self.deliver(&mut inner);
        inner.saved.signal(&self.link);
    }
}

impl Device for Window {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let device = &self.0;
        let mut inner = device.inner.lock().unwrap();
        let saved = &mut inner.saved;
        let mac = saved.mac;
        let value = match (self.1, offset) {
            // Revision 1 and UPT 1 are the ones offered.
            (1, 0x00 | 0x08) => 1,
            (1, 0x10) => saved.shared as u32,
            (1, 0x18) => (saved.shared >> 32) as u32,
            (1, 0x20) => device.command_result(saved),
            (1, 0x28) => u32::from_le_bytes(mac[..4].try_into().unwrap()),
            (1, 0x30) => u32::from(u16::from_le_bytes([mac[4], mac[5]])),
            // Reading the interrupt cause acknowledges it.
            (1, 0x38) => {
                let asserted = saved.line();
                for interrupt in &mut saved.interrupts {
                    interrupt.asserted = false;
                }
                u32::from(asserted)
            }
            (1, 0x40) => saved.events,
            _ => 0,
        };
        saved.signal(&device.link);
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let device = &self.0;
        let value = value(data) as u32;
        let mut inner = device.inner.lock().unwrap();
        let inner = &mut *inner;
        let saved = &mut inner.saved;
        match (self.1, offset) {
            (0, 0x800..0xc00) => device.deliver(inner),
            (1, 0x20) => device.command(inner, value),
            (0, offset @ 0..0x600) if offset % 8 == 0 => {
                let automask = saved.automask;
                if let Some(interrupt) = saved.interrupts.get_mut(offset as usize / 8) {
                    interrupt.masked = value & 1 != 0;
                    if !interrupt.masked && interrupt.pending {
                        interrupt.pending = false;
                        interrupt.asserted = true;
                        interrupt.masked = automask;
                    }
                }
            }
            (0, offset @ 0x600..0x800) => device.transmit(saved, (offset - 0x600) as usize / 8),
            (1, 0x10) => saved.shared = saved.shared & !0xffff_ffff | u64::from(value),
            (1, 0x18) => saved.shared = saved.shared & 0xffff_ffff | u64::from(value) << 32,
            (1, 0x28) => saved.mac[..4].copy_from_slice(&value.to_le_bytes()),
            (1, 0x30) => saved.mac[4..].copy_from_slice(&value.to_le_bytes()[..2]),
            // Acknowledging causes clears them in the shared area too.
            (1, 0x40) => {
                saved.events &= !value;
                device.publish_events(saved);
            }
            _ => {}
        }
        inner.saved.signal(&device.link);
    }
}

impl PciDevice for Vmxnet3 {
    type Options = [u8; 6];
    const IDENTITY: Identity = Identity {
        vendor: crate::device::pci::VMWARE,
        device: 0x07b0,
        revision: 0x01,
        class: 0x02_00_00,
        subsystem_vendor: crate::device::pci::VMWARE,
        subsystem: 0x07b0,
    };
    const MSIX: Option<msix::Layout> = Some(msix::Layout {
        bar: 2,
        table: 0,
        pending: MSIX_PENDING,
        vectors: INTERRUPTS as u16,
    });

    fn build(context: Context, options: Self::Options) -> Result<Arc<Self>> {
        Ok(Self::new(context.dma, context.link, options))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([
            (
                0,
                Bar::Memory32(REGISTERS_SIZE),
                Arc::new(Window(Arc::clone(self), 0)),
            ),
            (
                1,
                Bar::Memory32(REGISTERS_SIZE),
                Arc::new(Window(Arc::clone(self), 1)),
            ),
            (
                2,
                Bar::Memory32(MSIX_SIZE),
                Arc::new(Window(Arc::clone(self), 2)),
            ),
        ])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Held(Arc::clone(self)))
    }
}

impl Locked for Vmxnet3 {
    type Inner = Inner;

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    fn state(inner: &Inner) -> State {
        inner.saved.clone()
    }
}

impl Snapshot for Vmxnet3 {
    type State = State;

    fn save(&self) -> State {
        self.inner.lock().unwrap().saved.clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let level = state.line();
        inner.saved = state;
        inner.backlog.clear();
        self.link.interrupt(level);
        Ok(())
    }
}
