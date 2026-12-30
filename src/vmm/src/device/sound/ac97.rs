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
use codec::Codec;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

const MIXER_SIZE: u64 = 0x100;
const BUS_MASTER_SIZE: u64 = 0x40;

const PCM_IN: usize = 0;
const PCM_OUT: usize = 1;
const ENTRIES: u8 = 32;
const GLOBAL_CONTROL: u64 = 0x2c;
const GLOBAL_STATUS: u64 = 0x30;
const SEMAPHORE: u64 = 0x34;
const BOX_INTERRUPTS: [u32; 3] = [1 << 5, 1 << 6, 1 << 7];
const CODEC_READY: u32 = 1 << 8;

const HALTED: u16 = 1 << 0;
const LAST_VALID: u16 = 1 << 1;
const LAST_VALID_INTERRUPT: u16 = 1 << 2;
const COMPLETION: u16 = 1 << 3;
const FIFO_ERROR: u16 = 1 << 4;
const RUN: u8 = 1 << 0;
const RESET: u8 = 1 << 1;
const LAST_VALID_ENABLE: u8 = 1 << 2;
const FIFO_ERROR_ENABLE: u8 = 1 << 3;
const COMPLETION_ENABLE: u8 = 1 << 4;
const DESCRIPTOR_INTERRUPT: u16 = 1 << 15;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Channel {
    list: u32,
    current: u8,
    last: u8,
    status: u16,
    /// Samples left in the current buffer.
    remaining: u16,
    prefetched: u8,
    control: u8,
    address: u32,
    flags: u16,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            list: 0,
            current: 0,
            last: 0,
            status: HALTED,
            remaining: 0,
            prefetched: 0,
            control: 0,
            address: 0,
            flags: 0,
        }
    }
}

impl Channel {
    fn interrupt(&self) -> bool {
        self.status & COMPLETION != 0 && self.control & COMPLETION_ENABLE != 0
            || self.status & LAST_VALID_INTERRUPT != 0 && self.control & LAST_VALID_ENABLE != 0
            || self.status & FIFO_ERROR != 0 && self.control & FIFO_ERROR_ENABLE != 0
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    channels: [Channel; 3],
    global_control: u32,
    semaphore: bool,
    codec: Codec,
}

impl Default for State {
    fn default() -> Self {
        Self {
            channels: Default::default(),
            global_control: 0,
            semaphore: false,
            codec: Codec::new(true),
        }
    }
}

impl State {
    fn line(&self) -> bool {
        self.channels.iter().any(Channel::interrupt)
    }

    fn global_status(&self) -> u32 {
        let interrupts = self
            .channels
            .iter()
            .zip(BOX_INTERRUPTS)
            .filter(|(entry, _)| entry.interrupt())
            .fold(0, |bits, (_, bit)| bits | bit);
        interrupts | CODEC_READY
    }
}

#[derive(Default)]
struct Inner {
    saved: State,
    voice: Option<Voice>,
    pace: Pace,
    pickup: Option<Pickup>,
    recording: Pace,
}

enum Data<'a> {
    Play(&'a mut Voice),
    Record(&'a [u8]),
}

pub struct Ac97 {
    memory: Dma,
    link: Arc<Link>,
    clock: Arc<Clock>,
    ring: Arc<Ring>,
    microphone: Option<Arc<Microphone>>,
    inner: Mutex<Inner>,
    wake: Wake,
}

struct Window(Arc<Ac97>, bool);

impl Ac97 {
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

    pub fn output(&self) -> Arc<Ring> {
        Arc::clone(&self.ring)
    }

    pub fn wake(&self) -> &Wake {
        &self.wake
    }

    pub fn advance(&self) -> bool {
        let recording = self.record();
        self.play_out() || recording
    }

    fn record(&self) -> bool {
        let Some(microphone) = &self.microphone else {
            return false;
        };
        let now = self.clock.nanoseconds();
        let mut inner = self.inner.lock().unwrap();
        let inner = &mut *inner;
        let format = Format {
            rate: inner.saved.codec.input_rate(),
            stereo: true,
            wide: true,
        };
        let pcm = &inner.saved.channels[PCM_IN];
        let running = pcm.control & RUN != 0 && pcm.status & HALTED == 0 && self.link.master();
        microphone.demand(running);
        if !running {
            inner.recording.stop();
            inner.pickup = None;
            return false;
        }
        let frames = inner.recording.due(now, format.rate) as usize;
        let pickup = Pickup::in_slot(&mut inner.pickup, format);
        pickup.set_gain(inner.saved.codec.record_gain());
        let mut bytes = Vec::new();
        pickup.record(frames, microphone.ring(), &mut bytes);
        self.transfer(
            &mut inner.saved.channels[PCM_IN],
            bytes.len(),
            Data::Record(&bytes),
        );
        self.link.interrupt(inner.saved.line());
        true
    }

    fn play_out(&self) -> bool {
        let now = self.clock.nanoseconds();
        let mut inner = self.inner.lock().unwrap();
        let inner = &mut *inner;
        let format = Format {
            rate: inner.saved.codec.rate(),
            stereo: true,
            wide: true,
        };
        let pcm = &inner.saved.channels[PCM_OUT];
        let running = pcm.control & RUN != 0 && pcm.status & HALTED == 0 && self.link.master();
        if !running {
            inner.pace.stop();
            inner.voice = None;
        } else {
            let frames = inner.pace.due(now, format.rate);
            let voice = Voice::in_slot(&mut inner.voice, format);
            voice.set_gain(inner.saved.codec.gain());
            self.transfer(
                &mut inner.saved.channels[PCM_OUT],
                frames as usize * 4,
                Data::Play(voice),
            );
        }
        self.link.interrupt(inner.saved.line());
        running
    }

    fn fetch(&self, entry: &mut Channel) {
        let at = u64::from(entry.list) + 8 * u64::from(entry.current);
        let words: [u32; 2] = self.memory.read_obj(GuestAddress(at)).unwrap_or([0; 2]);
        entry.address = words[0] & !1;
        entry.remaining = words[1] as u16;
        entry.flags = (words[1] >> 16) as u16;
    }

    fn next(&self, entry: &mut Channel) {
        if entry.current == entry.last {
            entry.status |= HALTED | LAST_VALID | LAST_VALID_INTERRUPT;
            return;
        }
        entry.current = entry.prefetched;
        entry.prefetched = (entry.prefetched + 1) % ENTRIES;
        self.fetch(entry);
    }

    fn transfer(&self, entry: &mut Channel, mut bytes: usize, mut data: Data) {
        let mut buffer = [0u8; 4096];
        let mut done = 0;
        // Empty descriptors still end, so a ring of them cannot spin.
        for _ in 0..usize::from(ENTRIES) * 2 {
            if bytes == 0 || entry.status & HALTED != 0 {
                break;
            }
            if entry.remaining > 0 {
                let chunk = bytes
                    .min(usize::from(entry.remaining) * 2)
                    .min(buffer.len())
                    & !3;
                if chunk == 0 {
                    break;
                }
                let at = GuestAddress(entry.address.into());
                match &mut data {
                    Data::Play(voice) => {
                        if self.memory.read_slice(&mut buffer[..chunk], at).is_ok() {
                            voice.play(&buffer[..chunk], &self.ring);
                        }
                    }
                    Data::Record(recorded) => {
                        let _ = self.memory.write_slice(&recorded[done..done + chunk], at);
                    }
                }
                done += chunk;
                bytes -= chunk;
                entry.address = entry.address.wrapping_add(chunk as u32);
                entry.remaining -= (chunk / 2) as u16;
                if entry.remaining > 0 {
                    continue;
                }
            }
            if entry.flags & DESCRIPTOR_INTERRUPT != 0 {
                entry.status |= COMPLETION;
            }
            self.next(entry);
        }
    }

    fn start(&self, entry: &mut Channel) {
        entry.status &= !(HALTED | LAST_VALID);
        entry.current = entry.prefetched;
        entry.prefetched = (entry.prefetched + 1) % ENTRIES;
        self.fetch(entry);
    }

    fn read_bus_master(&self, inner: &mut Inner, offset: u64) -> u32 {
        let saved = &mut inner.saved;
        match offset {
            GLOBAL_CONTROL => return saved.global_control,
            GLOBAL_STATUS => return saved.global_status(),
            // Reading the semaphore claims it; a mixer access releases it.
            SEMAPHORE => return u32::from(std::mem::replace(&mut saved.semaphore, true)),
            _ => {}
        }
        let Some(entry) = saved.channels.get((offset / 0x10) as usize) else {
            return 0;
        };
        match offset % 0x10 {
            0x00 => entry.list,
            0x04 => entry.current.into(),
            0x05 => entry.last.into(),
            0x06 => entry.status.into(),
            0x08 => entry.remaining.into(),
            0x0a => entry.prefetched.into(),
            0x0b => entry.control.into(),
            _ => 0,
        }
    }

    fn write_bus_master(&self, inner: &mut Inner, offset: u64, value: u32, mask: u32) {
        let saved = &mut inner.saved;
        if offset == GLOBAL_CONTROL {
            saved.global_control = saved.global_control & !mask | value & mask;
            return;
        }
        let index = (offset / 0x10) as usize;
        let Some(entry) = saved.channels.get_mut(index) else {
            return;
        };
        match offset % 0x10 {
            0x00 => entry.list = (entry.list & !mask | value & mask) & !7,
            0x05 => {
                entry.last = value as u8 % ENTRIES;
                // A running box that halted at its last buffer resumes.
                if entry.control & RUN != 0 && entry.status & HALTED != 0 {
                    self.start(entry);
                }
            }
            0x06 => {
                entry.status &= !(value as u16 & (LAST_VALID_INTERRUPT | COMPLETION | FIFO_ERROR))
            }
            0x0b => {
                let control = value as u8;
                if control & RESET != 0 {
                    let enables =
                        entry.control & (LAST_VALID_ENABLE | FIFO_ERROR_ENABLE | COMPLETION_ENABLE);
                    *entry = Channel {
                        control: enables,
                        ..Channel::default()
                    };
                    if index == PCM_OUT {
                        inner.pace.stop();
                    } else if index == PCM_IN {
                        inner.recording.stop();
                    }
                    return;
                }
                let starting = control & RUN != 0 && entry.control & RUN == 0;
                if starting {
                    self.wake.wake();
                }
                entry.control = control & !RESET;
                if control & RUN == 0 {
                    entry.status |= HALTED;
                } else if starting && entry.remaining == 0 {
                    self.start(entry);
                } else if starting {
                    entry.status &= !HALTED;
                }
            }
            _ => {}
        }
    }
}

fn bus_master_layout(offset: u64) -> (u64, u64) {
    match offset {
        0x2c..0x38 => (offset & !3, 4),
        0x00..0x2c => {
            let base = offset & !0xf;
            match offset % 0x10 {
                0x00..0x04 => (base, 4),
                0x06..0x08 => (base + 6, 2),
                0x08..0x0a => (base + 8, 2),
                low => (base + low, 1),
            }
        }
        _ => (offset, 1),
    }
}

fn mixer_layout(offset: u64) -> (u64, u64) {
    (offset & !1, 2)
}

impl Device for Window {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let device = &self.0;
        let mut inner = device.inner.lock().unwrap();
        if self.1 {
            read_split(offset, data, bus_master_layout, |base| {
                device.read_bus_master(&mut inner, base)
            });
        } else {
            inner.saved.semaphore = false;
            read_split(offset, data, mixer_layout, |base| {
                inner.saved.codec.read(base as usize).into()
            });
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let device = &self.0;
        let mut inner = device.inner.lock().unwrap();
        if self.1 {
            write_split(offset, data, bus_master_layout, |base, value, mask| {
                device.write_bus_master(&mut inner, base, value, mask);
            });
        } else {
            inner.saved.semaphore = false;
            write_split(offset, data, mixer_layout, |base, value, mask| {
                let old = u32::from(inner.saved.codec.read(base as usize));
                inner
                    .saved
                    .codec
                    .write(base as usize, (value | old & !mask) as u16);
            });
        }
        let level = inner.saved.line();
        device.link.interrupt(level);
    }
}

impl PciDevice for Ac97 {
    type Options = Option<Arc<Microphone>>;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x2415,
        revision: 0x01,
        class: 0x04_01_00,
        subsystem_vendor: 0x8086,
        subsystem: 0x0000,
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
        pci::register_bars([
            (
                0,
                Bar::Io(MIXER_SIZE),
                Arc::new(Window(Arc::clone(self), false)),
            ),
            (
                1,
                Bar::Io(BUS_MASTER_SIZE),
                Arc::new(Window(Arc::clone(self), true)),
            ),
        ])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

/// A card that goes with its machine, as on a reset, stops recording.
impl Drop for Ac97 {
    fn drop(&mut self) {
        if let Some(microphone) = &self.microphone {
            microphone.demand(false);
        }
    }
}

impl Snapshot for Ac97 {
    type State = State;

    fn save(&self) -> State {
        self.inner.lock().unwrap().saved.clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        if !state.codec.valid() {
            return Err(crate::Error::State(
                "AC97 state has the wrong codec size".into(),
            ));
        }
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
