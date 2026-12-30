//! i440FX/PIIX3/PIIX4 PCI identities stay fixed so guests find the devices
//! they installed on.
use super::power::{self, Power, Registers};
use crate::{
    Result,
    bus::{Bus, Placed},
    device::pci::{Context, Identity, PciDevice, Vendor},
    irq::Line,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, Weak};

const SUBSYSTEM_VENDOR: u16 = 0x1af4;
const SUBSYSTEM: u16 = 0x1100;

/// The device-specific configuration bytes from 0x40.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Space(pub(super) Vec<u8>);

impl Default for Space {
    fn default() -> Self {
        Self(vec![0; 0xc0])
    }
}

impl Space {
    pub(crate) fn dword(&self, offset: u16) -> u32 {
        let at = usize::from(offset - 0x40);
        u32::from_le_bytes(self.0[at..at + 4].try_into().unwrap())
    }

    pub(crate) fn write(&mut self, offset: u16, value: u32, mask: u32) {
        let merged = self.dword(offset) & !mask | value & mask;
        let at = usize::from(offset - 0x40);
        self.0[at..at + 4].copy_from_slice(&merged.to_le_bytes());
    }

    pub(super) fn byte(&self, offset: u16) -> u8 {
        self.0[usize::from(offset - 0x40)]
    }

    pub(super) fn set(&mut self, offset: u16, value: u8) {
        self.0[usize::from(offset - 0x40)] = value;
    }
}

pub trait Shadow: Send + Sync {
    fn set(&self, region: usize, read: bool, write: bool);
}

const PAM: u16 = 0x59;
/// The first PAM register's high nibble holds 0xf0000–0xfffff, and each
/// next register's nibbles 16 KiB from 0xc0000 up.
pub const PAM_REGIONS: usize = 13;

pub(super) fn apply_pam(space: &Space, first: u16, shadow: &dyn Shadow) {
    for region in 0..PAM_REGIONS {
        let (register, high) = match region {
            0 => (first, true),
            region => (first + 1 + (region as u16 - 1) / 2, region % 2 == 0),
        };
        let bits = space.byte(register) >> if high { 4 } else { 0 };
        shadow.set(region, bits & 1 != 0, bits & 2 != 0);
    }
}

pub struct I440fx {
    space: Mutex<Space>,
    shadow: Arc<dyn Shadow>,
}

impl Vendor for I440fx {
    fn read_vendor(&self, offset: u16) -> u32 {
        self.space.lock().unwrap().dword(offset)
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        let mut space = self.space.lock().unwrap();
        space.write(offset, value, mask);
        if (PAM & !3..PAM + 7).contains(&offset) {
            apply_pam(&space, PAM, &*self.shadow);
        }
    }
}

impl PciDevice for I440fx {
    type Options = Arc<dyn Shadow>;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x1237,
        revision: 0x02,
        class: 0x06_0000,
        subsystem_vendor: SUBSYSTEM_VENDOR,
        subsystem: SUBSYSTEM,
    };
    const PIN: u8 = 0;

    fn build(_: Context, shadow: Arc<dyn Shadow>) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            space: Mutex::default(),
            shadow,
        }))
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }
}

impl Snapshot for I440fx {
    type State = Vec<u8>;

    fn save(&self) -> Vec<u8> {
        self.space.lock().unwrap().0.clone()
    }

    fn restore(&self, state: Vec<u8>) -> Result<()> {
        let mut space = self.space.lock().unwrap();
        *space = Space(state);
        apply_pam(&space, PAM, &*self.shadow);
        Ok(())
    }
}

pub type Irq = Arc<dyn Fn(u8, u32, bool) + Send + Sync>;

const PIRQ_DISABLED: u8 = 0x80;
const PCI_SOURCE: u32 = 1;

pub(super) struct Pirqs<const LINES: usize> {
    pub(super) space: Space,
    registers: [u16; LINES],
    levels: [u32; LINES],
    raised: u16,
}

impl<const LINES: usize> Pirqs<LINES> {
    pub(super) fn new(registers: [u16; LINES]) -> Self {
        let mut space = Space::default();
        for register in registers {
            space.set(register, PIRQ_DISABLED);
        }
        Self {
            space,
            registers,
            levels: [0; LINES],
            raised: 0,
        }
    }

    pub(super) fn hold(&mut self, line: usize, source: u32, level: bool) {
        let bit = 1 << source;
        let held = &mut self.levels[line];
        *held = *held & !bit | if level { bit } else { 0 };
    }

    pub(super) fn held(&self) -> [bool; LINES] {
        self.levels.map(|level| level != 0)
    }

    pub(super) fn update(&mut self, irq: &Irq) {
        let mut raised = 0u16;
        for (&level, register) in self.levels.iter().zip(self.registers) {
            let route = self.space.byte(register);
            if level != 0 && route & PIRQ_DISABLED == 0 {
                raised |= 1 << (route & 0xf);
            }
        }
        let changed = raised ^ self.raised;
        self.raised = raised;
        for request in (0..16).filter(|request| changed & 1 << request != 0) {
            irq(request, PCI_SOURCE, raised & 1 << request != 0);
        }
    }

    /// Takes saved configuration bytes; the next update raises every
    /// request the lines hold.
    pub(super) fn restore(&mut self, saved: Vec<u8>) {
        self.space = Space(saved);
        self.raised = 0;
    }
}

const PIRQ: [u16; 4] = [0x60, 0x61, 0x62, 0x63];

pub struct Piix3 {
    routes: Mutex<Pirqs<4>>,
    irq: Irq,
}

impl Piix3 {
    pub fn line(self: &Arc<Self>, slot: u8, pin: u8, source: u32) -> Box<dyn Line> {
        Box::new(PirqLine {
            piix: Arc::downgrade(self),
            line: usize::from((slot + 3 + pin) & 3),
            source,
        })
    }
}

struct PirqLine {
    piix: Weak<Piix3>,
    line: usize,
    source: u32,
}

impl Line for PirqLine {
    fn set(&self, level: bool) {
        let Some(piix) = self.piix.upgrade() else {
            return;
        };
        let mut routes = piix.routes.lock().unwrap();
        routes.hold(self.line, self.source, level);
        routes.update(&piix.irq);
    }
}

impl Vendor for Piix3 {
    fn read_vendor(&self, offset: u16) -> u32 {
        self.routes.lock().unwrap().space.dword(offset)
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        let mut routes = self.routes.lock().unwrap();
        routes.space.write(offset, value, mask);
        routes.update(&self.irq);
    }
}

impl PciDevice for Piix3 {
    type Options = Irq;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x7000,
        revision: 0,
        class: 0x06_0100,
        subsystem_vendor: SUBSYSTEM_VENDOR,
        subsystem: SUBSYSTEM,
    };
    const PIN: u8 = 0;
    const MULTIFUNCTION: bool = true;

    fn build(_: Context, irq: Irq) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            routes: Mutex::new(Pirqs::new(PIRQ)),
            irq,
        }))
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }
}

impl Snapshot for Piix3 {
    type State = Vec<u8>;

    fn save(&self) -> Vec<u8> {
        self.routes.lock().unwrap().space.0.clone()
    }

    fn restore(&self, state: Vec<u8>) -> Result<()> {
        let mut routes = self.routes.lock().unwrap();
        routes.restore(state);
        routes.update(&self.irq);
        Ok(())
    }
}

const PMBASE: u16 = 0x40;
const PMREGMISC: u16 = 0x80;
/// Marks the firmware's SMM setup done, as these machines have no SMM.
const DEVACTB_HIGH: u16 = 0x5b;
pub const GPE: u64 = 0xafe0;
pub const GPE_SIZE: u64 = 4;
const PM_SIZE: u64 = 0x40;

pub struct PmOptions {
    pub power: Arc<Power>,
    pub pio: Arc<Bus>,
}

pub struct Pm {
    space: Mutex<Space>,
    power: Arc<Power>,
    place: Placed,
}

impl Pm {
    fn decode(&self, space: &Space) {
        let base = u64::from(space.dword(PMBASE) & 0xffc0);
        let wanted = (space.byte(PMREGMISC) & 1 != 0 && base != 0).then_some(base);
        self.place.set(wanted, PM_SIZE, || {
            Arc::new(Registers(Arc::clone(&self.power)))
        });
    }
}

impl Vendor for Pm {
    fn read_vendor(&self, offset: u16) -> u32 {
        self.space.lock().unwrap().dword(offset)
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        let mut space = self.space.lock().unwrap();
        space.write(offset, value, mask);
        self.decode(&space);
    }
}

impl PciDevice for Pm {
    type Options = PmOptions;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x7113,
        revision: 0x03,
        class: 0x06_8000,
        subsystem_vendor: SUBSYSTEM_VENDOR,
        subsystem: SUBSYSTEM,
    };

    fn build(_: Context, options: PmOptions) -> Result<Arc<Self>> {
        let mut space = Space::default();
        space.set(DEVACTB_HIGH, 0x02);
        Ok(Arc::new(Self {
            space: Mutex::new(space),
            power: options.power,
            place: Placed::new(&options.pio),
        }))
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }
}

impl Snapshot for Pm {
    type State = (Vec<u8>, power::State);

    fn save(&self) -> Self::State {
        (self.space.lock().unwrap().0.clone(), self.power.save())
    }

    fn restore(&self, (saved, power): Self::State) -> Result<()> {
        let mut space = self.space.lock().unwrap();
        *space = Space(saved);
        self.decode(&space);
        self.power.restore(power)
    }
}
