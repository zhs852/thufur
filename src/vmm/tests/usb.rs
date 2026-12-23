//! The controllers follow schedules in guest memory. A fake host controls
//! when passthrough transfers complete and when the device disappears.
mod common;

use common::Attached;
use std::{
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use thufur_platform::LocalListener;
use thufur_vmm::{
    bus::Bus,
    clock::Clock,
    device::{
        pci::PciDevice,
        usb::{
            IN, Ports, Reply, Run, Setup, Speed, UsbDevice, Wake,
            carrier::{self, Carrier},
            ehci::{self, Ehci},
            hid::Tablet,
            passthrough::{self, Done, Failure, Gone, Host, Hub, Moved, Passthrough},
            uhci::{self, Uhci},
            xhci::{self, Xhci},
        },
    },
    memory::{self, Bytes, GuestAddress, Memory},
    timer::Queue,
    tree::Section,
};

const PORT: u64 = 0x1000;
const MMIO: u64 = 0x1000_0000;

/// A controller decoding its BARs at `PORT` or `MMIO`, mastering the bus.
fn attach<D: PciDevice>(ram: &Memory, clock: &Arc<Clock>, options: D::Options) -> Attached<D> {
    common::attach(ram, clock, options).decode(|_| PORT, MMIO)
}

/// Moves the clock on until `done`.
fn run(clock: &Clock, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ticks = clock.now();
    while !done() {
        assert!(Instant::now() < deadline, "the transfer did not finish");
        ticks += 24_000;
        clock.pause_at(ticks);
        thread::sleep(Duration::from_millis(1));
    }
}

const DESCRIPTOR: [u8; 8] = [0x80, 6, 0, 1, 0, 0, 18, 0];
const SET_ADDRESS: [u8; 8] = [0, 5, 3, 0, 0, 0, 0, 0];
const SET_CONFIGURATION: [u8; 8] = [0, 9, 1, 0, 0, 0, 0, 0];

mod uhci_schedule {
    use super::*;

    pub const SETUP: u32 = 0x2d;
    pub const IN: u32 = 0x69;
    pub const OUT: u32 = 0xe1;
    const ACTIVE: u32 = 1 << 23;

    /// Writes a transfer descriptor of `length` bytes.
    pub fn descriptor(
        ram: &Memory,
        at: u64,
        next: u32,
        pid: u32,
        address: u32,
        endpoint: u32,
        (length, buffer): (u32, u32),
    ) {
        let limit = length.wrapping_sub(1) & 0x7ff;
        let token = limit << 21 | endpoint << 15 | address << 8 | pid;
        for (index, word) in [next, ACTIVE, token, buffer].into_iter().enumerate() {
            ram.write_obj(word, GuestAddress(at + 4 * index as u64))
                .unwrap();
        }
    }

    pub fn finished(ram: &Memory, at: u64) -> bool {
        ram.read_obj::<u32>(GuestAddress(at + 4)).unwrap() & ACTIVE == 0
    }
}

#[test]
fn uhci_enumerates_the_tablet_and_polls_its_reports() {
    use uhci_schedule::{IN, OUT, SETUP, descriptor, finished};
    const LIST: u64 = 0x1000;
    const TD: u64 = 0x2000;
    const SETUP_DATA: u64 = 0x3000;
    const DATA: u64 = 0x3100;
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let queue = Arc::new(Queue::new(Arc::clone(&clock)).unwrap());
    let tablet = Arc::<Tablet>::default();
    let mut devices: [Option<Arc<dyn UsbDevice>>; uhci::PORTS] = Default::default();
    devices[0] = Some(Arc::clone(&tablet) as _);
    let options = uhci::Options {
        devices,
        queue: Arc::clone(&queue),
        ich9: false,
    };
    let Attached {
        device: _uhci,
        pio,
        endpoint: _endpoint,
        ..
    } = attach::<Uhci>(&ram, &clock, options);
    let write = |offset: u64, data: &[u8]| assert!(pio.view().write(PORT + offset, data));
    let read = |offset: u64| {
        let mut data = [0; 2];
        assert!(pio.view().read(PORT + offset, &mut data));
        u16::from_le_bytes(data)
    };
    // A device on the first port, none on the second, and nothing past it.
    assert_eq!(read(0x10), 0x0083);
    assert_eq!(read(0x12), 0x0080);
    assert_eq!(read(0x14), 0xff7f);
    write(0x10, &0x0200u16.to_le_bytes());
    write(0x10, &0x0000u16.to_le_bytes());
    write(0x10, &0x000eu16.to_le_bytes());
    assert_eq!(read(0x10), 0x0085);

    for frame in 0..1024 {
        ram.write_obj(TD as u32, GuestAddress(LIST + 4 * frame))
            .unwrap();
    }
    write(0x08, &(LIST as u32).to_le_bytes());
    write(0x00, &1u16.to_le_bytes());
    assert_eq!(read(0x02) & 0x20, 0);

    let control = |setup: [u8; 8], data: Option<u32>| {
        ram.write_slice(&setup, GuestAddress(SETUP_DATA)).unwrap();
        let chain = [TD, TD + 0x20, TD + 0x40];
        let stages = if let Some(length) = data {
            descriptor(
                &ram,
                chain[1],
                chain[2] as u32 | 4,
                IN,
                0,
                0,
                (length, DATA as u32),
            );
            descriptor(&ram, chain[2], 1, OUT, 0, 0, (0, 0));
            chain[2]
        } else {
            descriptor(&ram, chain[1], 1, IN, 0, 0, (0, 0));
            chain[1]
        };
        descriptor(
            &ram,
            chain[0],
            chain[1] as u32 | 4,
            SETUP,
            0,
            0,
            (8, SETUP_DATA as u32),
        );
        run(&clock, || finished(&ram, stages));
    };
    control(DESCRIPTOR, Some(18));
    let mut device = [0; 18];
    ram.read_slice(&mut device, GuestAddress(DATA)).unwrap();
    assert_eq!(device[..2], [18, 1]);
    assert_eq!(u16::from_le_bytes([device[8], device[9]]), 0x0627);

    control(SET_ADDRESS, None);
    // The old address is gone: the transfer times out and stops.
    ram.write_slice(&SET_CONFIGURATION, GuestAddress(SETUP_DATA))
        .unwrap();
    descriptor(&ram, TD, 1, SETUP, 0, 0, (8, SETUP_DATA as u32));
    run(&clock, || finished(&ram, TD));
    let status = ram.read_obj::<u32>(GuestAddress(TD + 4)).unwrap();
    assert_ne!(status & 1 << 18, 0);

    descriptor(&ram, TD + 0x20, (TD as u32 + 0x40) | 4, IN, 3, 0, (0, 0));
    descriptor(
        &ram,
        TD,
        (TD as u32 + 0x20) | 4,
        SETUP,
        3,
        0,
        (8, SETUP_DATA as u32),
    );
    descriptor(&ram, TD + 0x40, 1, IN, 3, 1, (8, DATA as u32));
    // The report is not there yet: the poll stays active with its NAK.
    run(&clock, || {
        ram.read_obj::<u32>(GuestAddress(TD + 0x44)).unwrap() & 1 << 19 != 0
    });
    assert!(!finished(&ram, TD + 0x40));
    tablet.pointer(0x1234, 0x0567, 1);
    run(&clock, || finished(&ram, TD + 0x40));
    let mut report = [0; 6];
    ram.read_slice(&mut report, GuestAddress(DATA)).unwrap();
    assert_eq!(report, [1, 0x34, 0x12, 0x67, 0x05, 0]);
}

mod ehci_schedule {
    use super::*;

    pub const OUT: u32 = 0;
    pub const IN: u32 = 1;
    pub const SETUP: u32 = 2;
    const ACTIVE: u32 = 1 << 7;
    pub const HALTED: u32 = 1 << 6;

    /// Writes a transfer descriptor of `length` bytes at `buffer`.
    pub fn descriptor(
        ram: &Memory,
        at: u64,
        (next, alternate): (u32, u32),
        pid: u32,
        (length, buffer): (u32, u32),
    ) {
        let token = length << 16 | pid << 8 | ACTIVE;
        for (index, word) in [next, alternate, token, buffer].into_iter().enumerate() {
            ram.write_obj(word, GuestAddress(at + 4 * index as u64))
                .unwrap();
        }
    }

    /// Writes a queue head that links to itself, at the ring's only place.
    pub fn head(ram: &Memory, at: u64, address: u32, endpoint: u32, packet: u32, first: u32) {
        let characteristics = packet << 16 | 1 << 15 | 1 << 14 | 2 << 12 | endpoint << 8 | address;
        let words = [at as u32 | 2, characteristics, 1 << 30, 0, first, 1, 0];
        for (index, word) in words.into_iter().enumerate() {
            ram.write_obj(word, GuestAddress(at + 4 * index as u64))
                .unwrap();
        }
    }

    pub fn token(ram: &Memory, at: u64) -> u32 {
        ram.read_obj(GuestAddress(at + 8)).unwrap()
    }

    pub fn finished(ram: &Memory, at: u64) -> bool {
        token(ram, at) & ACTIVE == 0
    }
}

#[test]
fn ehci_carries_the_guest_tools_carrier_at_high_speed() {
    use ehci_schedule::{HALTED, IN, OUT, SETUP, descriptor, finished, head, token};
    const QUEUE: u64 = 0x1000;
    const TD: u64 = 0x2000;
    const SETUP_DATA: u64 = 0x3000;
    const DATA: u64 = 0x4000;
    let ram = memory::new(&[(0, 0x20000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let queue = Arc::new(Queue::new(Arc::clone(&clock)).unwrap());
    let options = ehci::Options {
        devices: Default::default(),
        queue: Arc::clone(&queue),
        ich9: false,
    };
    let Attached {
        device: ehci,
        mmio,
        level,
        endpoint: _endpoint,
        ..
    } = attach::<Ehci>(&ram, &clock, options);
    let write = |offset: u64, value: u32| {
        assert!(mmio.view().write(MMIO + offset, &value.to_le_bytes()));
    };
    let read = |offset: u64| {
        let mut data = [0; 4];
        assert!(mmio.view().read(MMIO + offset, &mut data));
        u32::from_le_bytes(data)
    };
    const PORT_0: u64 = 0x64;
    assert_eq!(read(0) & 0xff, 0x20);
    assert_eq!(read(4) & 0xf, ehci::PORTS as u32);
    assert_eq!(read(PORT_0), 0x1000);
    write(0x28, 0x3f);

    // The carrier plugs itself in once its session connects.
    let socket = std::env::temp_dir().join(format!("thufur-ehci-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = LocalListener::bind(&socket).unwrap();
    let carrier = Carrier::new(socket.clone(), Arc::clone(&ehci), 0, Speed::High).unwrap();
    let (mut session, _) = listener.accept().unwrap();
    wait(|| read(PORT_0) == 0x1003);
    assert_ne!(read(0x24) & 4, 0);
    assert!(level.load(Ordering::SeqCst));
    write(0x24, 4);
    assert!(!level.load(Ordering::SeqCst));
    write(PORT_0, 0x1002 | 1 << 8);
    write(PORT_0, 0x1000);
    assert_eq!(read(PORT_0), 0x1005);

    write(0x38, QUEUE as u32);
    write(0x20, 1 | 1 << 5);

    let control = |address: u32, setup: [u8; 8], data: Option<u32>| {
        ram.write_slice(&setup, GuestAddress(SETUP_DATA)).unwrap();
        let chain = [TD, TD + 0x20, TD + 0x40];
        let last = if let Some(length) = data {
            descriptor(
                &ram,
                chain[1],
                (chain[2] as u32, 1),
                IN,
                (length, DATA as u32),
            );
            descriptor(&ram, chain[2], (1, 1), OUT, (0, 0));
            chain[2]
        } else {
            descriptor(&ram, chain[1], (1, 1), IN, (0, 0));
            chain[1]
        };
        descriptor(
            &ram,
            chain[0],
            (chain[1] as u32, 1),
            SETUP,
            (8, SETUP_DATA as u32),
        );
        head(&ram, QUEUE, address, 0, 64, TD as u32);
        run(&clock, || finished(&ram, last));
        assert_eq!(token(&ram, last) & HALTED, 0);
    };
    control(0, DESCRIPTOR, Some(18));
    let mut device = [0; 18];
    ram.read_slice(&mut device, GuestAddress(DATA)).unwrap();
    assert_eq!(u16::from_le_bytes([device[8], device[9]]), carrier::VENDOR);
    control(0, SET_ADDRESS, None);
    control(3, SET_CONFIGURATION, None);

    // Bulk OUT reaches the session, and the session's answer comes back
    // through bulk IN as a short packet.
    ram.write_slice(b"ping", GuestAddress(SETUP_DATA)).unwrap();
    descriptor(&ram, TD, (1, 1), OUT, (4, SETUP_DATA as u32));
    head(&ram, QUEUE, 3, 2, 512, TD as u32);
    run(&clock, || finished(&ram, TD));
    let mut received = [0; 4];
    session.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"ping");
    session.write_all(b"pong").unwrap();
    descriptor(&ram, TD + 0x20, (1, 1), IN, (1024, DATA as u32));
    head(&ram, QUEUE, 3, 1, 512, TD as u32 + 0x20);
    run(&clock, || finished(&ram, TD + 0x20));
    assert_eq!(1024 - (token(&ram, TD + 0x20) >> 16 & 0x7fff), 4);
    let mut answer = [0; 4];
    ram.read_slice(&mut answer, GuestAddress(DATA)).unwrap();
    assert_eq!(&answer, b"pong");
    drop(carrier);
    let _ = std::fs::remove_file(socket);
}

/// Writes a TRB with the cycle bit set.
fn trb(ram: &Memory, at: u64, parameter: u64, status: u32, control: u32) {
    ram.write_obj(parameter, GuestAddress(at)).unwrap();
    ram.write_obj(status, GuestAddress(at + 8)).unwrap();
    ram.write_obj(control | 1, GuestAddress(at + 12)).unwrap();
}

/// Writes an xHCI register, a pointer whole.
fn xhci_write(mmio: &Arc<Bus>, offset: u64, value: u64) {
    let wide = matches!(offset, 0x58 | 0x70 | 0x1030 | 0x1038);
    let bytes = &value.to_le_bytes()[..if wide { 8 } else { 4 }];
    assert!(mmio.view().write(MMIO + offset, bytes));
}

/// The tablet answering control requests only once released, as a host
/// device does.
#[derive(Default)]
struct Deferred {
    tablet: Tablet,
    held: AtomicBool,
    wake: Mutex<Option<Wake>>,
}

impl Deferred {
    fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
        let wake = self.wake.lock().unwrap().clone();
        wake.unwrap()();
    }
}

impl UsbDevice for Deferred {
    fn speed(&self) -> Speed {
        self.tablet.speed()
    }

    fn control(&self, setup: &Setup, data: &mut [u8]) -> Reply {
        if self.held.load(Ordering::SeqCst) {
            return Reply::Pending;
        }
        self.tablet.control(setup, data)
    }

    fn transfer(&self, address: u8, data: &mut [u8]) -> Reply {
        self.tablet.transfer(address, data)
    }

    fn reset(&self) {
        self.tablet.reset();
    }

    fn set_wake(&self, wake: Wake) {
        *self.wake.lock().unwrap() = Some(Arc::clone(&wake));
        self.tablet.set_wake(wake);
    }
}

/// FreeBSD's rings: each endpoint ring entry links to a transfer's TDs,
/// whose last Link TRB returns to the entry after it; queuing the same
/// transfer again points that Link TRB one entry further on. A stopped
/// endpoint the doorbell restarts reads as running in its context. The
/// first transfer completes when the device answers it later. Across a
/// suspend, whose resume writes the event ring's registers again, Restore
/// State keeps the events going where Save State left them; with nothing
/// saved it reports a restore error.
#[test]
fn xhci_runs_freebsd_control_transfers_again() {
    const DCBAA: u64 = 0x1000;
    const OUTPUT: u64 = 0x2000;
    const INPUT: u64 = 0x3000;
    const COMMANDS: u64 = 0x4000;
    const SEGMENTS: u64 = 0x5000;
    const EVENTS: u64 = 0x6000;
    const RING: u64 = 0x7000;
    const TD: u64 = 0x8000;
    const DATA: u64 = 0x9000;
    const LINK: u32 = 6 << 10 | 1 << 5;
    let ram = memory::new(&[(0, 0x20000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let mut devices: [Option<Arc<dyn UsbDevice>>; xhci::PORTS] = Default::default();
    let device = Arc::new(Deferred::default());
    devices[0] = Some(Arc::clone(&device) as _);
    let Attached {
        device: xhci,
        mmio,
        endpoint: _endpoint,
        ..
    } = attach::<Xhci>(&ram, &clock, devices);
    let write = |offset, value| xhci_write(&mmio, offset, value);
    // Transfer events: completion code, then endpoint.
    let transfers = || {
        (0..64)
            .map(|index| EVENTS + 16 * index)
            .map_while(|at| {
                let control = ram.read_obj::<u32>(GuestAddress(at + 12)).unwrap();
                (control & 1 != 0).then_some((at, control))
            })
            .filter(|(_, control)| control >> 10 & 0x3f == 32)
            .map(|(at, control)| {
                let status = ram.read_obj::<u32>(GuestAddress(at + 8)).unwrap();
                (status >> 24, control >> 16 & 0x1f)
            })
            .collect::<Vec<_>>()
    };

    write(0x78, 1);
    write(0x70, DCBAA);
    write(0x58, COMMANDS | 1);
    ram.write_obj(EVENTS, GuestAddress(SEGMENTS)).unwrap();
    ram.write_obj(64u32, GuestAddress(SEGMENTS + 8)).unwrap();
    write(0x1028, 1);
    write(0x1030, SEGMENTS);
    write(0x1038, EVENTS);
    write(0x40, 1);
    write(0x440, 1 << 4 | 1 << 9);
    ram.write_obj(OUTPUT, GuestAddress(DCBAA + 8)).unwrap();
    ram.write_obj([0u32, 0b11], GuestAddress(INPUT)).unwrap();
    ram.write_obj(1u32 << 16, GuestAddress(INPUT + 0x24))
        .unwrap();
    ram.write_obj(
        [0, 4 << 3 | 8 << 16, RING as u32 | 1, 0],
        GuestAddress(INPUT + 0x40),
    )
    .unwrap();
    trb(&ram, COMMANDS, 0, 0, 9 << 10);
    trb(&ram, COMMANDS + 16, INPUT, 0, 11 << 10 | 1 << 24);
    // FreeBSD stops the endpoint and moves its dequeue pointer before
    // it reconfigures it, which needs the restart in its context.
    trb(&ram, COMMANDS + 32, 0, 0, 15 << 10 | 1 << 24 | 1 << 16);
    trb(
        &ram,
        COMMANDS + 48,
        RING | 1,
        0,
        16 << 10 | 1 << 24 | 1 << 16,
    );
    write(0x2000, 0);

    let status = || {
        let mut bytes = [0; 4];
        assert!(mmio.view().read(MMIO + 0x44, &mut bytes));
        u32::from_le_bytes(bytes)
    };
    for entry in 0..4 {
        if entry == 2 {
            write(0x40, 0);
            write(0x40, 1 << 8);
            write(0x1028, 1);
            write(0x1030, SEGMENTS);
            write(0x1038, EVENTS);
            write(0x40, 1 << 9);
            assert_eq!(status() & 1 << 10, 0);
            write(0x40, 1);
        }
        ram.write_slice(&[0; 18], GuestAddress(DATA)).unwrap();
        let setup = u64::from_le_bytes(DESCRIPTOR);
        trb(&ram, TD, setup, 8, 2 << 10 | 1 << 6 | 1 << 5 | 3 << 16);
        trb(&ram, TD + 0x10, TD + 0x20, 0, LINK);
        trb(
            &ram,
            TD + 0x20,
            DATA,
            18,
            3 << 10 | 1 << 16 | 1 << 5 | 1 << 2,
        );
        trb(&ram, TD + 0x30, TD + 0x40, 0, LINK);
        trb(&ram, TD + 0x40, 0, 0, 4 << 10 | 1 << 5);
        trb(&ram, TD + 0x50, RING + 16 * (entry + 1), 0, LINK);
        ram.write_obj([0u64; 2], GuestAddress(RING + 16 * (entry + 1)))
            .unwrap();
        trb(&ram, RING + 16 * entry, TD, 0, 6 << 10);
        device.held.store(matches!(entry, 0 | 3), Ordering::SeqCst);
        write(0x2000 + 4, 1);
        if entry == 3 {
            // A replacement on the same port cannot answer the pending request.
            let next = Arc::new(Deferred::default());
            xhci.plug(0, None);
            xhci.plug(0, Some(Arc::clone(&next) as _));
            next.release();
            assert_eq!(ram.read_obj::<u16>(GuestAddress(DATA)).unwrap(), 0);
            break;
        }
        if entry == 0 {
            assert_eq!(transfers(), []);
            device.release();
        }
        assert_eq!(transfers(), vec![(1, 1); 3 * (entry as usize + 1)]);
        let mut descriptor = [0; 2];
        ram.read_slice(&mut descriptor, GuestAddress(DATA)).unwrap();
        assert_eq!(descriptor, [18, 1]);
        let context = ram.read_obj::<u32>(GuestAddress(OUTPUT + 0x20)).unwrap();
        assert_eq!(context & 0b111, 1);
    }
    write(0x40, 0);
    write(0x40, 1 << 9);
    assert_ne!(status() & 1 << 10, 0);
}

/// Commands whose completions find the event ring full wait, unread, for
/// the driver to move its dequeue pointer, and then run on.
#[test]
fn xhci_commands_wait_for_room_in_the_event_ring() {
    const COMMANDS: u64 = 0x1000;
    const SEGMENTS: u64 = 0x2000;
    const EVENTS: u64 = 0x3000;
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let Attached { mmio, .. } = attach::<Xhci>(&ram, &clock, Default::default());
    let write = |offset, value| xhci_write(&mmio, offset, value);
    // Each slot of the four-entry event ring: its cycle bit and command.
    let events = || {
        (0..4)
            .map(|index| {
                let at = EVENTS + 16 * index;
                let control = ram.read_obj::<u32>(GuestAddress(at + 12)).unwrap();
                let command = ram.read_obj::<u64>(GuestAddress(at)).unwrap();
                (control & 1, command.saturating_sub(COMMANDS) / 16)
            })
            .collect::<Vec<_>>()
    };
    for index in 0..8 {
        trb(&ram, COMMANDS + 16 * index, 0, 0, 23 << 10);
    }
    ram.write_obj(EVENTS, GuestAddress(SEGMENTS)).unwrap();
    ram.write_obj(4u32, GuestAddress(SEGMENTS + 8)).unwrap();
    write(0x58, COMMANDS | 1);
    write(0x1028, 1);
    write(0x1030, SEGMENTS);
    write(0x1038, EVENTS);
    // No port change events: the empty ports' connect changes are seen.
    for port in 0..xhci::PORTS as u64 {
        write(0x440 + 16 * port, 0x7f << 17);
    }
    write(0x40, 1);
    write(0x2000, 0);
    assert_eq!(events(), [(1, 0), (1, 1), (1, 2), (0, 0)]);
    // The last command has not run yet: a Disable Slot in its place fails.
    trb(&ram, COMMANDS + 16 * 7, 0, 0, 10 << 10);
    write(0x1038, EVENTS + 48);
    assert_eq!(events(), [(0, 4), (0, 5), (1, 2), (1, 3)]);
    write(0x1038, EVENTS + 32);
    assert_eq!(events(), [(0, 4), (0, 5), (0, 6), (0, 7)]);
    let status = ram.read_obj::<u32>(GuestAddress(EVENTS + 48 + 8)).unwrap();
    assert_eq!(status >> 24, 11);
}

/// A command ring that links back into itself runs 256 commands for each
/// ring of the doorbell, as QEMU's does, instead of holding the ringing
/// thread for good.
#[test]
fn xhci_runs_a_bounded_number_of_commands_a_doorbell() {
    const COMMANDS: u64 = 0x1000;
    const SEGMENTS: u64 = 0x2000;
    const EVENTS: u64 = 0x4000;
    const SIZE: u64 = 1024;
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let Attached { mmio, .. } = attach::<Xhci>(&ram, &clock, Default::default());
    let write = |offset, value| xhci_write(&mmio, offset, value);
    let completions = || {
        (0..SIZE)
            .filter(|index| {
                let control = ram
                    .read_obj::<u32>(GuestAddress(EVENTS + 16 * index + 12))
                    .unwrap();
                control & 1 != 0 && control >> 10 & 0x3f == 33
            })
            .count()
    };
    trb(&ram, COMMANDS, 0, 0, 23 << 10);
    trb(&ram, COMMANDS + 16, COMMANDS, 0, 6 << 10);
    ram.write_obj(EVENTS, GuestAddress(SEGMENTS)).unwrap();
    ram.write_obj(SIZE as u32, GuestAddress(SEGMENTS + 8))
        .unwrap();
    write(0x58, COMMANDS | 1);
    write(0x1028, 1);
    write(0x1030, SEGMENTS);
    write(0x1038, EVENTS);
    for port in 0..xhci::PORTS as u64 {
        write(0x440 + 16 * port, 0x7f << 17);
    }
    write(0x40, 1);
    write(0x2000, 0);
    assert_eq!(completions(), 256);
    write(0x2000, 0);
    assert_eq!(completions(), 512);
}

/// Records what is plugged into each port.
#[derive(Clone, Default)]
struct Plugs(Arc<Mutex<Vec<(usize, bool)>>>);

impl Ports for Plugs {
    fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        self.0.lock().unwrap().push((port, device.is_some()));
    }
}

fn wait(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn request(
    device: &dyn UsbDevice,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
) -> Vec<u8> {
    let setup = Setup {
        request_type,
        request,
        value,
        index,
        length: 512,
    };
    let mut data = vec![0; 512];
    match device.control(&setup, &mut data) {
        Reply::Done(moved) => data.truncate(moved),
        reply => panic!("the request failed: {reply:?}"),
    }
    data
}

#[test]
fn the_carrier_moves_bytes_and_returns_on_each_connection() {
    let socket = std::env::temp_dir().join(format!("thufur-carrier-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = LocalListener::bind(&socket).unwrap();
    let plugs = Plugs::default();
    let device = Carrier::new(socket.clone(), plugs.clone(), 5, Speed::Super).unwrap();
    let (session, _) = listener.accept().unwrap();
    wait(|| plugs.0.lock().unwrap().as_slice() == [(5, true)]);

    // The BOS names the descriptor set's vendor code, which returns WinUSB
    // and the device interface.
    let bos = request(&*device, 0x80, 6, 0x0f00, 0);
    let platform = &bos[bos.len() - 28..];
    assert_eq!(platform[..4], [28, 16, 5, 0]);
    let (length, code) = (
        u16::from_le_bytes([platform[24], platform[25]]),
        platform[26],
    );
    let set = request(&*device, 0xc0, code, 0, 7);
    assert_eq!(set.len(), usize::from(length));
    assert_eq!(u16::from_le_bytes([set[8], set[9]]), length);
    assert!(set.windows(6).any(|window| window == b"WINUSB"));
    let guid: Vec<u8> = carrier::INTERFACE
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert!(set.windows(guid.len()).any(|window| window == guid));

    // Bulk OUT reaches the session in order, pending transfers asked again
    // as the carrier wakes the controller.
    let woken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&woken);
    device.set_wake(Arc::new(move || flag.store(true, Ordering::SeqCst)));
    let sent: Vec<u8> = (0..300_000u32).map(|n| n as u8 ^ (n >> 8) as u8).collect();
    let reader = thread::spawn({
        let mut session = session.try_clone().unwrap();
        move || {
            let mut received = vec![0; 300_000];
            session.read_exact(&mut received).unwrap();
            received
        }
    });
    for chunk in sent.chunks(16 * 1024) {
        wait(|| device.transfer(2, &mut chunk.to_vec()) == Reply::Done(chunk.len()));
    }
    assert_eq!(reader.join().unwrap(), sent);

    // The session's bytes leave through bulk IN, at most a transfer at a time.
    let writer = thread::spawn({
        let (mut session, sent) = (session.try_clone().unwrap(), sent.clone());
        move || session.write_all(&sent).unwrap()
    });
    let mut received: Vec<u8> = Vec::new();
    let mut buffer = vec![0; 1024 * 1024];
    while received.len() < sent.len() {
        match device.transfer(IN | 1, &mut buffer) {
            Reply::Done(moved) => {
                assert!(moved <= 64 * 1024);
                received.extend(&buffer[..moved]);
            }
            reply => {
                assert_eq!(reply, Reply::Pending);
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
    writer.join().unwrap();
    assert_eq!(received, sent);
    assert!(woken.load(Ordering::SeqCst));

    // A closed connection takes the carrier off its port until the next, and
    // so does a restore.
    drop(session);
    let (session, _) = listener.accept().unwrap();
    wait(|| plugs.0.lock().unwrap().as_slice() == [(5, true), (5, false), (5, true)]);
    let port = carrier::Port(Arc::clone(&device));
    let saved = port.save().unwrap();
    port.restore(&saved.state, &mut |_| Ok(())).unwrap();
    let (_session, _) = listener.accept().unwrap();
    wait(|| plugs.0.lock().unwrap().len() == 5);
    assert_eq!(plugs.0.lock().unwrap()[3..], [(5, false), (5, true)]);
    drop(session);

    // At high speed the device reports USB 2.1, so that Windows asks for its
    // BOS, which then holds the USB 2.0 extension and the platform alone.
    let high = Carrier::new(socket.clone(), Plugs::default(), 3, Speed::High).unwrap();
    let device = request(&*high, 0x80, 6, 0x0100, 0);
    assert_eq!(u16::from_le_bytes([device[2], device[3]]), 0x0210);
    let bos = request(&*high, 0x80, 6, 0x0f00, 0);
    assert_eq!(
        (bos[4], usize::from(u16::from_le_bytes([bos[2], bos[3]]))),
        (2, bos.len())
    );
    let _ = std::fs::remove_file(&socket);
}

/// A host device that keeps what the passthrough device starts, for the
/// test to answer.
struct FakeHost {
    speed: Speed,
    started: Mutex<Vec<(String, Done)>>,
    runs: Mutex<Vec<(u8, Run, Moved)>>,
    aborted: Mutex<Vec<u8>>,
    watched: Mutex<Option<Gone>>,
}

impl FakeHost {
    fn new(speed: Speed) -> Self {
        Self {
            speed,
            started: Mutex::default(),
            runs: Mutex::default(),
            aborted: Mutex::default(),
            watched: Mutex::default(),
        }
    }

    /// The device leaves the host.
    fn leave(&self) {
        let gone = self.watched.lock().unwrap().take();
        gone.expect("the device watches its host")();
    }

    fn start(&self, what: String, done: Done) {
        self.started.lock().unwrap().push((what, done));
    }

    /// Answers the transfer started as `what`.
    fn answer(&self, what: &str, answer: passthrough::Answer) {
        let mut started = self.started.lock().unwrap();
        let at = started
            .iter()
            .position(|(started, _)| started == what)
            .unwrap_or_else(|| panic!("{what} was not started"));
        let (_, done) = started.remove(at);
        drop(started);
        done(answer);
    }

    fn started(&self) -> Vec<String> {
        let started = self.started.lock().unwrap();
        started.iter().map(|(what, _)| what.clone()).collect()
    }
}

impl Host for FakeHost {
    fn speed(&self) -> Speed {
        self.speed
    }

    fn control(&self, setup: Setup, _: Vec<u8>, done: Done) {
        self.start(format!("control {:#x}", setup.request), done);
    }

    fn transfer(&self, address: u8, data: Vec<u8>, done: Done) {
        self.start(format!("transfer {address:#x} {}", data.len()), done);
    }

    fn queue(&self, address: u8, run: Run, moved: Moved) {
        self.runs.lock().unwrap().push((address, run, moved));
    }

    fn configure(&self, value: u8, done: Done) {
        self.start(format!("configure {value}"), done);
    }

    fn select(&self, interface: u8, alternate: u8, done: Done) {
        self.start(format!("select {interface} {alternate}"), done);
    }

    fn clear_halt(&self, address: u8, done: Done) {
        self.start(format!("clear {address:#x}"), done);
    }

    fn abort(&self, address: u8) {
        self.aborted.lock().unwrap().push(address);
    }

    fn watch(&self, gone: Gone) {
        *self.watched.lock().unwrap() = Some(gone);
    }
}

#[test]
fn a_host_device_passes_through_and_leaves() {
    let host = Arc::new(FakeHost::new(Speed::High));
    let device = Passthrough::new(Arc::clone(&host) as _);
    let woken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&woken);
    device.set_wake(Arc::new(move || flag.store(true, Ordering::SeqCst)));
    let gone = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&gone);
    device.on_gone(Box::new(move || flag.store(true, Ordering::SeqCst)));

    // A request waits for the host's answer, which wakes the controller
    // and is the reply when the controller asks again.
    let setup = Setup::from_bytes(DESCRIPTOR);
    let mut data = [0; 18];
    assert_eq!(device.control(&setup, &mut data), Reply::Pending);
    assert_eq!(device.control(&setup, &mut data), Reply::Pending);
    assert_eq!(host.started(), ["control 0x6"]);
    host.answer("control 0x6", Ok(vec![18, 1, 0, 2]));
    assert!(woken.swap(false, Ordering::SeqCst));
    assert_eq!(device.control(&setup, &mut data), Reply::Done(4));
    assert_eq!(data[..4], [18, 1, 0, 2]);

    // Selecting the configuration and an alternate setting, and clearing a
    // halt, are the host's own calls.
    for (bytes, call) in [
        (SET_CONFIGURATION, "configure 1"),
        ([1, 0x0b, 2, 0, 1, 0, 0, 0], "select 1 2"),
        ([2, 1, 0, 0, 0x81, 0, 0, 0], "clear 0x81"),
    ] {
        let setup = Setup::from_bytes(bytes);
        assert_eq!(device.control(&setup, &mut []), Reply::Pending);
        host.answer(call, Ok(Vec::new()));
        assert_eq!(device.control(&setup, &mut []), Reply::Done(0));
    }

    // SET_ADDRESS and SET_FEATURE (TEST_MODE) never reach the host.
    let address = Setup::from_bytes([0, 5, 3, 0, 0, 0, 0, 0]);
    assert_eq!(device.control(&address, &mut []), Reply::Done(0));
    let test = Setup::from_bytes([0, 3, 2, 0, 0, 4, 0, 0]);
    assert_eq!(device.control(&test, &mut []), Reply::Stall);
    assert!(host.started().is_empty());

    // A cancelled transfer is aborted at the host, and its late answer
    // goes nowhere: the next transfer is the host's next.
    woken.store(false, Ordering::SeqCst);
    let mut packet = [7; 64];
    assert_eq!(device.transfer(2, &mut packet), Reply::Pending);
    device.cancel(2);
    assert_eq!(*host.aborted.lock().unwrap(), [2]);
    host.answer("transfer 0x2 64", Ok(vec![7; 64]));
    assert!(!woken.load(Ordering::SeqCst));
    assert_eq!(device.transfer(2, &mut packet[..31]), Reply::Pending);
    host.answer("transfer 0x2 31", Ok(vec![7; 31]));
    assert_eq!(device.transfer(2, &mut packet[..31]), Reply::Done(31));

    // A stall and a bus failure reach the guest as such.
    assert_eq!(device.transfer(IN | 1, &mut packet), Reply::Pending);
    host.answer("transfer 0x81 64", Err(Failure::Stall));
    assert_eq!(device.transfer(IN | 1, &mut packet), Reply::Stall);
    assert_eq!(device.transfer(IN | 1, &mut packet), Reply::Pending);
    host.answer("transfer 0x81 64", Err(Failure::Error));
    assert_eq!(device.transfer(IN | 1, &mut packet), Reply::Error);

    // The hub gives a high-speed device a USB 2 port; a device that left
    // the host says so once.
    let plugs = Plugs::default();
    let hub = Hub::default()
        .ports(plugs.clone(), [2, 3], passthrough::USB2)
        .ports(plugs.clone(), [4], passthrough::SUPER);
    assert_eq!(hub.plug(9, Arc::clone(&device)), Ok(2));
    assert!(hub.plug(9, Arc::clone(&device)).is_err());
    assert_eq!(device.transfer(IN | 3, &mut packet), Reply::Pending);
    host.answer("transfer 0x83 64", Err(Failure::Gone));
    assert!(gone.load(Ordering::SeqCst));
    assert!(hub.unplug(9));
    assert!(!hub.unplug(9));
    assert_eq!(*plugs.0.lock().unwrap(), [(2, true), (2, false)]);

    // A save carries no host device: the restored controller finds its port
    // empty and tells the guest.
    let ram = memory::new(&[(0, 0x10000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let Attached {
        device: saved,
        endpoint: _endpoint,
        ..
    } = attach::<Xhci>(&ram, &clock, Default::default());
    saved.plug(2, Some(device as _));
    let state = saved.section().save().unwrap().state;
    let Attached {
        device: restored,
        mmio,
        endpoint: _endpoint,
        ..
    } = attach::<Xhci>(&ram, &clock, Default::default());
    restored.section().restore(&state, &mut |_| Ok(())).unwrap();
    let mut portsc = [0; 4];
    assert!(mmio.view().read(MMIO + 0x440 + 2 * 16, &mut portsc));
    let portsc = u32::from_le_bytes(portsc);
    // Not connected, connect status changed.
    assert_eq!((portsc & 1, portsc >> 17 & 1), (0, 1));
}

/// The host gets an isochronous endpoint's packets as the driver queues
/// them, before it answered the ones before, and the driver sees each packet
/// complete in order: whole, short, or lost without halting the endpoint. A
/// stopped endpoint takes its packets back.
#[test]
fn isochronous_packets_run_ahead_and_complete_in_order() {
    const DCBAA: u64 = 0x1000;
    const OUTPUT: u64 = 0x2000;
    const INPUT: u64 = 0x3000;
    const COMMANDS: u64 = 0x4000;
    const SEGMENTS: u64 = 0x5000;
    const EVENTS: u64 = 0x6000;
    const RINGS: [u64; 2] = [0x7000, 0x8000];
    const DATA: u64 = 0x9000;
    const ISOCH: u32 = 5 << 10 | 1 << 31;
    const IOC: u32 = 1 << 5;
    let ram = memory::new(&[(0, 0x20000)]).unwrap();
    let clock = Arc::new(Clock::paused_at(0));
    let (host, device, _) = host_device(Speed::High);
    let mut devices: [Option<Arc<dyn UsbDevice>>; xhci::PORTS] = Default::default();
    devices[0] = Some(Arc::clone(&device) as _);
    let Attached {
        device: _xhci,
        mmio,
        endpoint: _endpoint,
        ..
    } = attach::<Xhci>(&ram, &clock, devices);
    let write = |offset, value| xhci_write(&mmio, offset, value);
    let events = |from: usize| {
        (from..64)
            .map(|index| GuestAddress(EVENTS + 16 * index as u64))
            .map(|at| ram.read_obj::<[u32; 4]>(at).unwrap())
            .take_while(|event| event[3] & 1 != 0)
            // TRB address, completion code, bytes left, endpoint.
            .map(|[address, _, status, control]| {
                let left = status & 0xff_ffff;
                (u64::from(address), status >> 24, left, control >> 16 & 0x1f)
            })
            .collect::<Vec<_>>()
    };
    write(0x78, 1);
    write(0x70, DCBAA);
    write(0x58, COMMANDS | 1);
    ram.write_obj([EVENTS, 64], GuestAddress(SEGMENTS)).unwrap();
    write(0x1028, 1);
    write(0x1030, SEGMENTS);
    write(0x1038, EVENTS);
    ram.write_obj(OUTPUT, GuestAddress(DCBAA + 8)).unwrap();
    // The default pipe, then the isochronous endpoints 1 OUT and 1 IN.
    ram.write_obj(1u32 << 16, GuestAddress(INPUT + 0x24))
        .unwrap();
    for (index, kind, ring) in [(1, 4, 0xa000), (2, 1, RINGS[0]), (3, 5, RINGS[1])] {
        let context = [0, kind << 3, ring as u32 | 1, 0];
        ram.write_obj(context, GuestAddress(INPUT + 0x20 * (index + 1)))
            .unwrap();
    }
    let command = |index: u64, parameter: u64, control: u32| {
        trb(&ram, COMMANDS + 16 * index, parameter, 0, control);
        write(0x2000, 0);
    };
    let contexts = |added: u32| ram.write_obj([0, added], GuestAddress(INPUT)).unwrap();
    write(0x40, 1);
    write(0x440, 1 << 4 | 1 << 9);
    let configure = Setup::from_bytes(SET_CONFIGURATION);
    device.control(&configure, &mut []);
    host.answer("configure 1", Ok(Vec::new()));
    assert_eq!(device.control(&configure, &mut []), Reply::Done(0));
    command(0, 0, 9 << 10);
    contexts(0b11);
    command(1, INPUT, 11 << 10 | 1 << 24);
    contexts(0b1100);
    command(2, INPUT, 12 << 10 | 1 << 24);
    let seen = events(0).len();

    // An OUT packet in two parts, then one more, reach the host at once.
    ram.write_slice(b"abcdef", GuestAddress(DATA)).unwrap();
    let [out, input] = RINGS;
    trb(&ram, out, DATA, 2, ISOCH | 1 << 4);
    trb(&ram, out + 0x10, DATA + 2, 1, 1 << 10 | IOC);
    trb(&ram, out + 0x20, DATA + 3, 3, ISOCH | IOC);
    write(0x2004, 2);
    let (address, mut run, moved) = host.runs.lock().unwrap().pop().unwrap();
    let lengths: Vec<_> = run.packets.iter().map(|packet| packet.length).collect();
    assert_eq!(
        (address, &run.data[..], &lengths[..]),
        (1, &b"abcdef"[..], &[3, 3][..])
    );
    for packet in &mut run.packets {
        packet.moved = Some(3);
    }
    moved(run);
    // Then the ring ran empty.
    let done = [(out + 0x10, 1, 0, 2), (out + 0x20, 1, 0, 2), (0, 14, 0, 2)];
    assert_eq!(events(seen), done);

    // The second IN run starts while the host has the first.
    trb(&ram, input, DATA, 8, ISOCH | IOC);
    trb(&ram, input + 0x10, DATA + 8, 8, ISOCH | IOC);
    write(0x2004, 3);
    trb(&ram, input + 0x20, DATA + 16, 8, ISOCH | IOC);
    write(0x2004, 3);
    let mut runs = std::mem::take(&mut *host.runs.lock().unwrap());
    assert_eq!(runs.len(), 2);
    let (_, last, last_moved) = runs.pop().unwrap();
    let (address, mut run, moved) = runs.pop().unwrap();
    assert_eq!(
        (address, run.packets.len(), last.packets.len()),
        (IN | 1, 2, 1)
    );
    run.data[8..11].copy_from_slice(b"xyz");
    run.packets[1].moved = Some(3);
    moved(run);
    let done = [(input, 4, 8, 3), (input + 0x10, 13, 5, 3)];
    assert_eq!(events(seen + 3), done);
    let mut data = [0; 11];
    ram.read_slice(&mut data, GuestAddress(DATA)).unwrap();
    assert_eq!(&data, b"abcdef\0\0xyz");

    // Stopping the endpoint gives the last one back; its late answer goes
    // nowhere.
    command(3, 0, 15 << 10 | 1 << 24 | 3 << 16);
    assert_eq!(*host.aborted.lock().unwrap(), [IN | 1]);
    last_moved(last);
    let events = events(seen + 5);
    assert_eq!((events.len(), events[0]), (2, (input + 0x20, 27, 0, 3)));
}

/// A passthrough device on its own fake host, and whether it said it left.
fn host_device(speed: Speed) -> (Arc<FakeHost>, Arc<Passthrough>, Arc<AtomicBool>) {
    let host = Arc::new(FakeHost::new(speed));
    let device = Passthrough::new(Arc::clone(&host) as _);
    let gone = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&gone);
    device.on_gone(Box::new(move || flag.store(true, Ordering::SeqCst)));
    (host, device, gone)
}

/// A device that leaves the host with no transfer moving leaves its port at
/// once, and the same device enumerating again on the host, a new one to
/// it, takes the port it freed; one that left before anyone asked says so
/// when asked.
#[test]
fn a_host_device_leaves_its_port_at_once_and_returns() {
    let plugs = Plugs::default();
    let hub = Arc::new(Hub::default().ports(plugs.clone(), [1], passthrough::USB1));
    let (host, device, _) = host_device(Speed::Full);
    let unplug = Arc::clone(&hub);
    device.on_gone(Box::new(move || assert!(unplug.unplug(1))));
    assert_eq!(hub.plug(1, Arc::clone(&device)), Ok(1));
    host.leave();
    let (_, returned, _) = host_device(Speed::Full);
    assert_eq!(hub.plug(2, returned), Ok(1));
    assert_eq!(*plugs.0.lock().unwrap(), [(1, true), (1, false), (1, true)]);

    let (host, device, _) = host_device(Speed::Full);
    host.leave();
    let told = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&told);
    device.on_gone(Box::new(move || flag.store(true, Ordering::SeqCst)));
    assert!(told.load(Ordering::SeqCst));
}
