//! Intel HD Audio (ICH6) controller. Reading a stream position or the wall
//! clock advances all streams to the current virtual time first, so positions
//! and wall clock always agree.
pub mod codec;

use crate::device::{
    Wake,
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice},
    read_split, write_split,
};
use crate::{
    Result,
    bus::Device,
    clock::Clock,
    host::audio::{Format, Microphone, Pace, Pickup, Ring, Voice},
    memory::GuestAddress,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// The memory BAR; registers repeat in its upper half.
const SIZE: u64 = 0x4000;

const INPUTS: usize = 4;
const STREAMS: usize = 8;
/// Four output and four input streams, 64-bit addressing.
const CAPABILITIES: u32 = 0x4401;
/// CORB and RIRB: 256 entries, the only size offered.
const RING_SIZE: u8 = 0x42;
const ENTRIES: u16 = 256;

const GCTL_RESET: u32 = 1 << 0;
const GIE: u32 = 1 << 31;
const CIE: u32 = 1 << 30;
const CORB_RUN: u8 = 1 << 1;
const CORB_MEMORY_ERROR: u8 = 1 << 0;
const RP_RESET: u16 = 1 << 15;
const RIRB_INTERRUPT: u8 = 1 << 0;
const RIRB_DMA: u8 = 1 << 1;
const RIRB_OVERRUN_INTERRUPT: u8 = 1 << 2;
const RIRB_OVERRUN: u8 = 1 << 2;
const IMMEDIATE_BUSY: u16 = 1 << 0;
const IMMEDIATE_VALID: u16 = 1 << 1;

const STREAM_RESET: u32 = 1 << 0;
const STREAM_RUN: u32 = 1 << 1;
/// Interrupt on completion, FIFO error and descriptor error enables.
const STREAM_ENABLES: u32 = 0b111 << 2;
const COMPLETION: u8 = 1 << 2;
const DESCRIPTOR_ERROR: u8 = 1 << 4;
const FIFO_READY: u8 = 1 << 5;
/// The output FIFO size the descriptors report, in bytes less one.
const FIFO_SIZE: u16 = 0xff;

/// A stream format register as a host format and the bytes of one frame in
/// guest memory; the format is `None` when the host cannot play it.
fn format(register: u16) -> (Option<Format>, usize, u32) {
    let base = if register & 1 << 14 != 0 {
        44_100
    } else {
        48_000
    };
    let multiple = u32::from(register >> 11 & 7) + 1;
    let divisor = u32::from(register >> 8 & 7) + 1;
    let rate = base * multiple / divisor;
    let channels = usize::from(register & 0xf) + 1;
    let (bytes, wide) = match register >> 4 & 7 {
        0 => (1, false),
        1 => (2, true),
        _ => (4, false),
    };
    let playable = channels <= 2 && bytes <= 2;
    let host = playable.then_some(Format {
        rate,
        stereo: channels == 2,
        wide,
    });
    (host, channels * bytes, rate)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Stream {
    control: u32,
    status: u8,
    position: u32,
    length: u32,
    last: u16,
    watermark: u16,
    format: u16,
    list: u64,
    entry: u16,
    offset: u32,
}

impl Stream {
    fn running(&self) -> bool {
        self.control & (STREAM_RUN | STREAM_RESET) == STREAM_RUN
    }

    fn interrupt(&self) -> bool {
        let enables = (self.control & STREAM_ENABLES) as u8;
        self.status & enables != 0
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct State {
    control: u32,
    wake: u16,
    codecs: u16,
    interrupts: u32,
    sync: u32,
    corb: u64,
    corb_write: u16,
    corb_read: u16,
    corb_reset: bool,
    corb_control: u8,
    corb_status: u8,
    rirb: u64,
    rirb_write: u16,
    rirb_count: u16,
    rirb_control: u8,
    rirb_status: u8,
    responses: u16,
    immediate: u32,
    immediate_response: u32,
    immediate_status: u16,
    positions: u64,
    streams: [Stream; STREAMS],
    codec: codec::State,
}

impl State {
    fn reset(&mut self) {
        // The codec keeps its state across a link reset.
        let codec = std::mem::take(&mut self.codec);
        *self = Self {
            codec,
            ..Self::default()
        };
    }

    fn controller_interrupt(&self) -> bool {
        self.rirb_status & RIRB_INTERRUPT != 0 && self.rirb_control & RIRB_INTERRUPT != 0
            || self.rirb_status & RIRB_OVERRUN != 0
                && self.rirb_control & RIRB_OVERRUN_INTERRUPT != 0
            || self.corb_status & CORB_MEMORY_ERROR != 0
                && self.corb_control & CORB_MEMORY_ERROR != 0
            || self.codecs & self.wake != 0
    }

    fn interrupt_status(&self) -> u32 {
        let streams = self
            .streams
            .iter()
            .enumerate()
            .fold(0, |bits, (index, stream)| {
                bits | u32::from(stream.interrupt()) << index
            });
        let controller = if self.controller_interrupt() { CIE } else { 0 };
        let any = streams | controller;
        any | if any != 0 { GIE } else { 0 }
    }

    fn line(&self) -> bool {
        let enabled = self.interrupts;
        enabled & GIE != 0 && self.interrupt_status() & enabled & !GIE != 0
    }
}

#[derive(Default)]
struct Inner {
    saved: State,
    voices: [Option<Voice>; STREAMS],
    pickups: [Option<Pickup>; INPUTS],
    pace: [Pace; STREAMS],
}

enum Data<'a> {
    Play(Option<&'a mut Voice>),
    Record(&'a [u8]),
}

pub struct Hda {
    memory: Dma,
    link: Arc<Link>,
    clock: Arc<Clock>,
    ring: Arc<Ring>,
    microphone: Option<Arc<Microphone>>,
    inner: Mutex<Inner>,
    wake: Wake,
}

impl Hda {
    fn new(
        memory: Dma,
        link: Arc<Link>,
        clock: Arc<Clock>,
        microphone: Option<Arc<Microphone>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            memory,
            link,
            clock,
            ring: Arc::default(),
            microphone,
            inner: Mutex::default(),
            wake: Wake::default(),
        })
    }

    pub fn wake(&self) -> &Wake {
        &self.wake
    }

    pub fn output(&self) -> Arc<Ring> {
        Arc::clone(&self.ring)
    }

    pub fn advance(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let running = self.sync(&mut inner);
        self.link.interrupt(inner.saved.line());
        running
    }

    fn sync(&self, inner: &mut Inner) -> bool {
        let now = self.clock.nanoseconds();
        let Inner {
            saved,
            voices,
            pickups,
            pace,
        } = inner;
        let mut running = false;
        if let Some(microphone) = &self.microphone {
            let gain = saved.codec.input_gain();
            let tag = saved.codec.input_stream();
            let mut recording = false;
            let mut bytes = Vec::new();
            for index in 0..INPUTS {
                let stream = &mut saved.streams[index];
                if !stream.running() || !self.link.master() {
                    pace[index].stop();
                    pickups[index] = None;
                    continue;
                }
                running = true;
                let (host, frame, rate) = format(stream.format);
                let frames = pace[index].due(now, rate) as usize;
                // The ADC records into the stream its tag names; others get silence.
                match host.filter(|_| tag != 0 && (stream.control >> 20 & 0xf) as u8 == tag) {
                    Some(host) => {
                        recording = true;
                        let pickup = Pickup::in_slot(&mut pickups[index], host);
                        pickup.set_gain(gain);
                        pickup.record(frames, microphone.ring(), &mut bytes);
                    }
                    None => {
                        pickups[index] = None;
                        bytes.clear();
                        bytes.resize(frames * frame, 0);
                    }
                }
                self.transfer(stream, bytes.len(), Data::Record(&bytes));
            }
            microphone.demand(recording);
        }
        let gain = saved.codec.gain();
        let tag = saved.codec.stream();
        for index in INPUTS..STREAMS {
            let stream = &mut saved.streams[index];
            if !stream.running() || !self.link.master() {
                pace[index].stop();
                voices[index] = None;
                continue;
            }
            running = true;
            let (host, frame, rate) = format(stream.format);
            let frames = pace[index].due(now, rate);
            let bytes = frames as usize * frame;
            // The DAC plays the stream its tag names; others go nowhere.
            match host.filter(|_| tag != 0 && (stream.control >> 20 & 0xf) as u8 == tag) {
                Some(host) => {
                    let voice = Voice::in_slot(&mut voices[index], host);
                    voice.set_gain(gain);
                    self.transfer(stream, bytes, Data::Play(Some(voice)));
                }
                None => {
                    voices[index] = None;
                    self.transfer(stream, bytes, Data::Play(None));
                }
            }
        }
        if saved.positions & 1 != 0 {
            let mut positions = [0u8; 8 * STREAMS];
            for (index, stream) in saved.streams.iter().enumerate() {
                positions[8 * index..8 * index + 4].copy_from_slice(&stream.position.to_le_bytes());
            }
            let _ = self
                .memory
                .write_slice(&positions, GuestAddress(saved.positions & !0x7f));
        }
        running
    }

    fn transfer(&self, stream: &mut Stream, mut bytes: usize, mut data: Data) {
        let mut buffer = [0u8; 4096];
        let mut done = 0;
        let mut empty = 0;
        while bytes > 0 && stream.length > 0 {
            let mut descriptor = [0u8; 16];
            let at = stream.list + 16 * u64::from(stream.entry);
            if self
                .memory
                .read_slice(&mut descriptor, GuestAddress(at))
                .is_err()
            {
                stream.status |= DESCRIPTOR_ERROR;
                return;
            }
            let address = u64::from_le_bytes(descriptor[..8].try_into().unwrap());
            let length = u32::from_le_bytes(descriptor[8..12].try_into().unwrap());
            let completion = descriptor[12] & 1 != 0;
            if length <= stream.offset {
                // An empty list cannot make progress.
                empty += 1;
                if empty > usize::from(stream.last) + 1 {
                    stream.status |= DESCRIPTOR_ERROR;
                    return;
                }
                stream.entry = if stream.entry >= stream.last {
                    0
                } else {
                    stream.entry + 1
                };
                stream.offset = 0;
                continue;
            }
            empty = 0;
            let chunk = bytes
                .min((length - stream.offset) as usize)
                .min((stream.length - stream.position) as usize)
                .min(buffer.len());
            let at = GuestAddress(address + u64::from(stream.offset));
            match &mut data {
                Data::Play(Some(voice)) => {
                    if self.memory.read_slice(&mut buffer[..chunk], at).is_ok() {
                        voice.play(&buffer[..chunk], &self.ring);
                    }
                }
                Data::Play(None) => {}
                Data::Record(recorded) => {
                    let _ = self.memory.write_slice(&recorded[done..done + chunk], at);
                }
            }
            done += chunk;
            bytes -= chunk;
            stream.offset += chunk as u32;
            stream.position = (stream.position + chunk as u32) % stream.length;
            if stream.offset == length {
                if completion {
                    stream.status |= COMPLETION;
                }
                stream.entry = if stream.entry >= stream.last {
                    0
                } else {
                    stream.entry + 1
                };
                stream.offset = 0;
            }
        }
    }

    fn commands(&self, saved: &mut State) {
        if saved.corb_control & CORB_RUN == 0 {
            return;
        }
        while saved.corb_read != saved.corb_write {
            saved.corb_read = (saved.corb_read + 1) % ENTRIES;
            let mut verb = [0u8; 4];
            let at = GuestAddress(saved.corb + 4 * u64::from(saved.corb_read));
            if self.memory.read_slice(&mut verb, at).is_err() {
                saved.corb_status |= CORB_MEMORY_ERROR;
                return;
            }
            let verb = u32::from_le_bytes(verb);
            // Only codec 0 is on the link; verbs for others get no response.
            if verb >> 28 != 0 || saved.rirb_control & RIRB_DMA == 0 {
                continue;
            }
            let response = saved.codec.verb(verb, self.microphone.is_some());
            saved.rirb_write = (saved.rirb_write + 1) % ENTRIES;
            let mut entry = [0u8; 8];
            entry[..4].copy_from_slice(&response.to_le_bytes());
            let at = GuestAddress(saved.rirb + 8 * u64::from(saved.rirb_write));
            let _ = self.memory.write_slice(&entry, at);
            saved.responses += 1;
            let count = match saved.rirb_count & 0xff {
                0 => ENTRIES,
                count => count,
            };
            if saved.responses >= count {
                saved.rirb_status |= RIRB_INTERRUPT;
                saved.responses = 0;
            }
        }
        if saved.responses > 0 {
            saved.rirb_status |= RIRB_INTERRUPT;
            saved.responses = 0;
        }
    }

    fn read_register(&self, inner: &mut Inner, offset: u64) -> u32 {
        if offset == 0x30 {
            self.sync(inner);
            // The 24 MHz wall clock.
            return (self.clock.nanoseconds() * 3 / 125) as u32;
        }
        if let Some((index, register)) = stream_register(offset) {
            if register == 0x04 {
                self.sync(inner);
            }
            let stream = &inner.saved.streams[index];
            return match register {
                0x00 => stream.control,
                0x03 => {
                    let ready = if stream.running() { FIFO_READY } else { 0 };
                    u32::from(stream.status | ready)
                }
                0x04 => stream.position,
                0x08 => stream.length,
                0x0c => stream.last.into(),
                0x0e => stream.watermark.into(),
                0x10 => {
                    if index >= INPUTS {
                        FIFO_SIZE.into()
                    } else {
                        0
                    }
                }
                0x12 => stream.format.into(),
                0x18 => stream.list as u32,
                0x1c => (stream.list >> 32) as u32,
                _ => 0,
            };
        }
        let saved = &inner.saved;
        match offset {
            0x00 => CAPABILITIES,
            // Version 1.0.
            0x02 => 0,
            0x03 => 1,
            // Output and input payload capabilities.
            0x04 => 0x3c,
            0x06 => 0x1d,
            0x08 => saved.control,
            0x0c => saved.wake.into(),
            0x0e => saved.codecs.into(),
            0x20 => saved.interrupts,
            0x24 => saved.interrupt_status(),
            0x38 => saved.sync,
            0x40 => saved.corb as u32,
            0x44 => (saved.corb >> 32) as u32,
            0x48 => saved.corb_write.into(),
            0x4a => (saved.corb_read | if saved.corb_reset { RP_RESET } else { 0 }).into(),
            0x4c => saved.corb_control.into(),
            0x4d => saved.corb_status.into(),
            0x4e | 0x5e => RING_SIZE.into(),
            0x50 => saved.rirb as u32,
            0x54 => (saved.rirb >> 32) as u32,
            0x58 => saved.rirb_write.into(),
            0x5a => saved.rirb_count.into(),
            0x5c => saved.rirb_control.into(),
            0x5d => saved.rirb_status.into(),
            0x60 => saved.immediate,
            0x64 => saved.immediate_response,
            0x68 => saved.immediate_status.into(),
            0x70 => saved.positions as u32,
            0x74 => (saved.positions >> 32) as u32,
            _ => 0,
        }
    }

    fn write_register(&self, inner: &mut Inner, offset: u64, value: u32, mask: u32) {
        let saved = &mut inner.saved;
        let merge = |old: u32| old & !mask | value & mask;
        let clear = value & mask;
        let low = |old: u64| old & !0xffff_ffff | u64::from(merge(old as u32));
        let high = |old: u64| old & 0xffff_ffff | u64::from(merge((old >> 32) as u32)) << 32;
        if let Some((index, register)) = stream_register(offset) {
            let stream = &mut saved.streams[index];
            match register {
                0x00 => {
                    let control = merge(stream.control) & 0xff_ff1f;
                    if control & STREAM_RESET != 0 {
                        *stream = Stream::default();
                    } else if control & STREAM_RUN == 0 {
                        inner.pace[index].stop();
                    } else if stream.control & STREAM_RUN == 0 {
                        self.wake.wake();
                    }
                    stream.control = control;
                }
                0x03 => stream.status &= !(clear as u8 & (COMPLETION | 0b11 << 3)),
                0x08 => stream.length = merge(stream.length),
                0x0c => stream.last = merge(stream.last.into()) as u16 & 0xff,
                0x0e => stream.watermark = merge(stream.watermark.into()) as u16,
                0x12 => stream.format = merge(stream.format.into()) as u16,
                0x18 => stream.list = low(stream.list) & !0x7f,
                0x1c => stream.list = high(stream.list),
                _ => {}
            }
            return;
        }
        match offset {
            0x08 => {
                let control = merge(saved.control) & (GCTL_RESET | 1 << 1 | 1 << 8);
                if control & GCTL_RESET == 0 {
                    saved.reset();
                    inner.pace = Default::default();
                    inner.voices = Default::default();
                    inner.pickups = Default::default();
                } else if saved.control & GCTL_RESET == 0 {
                    // Leaving reset: codec 0 announces itself.
                    saved.codecs |= 1;
                }
                saved.control = control;
            }
            0x0c => saved.wake = merge(saved.wake.into()) as u16 & 0x7fff,
            0x0e => saved.codecs &= !(clear as u16),
            0x20 => saved.interrupts = merge(saved.interrupts) & (GIE | CIE | 0xff),
            0x38 => saved.sync = merge(saved.sync) & 0xff,
            0x40 => saved.corb = low(saved.corb) & !0x7f,
            0x44 => saved.corb = high(saved.corb),
            0x48 => {
                saved.corb_write = merge(saved.corb_write.into()) as u16 & 0xff;
                self.commands(saved);
            }
            0x4a => {
                let read = merge(saved.corb_read.into()) as u16;
                saved.corb_reset = read & RP_RESET != 0;
                if saved.corb_reset {
                    saved.corb_read = 0;
                }
            }
            0x4c => {
                saved.corb_control = merge(saved.corb_control.into()) as u8 & 0b11;
                self.commands(saved);
            }
            0x4d => saved.corb_status &= !(clear as u8),
            0x50 => saved.rirb = low(saved.rirb) & !0x7f,
            0x54 => saved.rirb = high(saved.rirb),
            0x58 => {
                if clear & u32::from(RP_RESET) != 0 {
                    saved.rirb_write = 0;
                }
            }
            0x5a => saved.rirb_count = merge(saved.rirb_count.into()) as u16 & 0xff,
            0x5c => saved.rirb_control = merge(saved.rirb_control.into()) as u8 & 0b111,
            0x5d => saved.rirb_status &= !(clear as u8),
            0x60 => saved.immediate = merge(saved.immediate),
            0x68 => {
                let status = merge(saved.immediate_status.into()) as u16;
                if status & IMMEDIATE_VALID != 0 {
                    saved.immediate_status &= !IMMEDIATE_VALID;
                }
                if status & IMMEDIATE_BUSY != 0 && saved.immediate >> 28 == 0 {
                    saved.immediate_response =
                        saved.codec.verb(saved.immediate, self.microphone.is_some());
                    saved.immediate_status |= IMMEDIATE_VALID;
                }
            }
            0x70 => saved.positions = low(saved.positions) & !0x7e,
            0x74 => saved.positions = high(saved.positions),
            _ => {}
        }
    }
}

fn layout(offset: u64) -> (u64, u64) {
    const SIZES: [(u64, u64); 34] = [
        (0x00, 2),
        (0x02, 1),
        (0x03, 1),
        (0x04, 2),
        (0x06, 2),
        (0x08, 4),
        (0x0c, 2),
        (0x0e, 2),
        (0x10, 2),
        (0x18, 2),
        (0x1a, 2),
        (0x20, 4),
        (0x24, 4),
        (0x30, 4),
        (0x38, 4),
        (0x40, 4),
        (0x44, 4),
        (0x48, 2),
        (0x4a, 2),
        (0x4c, 1),
        (0x4d, 1),
        (0x4e, 1),
        (0x50, 4),
        (0x54, 4),
        (0x58, 2),
        (0x5a, 2),
        (0x5c, 1),
        (0x5d, 1),
        (0x5e, 1),
        (0x60, 4),
        (0x64, 4),
        (0x68, 2),
        (0x70, 4),
        (0x74, 4),
    ];
    if let Some((index, register)) = stream_register(offset) {
        let base = 0x80 + 0x20 * index as u64;
        let (start, size) = match register {
            0x00..0x03 => (0x00, 3),
            0x03 => (0x03, 1),
            0x04..0x08 => (0x04, 4),
            0x08..0x0c => (0x08, 4),
            0x0c..0x0e => (0x0c, 2),
            0x0e..0x10 => (0x0e, 2),
            0x10..0x12 => (0x10, 2),
            0x12..0x14 => (0x12, 2),
            0x14..0x18 => (0x14, 4),
            0x18..0x1c => (0x18, 4),
            _ => (0x1c, 4),
        };
        return (base + start, size);
    }
    SIZES
        .iter()
        .rev()
        .find(|&&(base, size)| base <= offset && offset < base + size)
        .copied()
        // Unassigned bytes are registers of their own that read as zero.
        .unwrap_or((offset, 1))
}

fn stream_register(offset: u64) -> Option<(usize, u64)> {
    let index = offset.checked_sub(0x80)? / 0x20;
    (index < STREAMS as u64).then_some((index as usize, (offset - 0x80) % 0x20))
}

impl Device for Hda {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut inner = self.inner.lock().unwrap();
        read_split(offset % (SIZE / 2), data, layout, |base| {
            self.read_register(&mut inner, base)
        });
        self.link.interrupt(inner.saved.line());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut inner = self.inner.lock().unwrap();
        write_split(offset % (SIZE / 2), data, layout, |base, value, mask| {
            self.write_register(&mut inner, base, value, mask);
        });
        self.link.interrupt(inner.saved.line());
    }
}

impl PciDevice for Hda {
    type Options = Option<Arc<Microphone>>;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x2668,
        revision: 0x01,
        class: 0x04_03_00,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };

    fn build(context: Context, microphone: Self::Options) -> Result<Arc<Self>> {
        Ok(Self::new(
            context.dma,
            context.link,
            context.clock,
            microphone,
        ))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(0, Bar::Memory32(SIZE), Arc::clone(self) as _)])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

/// A card that goes with its machine, as on a reset, stops recording.
impl Drop for Hda {
    fn drop(&mut self) {
        if let Some(microphone) = &self.microphone {
            microphone.demand(false);
        }
    }
}

impl Snapshot for Hda {
    type State = State;

    fn save(&self) -> State {
        self.inner.lock().unwrap().saved.clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let level = state.line();
        *inner = Inner {
            saved: state,
            ..Inner::default()
        };
        self.link.interrupt(level);
        Ok(())
    }
}
