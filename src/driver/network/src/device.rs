//! Portable vmxnet3 logic over two traits so the miniport and VMM tests run
//! the same code against the device model.

pub const RING: u32 = 256;
pub const RX_BUFFER: u32 = 2048;
const CHUNK: usize = 16 * 1024;
pub const MAX_PACKET: usize = 4 * CHUNK;
pub const MTU: u32 = 1500;

const SHARED: usize = 0;
const QUEUES: usize = 0x400;
const QUEUE_SIZE: usize = 256;
const TX_RING: usize = 0x1000;
const TX_COMPLETION: usize = 0x2000;
const RX_RING: usize = 0x3000;
const RX_COMPLETION: usize = 0x4000;
pub const CONTROL_SIZE: usize = 0x5000;

const MAGIC: u32 = 0xbabe_fee1;
const ACTIVATE: u32 = 0xcafe_0000;
const QUIESCE: u32 = 0xcafe_0001;
const RESET: u32 = 0xcafe_0002;
const RX_MODE: u32 = 0xcafe_0003;
const GET_LINK: u32 = 0xf00d_0002;

/// The interrupt the transmit queue completes on, which stays masked.
const SILENT: u8 = 1;

/// Pass-through registers: one interrupt mask per interrupt, 8 bytes apart.
const IMR: u32 = 0x000;
const TXPROD: u32 = 0x600;
const RXPROD: u32 = 0x800;
const VRRS: u32 = 0x00;
const UVRS: u32 = 0x08;
const DSAL: u32 = 0x10;
const DSAH: u32 = 0x18;
const CMD: u32 = 0x20;
const MACL: u32 = 0x28;
const MACH: u32 = 0x30;
const ICR: u32 = 0x38;
const ECR: u32 = 0x40;

const EVENT_LINK: u32 = 1 << 2;

pub const RX_UNICAST: u32 = 1 << 0;
pub const RX_MULTICAST: u32 = 1 << 1;
pub const RX_BROADCAST: u32 = 1 << 2;
pub const RX_ALL_MULTICAST: u32 = 1 << 3;
pub const RX_PROMISCUOUS: u32 = 1 << 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bar {
    /// BAR 0: interrupt masks and doorbells.
    PassThrough,
    /// BAR 1: version, commands, the shared area's address and the MAC.
    Virtual,
}

pub trait Registers {
    fn read(&self, bar: Bar, offset: u32) -> u32;
    fn write(&self, bar: Bar, offset: u32, value: u32);
}

pub trait Control {
    fn physical(&self) -> u64;
    fn read(&self, offset: usize, out: &mut [u8]);
    fn write(&mut self, offset: usize, data: &[u8]);
    fn barrier(&self);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Revision,
    Activate,
}

fn put<C: Control + ?Sized>(control: &mut C, offset: usize, value: &[u8]) {
    control.write(offset, value);
}

fn words<C: Control + ?Sized>(control: &C, offset: usize) -> [u32; 4] {
    let mut bytes = [0; 16];
    control.read(offset, &mut bytes);
    core::array::from_fn(|index| {
        u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
    })
}

#[derive(Clone, Copy, Debug)]
struct Position {
    index: u32,
    generation: bool,
}

impl Position {
    const START: Self = Self {
        index: 0,
        generation: true,
    };

    fn advance(&mut self) {
        self.index += 1;
        if self.index == RING {
            self.index = 0;
            self.generation = !self.generation;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Offload {
    None,
    /// `field` must already hold the pseudo-header sum.
    Checksum {
        start: u16,
        field: u16,
    },
    Segmentation {
        header: u16,
        mss: u16,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Packet {
    pub physical: u64,
    pub length: usize,
    pub offload: Offload,
}

#[derive(Clone, Copy, Debug, Default)]
struct Flight {
    last: u32,
    descriptors: u32,
    token: u32,
}

pub struct Transmit {
    next: Position,
    completion: Position,
    free: u32,
    flights: [Flight; RING as usize],
    oldest: usize,
    count: usize,
}

impl Transmit {
    fn new() -> Self {
        Self {
            next: Position::START,
            completion: Position::START,
            free: RING,
            flights: [Flight::default(); RING as usize],
            oldest: 0,
            count: 0,
        }
    }

    pub fn in_flight(&self) -> usize {
        self.count
    }

    pub fn kick<R: Registers + ?Sized>(&self, registers: &R) {
        registers.write(Bar::PassThrough, TXPROD, self.next.index);
    }

    pub fn send<C: Control + ?Sized>(
        &mut self,
        control: &mut C,
        packet: Packet,
        token: u32,
    ) -> bool {
        let count = packet.length.div_ceil(CHUNK).max(1) as u32;
        if packet.length == 0 || packet.length > MAX_PACKET || count > self.free {
            return false;
        }
        let (mode, header, position) = match packet.offload {
            Offload::None => (0, 0, 0),
            Offload::Checksum { start, field } => (2, start, field),
            Offload::Segmentation { header, mss } => (3, header, mss),
        };
        let first = self.next;
        let mut last = first.index;
        for number in 0..count {
            let at = self.next;
            let start = number as usize * CHUNK;
            let length = CHUNK.min(packet.length - start) as u32;
            let address = packet.physical + start as u64;
            let mut word3 = 0;
            if number == 0 {
                word3 |= u32::from(header) & 0x3ff | mode << 10;
            }
            if number + 1 == count {
                // End of packet, with a completion.
                word3 |= 1 << 12 | 1 << 13;
                last = at.index;
            }
            let word2 = length & 0x3fff
                | u32::from(at.generation) << 14
                | match number {
                    0 => u32::from(position) << 18,
                    _ => 0,
                };
            let slot = TX_RING + 16 * at.index as usize;
            put(control, slot, &address.to_le_bytes());
            put(control, slot + 12, &word3.to_le_bytes());
            if number > 0 {
                put(control, slot + 8, &word2.to_le_bytes());
            }
            self.next.advance();
        }
        // The first descriptor's generation goes last, so the device never
        // sees part of a packet.
        let word2 = (packet.length.min(CHUNK) as u32) & 0x3fff
            | u32::from(first.generation) << 14
            | u32::from(position) << 18;
        control.barrier();
        put(
            control,
            TX_RING + 16 * first.index as usize + 8,
            &word2.to_le_bytes(),
        );
        self.free -= count;
        let slot = (self.oldest + self.count) % RING as usize;
        self.flights[slot] = Flight {
            last,
            descriptors: count,
            token,
        };
        self.count += 1;
        true
    }

    pub fn complete<C: Control + ?Sized>(&mut self, control: &C, mut done: impl FnMut(u32)) {
        loop {
            let entry = words(control, TX_COMPLETION + 16 * self.completion.index as usize);
            if (entry[3] >> 31 != 0) != self.completion.generation {
                return;
            }
            self.completion.advance();
            let last = entry[0] & 0xfff;
            while self.count > 0 {
                let flight = self.flights[self.oldest];
                self.oldest = (self.oldest + 1) % RING as usize;
                self.count -= 1;
                self.free += flight.descriptors;
                done(flight.token);
                if flight.last == last {
                    break;
                }
            }
        }
    }
}

pub struct Receive {
    fill: Position,
    completion: Position,
}

impl Receive {
    pub fn refill<R: Registers + ?Sized>(&self, registers: &R) {
        registers.write(Bar::PassThrough, RXPROD, self.fill.index);
    }

    fn post<C: Control + ?Sized>(&mut self, control: &mut C, physical: u64) {
        let slot = RX_RING + 16 * self.fill.index as usize;
        put(control, slot, &physical.to_le_bytes());
        put(control, slot + 12, &0u32.to_le_bytes());
        control.barrier();
        // A head buffer; the generation bit goes last.
        let word2 = RX_BUFFER & 0x3fff | u32::from(self.fill.generation) << 31;
        put(control, slot + 8, &word2.to_le_bytes());
        self.fill.advance();
    }

    /// Drops frames split across buffers; caller must return the count via [`Receive::repost`].
    pub fn receive<C: Control + ?Sized>(
        &mut self,
        control: &C,
        limit: usize,
        mut frame: impl FnMut(u32, usize),
    ) -> usize {
        let mut taken = 0;
        while taken < limit {
            let at = RX_COMPLETION + 16 * self.completion.index as usize;
            let entry = words(control, at);
            if (entry[3] >> 31 != 0) != self.completion.generation {
                break;
            }
            self.completion.advance();
            taken += 1;
            let slot = entry[0] & 0xfff;
            let whole = entry[0] >> 14 & 3 == 3;
            let length = (entry[2] & 0x3fff) as usize;
            if whole && slot < RING && length <= RX_BUFFER as usize {
                frame(slot, length);
            }
        }
        taken
    }

    pub fn repost<C: Control + ?Sized>(
        &mut self,
        control: &mut C,
        buffer: impl Fn(u32) -> u64,
        count: usize,
    ) {
        for _ in 0..count {
            let next = self.fill.index;
            self.post(control, buffer(next));
        }
    }
}

pub struct Device {
    pub mac: [u8; 6],
    pub transmit: Transmit,
    pub receive: Receive,
}

impl Device {
    pub fn start<R: Registers + ?Sized, C: Control + ?Sized>(
        registers: &R,
        control: &mut C,
        buffer: impl Fn(u32) -> u64,
        mode: u32,
    ) -> Result<Self, Error> {
        if registers.read(Bar::Virtual, VRRS) & 1 == 0
            || registers.read(Bar::Virtual, UVRS) & 1 == 0
        {
            return Err(Error::Revision);
        }
        registers.write(Bar::Virtual, VRRS, 1);
        registers.write(Bar::Virtual, UVRS, 1);
        let low = registers.read(Bar::Virtual, MACL).to_le_bytes();
        let high = registers.read(Bar::Virtual, MACH).to_le_bytes();
        let mac = [low[0], low[1], low[2], low[3], high[0], high[1]];

        let zero = [0u8; 0x400];
        for offset in (0..CONTROL_SIZE).step_by(zero.len()) {
            put(control, offset, &zero);
        }
        let base = control.physical();
        let at = |offset: usize| base + offset as u64;
        put(control, SHARED, &MAGIC.to_le_bytes());
        // Driver version, a 64-bit Windows guest, revision 1 and UPT 1.
        put(control, SHARED + 8, &1u32.to_le_bytes());
        put(control, SHARED + 12, &(2u32 | 2 << 2).to_le_bytes());
        put(control, SHARED + 16, &1u32.to_le_bytes());
        put(control, SHARED + 20, &1u32.to_le_bytes());
        put(control, SHARED + 40, &at(QUEUES).to_le_bytes());
        put(control, SHARED + 52, &(2 * QUEUE_SIZE as u32).to_le_bytes());
        put(control, SHARED + 56, &MTU.to_le_bytes());
        put(control, SHARED + 60, &1u16.to_le_bytes());
        // One transmit and one receive queue, automasked interrupts, so a
        // burst of frames raises one until the driver unmasks it. Sends are
        // reaped as the next ones go out, so the transmit queue's completions
        // go to a second interrupt that stays masked.
        put(control, SHARED + 62, &[1, 1]);
        put(control, SHARED + 80, &[1, 2, 0]);
        put(control, SHARED + 120, &mode.to_le_bytes());
        let transmit = QUEUES;
        put(control, transmit + 16, &at(TX_RING).to_le_bytes());
        put(control, transmit + 32, &at(TX_COMPLETION).to_le_bytes());
        put(control, transmit + 56, &RING.to_le_bytes());
        put(control, transmit + 64, &RING.to_le_bytes());
        put(control, transmit + 72, &[SILENT]);
        let receive = QUEUES + QUEUE_SIZE;
        put(control, receive + 16, &at(RX_RING).to_le_bytes());
        put(control, receive + 56, &RING.to_le_bytes());
        put(control, receive + 64, &RING.to_le_bytes());
        put(control, receive + 32, &at(RX_COMPLETION).to_le_bytes());

        let mut device = Self {
            mac,
            transmit: Transmit::new(),
            receive: Receive {
                fill: Position::START,
                completion: Position::START,
            },
        };
        for slot in 0..RING {
            device.receive.post(control, buffer(slot));
        }
        control.barrier();
        registers.write(Bar::Virtual, DSAL, base as u32);
        registers.write(Bar::Virtual, DSAH, (base >> 32) as u32);
        registers.write(Bar::Virtual, CMD, ACTIVATE);
        if registers.read(Bar::Virtual, CMD) != 0 {
            return Err(Error::Activate);
        }
        registers.write(Bar::PassThrough, IMR, 0);
        registers.write(Bar::PassThrough, IMR + 8 * u32::from(SILENT), 1);
        device.receive.refill(registers);
        Ok(device)
    }

    pub fn filter<R: Registers + ?Sized, C: Control + ?Sized>(
        registers: &R,
        control: &mut C,
        mode: u32,
    ) {
        put(control, SHARED + 120, &mode.to_le_bytes());
        control.barrier();
        registers.write(Bar::Virtual, CMD, RX_MODE);
    }

    /// Whether the link is up, and its speed in Mb/s.
    pub fn link<R: Registers + ?Sized>(registers: &R) -> (bool, u32) {
        registers.write(Bar::Virtual, CMD, GET_LINK);
        let state = registers.read(Bar::Virtual, CMD);
        (state & 1 != 0, state >> 16)
    }

    /// Whether the link came or went since the last call, acknowledging the
    /// event; [`Device::link`] tells which.
    pub fn link_changed<R: Registers + ?Sized>(registers: &R) -> bool {
        if registers.read(Bar::Virtual, ECR) & EVENT_LINK == 0 {
            return false;
        }
        registers.write(Bar::Virtual, ECR, EVENT_LINK);
        true
    }

    /// Whether the interrupt was this adapter's; reading acknowledges it.
    pub fn acknowledge<R: Registers + ?Sized>(registers: &R) -> bool {
        registers.read(Bar::Virtual, ICR) != 0
    }

    /// The device auto-masks on raise; an interrupt raised while masked arrives on unmask.
    pub fn mask<R: Registers + ?Sized>(registers: &R, masked: bool) {
        registers.write(Bar::PassThrough, IMR, u32::from(masked));
    }

    /// Stops the adapter; it touches no memory afterwards.
    pub fn stop<R: Registers + ?Sized>(registers: &R) {
        registers.write(Bar::Virtual, CMD, QUIESCE);
        registers.write(Bar::Virtual, CMD, RESET);
    }
}

pub fn transport(frame: &[u8]) -> Option<(usize, u8)> {
    let kind = u16::from_be_bytes([*frame.get(12)?, *frame.get(13)?]);
    match kind {
        0x0800 => {
            let header = usize::from(frame.get(14)? & 0xf) * 4;
            Some((14 + header, *frame.get(23)?))
        }
        0x86dd => Some((54, *frame.get(20)?)),
        _ => None,
    }
}

pub const TCP: u8 = 6;
pub const UDP: u8 = 17;

pub fn checksum(frame: &[u8]) -> Option<Offload> {
    let (start, protocol) = transport(frame)?;
    let field = start
        + match protocol {
            TCP => 16,
            UDP => 6,
            _ => return None,
        };
    (field + 2 <= frame.len()).then_some(Offload::Checksum {
        start: start as u16,
        field: field as u16,
    })
}

pub fn segmentation(frame: &[u8], mss: u16) -> Option<Offload> {
    let (start, protocol) = transport(frame)?;
    if protocol != TCP || mss == 0 {
        return None;
    }
    let header = start + usize::from(frame.get(start + 12)? >> 4) * 4;
    (header <= frame.len() && header < 1024).then_some(Offload::Segmentation {
        header: header as u16,
        mss,
    })
}

pub fn finish(frame: &mut [u8], start: usize, field: usize) {
    let mut sum: u32 = 0;
    for pair in frame[start..].chunks(2) {
        sum += u32::from(pair[0]) << 8 | pair.get(1).copied().map_or(0, u32::from);
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    frame[field..field + 2].copy_from_slice(&(!(sum as u16)).to_be_bytes());
}
