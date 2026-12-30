//! Q35 MCH and ICH9 LPC PCI identities stay fixed so guests find the devices
//! they installed on.
use super::{
    piix::{Irq, Pirqs, Shadow, Space, apply_pam},
    power::{self, Gpe, Power, Registers},
};
use crate::{
    Result,
    bus::{Bus, Device, Placed},
    device::{
        pci::{Context, Ecam, Identity, PciDevice, Vendor},
        reply,
    },
    irq::Line,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use std::sync::{Arc, Mutex, OnceLock, Weak};

const SUBSYSTEM_VENDOR: u16 = 0x1af4;
const SUBSYSTEM: u16 = 0x1100;

pub const ECAM_BIOS: u64 = 0xb000_0000;
pub const ECAM_OVMF: u64 = 0xe000_0000;
pub const ECAM_SIZE: u64 = 0x1000_0000;

const PCIEXBAR: u16 = 0x60;
const PCIEXBAR_ENABLE: u32 = 1;
const PCIEXBAR_LENGTH: u32 = 3 << 1;
const PAM: u16 = 0x90;

pub struct MchOptions {
    pub shadow: Arc<dyn Shadow>,
    pub mmio: Arc<Bus>,
}

pub struct Mch {
    space: Mutex<Space>,
    shadow: Arc<dyn Shadow>,
    place: Placed,
    /// The window reaches this function, so the board keeps it.
    ecam: OnceLock<Weak<Ecam>>,
}

impl Mch {
    pub fn connect(&self, ecam: &Arc<Ecam>) {
        let _ = self.ecam.set(Arc::downgrade(ecam));
    }

    fn decode(&self, space: &Space) {
        let low = space.dword(PCIEXBAR);
        let base = u64::from(space.dword(PCIEXBAR + 4)) << 32 | u64::from(low & 0xf000_0000);
        let size = ECAM_SIZE >> ((low & PCIEXBAR_LENGTH) >> 1).min(2);
        let wanted = (low & PCIEXBAR_ENABLE != 0).then_some(base);
        if let Some(ecam) = self.ecam.get().and_then(Weak::upgrade) {
            self.place.set(wanted, size, || ecam);
        }
    }
}

impl Vendor for Mch {
    fn read_vendor(&self, offset: u16) -> u32 {
        self.space.lock().unwrap().dword(offset)
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        let mut space = self.space.lock().unwrap();
        space.write(offset, value, mask);
        if (PAM & !3..PAM + 7).contains(&offset) {
            apply_pam(&space, PAM, &*self.shadow);
        }
        if (PCIEXBAR..PCIEXBAR + 8).contains(&offset) {
            self.decode(&space);
        }
    }
}

impl PciDevice for Mch {
    type Options = MchOptions;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x29c0,
        revision: 0,
        class: 0x06_0000,
        subsystem_vendor: SUBSYSTEM_VENDOR,
        subsystem: SUBSYSTEM,
    };
    const PIN: u8 = 0;

    fn build(_: Context, options: MchOptions) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            space: Mutex::default(),
            shadow: options.shadow,
            place: Placed::new(&options.mmio),
            ecam: OnceLock::new(),
        }))
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }
}

impl Snapshot for Mch {
    type State = Vec<u8>;

    fn save(&self) -> Vec<u8> {
        self.space.lock().unwrap().0.clone()
    }

    fn restore(&self, state: Vec<u8>) -> Result<()> {
        let mut space = self.space.lock().unwrap();
        *space = Space(state);
        apply_pam(&space, PAM, &*self.shadow);
        self.decode(&space);
        Ok(())
    }
}

const PMBASE: u16 = 0x40;
const ACPI_CNTL: u16 = 0x44;
const ACPI_EN: u8 = 1 << 7;
const PM_SIZE: u64 = 0x80;
/// `SMI_EN` reads `SMI_APMC` so firmware sees its SMM setup as done.
const GPE: u64 = 0x20;
pub const GPE_SIZE: u64 = 0x10;
const SMI_EN: u64 = 0x30;
const SMI_APMC: u64 = 1 << 5;

/// PIRQA to PIRQD, then PIRQE to PIRQH.
const PIRQ: [u16; LINES] = [0x60, 0x61, 0x62, 0x63, 0x68, 0x69, 0x6a, 0x6b];
pub const LINES: usize = 8;
pub const FIRST_PIN: usize = 16;

/// The PIRQ line a function's pin reaches, which the DSDT repeats.
pub const fn pirq(slot: u8, pin: u8) -> usize {
    (slot as usize + pin as usize) % LINES
}

pub struct LpcOptions {
    pub power: Arc<Power>,
    pub pio: Arc<Bus>,
    pub irq: Irq,
    pub pin: Arc<dyn Fn(usize, bool) + Send + Sync>,
}

pub struct Lpc {
    routes: Mutex<Pirqs<LINES>>,
    power: Arc<Power>,
    place: Placed,
    irq: Irq,
    pin: Arc<dyn Fn(usize, bool) + Send + Sync>,
}

struct Ports {
    registers: Registers,
    gpe: Gpe,
}

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) {
        match offset {
            ..GPE => self.registers.read(offset, data),
            GPE..SMI_EN => self.gpe.read(offset - GPE, data),
            SMI_EN => reply(data, SMI_APMC),
            _ => data.fill(0),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        match offset {
            ..GPE => self.registers.write(offset, data),
            GPE..SMI_EN => self.gpe.write(offset - GPE, data),
            _ => {}
        }
    }
}

impl Lpc {
    fn update(&self, routes: &mut Pirqs<LINES>) {
        for (line, held) in routes.held().into_iter().enumerate() {
            (self.pin)(FIRST_PIN + line, held);
        }
        routes.update(&self.irq);
    }

    pub fn line(self: &Arc<Self>, slot: u8, pin: u8, source: u32) -> Box<dyn Line> {
        Box::new(PirqLine {
            lpc: Arc::downgrade(self),
            line: pirq(slot, pin),
            source,
        })
    }

    fn decode(&self, space: &Space) {
        let base = u64::from(space.dword(PMBASE) & 0xff80);
        let wanted = (space.byte(ACPI_CNTL) & ACPI_EN != 0 && base != 0).then_some(base);
        self.place.set(wanted, PM_SIZE, || {
            Arc::new(Ports {
                registers: Registers(Arc::clone(&self.power)),
                gpe: Gpe {
                    power: Arc::clone(&self.power),
                    half: GPE_SIZE / 2,
                },
            })
        });
    }
}

struct PirqLine {
    lpc: Weak<Lpc>,
    line: usize,
    source: u32,
}

impl Line for PirqLine {
    fn set(&self, level: bool) {
        let Some(lpc) = self.lpc.upgrade() else {
            return;
        };
        let mut routes = lpc.routes.lock().unwrap();
        routes.hold(self.line, self.source, level);
        lpc.update(&mut routes);
    }
}

impl Vendor for Lpc {
    fn read_vendor(&self, offset: u16) -> u32 {
        self.routes.lock().unwrap().space.dword(offset)
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        let mut routes = self.routes.lock().unwrap();
        routes.space.write(offset, value, mask);
        self.update(&mut routes);
        self.decode(&routes.space);
    }
}

impl PciDevice for Lpc {
    type Options = LpcOptions;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x2918,
        revision: 0x02,
        class: 0x06_0100,
        subsystem_vendor: SUBSYSTEM_VENDOR,
        subsystem: SUBSYSTEM,
    };
    const PIN: u8 = 0;
    const MULTIFUNCTION: bool = true;

    fn build(_: Context, options: LpcOptions) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            routes: Mutex::new(Pirqs::new(PIRQ)),
            power: options.power,
            place: Placed::new(&options.pio),
            irq: options.irq,
            pin: options.pin,
        }))
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }
}

impl Snapshot for Lpc {
    type State = (Vec<u8>, power::State);

    fn save(&self) -> Self::State {
        let space = self.routes.lock().unwrap().space.0.clone();
        (space, self.power.save())
    }

    fn restore(&self, (saved, power): Self::State) -> Result<()> {
        let mut routes = self.routes.lock().unwrap();
        routes.restore(saved);
        self.update(&mut routes);
        self.decode(&routes.space);
        self.power.restore(power)
    }
}
