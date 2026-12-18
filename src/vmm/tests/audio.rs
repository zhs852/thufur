//! Each sound card behind its PCI endpoint plays a looped 48 kHz buffer at
//! its nominal rate on the virtual clock: its interrupt marks each period,
//! positions wrap, the host ring receives the samples after its prebuffer,
//! and its state survives a save. The HD Audio controller also answers
//! codec verbs through its rings and publishes positions in memory.
mod common;

use common::Attached;
use std::sync::{Arc, atomic::Ordering};
use thufur_vmm::{
    clock::Clock,
    device::{pci::PciDevice, sound::ac97::Ac97, sound::hda::Hda},
    memory::{self, Bytes, GuestAddress, Memory},
    snapshot::{self, Snapshot},
};

const PORT: u64 = 0x1000;
const MMIO: u64 = 0x1000_0000;

fn at(clock: &Clock, milliseconds: u64) {
    clock.pause_at(thufur_vmm::host::clock::ticks(
        std::time::Duration::from_millis(milliseconds),
    ));
    assert_eq!(clock.nanoseconds(), milliseconds * 1_000_000);
}

/// A card on guest RAM `ram`, behind an endpoint that decodes its I/O BARs
/// at `PORT` and 0x100 apart or its memory BAR at `MMIO` and masters the
/// bus.
fn attach<D: PciDevice>(ram: &Memory, clock: &Arc<Clock>, options: D::Options) -> Attached<D> {
    common::attach(ram, clock, options).decode(|index| PORT + 0x100 * index as u64, MMIO)
}

/// The looped test signal: `frames` 16-bit stereo frames at half scale.
fn signal(frames: usize) -> Vec<u8> {
    [0x4000i16, -0x4000]
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect::<Vec<_>>()
        .repeat(frames)
}

/// Mixes the first 1056 frames, which started with the half-ring prebuffer:
/// one silent frame from the resampler, then the signal.
fn check_signal(ring: &thufur_vmm::host::audio::Ring) {
    let mut output = vec![[0.0f32; 2]; 1056];
    ring.mix(&mut output);
    assert_eq!(output[0], [0.0; 2]);
    assert!(output[1..].iter().all(|&frame| frame == [0.5, -0.5]));
}

#[test]
fn hda_plays_a_looped_buffer() {
    const CORB: u64 = 0x1000;
    const RIRB: u64 = 0x2000;
    const LIST: u64 = 0x3000;
    const BUFFER: u64 = 0x4000;
    const POSITIONS: u64 = 0x5000;
    const STREAM: u64 = 0x80 + 4 * 0x20;
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let Attached {
        device,
        mmio,
        level,
        endpoint: _endpoint,
        ..
    } = attach::<Hda>(&ram, &clock, None);
    let write = |offset: u64, value: &[u8]| assert!(mmio.view().write(MMIO + offset, value));
    let read = |offset: u64, len: usize| {
        let mut data = [0; 8];
        assert!(mmio.view().read(MMIO + offset, &mut data[..len]));
        u64::from_le_bytes(data)
    };

    // Leaving reset, codec 0 announces itself.
    write(0x08, &1u32.to_le_bytes());
    assert_eq!(read(0x0e, 2), 1);
    write(0x0e, &1u16.to_le_bytes());
    write(0x40, &(CORB as u32).to_le_bytes());
    write(0x50, &(RIRB as u32).to_le_bytes());
    write(0x5a, &1u16.to_le_bytes());
    // Response interrupts and DMA, then the CORB.
    write(0x5c, &[0b11]);
    write(0x4c, &[0b10]);
    // Global, controller and the first output stream's interrupts.
    write(0x20, &(1u32 << 31 | 1 << 30 | 1 << 4).to_le_bytes());
    // The vendor ID, stream tag 1 for the DAC, and its left output gain.
    let verbs = [0x000f_0000u32, 0x0027_0610, 0x002b_a000];
    for (index, verb) in verbs.iter().enumerate() {
        ram.write_obj(*verb, GuestAddress(CORB + 4 * (index as u64 + 1)))
            .unwrap();
    }
    write(0x48, &3u16.to_le_bytes());
    let responses: Vec<u32> = (1..=3)
        .map(|index| ram.read_obj(GuestAddress(RIRB + 8 * index)).unwrap())
        .collect();
    assert_eq!(responses, [0x1af4_0012, 0, 0x4a]);
    assert_eq!(read(0x58, 2), 3);
    assert_eq!(read(0x24, 4), 1 << 31 | 1 << 30);
    assert!(level.load(Ordering::SeqCst));
    write(0x5d, &[1]);
    assert!(!level.load(Ordering::SeqCst));

    // Two descriptors of 64 frames, each interrupting on completion.
    ram.write_slice(&signal(128), GuestAddress(BUFFER)).unwrap();
    for entry in 0..2u64 {
        let at = GuestAddress(LIST + 16 * entry);
        ram.write_obj(BUFFER + 0x100 * entry, at).unwrap();
        ram.write_obj([0x100u32, 1], GuestAddress(at.0 + 8))
            .unwrap();
    }
    write(STREAM + 0x08, &0x200u32.to_le_bytes());
    write(STREAM + 0x0c, &1u16.to_le_bytes());
    // 48 kHz, 16-bit stereo.
    write(STREAM + 0x12, &0x11u16.to_le_bytes());
    write(STREAM + 0x18, &(LIST as u32).to_le_bytes());
    write(0x70, &(POSITIONS as u32 | 1).to_le_bytes());
    // Stream tag 1, interrupt on completion, running; the status byte too.
    write(STREAM, &(1u32 << 20 | 1 << 2 | 1 << 1).to_le_bytes());
    device.advance();

    // Reading a position brings the stream up to the time.
    at(&clock, 1);
    assert_eq!(read(STREAM + 0x04, 4), 192);
    assert_eq!(read(STREAM + 0x03, 1), 0x20);
    at(&clock, 2);
    assert_eq!(read(0x2000 + STREAM + 0x04, 4), 384);
    assert_eq!(read(STREAM + 0x03, 1), 0x24);
    assert_eq!(read(0x24, 4), 1 << 31 | 1 << 4);
    assert!(level.load(Ordering::SeqCst));
    assert_eq!(
        ram.read_obj::<u32>(GuestAddress(POSITIONS + 4 * 8))
            .unwrap(),
        384
    );
    assert_eq!(read(0x30, 4), 48_000);
    let saved = device.save();
    write(STREAM + 0x03, &[1 << 2]);
    assert!(!level.load(Ordering::SeqCst));

    at(&clock, 22);
    device.advance();
    assert_eq!(read(STREAM + 0x04, 4), 1056 * 4 % 0x200);
    check_signal(&device.output());

    let restored = snapshot::decode(&snapshot::encode(&saved).unwrap()).unwrap();
    device.restore(restored).unwrap();
    assert!(level.load(Ordering::SeqCst));
}

/// A late read catches up the stream through several passes of its list,
/// and a full ring holds back neither the position nor the rate.
#[test]
fn hda_positions_keep_their_rate_across_wraps() {
    const LIST: u64 = 0x1000;
    const BUFFER: u64 = 0x2000;
    const POSITIONS: u64 = 0x5000;
    const STREAM: u64 = 0x80 + 4 * 0x20;
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let Attached {
        device,
        mmio,
        endpoint: _endpoint,
        ..
    } = attach::<Hda>(&ram, &clock, None);
    let write = |offset: u64, value: &[u8]| assert!(mmio.view().write(MMIO + offset, value));
    let read = |offset: u64| {
        let mut data = [0; 4];
        assert!(mmio.view().read(MMIO + offset, &mut data));
        u32::from_le_bytes(data)
    };
    write(0x08, &1u32.to_le_bytes());
    for entry in 0..2u64 {
        let at = GuestAddress(LIST + 16 * entry);
        ram.write_obj(BUFFER + 1920 * entry, at).unwrap();
        ram.write_obj([1920u32, 0], GuestAddress(at.0 + 8)).unwrap();
    }
    write(STREAM + 0x08, &3840u32.to_le_bytes());
    write(STREAM + 0x0c, &1u16.to_le_bytes());
    // 48 kHz, 16-bit stereo: 192 bytes a millisecond.
    write(STREAM + 0x12, &0x11u16.to_le_bytes());
    write(STREAM + 0x18, &(LIST as u32).to_le_bytes());
    write(0x70, &(POSITIONS as u32 | 1).to_le_bytes());
    write(STREAM, &(1u32 << 20 | 1 << 1).to_le_bytes());
    device.advance();

    at(&clock, 5);
    assert_eq!(read(STREAM + 0x04), 960);
    at(&clock, 24);
    assert_eq!(read(STREAM + 0x04), 768);
    at(&clock, 161);
    // The wall clock brings the streams up to the time as well.
    read(0x30);
    assert_eq!(
        ram.read_obj::<u32>(GuestAddress(POSITIONS + 4 * 8))
            .unwrap(),
        192
    );
    assert_eq!(read(STREAM + 0x04), 192);
    at(&clock, 168);
    assert_eq!(read(STREAM + 0x04), 1536);
}

#[test]
fn ac97_plays_a_looped_buffer() {
    const LIST: u64 = 0x3000;
    const BUFFER: u64 = 0x4000;
    const MIXER: u64 = PORT;
    const BUS_MASTER: u64 = PORT + 0x100;
    const PCM_OUT: u64 = BUS_MASTER + 0x10;
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let Attached {
        device,
        pio,
        level,
        endpoint: _endpoint,
        ..
    } = attach::<Ac97>(&ram, &clock, None);
    let write = |port: u64, value: &[u8]| assert!(pio.view().write(port, value));
    let read = |port: u64, len: usize| {
        let mut data = [0; 4];
        assert!(pio.view().read(port, &mut data[..len]));
        u32::from_le_bytes(data)
    };

    // The codec semaphore, then variable-rate playback at 48 kHz, unmuted.
    assert_eq!(read(BUS_MASTER + 0x34, 1), 0);
    assert_eq!(read(BUS_MASTER + 0x34, 1), 1);
    write(MIXER + 0x2a, &1u16.to_le_bytes());
    write(MIXER + 0x2c, &44_100u16.to_le_bytes());
    assert_eq!(read(MIXER + 0x2c, 2), 44_100);
    write(MIXER + 0x2c, &48_000u16.to_le_bytes());
    write(MIXER + 0x02, &0u16.to_le_bytes());
    write(MIXER + 0x18, &0x0808u16.to_le_bytes());
    // 32 descriptors of 64 frames each, interrupting on completion.
    ram.write_slice(&signal(64), GuestAddress(BUFFER)).unwrap();
    for entry in 0..32u64 {
        let flags = 128u32 | 1 << 31;
        ram.write_obj([BUFFER as u32, flags], GuestAddress(LIST + 8 * entry))
            .unwrap();
    }
    write(PCM_OUT, &(LIST as u32).to_le_bytes());
    write(PCM_OUT + 0x05, &[31]);
    // Running, interrupting on completion and on the last valid buffer.
    write(PCM_OUT + 0x0b, &[1 | 1 << 2 | 1 << 4]);
    device.advance();

    at(&clock, 1);
    device.advance();
    // 48 frames into the first buffer: 32 of its 128 samples left.
    assert_eq!(read(PCM_OUT + 0x08, 2), 32);
    assert_eq!(read(PCM_OUT + 0x04, 1), 0);
    at(&clock, 2);
    device.advance();
    assert_eq!(read(PCM_OUT + 0x04, 1), 1);
    assert_eq!(read(PCM_OUT + 0x06, 2), 1 << 3);
    assert_eq!(read(BUS_MASTER + 0x30, 4), 1 << 6 | 1 << 8);
    assert!(level.load(Ordering::SeqCst));
    write(PCM_OUT + 0x06, &(1u16 << 3).to_le_bytes());
    assert!(!level.load(Ordering::SeqCst));

    at(&clock, 22);
    device.advance();
    check_signal(&device.output());
    // Past the last valid buffer the channel halts and says so.
    at(&clock, 44);
    device.advance();
    assert_eq!(read(PCM_OUT + 0x06, 2) & 0b111, 0b111);
    assert!(level.load(Ordering::SeqCst));
}
