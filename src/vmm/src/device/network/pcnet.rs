// SPDX-License-Identifier: Apache-2.0 AND MIT
//! AMD PCnet-PCI II (Am79C970A). Starts in 16-bit word I/O until a 32-bit write
//! to the data port switches to dword I/O. Ring counters count down from the
//! ring length as on hardware, and [`Pcnet::poll`] stands in for the transmit
//! polling timer. The chip has no link-change interrupt; a pulled cable shows
//! in the LED registers the driver polls.
//!
//! The register behavior follows QEMU's pcnet.c:
//!
//! Copyright (c) 2004 Antony T Curtis
//!
//! Permission is hereby granted, free of charge, to any person obtaining a
//! copy of this software and associated documentation files (the
//! "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to
//! permit persons to whom the Software is furnished to do so, subject to
//! the following conditions:
//!
//! The above copyright notice and this permission notice shall be included
//! in all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
//! OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
//! MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
//! IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
//! CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
//! TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
//! SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
use crate::device::{
    network::{Held, Locked, crc32},
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice},
    reply, value,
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
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock,
    atomic::{AtomicBool, Ordering},
};

const SIZE: u64 = 0x20;

const MISC_CONFIG: usize = 2;
const LINK_STATUS: usize = 4;
const BURST: usize = 18;
const STYLE: usize = 20;
const DWORD_IO: u16 = 0x0080;
const LINK_UP: u16 = 0x40;

const INIT: u16 = 0x0001;
const START: u16 = 0x0002;
const STOP: u16 = 0x0004;
const DEMAND: u16 = 0x0008;
const TX_ON: u16 = 0x0010;
const RX_ON: u16 = 0x0020;
const INTERRUPT_ENABLE: u16 = 0x0040;
const INTERRUPT: u16 = 0x0080;
const INIT_DONE: u16 = 0x0100;
const TX_INTERRUPT: u16 = 0x0200;
const RX_INTERRUPT: u16 = 0x0400;
const MISSED: u16 = 0x1000;

const OWN: u16 = 0x8000;
const ERROR: u16 = 0x4000;
const OVERFLOW: u16 = 0x1000;
const BUFFER_ERROR: u16 = 0x0400;
const START_OF_PACKET: u16 = 0x0200;
const END_OF_PACKET: u16 = 0x0100;
const PHYSICAL_MATCH: u16 = 0x0040;
const FILTER_MATCH: u16 = 0x0020;
const BROADCAST_MATCH: u16 = 0x0010;
const ADD_FCS: u16 = 0x2000;
const LATE_INTERRUPT: u16 = 0x1000;
const UNDERFLOW: u32 = 0x4000_0000;
const BUFFER: u32 = 0x8000_0000;

/// The most a frame may take in the chip's buffer, which keeps four bytes
/// for the FCS.
const FRAME: usize = 4092;

#[derive(Clone, Copy, Debug, Default)]
struct Descriptor {
    address: u32,
    length: u16,
    status: u16,
    misc: u32,
}

impl Descriptor {
    /// The buffer's size from its two's-complement byte count.
    fn size(&self) -> usize {
        4096 - usize::from(self.length & 0x0fff)
    }

    /// Whether the descriptor's fixed bits are as a driver writes them.
    fn valid(&self, receive: bool) -> bool {
        self.length & 0xf000 == 0xf000 && (!receive || self.misc & 0xf000 == 0)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    csr: Vec<u16>,
    bcr: Vec<u16>,
    rap: u16,
    prom: [u8; 16],
    rdra: u32,
    tdra: u32,
}

impl State {
    fn new(mac: [u8; 6]) -> Self {
        let mut prom = [0u8; 16];
        prom[..6].copy_from_slice(&mac);
        // The hardware ID AMD drivers expect, then "WW" and the checksum.
        prom[9] = 0x11;
        prom[14] = 0x57;
        prom[15] = 0x57;
        let checksum = prom.iter().map(|&byte| u16::from(byte)).sum::<u16>();
        prom[12..14].copy_from_slice(&checksum.to_le_bytes());
        let mut state = Self {
            csr: vec![0; 128],
            bcr: vec![0; 32],
            rap: 0,
            prom,
            rdra: 0,
            tdra: 0,
        };
        state.hard_reset();
        state
    }

    fn hard_reset(&mut self) {
        for (register, value) in [
            (0, 0x0005),
            (1, 0x0005),
            (MISC_CONFIG, 0x0002),
            (LINK_STATUS, 0x00c0),
            (5, 0x0084),
            (6, 0x0088),
            (7, 0x0090),
            (9, 0x0000),
            // Word I/O: only this reset ends dword I/O.
            (BURST, 0x9001),
            (19, 0x0002),
            (STYLE, 0x0200),
            (22, 0xff06),
        ] {
            self.bcr[register] = value;
        }
        self.soft_reset();
    }

    /// The reset that reading the reset port causes, which leaves dword I/O
    /// on, as the Am79C970A's S_RESET does.
    fn soft_reset(&mut self) {
        self.rdra = 0;
        self.tdra = 0;
        self.rap = 0;
        let address = |at: usize| u16::from_le_bytes([self.prom[at], self.prom[at + 1]]);
        let station = [address(0), address(2), address(4)];
        for (register, value) in [
            (0, 0x0004),
            (3, 0),
            (4, 0x0115),
            (5, 0),
            (6, 0),
            (8, 0),
            (9, 0),
            (10, 0),
            (11, 0),
            (12, station[0]),
            (13, station[1]),
            (14, station[2]),
            (72, 1),
            (74, 1),
            (76, 1),
            (78, 1),
            (80, 0x1410),
            (88, 0x1003),
            (89, 0x0262),
            (94, 0),
            (100, 0x0200),
            (103, 0x0105),
            (112, 0),
            (114, 0),
            (122, 0),
            (124, 0),
        ] {
            self.csr[register] = value;
        }
        self.csr[15] &= 0x21c4;
    }

    fn dword_io(&self) -> bool {
        self.bcr[BURST] & DWORD_IO != 0
    }

    fn wide(&self) -> bool {
        self.bcr[STYLE] & 0x0100 != 0
    }

    fn style(&self) -> u16 {
        self.bcr[STYLE] & 0xff
    }

    /// A descriptor address: 16-bit styles take the high byte from CSR2.
    fn physical(&self, address: u32) -> u64 {
        u64::from(if self.wide() {
            address
        } else {
            address | (u32::from(self.csr[2]) & 0xff00) << 16
        })
    }

    fn csr32(&self, low: usize) -> u32 {
        u32::from(self.csr[low]) | u32::from(self.csr[low + 1]) << 16
    }

    fn set_csr32(&mut self, low: usize, value: u32) {
        self.csr[low] = value as u16;
        self.csr[low + 1] = (value >> 16) as u16;
    }

    fn descriptor_size(&self) -> u32 {
        if self.style() != 0 { 16 } else { 8 }
    }

    /// The receive descriptor `index` places before the end of the ring.
    fn receive_address(&self, mut index: i32) -> u32 {
        let length = i32::from(self.csr[76]);
        while index < 1 {
            index += length;
        }
        self.rdra + (length - index) as u32 * self.descriptor_size()
    }

    fn update(&mut self) -> bool {
        let (csr0, csr3, csr4, csr5) = (self.csr[0], self.csr[3], self.csr[4], self.csr[5]);
        self.csr[0] &= !INTERRUPT;
        let mut level = false;
        if csr0 & !csr3 & 0x5f00 != 0
            || (csr4 >> 1) & !csr4 & 0x0115 != 0
            || (csr5 >> 1) & csr5 & 0x0048 != 0
        {
            level = csr0 & INTERRUPT_ENABLE != 0;
            self.csr[0] |= INTERRUPT;
        }
        // A user interrupt request.
        if self.csr[4] & 0x0080 != 0 && csr0 & INTERRUPT_ENABLE != 0 {
            self.csr[4] = self.csr[4] & !0x0080 | 0x0040;
            self.csr[0] |= INTERRUPT;
            level = true;
        }
        if (csr5 >> 1) & csr5 & 0x0500 != 0 {
            self.csr[0] |= INTERRUPT;
            level = true;
        }
        level
    }

    fn start(&mut self) {
        if self.csr[15] & 0x0002 == 0 {
            self.csr[0] |= TX_ON;
        }
        if self.csr[15] & 0x0001 == 0 {
            self.csr[0] |= RX_ON;
        }
        self.csr[0] = self.csr[0] & !STOP | START;
    }

    fn stop(&mut self) {
        self.csr[0] = self.csr[0] & !0xffeb | 0x0014;
        self.csr[4] &= !0x02c2;
        self.csr[5] &= !0x0011;
    }

    fn write_bcr(&mut self, register: u16, mut value: u16) {
        let register = usize::from(register & 127);
        match register {
            STYLE => {
                // The style changes only while stopped or suspended.
                if self.csr[0] & STOP == 0 && self.csr[5] & 0x0001 == 0 {
                    return;
                }
                value &= !0x0300;
                value |= match value & 0xff {
                    0 => 0x0200,
                    1 => 0x0100,
                    2 | 3 => 0x0300,
                    _ => {
                        value = 0;
                        0x0200
                    }
                };
            }
            MISC_CONFIG | LINK_STATUS | 5..=7 | 9 | BURST | 19 | 22 => {}
            _ => return,
        }
        self.bcr[register] = value;
    }

    fn read_bcr(&self, register: u16, plugged: bool) -> u16 {
        let register = usize::from(register & 127);
        match register {
            LINK_STATUS | 5..=7 => {
                let value = self.bcr[register] & !0x8000;
                value
                    | if plugged && value & 0x017f & LINK_UP != 0 {
                        0x8000
                    } else {
                        0
                    }
            }
            _ => self.bcr.get(register).copied().unwrap_or(0),
        }
    }
}

pub struct Pcnet {
    memory: Dma,
    link: Arc<Link>,
    backend: OnceLock<Arc<dyn Backend>>,
    plugged: AtomicBool,
    state: Mutex<State>,
}

impl Pcnet {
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

    pub fn plug(&self, plugged: bool) {
        self.plugged.store(plugged, Ordering::Release);
    }

    fn plugged(&self) -> bool {
        self.plugged.load(Ordering::Acquire)
    }

    /// Transmits what the driver queued without asking, as the chip's
    /// polling timer does.
    pub fn poll(&self) {
        let mut state = self.state.lock().unwrap();
        if state.csr[0] & DEMAND != 0 {
            self.transmit(&mut state);
        }
        if state.csr[0] & STOP == 0 && state.csr[5] & 0x0001 == 0 && state.csr[4] & 0x1000 == 0 {
            self.poll_rings(&mut state);
        }
        let level = state.update();
        self.link.interrupt(level);
    }

    fn load(&self, state: &State, address: u64) -> Descriptor {
        if !state.wide() {
            let words: [u16; 4] = self
                .memory
                .read_obj(GuestAddress(address))
                .unwrap_or([0; 4]);
            let base = u32::from(words[0]) | u32::from(words[1]) << 16;
            return Descriptor {
                address: base & 0x00ff_ffff,
                length: words[2],
                status: (base >> 16) as u16 & 0xff00,
                misc: u32::from(words[3]) << 16,
            };
        }
        let words: [u32; 4] = self
            .memory
            .read_obj(GuestAddress(address))
            .unwrap_or([0; 4]);
        let (mut base, mut misc) = (words[0], words[2]);
        if state.style() == 3 {
            (base, misc) = (misc, base);
        }
        Descriptor {
            address: base,
            length: words[1] as u16,
            status: (words[1] >> 16) as u16,
            misc,
        }
    }

    /// In 16-bit style, a receive descriptor keeps its message count in the last word.
    fn store(&self, state: &State, address: u64, descriptor: &Descriptor, receive: bool) {
        if !state.wide() {
            let base =
                descriptor.address & 0x00ff_ffff | u32::from(descriptor.status & 0xff00) << 16;
            let last = if receive {
                descriptor.misc as u16
            } else {
                (descriptor.misc >> 16) as u16
            };
            let words = [base as u16, (base >> 16) as u16, descriptor.length, last];
            let _ = self.memory.write_obj(words, GuestAddress(address));
            return;
        }
        let (mut base, mut misc) = (descriptor.address, descriptor.misc);
        if state.style() == 3 {
            (base, misc) = (misc, base);
        }
        let words = [
            base,
            u32::from(descriptor.length) | u32::from(descriptor.status) << 16,
            misc,
            0,
        ];
        let _ = self.memory.write_obj(words, GuestAddress(address));
    }

    /// The receive descriptor in a 16-bit ring keeps its message count in
    /// its last word; loading puts it where the 32-bit styles have it.
    fn load_receive(&self, state: &State, address: u64) -> Descriptor {
        let mut descriptor = self.load(state, address);
        if !state.wide() {
            descriptor.misc >>= 16;
        }
        descriptor
    }

    fn init(&self, state: &mut State) {
        let block = state.physical(state.csr32(1));
        let (mode, rlen, tlen, ladrf, padr, rdra, tdra);
        if state.wide() {
            let bytes: [u8; 28] = self.memory.read_obj(GuestAddress(block)).unwrap_or([0; 28]);
            let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            let dword = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            mode = word(0);
            rlen = bytes[2] >> 4;
            tlen = bytes[3] >> 4;
            padr = [word(4), word(6), word(8)];
            ladrf = [word(12), word(14), word(16), word(18)];
            rdra = dword(20);
            tdra = dword(24);
        } else {
            let bytes: [u8; 24] = self.memory.read_obj(GuestAddress(block)).unwrap_or([0; 24]);
            let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            let dword = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            mode = word(0);
            padr = [word(2), word(4), word(6)];
            ladrf = [word(8), word(10), word(12), word(14)];
            rlen = (dword(16) >> 29) as u8;
            tlen = (dword(20) >> 29) as u8;
            rdra = dword(16) & 0x00ff_ffff;
            tdra = dword(20) & 0x00ff_ffff;
        }
        let ring = |length: u8| if length < 9 { 1u16 << length } else { 512 };
        state.csr[76] = ring(rlen);
        state.csr[78] = ring(tlen);
        state.csr[6] = u16::from(tlen) << 12 | u16::from(rlen) << 8;
        state.csr[15] = mode;
        state.csr[8..12].copy_from_slice(&ladrf);
        state.csr[12..15].copy_from_slice(&padr);
        state.rdra = state.physical(rdra) as u32;
        state.tdra = state.physical(tdra) as u32;
        state.csr[72] = state.csr[76];
        state.csr[74] = state.csr[78];
        state.csr[0] = state.csr[0] & !STOP | INIT_DONE | INIT;
    }

    fn poll_receive(&self, state: &mut State) {
        state.set_csr32(28, 0);
        if state.rdra != 0 {
            let counter = i32::from(state.csr[72]);
            let current = state.receive_address(counter);
            let valid = |address: u32| {
                self.load_receive(state, state.physical(address))
                    .valid(true)
            };
            if valid(current) {
                let next = state.receive_address(counter - 1);
                let after = state.receive_address(counter - 2);
                let next = if valid(next) && next != current {
                    next
                } else {
                    0
                };
                let after = if valid(after) && after != current {
                    after
                } else {
                    0
                };
                state.set_csr32(28, current);
                state.set_csr32(26, next);
                state.set_csr32(36, after);
            }
        }
        for (address, count, status) in [(28, 40, 41), (26, 44, 45)] {
            let at = state.csr32(address);
            let descriptor = if at != 0 {
                self.load_receive(state, state.physical(at))
            } else {
                Descriptor::default()
            };
            state.csr[count] = descriptor.length & 0x0fff;
            state.csr[status] = descriptor.status;
        }
    }

    fn poll_transmit(&self, state: &mut State) -> bool {
        state.set_csr32(34, 0);
        if state.tdra != 0 {
            let index = u32::from(state.csr[78] - state.csr[74]);
            let current = state.tdra + index * state.descriptor_size();
            if self.load(state, state.physical(current)).valid(false) {
                if state.csr32(34) != current {
                    state.csr[60] = state.csr[34];
                    state.csr[61] = state.csr[35];
                    state.csr[62] = state.csr[42];
                    state.csr[63] = state.csr[43];
                }
                state.set_csr32(34, current);
            }
        }
        let at = state.csr32(34);
        let descriptor = if at != 0 {
            self.load(state, state.physical(at))
        } else {
            Descriptor::default()
        };
        state.csr[42] = descriptor.length & 0x0fff;
        state.csr[43] = descriptor.status;
        state.csr[43] & OWN != 0
    }

    fn poll_rings(&self, state: &mut State) {
        if state.csr[0] & RX_ON != 0 {
            self.poll_receive(state);
        }
        if state.csr[0] & DEMAND != 0
            || state.csr[0] & TX_ON != 0 && state.csr[4] & 0x1000 == 0 && self.poll_transmit(state)
        {
            self.transmit(state);
        }
    }

    fn transmit(&self, state: &mut State) {
        if state.csr[0] & TX_ON == 0 {
            state.csr[0] &= !DEMAND;
            return;
        }
        let mut frame: Option<Vec<u8>> = None;
        let mut first = 0;
        for _ in 0..state.csr[78] {
            if !self.poll_transmit(state) {
                // A frame whose end the driver has not handed over yet.
                if frame.is_some() {
                    let mut descriptor = self.load(state, first);
                    descriptor.misc |= BUFFER | UNDERFLOW;
                    descriptor.status = descriptor.status & !OWN | ERROR;
                    self.store(state, first, &descriptor, false);
                    state.csr[0] |= TX_INTERRUPT;
                    if state.csr[3] & 0x0040 == 0 {
                        state.csr[0] &= !TX_ON;
                    }
                }
                break;
            }
            let at = state.physical(state.csr32(34));
            let mut descriptor = self.load(state, at);
            if descriptor.status & START_OF_PACKET != 0 {
                frame = Some(Vec::new());
                first = at;
            }
            if let Some(data) = &mut frame {
                let size = descriptor.size();
                if data.len() + size > FRAME {
                    frame = None;
                } else {
                    let start = data.len();
                    data.resize(start + size, 0);
                    let address = GuestAddress(state.physical(descriptor.address));
                    let _ = self.memory.read_slice(&mut data[start..], address);
                    if descriptor.status & END_OF_PACKET != 0 {
                        let data = frame.take().unwrap();
                        let add_fcs = descriptor.status & ADD_FCS != 0;
                        self.send(state, data, add_fcs);
                        state.csr[0] &= !DEMAND;
                        state.csr[4] |= 0x0004;
                    }
                }
            }
            descriptor.status &= !OWN;
            self.store(state, at, &descriptor, false);
            if state.csr[5] & 0x8000 == 0
                || state.csr[5] & 0x4000 != 0 && descriptor.status & LATE_INTERRUPT != 0
            {
                state.csr[0] |= TX_INTERRUPT;
            }
            state.csr[74] = if state.csr[74] <= 1 {
                state.csr[78]
            } else {
                state.csr[74] - 1
            };
        }
    }

    fn send(&self, state: &mut State, data: Vec<u8>, add_fcs: bool) {
        if state.csr[15] & 0x0004 != 0 {
            let mut data = data;
            if add_fcs || state.csr[15] & 0x0008 == 0 {
                data.extend(crc32(&data).to_le_bytes());
            }
            self.deliver(state, &data);
        } else if let Some(backend) = self.backend.get().filter(|_| self.plugged()) {
            backend.send(data);
        }
    }

    /// Places a frame that already carries its FCS in the receive ring.
    fn deliver(&self, state: &mut State, data: &[u8]) {
        // A frame the driver loops back may be too short to address anyone.
        let Some(destination) = data.get(..6) else {
            return;
        };
        let csr15 = state.csr[15];
        let promiscuous = csr15 & 0x8000 != 0;
        let station: Vec<u8> = state.csr[12..15]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        let physical = csr15 & 0x2000 == 0 && destination == station;
        let broadcast = csr15 & 0x4000 == 0 && destination == BROADCAST;
        let filter = destination[0] & 1 != 0 && state.csr[8..12].iter().any(|&word| word != 0) && {
            // The logical address filter hashes with the frame check's CRC.
            let index = crc32(destination) >> 26;
            state.csr[8 + (index >> 4) as usize] >> (index & 15) & 1 != 0
        };
        if !(promiscuous || physical || broadcast || filter) {
            return;
        }
        self.poll_receive(state);
        if state.csr[41] & OWN == 0 && state.rdra != 0 {
            let mut counter = i32::from(state.csr[72]) - 1;
            for _ in 1..state.csr[76] {
                if counter <= 1 {
                    counter = i32::from(state.csr[76]);
                }
                let at = state.physical(state.receive_address(counter));
                if self.load_receive(state, at).status & OWN != 0 {
                    state.csr[72] = counter as u16;
                    self.poll_receive(state);
                    break;
                }
                counter -= 1;
            }
        }
        if state.csr[41] & OWN == 0 {
            state.csr[0] |= MISSED;
            state.csr[112] = state.csr[112].wrapping_add(1);
            return;
        }
        let mut remaining = data;
        let mut used = 0;
        let mut current = state.csr32(28);
        for next in [None, Some(26), Some(36)] {
            if let Some(register) = next {
                let address = state.csr32(register);
                if remaining.is_empty() || address == 0 {
                    break;
                }
                if self.load_receive(state, state.physical(address)).status & OWN == 0 {
                    break;
                }
                current = address;
            }
            let at = state.physical(current);
            let mut descriptor = self.load_receive(state, at);
            if next.is_none() {
                descriptor.status |= START_OF_PACKET;
            }
            let count = descriptor.size().min(remaining.len());
            let _ = self.memory.write_slice(
                &remaining[..count],
                GuestAddress(state.physical(descriptor.address)),
            );
            remaining = &remaining[count..];
            descriptor.status &= !OWN;
            self.store(state, at, &descriptor, true);
            used += 1;
        }
        let at = state.physical(current);
        let mut descriptor = self.load_receive(state, at);
        if remaining.is_empty() {
            descriptor.misc = descriptor.misc & !0x0fff | data.len() as u32 & 0x0fff;
            descriptor.status |= END_OF_PACKET;
            for (matched, bit) in [
                (physical, PHYSICAL_MATCH),
                (filter, FILTER_MATCH),
                (broadcast, BROADCAST_MATCH),
            ] {
                if !promiscuous && matched {
                    descriptor.status |= bit;
                }
            }
        } else {
            descriptor.status |= OVERFLOW | BUFFER_ERROR | ERROR;
        }
        self.store(state, at, &descriptor, true);
        state.csr[0] |= RX_INTERRUPT;
        for _ in 0..used {
            state.csr[72] = if state.csr[72] <= 1 {
                state.csr[76]
            } else {
                state.csr[72] - 1
            };
        }
        self.poll_receive(state);
    }

    fn write_csr(&self, state: &mut State, register: u16, value: u16) {
        let mut value = value;
        match register {
            0 => {
                // Writing ones clears the interrupt flags.
                state.csr[0] &= !(value & 0x7f00);
                state.csr[0] =
                    state.csr[0] & !INTERRUPT_ENABLE | value & (INTERRUPT_ENABLE | DEMAND);
                value = value & 0x007f | state.csr[0] & 0x7f00;
                if value & 7 == 7 {
                    value &= !3;
                }
                if state.csr[0] & STOP == 0 && value & STOP != 0 {
                    state.stop();
                }
                if state.csr[0] & INIT == 0 && value & INIT != 0 {
                    self.init(state);
                }
                if state.csr[0] & START == 0 && value & START != 0 {
                    state.start();
                }
                if state.csr[0] & DEMAND != 0 {
                    self.transmit(state);
                }
                return;
            }
            // Status bits in CSR4 and CSR5 clear when written with ones.
            4 => {
                state.csr[4] &= !(value & 0x026a);
                value = value & !0x026a | state.csr[4] & 0x026a;
            }
            5 => {
                state.csr[5] &= !(value & 0x0a90);
                value = value & !0x0a90 | state.csr[5] & 0x0a90;
            }
            1..=15 | 18..=47 | 72 | 74 => {}
            76 | 78 => value = if value > 0 { value } else { 512 },
            112 if state.csr[0] & STOP != 0 || state.csr[5] & 0x0001 != 0 => {}
            16 => return self.write_csr(state, 1, value),
            17 => return self.write_csr(state, 2, value),
            58 => state.write_bcr(STYLE as u16, value),
            _ => return,
        }
        state.csr[usize::from(register)] = value;
    }

    fn read_csr(&self, state: &mut State, register: u16) -> u32 {
        match register {
            0 => {
                state.update();
                let value = state.csr[0];
                u32::from(value | if value & 0x7800 != 0 { 0x8000 } else { 0 })
            }
            16 => self.read_csr(state, 1),
            17 => self.read_csr(state, 2),
            58 => state.read_bcr(STYLE as u16, self.plugged()).into(),
            88 => state.csr32(88),
            _ => state
                .csr
                .get(usize::from(register))
                .copied()
                .unwrap_or(0)
                .into(),
        }
    }

    fn port(&self, state: &mut State, offset: u64, dword: bool, write: Option<u32>) -> u32 {
        let dword_io = state.dword_io();
        if dword != dword_io {
            // The first 32-bit write to the data port switches to dword I/O.
            if dword && !dword_io && offset == 0x10 && write.is_some() {
                let burst = state.read_bcr(BURST as u16, self.plugged());
                state.write_bcr(BURST as u16, burst | DWORD_IO);
            }
            return !0;
        }
        let (address, reset, bus) = if dword_io {
            (0x14, 0x18, 0x1c)
        } else {
            (0x12, 0x14, 0x16)
        };
        match (offset, write) {
            (0x10, Some(value)) => self.write_csr(state, state.rap, value as u16),
            (0x10, None) => return self.read_csr(state, state.rap),
            (offset, Some(value)) if offset == address => state.rap = value as u16 & 0x7f,
            (offset, None) if offset == address => return state.rap.into(),
            (offset, None) if offset == reset => {
                state.soft_reset();
                return 0;
            }
            (offset, Some(value)) if offset == bus => state.write_bcr(state.rap, value as u16),
            (offset, None) if offset == bus => {
                return state.read_bcr(state.rap, self.plugged()).into();
            }
            _ => {}
        }
        0
    }

    fn access(&self, offset: u64, len: usize, write: Option<u32>) -> u32 {
        let mut state = self.state.lock().unwrap();
        let offset = offset % SIZE;
        let dword_io = state.dword_io();
        let result = if offset < 0x10 {
            let allowed = match len {
                1 => !dword_io,
                2 => !dword_io && offset.is_multiple_of(2),
                4 => dword_io && offset.is_multiple_of(4),
                _ => false,
            };
            let at = offset as usize;
            match write {
                _ if !allowed => !0,
                Some(value) => {
                    if state.bcr[MISC_CONFIG] & 0x0100 != 0 {
                        for (index, byte) in value.to_le_bytes()[..len].iter().enumerate() {
                            state.prom[(at + index) & 15] = *byte;
                        }
                    }
                    0
                }
                None => (0..len).fold(0, |value, index| {
                    value | u32::from(state.prom[(at + index) & 15]) << (8 * index)
                }),
            }
        } else if len == 2 || len == 4 {
            // The chip's polling timer also runs on every register access.
            if state.csr[0] & DEMAND != 0 {
                self.transmit(&mut state);
            }
            self.port(&mut state, offset, len == 4, write)
        } else {
            !0
        };
        let level = state.update();
        self.link.interrupt(level);
        result
    }
}

impl Adapter for Pcnet {
    fn receive(&self, frame: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let csr = (state.csr[15], state.csr[0], state.csr[5]);
        // Disabled, stopped, suspended or looped back.
        if csr.0 & 0x0001 != 0
            || csr.1 & STOP != 0
            || csr.2 & 0x0001 != 0
            || csr.0 & 0x0004 != 0
            || frame.len() < 6
            || !self.plugged()
        {
            return;
        }
        if !self.link.master() {
            return;
        }
        let mut data = frame[..frame.len().min(FRAME)].to_vec();
        data.resize(data.len().max(60), 0);
        // The FCS position, which the driver does not check.
        data.extend([0; 4]);
        self.deliver(&mut state, &data);
        self.poll_rings(&mut state);
        let level = state.update();
        self.link.interrupt(level);
    }
}

impl Device for Pcnet {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let value = self.access(offset, data.len(), None);
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.access(offset, data.len(), Some(value(data) as u32));
    }
}

impl PciDevice for Pcnet {
    type Options = [u8; 6];
    const IDENTITY: Identity = Identity {
        vendor: 0x1022,
        device: 0x2000,
        revision: 0x10,
        class: 0x02_00_00,
        subsystem_vendor: 0,
        subsystem: 0,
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

impl Locked for Pcnet {
    type Inner = State;

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn state(state: &State) -> State {
        state.clone()
    }
}

impl Snapshot for Pcnet {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, mut state: State) -> Result<()> {
        if state.csr.len() != 128 || state.bcr.len() != 32 {
            return Err(crate::Error::State(
                "PCnet state has the wrong register counts".into(),
            ));
        }
        let level = state.update();
        *self.state.lock().unwrap() = state;
        self.link.interrupt(level);
        Ok(())
    }
}
