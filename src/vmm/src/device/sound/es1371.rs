use crate::device::{
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice},
    reply,
    sound::ac97::codec::Codec,
    value,
};
use crate::{
    Error, Result,
    bus::Device,
    clock::Clock,
    host::audio::{Format, Pace, Ring, Voice},
    memory::GuestAddress,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

const SIZE: u64 = 0x100;

const CONTROL: u64 = 0x00;
const STATUS: u64 = 0x04;
const MEMORY_PAGE: u64 = 0x0c;
const SAMPLE_RATE: u64 = 0x10;
const CODEC: u64 = 0x14;
const LEGACY: u64 = 0x18;
const SERIAL: u64 = 0x20;
const COUNTS: u64 = 0x24;
/// Frame address and size registers, by memory page and offset.
const FRAMES: [u64; 3] = [0xc30, 0xc38, 0xd30];

const INTERRUPT: u32 = 1 << 31;
const STATUS_BITS: [u32; 3] = [1 << 2, 1 << 1, 1 << 0];
const ENABLES: [u32; 3] = [1 << 6, 1 << 5, 1 << 4];
const SRC_WRITE: u32 = 1 << 24;
const SRC_DISABLE: u32 = 1 << 22;
const CODEC_READ: u32 = 1 << 23;
const CODEC_READY: u32 = 1 << 31;

fn format_bits(sctl: u32, channel: usize) -> u32 {
    sctl >> (2 * channel) & 3
}

fn interrupt_enable(channel: usize) -> u32 {
    1 << (8 + channel)
}

fn pause(channel: usize) -> u32 {
    1 << (11 + channel)
}

fn stop_mode(channel: usize) -> u32 {
    1 << (13 + channel)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Channel {
    /// The current count above the programmed count less one, in frames.
    count: u32,
    address: u32,
    /// The current dword above the buffer size less one, in dwords.
    frames: u32,
    /// Bytes already taken from the current dword.
    leftover: u32,
    halted: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    control: u32,
    status: u32,
    page: u32,
    sctl: u32,
    src_control: u32,
    src_ram: Vec<u16>,
    codec_control: u32,
    codec: Codec,
    channels: [Channel; 3],
}

impl Default for State {
    fn default() -> Self {
        Self {
            control: 1,
            status: 0,
            page: 0,
            sctl: 0,
            src_control: 0,
            src_ram: vec![0; 128],
            codec_control: 0,
            codec: Codec::new(false),
            channels: Default::default(),
        }
    }
}

impl State {
    fn write_codec(&mut self, value: u32) {
        let register = (value >> 16 & 0x7e) as usize;
        self.codec_control = if value & CODEC_READ != 0 {
            CODEC_READY | (register as u32) << 16 | u32::from(self.codec.read(register))
        } else {
            self.codec.write(register, value as u16);
            0
        };
    }

    fn rate(&self, channel: usize) -> Option<u32> {
        let base = 0x70 + 4 * channel;
        let frequency = u64::from(self.src_ram[base + 1] & 0xfc00) << 5
            | u64::from(self.src_ram[base + 3] & 0x7fff);
        let rate = (frequency * 3000 + 16384) >> 15;
        (4000..=48000).contains(&rate).then_some(rate as u32)
    }

    fn playing(&self, channel: usize) -> Option<Format> {
        let disabled = SRC_DISABLE | 1 << (21 - channel);
        let on = self.control & ENABLES[channel] != 0
            && self.sctl & pause(channel) == 0
            && self.src_control & disabled == 0
            && !self.channels[channel].halted;
        let bits = format_bits(self.sctl, channel);
        on.then_some(())?;
        Some(Format {
            rate: self.rate(channel)?,
            stereo: bits & 1 != 0,
            wide: bits & 2 != 0,
        })
    }

    fn line(&mut self) -> bool {
        let level = self.status & STATUS_BITS.iter().fold(0, |all, bit| all | bit) != 0;
        self.status = self.status & !INTERRUPT | if level { INTERRUPT } else { 0 };
        level
    }

    fn register(&self, offset: u64) -> u64 {
        match offset {
            0x30..0x40 => u64::from(self.page) << 8 | offset,
            _ => offset,
        }
    }

    fn read(&self, offset: u64) -> u32 {
        match self.register(offset) {
            CONTROL => self.control,
            STATUS => self.status,
            MEMORY_PAGE => self.page,
            SAMPLE_RATE => {
                self.src_control | u32::from(self.src_ram[(self.src_control >> 25) as usize])
            }
            CODEC => self.codec_control,
            // Legacy ISA decoding is off.
            LEGACY => 0,
            SERIAL => self.sctl,
            offset @ (COUNTS | 0x28 | 0x2c) => self.channels[(offset - COUNTS) as usize / 4].count,
            offset => FRAMES
                .iter()
                .enumerate()
                .find_map(|(channel, &base)| {
                    let channel = &self.channels[channel];
                    match offset.checked_sub(base) {
                        Some(0) => Some(channel.address),
                        Some(4) => Some(channel.frames),
                        _ => None,
                    }
                })
                .unwrap_or(!0),
        }
    }

    fn write(&mut self, offset: u64, value: u32) {
        match self.register(offset) {
            CONTROL => {
                for (channel, enable) in ENABLES.iter().enumerate() {
                    if value & enable == 0 {
                        self.channels[channel].halted = false;
                    }
                }
                self.control = value;
            }
            MEMORY_PAGE => self.page = value & 0xf,
            SAMPLE_RATE => {
                self.src_control = value & 0xfe7f_0000;
                if value & SRC_WRITE != 0 {
                    self.src_ram[(value >> 25) as usize] = value as u16;
                }
            }
            CODEC => self.write_codec(value),
            SERIAL => {
                // Clearing an interrupt enable acknowledges its interrupt.
                for (channel, bit) in STATUS_BITS.iter().enumerate() {
                    if value & interrupt_enable(channel) == 0 {
                        self.status &= !bit;
                    }
                }
                self.sctl = value;
            }
            offset @ (COUNTS | 0x28 | 0x2c) => {
                let channel = &mut self.channels[(offset - COUNTS) as usize / 4];
                channel.count = value << 16 | value & 0xffff;
                channel.halted = false;
            }
            offset => {
                for (channel, &base) in FRAMES.iter().enumerate() {
                    let channel = &mut self.channels[channel];
                    match offset.checked_sub(base) {
                        Some(0) => channel.address = value,
                        Some(4) => {
                            channel.frames = value;
                            channel.leftover = 0;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

struct Inner {
    saved: State,
    voices: [Option<Voice>; 2],
    pace: [Pace; 2],
}

pub struct Es1371 {
    memory: Dma,
    link: Arc<Link>,
    clock: Arc<Clock>,
    rings: [Arc<Ring>; 2],
    inner: Mutex<Inner>,
}

impl Es1371 {
    fn new(memory: Dma, link: Arc<Link>, clock: Arc<Clock>) -> Arc<Self> {
        Arc::new(Self {
            memory,
            link,
            clock,
            rings: Default::default(),
            inner: Mutex::new(Inner {
                saved: State::default(),
                voices: Default::default(),
                pace: Default::default(),
            }),
        })
    }

    pub fn outputs(&self) -> [Arc<Ring>; 2] {
        self.rings.clone()
    }

    pub fn advance(&self) {
        let now = self.clock.nanoseconds();
        let mut inner = self.inner.lock().unwrap();
        let Inner {
            saved,
            voices,
            pace,
        } = &mut *inner;
        for channel in 0..2 {
            let Some(format) = saved.playing(channel) else {
                pace[channel].stop();
                voices[channel] = None;
                continue;
            };
            let voice = Voice::in_slot(&mut voices[channel], format);
            voice.set_gain(saved.codec.gain());
            let frames = pace[channel].due(now, format.rate);
            if self.link.master() {
                self.play(
                    saved,
                    channel,
                    voice,
                    frames as usize * format.frame_bytes(),
                );
            }
        }
        let level = saved.line();
        self.link.interrupt(level);
    }

    fn play(&self, saved: &mut State, index: usize, voice: &mut Voice, mut bytes: usize) {
        let frame = voice.format().frame_bytes();
        let mut buffer = [0u8; 4096];
        while bytes > 0 {
            let channel = &mut saved.channels[index];
            let (size, current) = (channel.frames & 0xffff, channel.frames >> 16);
            if current > size {
                return;
            }
            let left = ((size - current + 1) * 4 - channel.leftover) as usize;
            let counted = ((channel.count >> 16) as usize + 1) * frame;
            let chunk = bytes
                .min(left)
                .min(counted)
                .min(buffer.len() / frame * frame);
            let address = u64::from(channel.address) + u64::from(current * 4 + channel.leftover);
            if chunk == 0
                || self
                    .memory
                    .read_slice(&mut buffer[..chunk], GuestAddress(address))
                    .is_err()
            {
                return;
            }
            voice.play(&buffer[..chunk], &self.rings[index]);
            bytes -= chunk;
            let consumed = channel.leftover as usize + chunk;
            let current = current + (consumed / 4) as u32;
            channel.leftover = (consumed % 4) as u32;
            channel.frames = size | if current <= size { current << 16 } else { 0 };
            if chunk < counted {
                channel.count =
                    channel.count & 0xffff | (((counted - chunk) / frame - 1) as u32) << 16;
                continue;
            }
            channel.count = channel.count & 0xffff | channel.count << 16;
            if saved.sctl & interrupt_enable(index) != 0 {
                saved.status |= STATUS_BITS[index];
            }
            if saved.sctl & stop_mode(index) != 0 {
                saved.channels[index].halted = true;
                return;
            }
        }
    }
}

impl Device for Es1371 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let value = self.inner.lock().unwrap().saved.read(offset);
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut inner = self.inner.lock().unwrap();
        inner.saved.write(offset, value(data) as u32);
        let level = inner.saved.line();
        self.link.interrupt(level);
    }
}

impl PciDevice for Es1371 {
    type Options = ();
    const IDENTITY: Identity = Identity {
        vendor: 0x1274,
        device: 0x1371,
        revision: 0x09,
        class: 0x04_01_00,
        subsystem_vendor: 0x4942,
        subsystem: 0x4c4c,
    };

    fn build(context: Context, _: ()) -> Result<Arc<Self>> {
        Ok(Self::new(context.dma, context.link, context.clock))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(0, Bar::Io(SIZE), Arc::clone(self) as _)])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

impl Snapshot for Es1371 {
    type State = State;

    fn save(&self) -> State {
        self.inner.lock().unwrap().saved.clone()
    }

    fn restore(&self, mut state: State) -> Result<()> {
        if state.src_ram.len() != 128 || !state.codec.valid() {
            return Err(Error::State("ES1371 state has the wrong RAM sizes".into()));
        }
        let mut inner = self.inner.lock().unwrap();
        let level = state.line();
        *inner = Inner {
            saved: state,
            voices: Default::default(),
            pace: Default::default(),
        };
        self.link.interrupt(level);
        Ok(())
    }
}
