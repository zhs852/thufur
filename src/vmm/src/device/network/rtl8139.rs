//! The Realtek RTL8139C in normal mode: four transmit descriptors in
//! registers, and a receive ring buffer of 8 to 64 KiB that frames enter
//! with a status and length header and their CRC. The station address
//! comes from a 93C46 EEPROM the driver clocks through its command register.
//! The PHY reports a 100 Mb/s full-duplex link while the cable is in, and a
//! link change interrupt when it comes or goes. C+ mode, the general-purpose
//! timer interrupt and power management are absent; the revision reports a
//! chip without C+ so drivers keep to normal mode.
use crate::device::{
    network::{Held, Locked, crc32},
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice},
    read_split, write_split,
};
use crate::{
    Result,
    bus::Device,
    host::net::{Adapter, Backend, packet::BROADCAST},
    memory::GuestAddress,
    snapshot::Snapshot,
    tree::Section,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// The I/O and memory BARs, which both hold the registers.
const SIZE: u64 = 0x100;

const STATUS: u64 = 0x10;
const ADDRESSES: u64 = 0x20;
const RX_START: u64 = 0x30;
const COMMAND: u64 = 0x37;
const READ_POINTER: u64 = 0x38;
const WRITE_POINTER: u64 = 0x3a;
const INTERRUPT_MASK: u64 = 0x3c;
const INTERRUPT_STATUS: u64 = 0x3e;
const TX_CONFIG: u64 = 0x40;
const RX_CONFIG: u64 = 0x44;
const TIMER: u64 = 0x48;
const MISSED: u64 = 0x4c;
const EEPROM: u64 = 0x50;
const MEDIA_STATUS: u64 = 0x58;
const TX_SUMMARY: u64 = 0x60;
const BASIC_CONTROL: u64 = 0x62;
const BASIC_STATUS: u64 = 0x64;
const ADVERTISEMENT: u64 = 0x66;
const PARTNER: u64 = 0x68;
const CONFIG_STATUS: u64 = 0x74;

/// Command bits.
const BUFFER_EMPTY: u8 = 1 << 0;
const TX_ENABLE: u8 = 1 << 2;
const RX_ENABLE: u8 = 1 << 3;
const RESET: u8 = 1 << 4;
/// Interrupt bits.
const RX_OK: u16 = 1 << 0;
const TX_OK: u16 = 1 << 2;
/// Transmit status bits.
const OWN: u32 = 1 << 13;
const TRANSMITTED: u32 = 1 << 15;
/// Receive configuration bits.
const ACCEPT_ALL: u32 = 1 << 0;
const ACCEPT_PHYSICAL: u32 = 1 << 1;
const ACCEPT_MULTICAST: u32 = 1 << 2;
const ACCEPT_BROADCAST: u32 = 1 << 3;
const RX_OVERFLOW: u16 = 1 << 4;
/// Packet underrun, which also reports a link change.
const LINK_CHANGE: u16 = 1 << 5;
/// The media status's link-fail bit, the PHY status's link bit, and the
/// configuration status's link-OK and latched link-change bits.
const MEDIA_LINK_FAIL: u32 = 1 << 2;
const PHY_LINK: u16 = 1 << 2;
const LINK_OK: u32 = 1 << 10;
const LINK_CHANGED: u32 = 1 << 11;
const WRAP: u32 = 1 << 7;
/// Frames held for a receive ring without room.
const BACKLOG: usize = 256;
/// The RTL8139C hardware version in the transmit configuration.
const VERSION: u32 = 0x7400_0000;
/// 100BASE-TX and 10BASE-T in both duplexes, autonegotiation complete,
/// link up.
const PHY_STATUS: u16 = 0x782d;
const PHY_ABILITIES: u16 = 0x05e1;

/// A 93C46 EEPROM: 64 words read and written through the Microwire lines
/// in the EEPROM command register.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Eeprom {
    words: Vec<u16>,
    /// The bits clocked in since chip select, the command once decoded, and
    /// the bits still to shift out.
    input: u32,
    count: u32,
    output: u32,
    remaining: u32,
    writable: bool,
    clock: bool,
}

impl Eeprom {
    fn new(mac: [u8; 6]) -> Self {
        let mut words = vec![0u16; 64];
        // The ID, the PCI identity and the station address.
        words[0] = 0x8129;
        words[1] = Rtl8139::IDENTITY.vendor;
        words[2] = Rtl8139::IDENTITY.device;
        for (index, pair) in mac.chunks(2).enumerate() {
            words[7 + index] = u16::from_le_bytes([pair[0], pair[1]]);
        }
        Self {
            words,
            input: 0,
            count: 0,
            output: 0,
            remaining: 0,
            writable: false,
            clock: false,
        }
    }

    fn station(&self) -> [u8; 6] {
        let mut mac = [0; 6];
        for (pair, word) in mac.chunks_mut(2).zip(&self.words[7..]) {
            pair.copy_from_slice(&word.to_le_bytes());
        }
        mac
    }

    /// Applies the lines in the low four bits of the command register: data
    /// out, data in, clock and chip select from bit 0.
    fn lines(&mut self, lines: u8) {
        let select = lines & 1 << 3 != 0;
        let clock = lines & 1 << 2 != 0;
        let input = lines & 1 << 1 != 0;
        if !select {
            (self.input, self.count, self.remaining) = (0, 0, 0);
            self.clock = clock;
            return;
        }
        let rising = clock && !self.clock;
        self.clock = clock;
        if !rising {
            return;
        }
        if self.remaining > 0 {
            self.remaining -= 1;
            return;
        }
        // Leading zeros before the start bit are ignored.
        if self.count == 0 && !input {
            return;
        }
        self.input = self.input << 1 | u32::from(input);
        self.count += 1;
        let address = (self.input & 0x3f) as usize;
        match (self.count, self.input >> 6 & 7) {
            // Start bit, opcode and six address bits.
            (9, 0b110) => {
                // A dummy zero, then the word.
                self.output = u32::from(self.words[address]);
                self.remaining = 17;
                self.input = 0;
                self.count = 0;
            }
            (9, 0b100) => {
                // Write enable and disable share an opcode.
                match address >> 4 {
                    0b11 => self.writable = true,
                    0b00 => self.writable = false,
                    _ => {}
                }
                (self.input, self.count) = (0, 0);
            }
            (9, 0b111) => {
                if self.writable {
                    self.words[address] = 0xffff;
                }
                (self.input, self.count) = (0, 0);
            }
            (25, _) if self.input >> 22 & 7 == 0b101 => {
                let address = (self.input >> 16 & 0x3f) as usize;
                if self.writable {
                    self.words[address] = self.input as u16;
                }
                (self.input, self.count) = (0, 0);
            }
            _ => {}
        }
    }

    fn data(&self) -> bool {
        // The word's bits follow the dummy zero, most significant first.
        self.remaining > 0 && self.remaining <= 16 && self.output >> (self.remaining - 1) & 1 != 0
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    mac: [u8; 6],
    multicast: [u8; 8],
    tx_status: [u32; 4],
    tx_address: [u32; 4],
    rx_start: u32,
    command: u8,
    /// Where the guest reads next, and where the next frame goes.
    read: u16,
    write: u16,
    mask: u16,
    status: u16,
    tx_config: u32,
    rx_config: u32,
    missed: u32,
    /// The EEPROM command register's mode and the lines the guest drives,
    /// which drivers change one at a time in what they read back.
    eeprom_mode: u8,
    config: [u8; 6],
    basic_control: u16,
    advertisement: u16,
    eeprom: Eeprom,
    /// The link came or went since the driver last read the configuration
    /// status; a restored machine starts with none.
    #[serde(skip)]
    link_changed: bool,
    /// Frames held for a ring without room; a restored machine has none,
    /// as its connections are gone too.
    #[serde(skip)]
    backlog: VecDeque<Vec<u8>>,
}

impl State {
    /// A chip reset to station address `mac`, which keeps the EEPROM.
    fn reset(&mut self, mac: [u8; 6]) {
        let eeprom = self.eeprom.clone();
        *self = Self {
            eeprom,
            ..Self::new(mac)
        };
    }

    fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            multicast: [0; 8],
            tx_status: [OWN; 4],
            tx_address: [0; 4],
            rx_start: 0,
            command: BUFFER_EMPTY,
            read: 0xfff0,
            write: 0,
            mask: 0,
            status: 0,
            tx_config: VERSION,
            rx_config: 0,
            missed: 0,
            eeprom_mode: 0,
            config: [0; 6],
            basic_control: 0x1000,
            advertisement: PHY_ABILITIES,
            eeprom: Eeprom::new(mac),
            link_changed: false,
            backlog: VecDeque::new(),
        }
    }

    /// The receive ring's size, and whether a frame may run past its end.
    fn ring(&self) -> (u32, bool) {
        (
            8192 << (self.rx_config >> 11 & 3),
            self.rx_config & WRAP != 0,
        )
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        let destination = &frame[..6];
        let config = self.rx_config;
        config & ACCEPT_ALL != 0
            || destination == BROADCAST && config & ACCEPT_BROADCAST != 0
            || destination[0] & 1 != 0 && destination != BROADCAST && config & ACCEPT_MULTICAST != 0
            || destination == self.mac && config & ACCEPT_PHYSICAL != 0
    }

    fn line(&self) -> bool {
        self.status & self.mask != 0
    }

    fn empty(&self) -> bool {
        self.read.wrapping_add(16) as u32 % self.ring().0 == u32::from(self.write)
    }
}

pub struct Rtl8139 {
    memory: Dma,
    link: Arc<Link>,
    backend: OnceLock<Arc<dyn Backend>>,
    /// The cable is in; the host's network, not the guest, sets it.
    plugged: AtomicBool,
    state: Mutex<State>,
}

impl Rtl8139 {
    fn new(memory: Dma, link: Arc<Link>, mac: [u8; 6]) -> Arc<Self> {
        Arc::new(Self {
            memory,
            link,
            backend: OnceLock::new(),
            plugged: AtomicBool::new(true),
            state: Mutex::new(State::new(mac)),
        })
    }

    pub fn connect(&self, backend: Arc<dyn Backend>) {
        let _ = self.backend.set(backend);
    }

    /// Plugs the cable in or pulls it out, which the chip reports as a link
    /// change.
    pub fn plug(&self, plugged: bool) {
        let mut state = self.state.lock().unwrap();
        if self.plugged.swap(plugged, Ordering::AcqRel) == plugged {
            return;
        }
        state.backlog.clear();
        state.link_changed = true;
        state.status |= LINK_CHANGE;
        self.link.interrupt(state.line());
    }

    fn plugged(&self) -> bool {
        self.plugged.load(Ordering::Acquire)
    }

    fn transmit(&self, state: &mut State, index: usize) {
        let size = (state.tx_status[index] & 0x1fff) as usize;
        if state.command & TX_ENABLE == 0 || !self.link.master() {
            return;
        }
        let mut frame = vec![0; size];
        if self
            .memory
            .read_slice(&mut frame, GuestAddress(state.tx_address[index].into()))
            .is_ok()
            && let Some(backend) = self.backend.get().filter(|_| self.plugged())
        {
            backend.send(frame);
        }
        state.tx_status[index] |= OWN | TRANSMITTED;
        state.status |= TX_OK;
    }

    fn read_register(&self, state: &mut State, offset: u64) -> u32 {
        let index = (offset as usize & 0xf) / 4;
        match offset {
            0x00..0x06 => state.mac[offset as usize].into(),
            0x08..0x10 => state.multicast[offset as usize - 8].into(),
            STATUS..0x20 => state.tx_status[index],
            ADDRESSES..0x30 => state.tx_address[index],
            RX_START => state.rx_start,
            COMMAND => u32::from(
                state.command & !BUFFER_EMPTY | if state.empty() { BUFFER_EMPTY } else { 0 },
            ),
            READ_POINTER => state.read.into(),
            WRITE_POINTER => state.write.into(),
            INTERRUPT_MASK => state.mask.into(),
            INTERRUPT_STATUS => state.status.into(),
            TX_CONFIG => state.tx_config,
            RX_CONFIG => state.rx_config,
            TIMER => 0,
            MISSED => state.missed,
            EEPROM => u32::from(state.eeprom_mode | u8::from(state.eeprom.data())),
            0x51..0x58 => state
                .config
                .get(offset as usize - 0x51)
                .copied()
                .unwrap_or(0)
                .into(),
            // 100 Mb/s, with the link up or failed.
            MEDIA_STATUS if self.plugged() => 0,
            MEDIA_STATUS => MEDIA_LINK_FAIL,
            TX_SUMMARY => (0..4).fold(0, |bits, index| {
                let status = state.tx_status[index];
                bits | u32::from(status & OWN != 0) << index
                    | u32::from(status & TRANSMITTED != 0) << (index + 12)
            }),
            BASIC_CONTROL => state.basic_control.into(),
            BASIC_STATUS if self.plugged() => PHY_STATUS.into(),
            BASIC_STATUS => (PHY_STATUS & !PHY_LINK).into(),
            ADVERTISEMENT => state.advertisement.into(),
            PARTNER => PHY_ABILITIES.into(),
            // Reading the link change clears it.
            CONFIG_STATUS => {
                let changed = std::mem::take(&mut state.link_changed);
                let ok = if self.plugged() { LINK_OK } else { 0 };
                ok | if changed { LINK_CHANGED } else { 0 }
            }
            _ => 0,
        }
    }

    fn write_register(&self, state: &mut State, offset: u64, value: u32, mask: u32) {
        let merge = |old: u32| old & !mask | value & mask;
        let index = (offset as usize & 0xf) / 4;
        match offset {
            0x00..0x06 => state.mac[offset as usize] = value as u8,
            0x08..0x10 => state.multicast[offset as usize - 8] = value as u8,
            STATUS..0x20 => {
                state.tx_status[index] = merge(state.tx_status[index]) & 0x003f_3fff;
                // Clearing the ownership bit hands the buffer to the chip.
                if state.tx_status[index] & OWN == 0 {
                    self.transmit(state, index);
                }
            }
            ADDRESSES..0x30 => state.tx_address[index] = merge(state.tx_address[index]),
            RX_START => state.rx_start = merge(state.rx_start),
            COMMAND => {
                let command = value as u8;
                if command & RESET != 0 {
                    state.reset(state.mac);
                    return;
                }
                state.command = command & (TX_ENABLE | RX_ENABLE);
            }
            READ_POINTER => state.read = merge(state.read.into()) as u16,
            INTERRUPT_MASK => state.mask = merge(state.mask.into()) as u16 & 0xe07f,
            INTERRUPT_STATUS => state.status &= !(value as u16),
            TX_CONFIG => state.tx_config = VERSION | merge(state.tx_config) & 0x03ff_07f0,
            RX_CONFIG => state.rx_config = merge(state.rx_config) & 0x0fff_ffbf,
            MISSED => state.missed = 0,
            EEPROM => {
                state.eeprom_mode = value as u8 & 0xce;
                let mode = state.eeprom_mode & 0xc0;
                // Auto-load resets the chip from the EEPROM and returns to
                // normal mode, which drivers wait for.
                if mode == 0x40 {
                    state.reset(state.eeprom.station());
                    return;
                }
                // Outside programming mode the EEPROM is deselected.
                let lines = if mode == 0x80 { value as u8 } else { 0 };
                state.eeprom.lines(lines);
            }
            0x51..0x57 => {
                // Configuration writes need the EEPROM register's unlock.
                if state.eeprom_mode & 0xc0 == 0xc0 {
                    state.config[offset as usize - 0x51] = value as u8;
                }
            }
            BASIC_CONTROL => {
                state.basic_control = merge(state.basic_control.into()) as u16 & !0x8000
            }
            ADVERTISEMENT => state.advertisement = merge(state.advertisement.into()) as u16,
            _ => {}
        }
    }
}

/// The register holding byte `offset` and its size.
fn layout(offset: u64) -> (u64, u64) {
    match offset {
        STATUS..0x34 | TX_CONFIG..0x50 => (offset & !3, 4),
        READ_POINTER..0x40 | TX_SUMMARY..0x6a | CONFIG_STATUS..0x76 => (offset & !1, 2),
        _ => (offset, 1),
    }
}

impl Rtl8139 {
    /// Moves held frames into the receive ring while it has room for them,
    /// and reports an overflow for as long as some stay behind, as the chip
    /// does for each frame a full ring turns away. A driver acknowledges
    /// received frames as it reads them and may stop before the ring is
    /// empty; with frames waiting and nothing more to announce them, it
    /// would never come back.
    fn deliver(&self, state: &mut State) {
        if state.command & RX_ENABLE == 0 || !self.link.master() {
            return;
        }
        self.fill(state);
        if !state.backlog.is_empty() {
            state.status |= RX_OVERFLOW;
        }
    }

    fn fill(&self, state: &mut State) {
        while let Some(frame) = state.backlog.front() {
            let mut data = frame.clone();
            data.resize(data.len().max(60), 0);
            data.extend(crc32(&data).to_le_bytes());
            let (size, wrap) = state.ring();
            // The header, the frame with its CRC, and alignment to a dword.
            let length = (4 + data.len() + 3) & !3;
            let read = u32::from(state.read.wrapping_add(16)) % size;
            let write = u32::from(state.write) % size;
            let free = (read + size - write - 1) % size;
            if length as u32 > free {
                return;
            }
            let destination = &data[..6];
            let mut header = 1u16;
            header |= u16::from(destination == BROADCAST) << 13;
            header |= u16::from(destination == state.mac) << 14;
            header |= u16::from(destination[0] & 1 != 0 && destination != BROADCAST) << 15;
            let mut record = header.to_le_bytes().to_vec();
            record.extend((data.len() as u16).to_le_bytes());
            record.extend(&data);
            record.resize(length, 0);
            // Without wrap the frame continues at the ring's start; with
            // it, the chip writes past the end into the spare space after
            // the ring.
            let first = if wrap {
                record.len()
            } else {
                record.len().min((size - write) as usize)
            };
            let base = u64::from(state.rx_start);
            let _ = self
                .memory
                .write_slice(&record[..first], GuestAddress(base + u64::from(write)));
            let _ = self
                .memory
                .write_slice(&record[first..], GuestAddress(base));
            state.write = ((write + length as u32) % size) as u16;
            state.status |= RX_OK;
            state.backlog.pop_front();
        }
    }
}

impl Adapter for Rtl8139 {
    /// Holds the frame until the ring has room. The chip would drop it, but
    /// a ring of 8 to 64 KiB is smaller than one burst of the user
    /// network's 64 KiB of a connection, and a sender that loses most of
    /// each burst crawls.
    fn receive(&self, frame: &[u8]) {
        let mut state = self.state.lock().unwrap();
        if state.command & RX_ENABLE == 0
            || frame.len() < 6
            || !self.plugged()
            || !state.accepts(frame)
        {
            return;
        }
        if state.backlog.len() == BACKLOG {
            state.backlog.pop_front();
            state.missed += 1;
        }
        state.backlog.push_back(frame.to_vec());
        self.deliver(&mut state);
        self.link.interrupt(state.line());
    }
}

impl Device for Rtl8139 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        read_split(offset, data, layout, |base| {
            self.read_register(&mut state, base)
        });
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        write_split(offset, data, layout, |base, value, mask| {
            self.write_register(&mut state, base, value, mask);
        });
        // The guest may have made room in the ring or enabled the receiver.
        self.deliver(&mut state);
        self.link.interrupt(state.line());
    }
}

/// The station address; the registers in the I/O and memory BARs.
impl PciDevice for Rtl8139 {
    type Options = [u8; 6];
    const IDENTITY: Identity = Identity {
        vendor: 0x10ec,
        device: 0x8139,
        revision: 0x10,
        // Ethernet controller.
        class: 0x02_00_00,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };

    fn build(context: Context, options: Self::Options) -> Result<Arc<Self>> {
        Ok(Self::new(context.dma, context.link, options))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([
            (0, Bar::Io(SIZE), Arc::clone(self) as _),
            (1, Bar::Memory32(SIZE), Arc::clone(self) as _),
        ])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Held(Arc::clone(self)))
    }
}

impl Locked for Rtl8139 {
    type Inner = State;

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn state(state: &State) -> State {
        state.clone()
    }
}

impl Snapshot for Rtl8139 {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        if state.eeprom.words.len() != 64 {
            return Err(crate::Error::State(
                "RTL8139 state has the wrong EEPROM size".into(),
            ));
        }
        let level = state.line();
        *self.state.lock().unwrap() = state;
        self.link.interrupt(level);
        Ok(())
    }
}
