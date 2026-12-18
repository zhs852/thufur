//! Guest audio to and from the host: each voice converts a guest PCM stream
//! to the host format, 48 kHz stereo float, and hands it to the host output
//! through a lock-free ring, and each pickup converts what the microphone's
//! ring holds into a guest stream. Devices move data at their stream's
//! nominal rate on the virtual clock; the rings absorb the difference to the
//! host's audio clock.
//!
//! The host modules use the default devices of Core Audio, ALSA and WASAPI.
#[cfg(target_os = "linux")]
mod alsa;
#[cfg(target_os = "macos")]
mod coreaudio;
mod microphone;
#[cfg(windows)]
mod wasapi;

use crate::Result;
#[cfg(target_os = "linux")]
use alsa::{Input as HostInput, Output as HostOutput};
#[cfg(target_os = "macos")]
use coreaudio::{Input as HostInput, Output as HostOutput};
pub use microphone::Microphone;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
#[cfg(windows)]
use wasapi::{Stream as HostInput, Stream as HostOutput};

/// The host rate, of output and input alike.
pub const RATE: u32 = 48_000;
/// Frames each ring holds, about 43 ms; output starts once half is queued.
const RING: usize = 2048;

/// The host's output device, which plays the rings mixed until dropped.
pub trait Output: Sized {
    fn start(rings: Vec<Arc<Ring>>) -> Result<Self>;
}

/// The host's input device, which records into the ring until dropped.
pub trait Input: Sized {
    fn start(ring: Arc<Ring>) -> Result<Self>;
}

pub fn play(rings: Vec<Arc<Ring>>) -> Result<impl Sized> {
    <HostOutput as Output>::start(rings)
}

/// A guest PCM format: unsigned 8-bit or signed 16-bit little-endian samples,
/// mono or interleaved stereo.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub stereo: bool,
    pub wide: bool,
}

impl Format {
    pub fn frame_bytes(&self) -> usize {
        (1 + usize::from(self.stereo)) * (1 + usize::from(self.wide))
    }

    fn frame(&self, bytes: &[u8]) -> [f32; 2] {
        let sample = |at: usize| {
            if self.wide {
                f32::from(i16::from_le_bytes([bytes[2 * at], bytes[2 * at + 1]])) / 32768.0
            } else {
                (f32::from(bytes[at]) - 128.0) / 128.0
            }
        };
        let left = sample(0);
        [left, if self.stereo { sample(1) } else { left }]
    }

    fn encode(&self, frame: [f32; 2], bytes: &mut Vec<u8>) {
        let mono = [(frame[0] + frame[1]) / 2.0];
        for sample in if self.stereo { &frame[..] } else { &mono } {
            let sample = sample.clamp(-1.0, 1.0);
            if self.wide {
                bytes.extend(((sample * 32767.0) as i16).to_le_bytes());
            } else {
                bytes.push((sample * 127.0 + 128.0) as u8);
            }
        }
    }
}

/// A single-producer, single-consumer ring of stereo frames. The consumer
/// plays silence while it is short and owes nothing for it afterwards; a
/// producer that overruns it replaces the oldest frames.
pub struct Ring {
    frames: Box<[[AtomicU32; 2]]>,
    written: AtomicU64,
    read: AtomicU64,
    /// Whether the consumer has its prebuffer and is playing.
    playing: AtomicBool,
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            frames: (0..RING).map(|_| Default::default()).collect(),
            written: AtomicU64::default(),
            read: AtomicU64::default(),
            playing: AtomicBool::default(),
        }
    }
}

impl Ring {
    fn push(&self, frame: [f32; 2]) {
        let written = self.written.load(Ordering::Relaxed);
        let slot = &self.frames[written as usize % RING];
        slot[0].store(frame[0].to_bits(), Ordering::Relaxed);
        slot[1].store(frame[1].to_bits(), Ordering::Relaxed);
        self.written.store(written + 1, Ordering::Release);
    }

    /// Adds the queued frames to `output`, the consumer's side.
    pub fn mix(&self, output: &mut [[f32; 2]]) {
        let written = self.written.load(Ordering::Acquire);
        let mut read = self
            .read
            .load(Ordering::Relaxed)
            .max(written.saturating_sub(RING as u64));
        if !self.playing.load(Ordering::Relaxed) && written - read < RING as u64 / 2 {
            self.read.store(read, Ordering::Relaxed);
            return;
        }
        self.playing.store(true, Ordering::Relaxed);
        for frame in output {
            if read == written {
                // Short: wait for a new prebuffer rather than owing this gap.
                self.playing.store(false, Ordering::Relaxed);
                break;
            }
            let slot = &self.frames[read as usize % RING];
            frame[0] += f32::from_bits(slot[0].load(Ordering::Relaxed));
            frame[1] += f32::from_bits(slot[1].load(Ordering::Relaxed));
            read += 1;
        }
        self.read.store(read, Ordering::Relaxed);
    }
}

/// Converts one guest stream into a ring: linear interpolation to the host
/// rate, then the left and right gain.
pub struct Voice {
    format: Format,
    gain: [f32; 2],
    /// The last guest frame and how far past it the next host frame falls,
    /// in guest frames.
    previous: [f32; 2],
    position: f64,
}

impl Voice {
    /// The voice `slot` holds for `format`, made anew where the slot is
    /// empty or its voice has another format, which starts the conversion
    /// over.
    pub fn in_slot(slot: &mut Option<Self>, format: Format) -> &mut Self {
        if slot.as_ref().is_some_and(|held| held.format != format) {
            *slot = None;
        }
        slot.get_or_insert_with(|| Self::new(format))
    }

    pub fn new(format: Format) -> Self {
        Self {
            format,
            gain: [1.0; 2],
            previous: [0.0; 2],
            position: 0.0,
        }
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn set_gain(&mut self, gain: [f32; 2]) {
        self.gain = gain;
    }

    pub fn play(&mut self, bytes: &[u8], ring: &Ring) {
        let step = f64::from(self.format.rate) / f64::from(RATE);
        for chunk in bytes.chunks_exact(self.format.frame_bytes()) {
            let frame = self.format.frame(chunk);
            while self.position < 1.0 {
                let at = self.position as f32;
                ring.push(std::array::from_fn(|channel| {
                    let previous = self.previous[channel];
                    (previous + (frame[channel] - previous) * at) * self.gain[channel]
                }));
                self.position += step;
            }
            self.position -= 1.0;
            self.previous = frame;
        }
    }
}

/// Converts the microphone's ring into one guest stream: linear
/// interpolation to the guest's rate, the record gain, then the guest's
/// format.
pub struct Pickup {
    format: Format,
    gain: [f32; 2],
    /// The two host frames the next guest frame falls between, and how far
    /// past the first it falls, in host frames.
    previous: [f32; 2],
    next: [f32; 2],
    position: f64,
    host: Vec<[f32; 2]>,
}

impl Pickup {
    /// The pickup `slot` holds for `format`, made anew where the slot is
    /// empty or its pickup has another format, which starts the conversion
    /// over.
    pub fn in_slot(slot: &mut Option<Self>, format: Format) -> &mut Self {
        if slot.as_ref().is_some_and(|held| held.format != format) {
            *slot = None;
        }
        slot.get_or_insert_with(|| Self::new(format))
    }

    pub fn new(format: Format) -> Self {
        Self {
            format,
            gain: [1.0; 2],
            previous: [0.0; 2],
            next: [0.0; 2],
            position: 0.0,
            host: Vec::new(),
        }
    }

    pub fn set_gain(&mut self, gain: [f32; 2]) {
        self.gain = gain;
    }

    /// Records `frames` guest frames from `ring` into `bytes`, replacing
    /// what they held; silence where the ring runs short.
    pub fn record(&mut self, frames: usize, ring: &Ring, bytes: &mut Vec<u8>) {
        let step = f64::from(RATE) / f64::from(self.format.rate);
        let needed = (self.position + step * frames as f64) as usize;
        self.host.clear();
        self.host.resize(needed, [0.0; 2]);
        ring.mix(&mut self.host);
        let mut host = self.host.iter();
        bytes.clear();
        for _ in 0..frames {
            self.position += step;
            while self.position >= 1.0 {
                self.previous = self.next;
                self.next = host.next().copied().unwrap_or_default();
                self.position -= 1.0;
            }
            let at = self.position as f32;
            let frame = std::array::from_fn(|channel| {
                let previous = self.previous[channel];
                (previous + (self.next[channel] - previous) * at) * self.gain[channel]
            });
            self.format.encode(frame, bytes);
        }
    }
}

/// Moves a stream at its nominal rate: the frames due by each virtual-clock
/// time since the stream started.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pace {
    /// The last time and the nanosecond-frames left over from it.
    last: Option<u64>,
    carry: u64,
}

impl Pace {
    /// The frames at `rate` due by `now`, in nanoseconds; none on the first
    /// call, which starts the stream.
    pub fn due(&mut self, now: u64, rate: u32) -> u64 {
        let Some(last) = self.last.replace(now) else {
            self.carry = 0;
            return 0;
        };
        let total = now.saturating_sub(last) * u64::from(rate) + self.carry;
        self.carry = total % 1_000_000_000;
        total / 1_000_000_000
    }

    /// Stops the stream; the next call to [`Pace::due`] starts it again.
    pub fn stop(&mut self) {
        self.last = None;
    }
}

/// The left and right gain of an AC'97 record gain register, in 1.5 dB
/// steps above 0 dB, or silence when it is muted.
pub fn ac97_record_gain(register: u16) -> [f32; 2] {
    if register & 0x8000 != 0 {
        return [0.0; 2];
    }
    std::array::from_fn(|channel| {
        let steps = register >> if channel == 0 { 8 } else { 0 } & 0xf;
        10f32.powf(1.5 * f32::from(steps) / 20.0)
    })
}

/// The left and right gain for AC'97 attenuation registers in 1.5 dB steps
/// below `unity`, or silence when either is muted.
pub fn ac97_gain(registers: &[u16], unity: u16) -> [f32; 2] {
    if registers.iter().any(|register| register & 0x8000 != 0) {
        return [0.0; 2];
    }
    std::array::from_fn(|channel| {
        let shift = if channel == 0 { 8 } else { 0 };
        let steps: u16 = registers
            .iter()
            .map(|register| register >> shift & 0x1f)
            .sum();
        let decibels = -1.5 * (f32::from(steps) - f32::from(unity));
        10f32.powf(decibels / 20.0).min(1.0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pickup_resamples_the_ring_into_the_guest_format() {
        let ring = Ring::default();
        // Past the prebuffer, a steady half-scale left channel.
        for _ in 0..RING {
            ring.push([0.5, 0.0]);
        }
        let mut pickup = Pickup::new(Format {
            rate: 8000,
            stereo: false,
            wide: true,
        });
        let mut bytes = Vec::new();
        pickup.record(100, &ring, &mut bytes);
        assert_eq!(bytes.len(), 200);
        // Mono averages the channels; the first frame still rises from silence.
        let last = i16::from_le_bytes([bytes[198], bytes[199]]);
        assert_eq!(last, (0.25 * 32767.0) as i16);
        // Six host frames went into each guest frame.
        assert_eq!(ring.read.load(Ordering::Relaxed), 600);
    }
}
