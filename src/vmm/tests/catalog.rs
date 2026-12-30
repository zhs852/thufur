//! The TPM restores in place because libtpms runs once per process and
//! re-encodes its volatile clock; the display needs a VM and render backend
//! and has its own suites.
mod common;

use common::Level;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use thufur_vmm::{
    bus::Bus,
    clock::Clock,
    device::system::gic::Gic,
    device::{
        network::pcnet::Pcnet,
        network::rtl8139::Rtl8139,
        network::vmxnet3::Vmxnet3,
        pci::{Bar, Context, Dma, Endpoint, Extra, Function, Link, PciDevice},
        sound::ac97::Ac97,
        sound::es1371::Es1371,
        sound::hda::Hda,
        storage::ahci::Ahci,
        storage::ata::{Drive, Optical},
        storage::scsi::Cdrom,
        system::battery::{Battery, Status},
        system::fw_cfg::FwCfg,
        system::ged::Ged,
        system::pflash::{self, Pflash},
        system::pl011::Pl011,
        system::pl031::Pl031,
        system::tpm_tis::TpmTis,
        usb::ehci::{self, Ehci},
        usb::hid::{Keyboard, Tablet},
        usb::uhci::{self, Uhci},
        usb::xhci::Xhci,
    },
    host::tpm::Engine,
    memory::{self, Bytes, GuestAddress, Memory},
    snapshot::Snapshot,
    timer::Queue,
    tree::{Section, Snap},
};

const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const MEMORY: [u64; 2] = [0x1000_0000, 0x2000_0000];
const PORTS: [u64; 2] = [0x1000, 0x8000];

struct Placed<D> {
    device: Arc<D>,
    endpoint: Arc<Endpoint>,
    link: Arc<Link>,
    dma: Dma,
    mmio: Arc<Bus>,
    pio: Arc<Bus>,
    level: Arc<AtomicBool>,
    bars: Vec<(usize, Bar)>,
}

fn place<D: PciDevice>(ram: &Memory, options: D::Options) -> Placed<D> {
    let (mmio, pio) = (Arc::new(Bus::default()), Arc::new(Bus::default()));
    let level = Arc::new(AtomicBool::default());
    let link = Link::new(Box::new(Level(Arc::clone(&level))), None);
    let dma = Dma::new(ram.clone(), Arc::clone(&link));
    let context = Context {
        dma: dma.clone(),
        link: Arc::clone(&link),
        clock: Arc::new(Clock::paused_at(0)),
        ram: None,
    };
    let device = D::build(context, options).unwrap();
    let windows = device.bars();
    let bars = windows
        .iter()
        .enumerate()
        .filter_map(|(index, bar)| bar.as_ref().map(|(bar, _)| (index, *bar)))
        .collect();
    let endpoint = Endpoint::new(
        D::IDENTITY,
        windows,
        Extra::default(),
        &mmio,
        &pio,
        Arc::clone(&link),
    );
    device.attached(&endpoint);
    Placed {
        device,
        endpoint,
        link,
        dma,
        mmio,
        pio,
        level,
        bars,
    }
}

impl<D> Placed<D> {
    fn config(&self, offset: u16) -> u32 {
        let mut data = [0; 4];
        self.endpoint.read_config(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn set_config(&self, offset: u16, value: u32) {
        self.endpoint.write_config(offset, &value.to_le_bytes());
    }

    fn program(&self, place: usize) {
        for &(index, bar) in &self.bars {
            let base = match bar {
                Bar::Io(_) => PORTS[place] + 0x100 * index as u64,
                _ => MEMORY[place] + 0x10_0000 * index as u64,
            };
            self.set_config(0x10 + 4 * index as u16, base as u32);
            if matches!(bar, Bar::Memory64(_) | Bar::Prefetch64(_)) {
                self.set_config(0x14 + 4 * index as u16, 0);
            }
        }
    }

    fn decodes(&self, place: usize) -> Vec<bool> {
        self.bars
            .iter()
            .map(|&(index, bar)| {
                let mut data = [0; 4];
                match bar {
                    Bar::Io(_) => self
                        .pio
                        .view()
                        .read(PORTS[place] + 0x100 * index as u64, &mut data),
                    _ => self
                        .mmio
                        .view()
                        .read(MEMORY[place] + 0x10_0000 * index as u64, &mut data),
                }
            })
            .collect()
    }
}

fn check<D: PciDevice>(name: &str, options: impl Fn() -> D::Options) {
    let ram = memory::new(&[(0, 0x10_0000)]).unwrap();
    let placed = place::<D>(&ram, options());
    assert_eq!(
        placed.config(0) & 0xffff,
        u32::from(D::IDENTITY.vendor),
        "{name}"
    );
    assert!(!placed.bars.is_empty(), "{name}");
    let (all, none) = (
        vec![true; placed.bars.len()],
        vec![false; placed.bars.len()],
    );

    for &(index, bar) in &placed.bars {
        let offset = 0x10 + 4 * index as u16;
        placed.set_config(offset, u32::MAX);
        let size = match bar {
            Bar::Memory32(size)
            | Bar::Prefetch32(size)
            | Bar::Memory64(size)
            | Bar::Prefetch64(size)
            | Bar::Io(size) => size,
        };
        let mask = !(size as u32 - 1);
        assert_eq!(placed.config(offset) & mask, mask, "{name} BAR {index}");
    }

    placed.program(0);
    assert_eq!(placed.decodes(0), none, "{name} decodes before enabled");
    placed.set_config(0x04, 0b11);
    assert_eq!(placed.decodes(0), all, "{name}");
    placed.program(1);
    assert_eq!(placed.decodes(0), none, "{name} still decodes where it was");
    assert_eq!(placed.decodes(1), all, "{name}");
    placed.set_config(0x04, 0);
    assert_eq!(placed.decodes(1), none, "{name} decodes once disabled");

    assert_eq!(placed.config(0x3c) >> 8 & 0xff, 1, "{name}");
    placed.link.interrupt(true);
    assert!(placed.level.load(Ordering::SeqCst), "{name}");
    assert_ne!(placed.config(0x04) & 1 << 19, 0, "{name}");
    placed.set_config(0x04, 1 << 10);
    assert!(
        !placed.level.load(Ordering::SeqCst),
        "{name} interrupts disabled"
    );
    placed.set_config(0x04, 0);
    assert!(placed.level.load(Ordering::SeqCst), "{name}");
    placed.link.interrupt(false);

    ram.write_obj(0x5448_5546u32, GuestAddress(0x100)).unwrap();
    assert!(
        placed.dma.read_obj::<u32>(GuestAddress(0x100)).is_err(),
        "{name}"
    );
    assert!(
        placed.dma.write_obj(0u32, GuestAddress(0x100)).is_err(),
        "{name}"
    );
    placed.set_config(0x04, 0b111);
    assert_eq!(
        placed.dma.read_obj::<u32>(GuestAddress(0x100)).unwrap(),
        0x5448_5546,
        "{name}"
    );

    let saved = placed.device.section().save().unwrap().state;
    let config = placed.endpoint.save();
    let copy = place::<D>(&ram, options());
    copy.endpoint.restore(config).unwrap();
    copy.device
        .section()
        .restore(&saved, &mut |_| Ok(()))
        .unwrap();
    assert_eq!(copy.decodes(1), all, "{name} restored");
    assert_eq!(copy.device.section().save().unwrap().state, saved, "{name}");
}

#[test]
fn pci_catalog_entries_share_the_pci_core() {
    check::<Ahci>("AHCI", || {
        let optical = Optical::new(Cdrom::new(None), "DVD", "1");
        [None, Some(Drive::Optical(optical)), None, None, None, None]
    });
    check::<Xhci>("xHCI", Default::default);
    let queue = Arc::new(Queue::new(Arc::new(Clock::paused_at(0))).unwrap());
    check::<Uhci>("UHCI", || uhci::Options {
        devices: Default::default(),
        queue: Arc::clone(&queue),
        ich9: false,
    });
    check::<Ehci>("EHCI", || ehci::Options {
        devices: Default::default(),
        queue: Arc::clone(&queue),
        ich9: false,
    });
    check::<Vmxnet3>("vmxnet3", || MAC);
    check::<Rtl8139>("RTL8139", || MAC);
    check::<Pcnet>("PCnet", || MAC);
    check::<Hda>("HD Audio", || None);
    check::<Ac97>("AC97", || None);
    check::<Es1371>("ES1371", || ());
}

fn round_trip(name: &str, device: Arc<dyn Section>, copy: Arc<dyn Section>) {
    let saved = device.save().unwrap().state;
    copy.restore(&saved, &mut |_| Ok(())).unwrap();
    assert_eq!(copy.save().unwrap().state, saved, "{name}");
}

fn snap<T: Snapshot + Send + Sync + 'static>(device: T) -> Arc<dyn Section> {
    Arc::new(Snap(Arc::new(device)))
}

#[test]
fn platform_and_usb_devices_round_trip() {
    let ram = memory::new(&[(0, 0x1_0000)]).unwrap();
    let flash = || {
        let bank = memory::new(&[(0, 0x4_0000)]).unwrap();
        Pflash::new(bank, 0, pflash::ARM, None, Box::new(|_| Ok(()))).unwrap()
    };
    let status = Status {
        present: true,
        online: true,
        percent: 80,
        ..Status::default()
    };
    let battery = || Battery::new(status, Box::new(|| {})).unwrap();
    let files = || vec![("etc/thufur".to_owned(), b"thufur".to_vec())];
    let ged = || Ged::new(Box::new(Level(Arc::default())));
    let log = Arc::<Mutex<Vec<u8>>>::default();
    let uart = || Pl011::new(Box::new(Writer(Arc::clone(&log))), None);
    let gic = || Arc::try_unwrap(Gic::new(2, 64).unwrap()).ok().unwrap();
    for (name, device, copy) in [
        ("flash", snap(flash()), snap(flash())),
        ("PL011", snap(uart()), snap(uart())),
        ("PL031", snap(Pl031::new(3600)), snap(Pl031::new(3600))),
        (
            "fw_cfg",
            snap(FwCfg::new(ram.clone(), files(), Vec::new()).unwrap()),
            snap(FwCfg::new(ram.clone(), files(), Vec::new()).unwrap()),
        ),
        ("GED", snap(ged()), snap(ged())),
        ("battery", snap(battery()), snap(battery())),
        ("GIC", snap(gic()), snap(gic())),
        (
            "keyboard",
            snap(Keyboard::default()),
            snap(Keyboard::default()),
        ),
        ("tablet", snap(Tablet::default()), snap(Tablet::default())),
    ] {
        round_trip(name, device, copy);
    }
    let state = std::env::temp_dir().join(format!("thufur-catalog-{}.tpm", std::process::id()));
    let tpm = TpmTis::new(Engine::start(state.clone()).unwrap());
    let saved = Section::save(&tpm).unwrap().state;
    Section::restore(&tpm, &saved, &mut |_| Ok(())).unwrap();
    let _ = std::fs::remove_file(state);
}

struct Writer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Writer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
